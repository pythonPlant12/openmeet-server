//! Account deletion, the coordinator that runs every owner's cleanup in one transaction. Direct
//! conversations and groups with no other member go with the account. Groups it owns pass to the next
//! member, as when an owner leaves. Its messages and calls in the remaining groups move to the placeholder
//! account, so other members keep their history.
//!
//! Owners that have moved to the feature layout delete their rows through their `delete_user_data`
//! service; conversations also passes on the user's groups and deletes the conversations that end with
//! the account. The message and call writes below stay inline until those features move and add their
//! own services.

use std::collections::HashSet;

use diesel::prelude::*;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::avatars::delete_avatar;
use crate::{
    AppState,
    auth::{self, models::DELETED_USER_ID},
    common::{ApiError, ApiResult},
    rooms::{history, meetings},
    schema::{
        call_session_members, call_sessions, conversation_message_attachments,
        conversation_messages, revoked_sfu_rooms, users,
    },
    social::{
        conversations,
        events::services::SocialResource,
        friends,
        groups::{disconnect_user_from_sfu_rooms, revoke_and_close_sfu_rooms},
        models::NewRevokedSfuRoom,
        notifications, presence,
    },
};

const DELETED_USER_NAME: &str = "Deleted user";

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
        if let Err(error) = delete_avatar(state.avatar_storage.as_ref(), &avatar_key).await {
            tracing::warn!(%error, %user_id, %avatar_key, "Failed to remove deleted account avatar");
        }
    }
    for attachment_key in deleted.attachment_keys {
        if let Err(error) = state.avatar_storage.delete(&attachment_key).await {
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
    meetings::services::delete_user_data(conn, user_id).await?;
    history::services::delete_user_data(conn, user_id).await?;

    let released = conversations::services::release_user_conversations(conn, user_id).await?;
    deleted.conversation_recipients = released.recipients;
    delete_conversations(conn, &released.ended, &mut deleted).await?;
    let kept = released.kept_groups;

    // Expired calls can still hold SFU peers until every participant leaves.
    let (left_call_ids, left_room_ids): (Vec<Uuid>, Vec<String>) = call_sessions::table
        .inner_join(call_session_members::table)
        .filter(call_sessions::conversation_id.eq_any(&kept))
        .filter(call_sessions::status.eq_any(["active", "expired"]))
        .filter(call_session_members::user_id.eq(user_id))
        .select((call_sessions::id, call_sessions::sfu_room_id))
        .load::<(Uuid, String)>(conn)
        .await?
        .into_iter()
        .unzip();
    deleted.left_room_ids = left_room_ids;
    deleted.call_recipients.extend(
        call_session_members::table
            .filter(call_session_members::call_session_id.eq_any(&left_call_ids))
            .select(call_session_members::user_id)
            .load::<Uuid>(conn)
            .await?,
    );

    diesel::update(
        conversation_messages::table.filter(conversation_messages::sender_id.eq(user_id)),
    )
    .set((
        conversation_messages::sender_id.eq(DELETED_USER_ID),
        conversation_messages::sender_name.eq(DELETED_USER_NAME),
    ))
    .execute(conn)
    .await?;
    diesel::update(call_sessions::table.filter(call_sessions::initiator_id.eq(user_id)))
        .set(call_sessions::initiator_id.eq(DELETED_USER_ID))
        .execute(conn)
        .await?;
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
    deleted.call_recipients.extend(
        call_session_members::table
            .inner_join(call_sessions::table)
            .filter(call_sessions::conversation_id.eq_any(conversation_ids))
            .select(call_session_members::user_id)
            .load::<Uuid>(conn)
            .await?,
    );
    deleted.revoked_room_ids = call_sessions::table
        .filter(call_sessions::conversation_id.eq_any(conversation_ids))
        .select(call_sessions::sfu_room_id)
        .load(conn)
        .await?;
    deleted.attachment_keys = conversation_message_attachments::table
        .inner_join(conversation_messages::table.on(
            conversation_messages::sequence.eq(conversation_message_attachments::message_sequence),
        ))
        .filter(conversation_messages::conversation_id.eq_any(conversation_ids))
        .select(conversation_message_attachments::storage_key)
        .load(conn)
        .await?;
    let tombstones = deleted
        .revoked_room_ids
        .iter()
        .map(|sfu_room_id| NewRevokedSfuRoom { sfu_room_id })
        .collect::<Vec<_>>();
    if !tombstones.is_empty() {
        diesel::insert_into(revoked_sfu_rooms::table)
            .values(&tombstones)
            .on_conflict_do_nothing()
            .execute(conn)
            .await?;
    }
    deleted
        .avatar_keys
        .extend(conversations::services::delete_conversations(conn, conversation_ids).await?);
    Ok(())
}

fn user_not_found() -> ApiError {
    ApiError::not_found("User not found")
}
