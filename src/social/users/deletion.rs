//! Account deletion, the coordinator that runs every owner's cleanup in one transaction. Direct
//! conversations and groups with no other member go with the account. Groups it owns pass to the next
//! member, as when an owner leaves. Its messages and calls in the remaining groups move to the placeholder
//! account, so other members keep their history.
//!
//! Each table owner deletes its rows through its `delete_user_data` service. Conversations also passes on
//! the user's groups and deletes the conversations that end with the account. Calls revoke the rooms of
//! the conversations that end and report the calls the user leaves in the remaining groups.

use std::collections::HashSet;

use diesel::prelude::*;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::{avatars::delete_avatar, services::user_not_found};
use crate::{
    AppState,
    auth::{self, models::DELETED_USER_ID},
    common::ApiResult,
    rooms::{
        calls::{
            self,
            services::{disconnect_user_from_sfu_rooms, revoke_and_close_sfu_rooms},
        },
        history, meetings,
    },
    schema::users,
    social::{
        conversations, events::services::SocialResource, friends, groups::invitations, messages,
        notifications, presence, segments,
    },
};

/// What is left to clean up outside the database once the account is gone.
#[derive(Default)]
struct DeletedAccount {
    avatar_keys: Vec<String>,
    attachment_keys: Vec<String>,
    /// Calls of deleted conversations: every peer leaves.
    revoked_room_ids: Vec<String>,
    /// Calls of remaining groups: only the deleted user leaves.
    left_room_ids: Vec<String>,
    conversation_recipients: HashSet<Uuid>,
    call_recipients: HashSet<Uuid>,
    friend_ids: HashSet<Uuid>,
}

/// Deletes the account and everything that belongs only to it. Fails with 404 for an unknown account or the
/// placeholder account.
/// The caller has authorized the deletion.
pub(super) async fn delete_account(state: &AppState, user_id: Uuid) -> ApiResult<()> {
    if user_id == DELETED_USER_ID {
        return Err(user_not_found());
    }
    let mut conn = state.pool.get().await?;
    let deleted = conn
        .transaction(async move |conn| delete_account_rows(conn, user_id).await)
        .await?;

    revoke_and_close_sfu_rooms(state, &deleted.revoked_room_ids).await;
    disconnect_user_from_sfu_rooms(state, &deleted.left_room_ids, user_id).await;
    state.social_events.publish(
        deleted.conversation_recipients,
        SocialResource::Conversations,
    );
    state
        .social_events
        .publish(deleted.call_recipients, SocialResource::Calls);
    state
        .social_events
        .publish(deleted.friend_ids, SocialResource::Friends);
    for avatar_key in deleted.avatar_keys {
        if let Err(error) = delete_avatar(state.object_storage.as_ref(), &avatar_key).await {
            tracing::warn!(%error, %user_id, %avatar_key, "Failed to remove deleted account avatar");
        }
    }
    for attachment_key in deleted.attachment_keys {
        if let Err(error) = state.object_storage.delete(&attachment_key).await {
            tracing::warn!(%error, %user_id, %attachment_key, "Failed to remove deleted account attachment");
        }
    }
    Ok(())
}

async fn delete_account_rows(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> ApiResult<DeletedAccount> {
    let avatar_key: Option<String> = users::table
        .find(user_id)
        .select(users::avatar_key)
        .for_update()
        .first(conn)
        .await
        .optional()?
        .ok_or_else(user_not_found)?;
    let mut deleted = DeletedAccount {
        avatar_keys: avatar_key.into_iter().collect(),
        ..DeletedAccount::default()
    };

    deleted.friend_ids = friends::services::delete_user_data(conn, user_id)
        .await?
        .into_iter()
        .collect();
    presence::services::delete_user_data(conn, user_id).await?;
    notifications::services::delete_user_data(conn, user_id).await?;
    segments::services::delete_user_data(conn, user_id).await?;
    invitations::services::delete_user_data(conn, user_id).await?;
    meetings::services::delete_user_data(conn, user_id).await?;
    history::services::delete_user_data(conn, user_id).await?;

    let released = conversations::services::release_user_conversations(conn, user_id).await?;
    deleted.conversation_recipients = released.recipients;
    delete_conversations(conn, &released.ended, &mut deleted).await?;

    let left = calls::services::user_call_rooms(conn, &released.kept_groups, user_id).await?;
    deleted.left_room_ids = left.room_ids;
    deleted.call_recipients.extend(left.member_ids);

    messages::services::delete_user_data(conn, user_id).await?;
    calls::services::delete_user_data(conn, user_id).await?;
    conversations::services::delete_user_data(conn, user_id).await?;
    auth::services::delete_user_data(conn, user_id).await?;

    deleted.conversation_recipients.remove(&user_id);
    deleted.call_recipients.remove(&user_id);
    Ok(deleted)
}

/// Deletes conversations that end with the account, and records their calls and stored files first, since
/// those rows go with the conversations.
async fn delete_conversations(
    conn: &mut AsyncPgConnection,
    conversation_ids: &[Uuid],
    deleted: &mut DeletedAccount,
) -> ApiResult<()> {
    if conversation_ids.is_empty() {
        return Ok(());
    }
    let calls = calls::services::conversation_call_rooms(conn, conversation_ids).await?;
    deleted.call_recipients.extend(calls.member_ids);
    deleted.revoked_room_ids = calls.room_ids;
    deleted.attachment_keys =
        messages::services::attachment_keys_in_conversations(conn, conversation_ids).await?;
    calls::services::revoke_sfu_rooms(conn, &deleted.revoked_room_ids).await?;
    deleted
        .avatar_keys
        .extend(conversations::services::delete_conversations(conn, conversation_ids).await?);
    Ok(())
}
