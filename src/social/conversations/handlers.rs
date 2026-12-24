use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use chrono::Utc;
use diesel::{deserialize::QueryableByName, prelude::*, sql_query, sql_types::Uuid as SqlUuid};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::{
    models::{Conversation, DirectMessageRequest, NewConversation, NewDirectMessageRequest},
    serializers::{
        DirectMessageRequestResponse, OpenDirectConversationResponse, RespondToDirectMessageRequest,
    },
    services::{
        ConversationAccess, ConversationKind, ConversationResponse, authorize_chat_actor,
        authorize_listed_conversation, conversation_live_room, conversation_response,
        guest_conversation, mark_guest_delivered, mark_guest_read, mark_read,
        publish_progress_change, unpin, user_conversation, user_conversations,
    },
};
use crate::{
    AppState,
    auth::{ChatActor, CurrentUser, guest_passes::MeetingChatGuest},
    common::{ApiError, ApiResult},
    schema::{
        conversation_hidden_states, conversation_messages, conversation_pins, conversations,
        direct_message_requests, users,
    },
    social::{
        events::services::SocialResource, friends::services::are_friends,
        messages::services::mark_all_edits_read, users::services::ensure_user_exists,
    },
};

// GET /social/conversations
pub(super) async fn list_conversations(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<Json<Vec<ConversationResponse>>> {
    let mut conn = state.pool.get().await?;
    Ok(Json(user_conversations(&mut conn, user.id()).await?))
}

// GET /social/conversations/{id}
/// One conversation with the user's unread count, also a meeting chat, which the list never shows. A guest
/// gets only the meeting chat of the room they are in.
pub(super) async fn get_conversation(
    State(state): State<AppState>,
    actor: ChatActor,
    Path(conversation_id): Path<Uuid>,
) -> ApiResult<Json<ConversationResponse>> {
    let mut conn = state.pool.get().await?;
    let conversation = match &actor {
        ChatActor::User(user) => {
            let live = conversation_live_room(&mut conn, &state.room_repo, conversation_id).await?;
            user_conversation(&mut conn, &live, conversation_id, user.id()).await?
        }
        ChatActor::Guest(guest) => guest_conversation(&mut conn, conversation_id, guest).await?,
    };
    Ok(Json(conversation))
}

// DELETE /social/conversations/{id}
/// Hides a direct conversation from the user's list until either user sends a message or the user opens
/// it again.
pub(super) async fn hide_direct_conversation(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(conversation_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let conversation: Conversation = conversations::table
        .find(conversation_id)
        .select(Conversation::as_select())
        .first(&mut conn)
        .await
        .optional()?
        .ok_or_else(conversation_not_found)?;

    if ConversationKind::of(&conversation) != Some(ConversationKind::Direct)
        || (conversation.direct_user_low_id != Some(user_id)
            && conversation.direct_user_high_id != Some(user_id))
    {
        return Err(conversation_not_found());
    }

    diesel::insert_into(conversation_hidden_states::table)
        .values((
            conversation_hidden_states::conversation_id.eq(conversation_id),
            conversation_hidden_states::user_id.eq(user_id),
        ))
        .on_conflict((
            conversation_hidden_states::conversation_id,
            conversation_hidden_states::user_id,
        ))
        .do_nothing()
        .execute(&mut conn)
        .await?;
    // A hidden conversation is not in the list, so its pin would only use up one of the user's pins.
    unpin(&mut conn, conversation_id, user_id).await?;
    state
        .social_events
        .publish([user_id], SocialResource::Conversations);
    Ok(StatusCode::NO_CONTENT)
}

// POST /social/conversations/direct/{user_id}
/// Opens the direct conversation with another user. Friends get it at once; anyone else first gets a
/// direct-message request that the other user accepts or declines.
pub(super) async fn open_direct_conversation(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(target_id): Path<Uuid>,
) -> ApiResult<Json<OpenDirectConversationResponse>> {
    let user_id = user.id();
    if target_id == user_id {
        return Err(ApiError::bad_request(
            "Cannot open a direct conversation with yourself",
        ));
    }
    let mut conn = state.pool.get().await?;
    ensure_user_exists(&mut conn, target_id).await?;

    if let Some(conversation) = find_direct_conversation(&mut conn, user_id, target_id).await? {
        unhide(&mut conn, conversation.id, user_id).await?;
        state
            .social_events
            .publish([user_id], SocialResource::Conversations);
        return Ok(Json(OpenDirectConversationResponse {
            state: "available".to_string(),
            conversation: Some(conversation_response(&conversation, user_id, None)?),
            request_id: None,
        }));
    }

    if are_friends(&mut conn, user_id, target_id).await? {
        let conversation = conn
            .transaction(async move |conn| -> ApiResult<Conversation> {
                let conversation = ensure_direct_conversation(conn, user_id, target_id).await?;
                resolve_pending_direct_request(conn, user_id, target_id).await?;
                Ok(conversation)
            })
            .await?;
        unhide(&mut conn, conversation.id, user_id).await?;
        state
            .social_events
            .publish([user_id, target_id], SocialResource::Conversations);
        return Ok(Json(OpenDirectConversationResponse {
            state: "available".to_string(),
            conversation: Some(conversation_response(&conversation, user_id, None)?),
            request_id: None,
        }));
    }

    let existing: Option<DirectMessageRequest> = direct_message_requests::table
        .filter(
            direct_message_requests::requester_id
                .eq(user_id)
                .and(direct_message_requests::recipient_id.eq(target_id))
                .or(direct_message_requests::requester_id
                    .eq(target_id)
                    .and(direct_message_requests::recipient_id.eq(user_id))),
        )
        .select(DirectMessageRequest::as_select())
        .first(&mut conn)
        .await
        .optional()?;
    if let Some(request) = existing {
        if request.requester_id == user_id && request.status == "pending" {
            return Ok(Json(OpenDirectConversationResponse {
                state: "pending".to_string(),
                conversation: None,
                request_id: Some(request.id),
            }));
        }
        if request.status == "accepted" {
            let conversation = ensure_direct_conversation(&mut conn, user_id, target_id).await?;
            state
                .social_events
                .publish([user_id, target_id], SocialResource::Conversations);
            return Ok(Json(OpenDirectConversationResponse {
                state: "available".to_string(),
                conversation: Some(conversation_response(&conversation, user_id, None)?),
                request_id: Some(request.id),
            }));
        }
        return Err(ApiError::conflict(DIRECT_REQUEST_EXISTS));
    }

    let request: DirectMessageRequest = diesel::insert_into(direct_message_requests::table)
        .values(NewDirectMessageRequest {
            requester_id: user_id,
            recipient_id: target_id,
        })
        .returning(DirectMessageRequest::as_returning())
        .get_result(&mut conn)
        .await
        .map_err(ApiError::when_unique_violation(DIRECT_REQUEST_EXISTS))?;

    state
        .social_events
        .publish([target_id], SocialResource::Conversations);

    Ok(Json(OpenDirectConversationResponse {
        state: "pending".to_string(),
        conversation: None,
        request_id: Some(request.id),
    }))
}

// GET /social/conversations/direct/requests
pub(super) async fn list_direct_message_requests(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<Json<Vec<DirectMessageRequestResponse>>> {
    let mut conn = state.pool.get().await?;
    let requests: Vec<DirectMessageRequest> = direct_message_requests::table
        .filter(direct_message_requests::recipient_id.eq(user.id()))
        .filter(direct_message_requests::status.eq("pending"))
        .order(direct_message_requests::created_at.desc())
        .select(DirectMessageRequest::as_select())
        .load(&mut conn)
        .await?;

    Ok(Json(
        requests
            .into_iter()
            .map(|request| DirectMessageRequestResponse {
                id: request.id,
                requester_id: request.requester_id,
                created_at: request.created_at,
            })
            .collect(),
    ))
}

// POST /social/conversations/direct/requests/{id}/respond
pub(super) async fn respond_to_direct_message_request(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(request_id): Path<Uuid>,
    Json(request): Json<RespondToDirectMessageRequest>,
) -> ApiResult<Json<OpenDirectConversationResponse>> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let (direct_request, conversation) = conn
        .transaction(
            async move |conn| -> ApiResult<(DirectMessageRequest, Option<Conversation>)> {
                let status = if request.accept {
                    "accepted"
                } else {
                    "declined"
                };
                let direct_request: DirectMessageRequest = diesel::update(
                    direct_message_requests::table
                        .filter(direct_message_requests::id.eq(request_id))
                        .filter(direct_message_requests::recipient_id.eq(user_id))
                        .filter(direct_message_requests::status.eq("pending")),
                )
                .set((
                    direct_message_requests::status.eq(status),
                    direct_message_requests::updated_at.eq(Utc::now()),
                ))
                .returning(DirectMessageRequest::as_returning())
                .get_result(conn)
                .await
                .map_err(ApiError::when_not_found(
                    "Direct-message request is no longer available",
                ))?;

                let conversation = if request.accept {
                    Some(
                        ensure_direct_conversation(conn, user_id, direct_request.requester_id)
                            .await?,
                    )
                } else {
                    None
                };

                Ok((direct_request, conversation))
            },
        )
        .await?;

    state.social_events.publish(
        [direct_request.requester_id, direct_request.recipient_id],
        SocialResource::Conversations,
    );

    let Some(conversation) = conversation else {
        return Ok(Json(OpenDirectConversationResponse {
            state: "declined".to_string(),
            conversation: None,
            request_id: Some(direct_request.id),
        }));
    };
    Ok(Json(OpenDirectConversationResponse {
        state: "available".to_string(),
        conversation: Some(conversation_response(&conversation, user_id, None)?),
        request_id: Some(direct_request.id),
    }))
}

// POST /social/conversations/{id}/read
/// A guest may mark only the meeting chat of the room they are in.
pub(super) async fn mark_conversation_read(
    State(state): State<AppState>,
    actor: ChatActor,
    Path(conversation_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let mut conn = state.pool.get().await?;
    let live = conversation_live_room(&mut conn, &state.room_repo, conversation_id).await?;
    authorize_chat_actor(
        &mut conn,
        &live,
        conversation_id,
        &actor,
        ConversationAccess::Read,
    )
    .await?;
    let latest_sequence: Option<i64> = conversation_messages::table
        .filter(conversation_messages::conversation_id.eq(conversation_id))
        .select(diesel::dsl::max(conversation_messages::sequence))
        .first(&mut conn)
        .await?;
    let latest_sequence = latest_sequence.unwrap_or(0);
    let user_id = match &actor {
        ChatActor::User(user) => user.id(),
        ChatActor::Guest(guest) => {
            if mark_guest_read(
                &mut conn,
                conversation_id,
                guest.guest_id(),
                latest_sequence,
            )
            .await?
            {
                publish_progress_change(&state, &mut conn, &[conversation_id], None).await?;
            }
            return Ok(StatusCode::NO_CONTENT);
        }
    };
    let saw_edits = mark_all_edits_read(&mut conn, conversation_id, user_id).await?;
    let advanced =
        mark_read(&mut conn, conversation_id, user_id, latest_sequence).await? || saw_edits;
    // Other open sessions of the same user refresh their unread badges, and the senders their message status.
    state
        .social_events
        .publish([user_id], SocialResource::Conversations);
    if advanced {
        publish_progress_change(&state, &mut conn, &[conversation_id], Some(user_id)).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(QueryableByName)]
struct DeliveredConversation {
    #[diesel(sql_type = SqlUuid)]
    conversation_id: Uuid,
}

// POST /social/conversations/delivered
/// Records that every message so far in the user's conversations reached one of their devices. Clients report
/// it whenever the `conversations` live update announces a change, and when they connect, so a message sent
/// while the user was offline turns delivered once they are back. Delivery progress never moves back.
/// It covers the groups the user is a member of, their direct conversations, and the meeting chats they
/// received messages in. A guest reports it for the meeting chat of the room they are in, whenever signaling
/// says that chat changed.
pub(super) async fn mark_conversations_delivered(
    State(state): State<AppState>,
    actor: ChatActor,
) -> ApiResult<StatusCode> {
    let user_id = match &actor {
        ChatActor::User(user) => user.id(),
        ChatActor::Guest(guest) => return mark_meeting_chat_delivered(&state, guest).await,
    };
    let mut conn = state.pool.get().await?;
    let delivered: Vec<DeliveredConversation> = sql_query(
        "WITH user_conversations AS (
             SELECT conversation_id FROM conversation_members WHERE user_id = $1
             UNION
             SELECT id FROM conversations
             WHERE kind = 'direct' AND (direct_user_low_id = $1 OR direct_user_high_id = $1)
             UNION
             SELECT messages.conversation_id
             FROM meeting_message_recipients AS recipients
             JOIN conversation_messages AS messages ON messages.sequence = recipients.message_sequence
             WHERE recipients.user_id = $1
         ),
         latest AS (
             SELECT messages.conversation_id, MAX(messages.sequence) AS sequence
             FROM conversation_messages AS messages
             JOIN user_conversations ON user_conversations.conversation_id = messages.conversation_id
             GROUP BY messages.conversation_id
         )
         INSERT INTO conversation_read_states (conversation_id, user_id, last_delivered_sequence)
         SELECT conversation_id, $1, sequence FROM latest
         ON CONFLICT (conversation_id, user_id) DO UPDATE
         SET last_delivered_sequence = EXCLUDED.last_delivered_sequence
         WHERE conversation_read_states.last_delivered_sequence < EXCLUDED.last_delivered_sequence
         RETURNING conversation_id",
    )
    .bind::<SqlUuid, _>(user_id)
    .load(&mut conn)
    .await?;
    if !delivered.is_empty() {
        let conversation_ids = delivered
            .iter()
            .map(|conversation| conversation.conversation_id)
            .collect::<Vec<_>>();
        // The senders' message status changes.
        publish_progress_change(&state, &mut conn, &conversation_ids, Some(user_id)).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The guest side of [`mark_conversations_delivered`]: every message so far in their room's meeting chat
/// reached the guest's device. A room nobody has chatted in yet has no meeting chat, and nothing to deliver.
async fn mark_meeting_chat_delivered(
    state: &AppState,
    guest: &MeetingChatGuest,
) -> ApiResult<StatusCode> {
    let mut conn = state.pool.get().await?;
    let Some(conversation_id) = conversations::table
        .filter(conversations::meeting_room_id.eq(guest.room_id()))
        .select(conversations::id)
        .first::<Uuid>(&mut conn)
        .await
        .optional()?
    else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let Some(sequence) = conversation_messages::table
        .filter(conversation_messages::conversation_id.eq(conversation_id))
        .select(diesel::dsl::max(conversation_messages::sequence))
        .first::<Option<i64>>(&mut conn)
        .await?
    else {
        return Ok(StatusCode::NO_CONTENT);
    };
    if mark_guest_delivered(&mut conn, conversation_id, guest.guest_id(), sequence).await? {
        publish_progress_change(state, &mut conn, &[conversation_id], None).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

// POST /social/conversations/{id}/unread
/// Flags a conversation as unread for the current user without changing message read progress.
/// Opening the conversation clears the flag.
pub(super) async fn mark_conversation_unread(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(conversation_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    authorize_listed_conversation(&mut conn, conversation_id, user_id).await?;
    sql_query(
        "INSERT INTO conversation_read_states (conversation_id, user_id, marked_unread)
         VALUES ($1, $2, TRUE)
         ON CONFLICT (conversation_id, user_id) DO UPDATE
         SET marked_unread = TRUE, updated_at = NOW()",
    )
    .bind::<SqlUuid, _>(conversation_id)
    .bind::<SqlUuid, _>(user_id)
    .execute(&mut conn)
    .await?;
    state
        .social_events
        .publish([user_id], SocialResource::Conversations);
    Ok(StatusCode::NO_CONTENT)
}

// POST /social/conversations/{id}/pin
/// Pins the conversation for the current user only. A conversation that is already pinned keeps its pinned
/// time. Fails with 409 when the user already has the most pinned conversations.
pub(super) async fn pin_conversation(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(conversation_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    authorize_listed_conversation(&mut conn, conversation_id, user_id).await?;
    conn.transaction(async move |conn| -> ApiResult<()> {
        // Locking the user's row makes concurrent pins by the same user wait, so together they cannot pass
        // the limit.
        users::table
            .find(user_id)
            .select(users::id)
            .for_no_key_update()
            .first::<Uuid>(conn)
            .await?;
        let pinned: Vec<Uuid> = conversation_pins::table
            .filter(conversation_pins::user_id.eq(user_id))
            .select(conversation_pins::conversation_id)
            .load(conn)
            .await?;
        if pinned.contains(&conversation_id) {
            return Ok(());
        }
        ensure_pin_allowed(pinned.len())?;
        diesel::insert_into(conversation_pins::table)
            .values((
                conversation_pins::user_id.eq(user_id),
                conversation_pins::conversation_id.eq(conversation_id),
            ))
            .execute(conn)
            .await?;
        Ok(())
    })
    .await?;
    // The user's other devices reorder their lists.
    state
        .social_events
        .publish([user_id], SocialResource::Conversations);
    Ok(StatusCode::NO_CONTENT)
}

// POST /social/conversations/{id}/unpin
/// Unpins the conversation for the current user. Unpinning a conversation that is not pinned does nothing.
pub(super) async fn unpin_conversation(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(conversation_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    unpin(&mut conn, conversation_id, user_id).await?;
    state
        .social_events
        .publish([user_id], SocialResource::Conversations);
    Ok(StatusCode::NO_CONTENT)
}

/// How many conversations one user can pin.
const MAX_PINNED_CONVERSATIONS: usize = 5;

/// Allows one more pin for a user who has `pinned_count` pinned conversations, or rejects it with 409.
fn ensure_pin_allowed(pinned_count: usize) -> ApiResult<()> {
    if pinned_count >= MAX_PINNED_CONVERSATIONS {
        return Err(ApiError::conflict(format!(
            "You can pin up to {MAX_PINNED_CONVERSATIONS} chats"
        )));
    }
    Ok(())
}

fn conversation_not_found() -> ApiError {
    ApiError::not_found("Conversation not found")
}

const DIRECT_REQUEST_EXISTS: &str = "A direct-message request already exists for these users";

async fn unhide(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    user_id: Uuid,
) -> ApiResult<()> {
    diesel::delete(
        conversation_hidden_states::table
            .filter(conversation_hidden_states::conversation_id.eq(conversation_id))
            .filter(conversation_hidden_states::user_id.eq(user_id)),
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// The users of a direct conversation, lower ID first, as the pair columns store them.
fn direct_pair(first_user_id: Uuid, second_user_id: Uuid) -> (Uuid, Uuid) {
    if first_user_id < second_user_id {
        (first_user_id, second_user_id)
    } else {
        (second_user_id, first_user_id)
    }
}

async fn ensure_direct_conversation(
    conn: &mut AsyncPgConnection,
    first_user_id: Uuid,
    second_user_id: Uuid,
) -> ApiResult<Conversation> {
    let (low_id, high_id) = direct_pair(first_user_id, second_user_id);
    diesel::insert_into(conversations::table)
        .values(NewConversation {
            id: Uuid::new_v4(),
            kind: "direct".to_string(),
            creator_id: first_user_id,
            title: None,
            access_policy: None,
            password_hash: None,
            direct_user_low_id: Some(low_id),
            direct_user_high_id: Some(high_id),
            group_code: None,
            legacy_group_code: None,
            avatar_key: None,
        })
        .on_conflict((
            conversations::direct_user_low_id,
            conversations::direct_user_high_id,
        ))
        .do_nothing()
        .execute(conn)
        .await?;

    // Direct access is derived from immutable pair columns, never membership rows.
    find_direct_conversation(conn, first_user_id, second_user_id)
        .await?
        .ok_or_else(|| ApiError::internal("direct conversation was not created"))
}

async fn resolve_pending_direct_request(
    conn: &mut AsyncPgConnection,
    first_user_id: Uuid,
    second_user_id: Uuid,
) -> QueryResult<()> {
    diesel::update(
        direct_message_requests::table
            .filter(direct_message_requests::status.eq("pending"))
            .filter(
                direct_message_requests::requester_id
                    .eq(first_user_id)
                    .and(direct_message_requests::recipient_id.eq(second_user_id))
                    .or(direct_message_requests::requester_id
                        .eq(second_user_id)
                        .and(direct_message_requests::recipient_id.eq(first_user_id))),
            ),
    )
    .set((
        direct_message_requests::status.eq("accepted"),
        direct_message_requests::updated_at.eq(Utc::now()),
    ))
    .execute(conn)
    .await?;
    Ok(())
}

async fn find_direct_conversation(
    conn: &mut AsyncPgConnection,
    first_user_id: Uuid,
    second_user_id: Uuid,
) -> QueryResult<Option<Conversation>> {
    let (low_id, high_id) = direct_pair(first_user_id, second_user_id);
    conversations::table
        .filter(conversations::kind.eq("direct"))
        .filter(conversations::direct_user_low_id.eq(low_id))
        .filter(conversations::direct_user_high_id.eq(high_id))
        .select(Conversation::as_select())
        .first(conn)
        .await
        .optional()
}

#[cfg(test)]
mod tests {
    use axum::{http::StatusCode, response::IntoResponse};

    use super::ensure_pin_allowed;

    #[test]
    fn allows_five_pinned_conversations_and_rejects_a_sixth() {
        for pinned in 0..5 {
            assert!(
                ensure_pin_allowed(pinned).is_ok(),
                "pin with {pinned} pinned"
            );
        }
        let rejected = ensure_pin_allowed(5).unwrap_err().into_response();
        assert_eq!(rejected.status(), StatusCode::CONFLICT);
        assert!(ensure_pin_allowed(6).is_err());
    }
}
