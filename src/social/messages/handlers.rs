use std::collections::HashMap;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use diesel::{
    deserialize::QueryableByName,
    prelude::*,
    sql_query,
    sql_types::{Array, BigInt, Bool, Nullable, Text, Uuid as SqlUuid},
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::{
    models::{ConversationMessage, ConversationMessageAttachment},
    recipients::own_meeting_message_receipts,
    serializers::{
        ConversationMessagesResponse, CreateConversationMessageRequest,
        ListConversationMessagesQuery, ToggleMessageReactionRequest,
    },
    services::{
        ConversationMessageResponse, MessageAttachmentResponse, MessageReactionSummary, Recipients,
        VoiceMessageDetails, alert_new_message, attachment_url, authorize_sender,
        conversation_participants, ensure_message_in_conversation, insert_message,
        message_response, publish_conversation_change, reply_preview, reply_previews,
        validate_reaction,
    },
};
use crate::{
    AppState,
    auth::{ChatActor, CurrentUser},
    common::{ApiError, ApiResult},
    schema::{
        conversation_message_attachments, conversation_messages, conversation_read_states,
        message_reactions, users,
    },
    social::conversations::services::{
        ConversationAccess, ConversationKind, authorize_chat_actor, authorize_conversation_access,
        bump_for_new_message, conversation_live_room, conversation_receipts,
        guest_last_read_sequence, mark_guest_read, mark_read, message_receipts,
        publish_progress_change,
    },
};

// POST /social/conversations/{id}/messages
/// Sends a message. A guest may send one only in the meeting chat of the room they are in.
pub(super) async fn create_message(
    State(state): State<AppState>,
    actor: ChatActor,
    Path(conversation_id): Path<Uuid>,
    Json(request): Json<CreateConversationMessageRequest>,
) -> ApiResult<(StatusCode, Json<ConversationMessageResponse>)> {
    let content = validate_message_content(&request.content)?;
    let reply_to_sequence = request.reply_to_sequence;
    let mut conn = state.pool.get().await?;
    authorize_sender(&state, &mut conn, &actor).await?;
    let live = conversation_live_room(&mut conn, &state.room_repo, conversation_id).await?;

    let sender = &actor;
    let app = &state;
    let live = &live;
    let (message, sender_nickname, recipients) = conn
        .transaction(async move |conn| {
            authorize_chat_actor(
                conn,
                live,
                conversation_id,
                sender,
                ConversationAccess::Write,
            )
            .await?;
            sender.ensure_still_connected(app, live)?;
            if let Some(sequence) = reply_to_sequence {
                ensure_message_in_conversation(conn, conversation_id, sequence).await?;
            }
            let recipients = conversation_participants(conn, live, conversation_id).await?;
            let (message, sender_nickname) = insert_message(
                conn,
                live,
                conversation_id,
                sender,
                &recipients,
                content,
                reply_to_sequence,
            )
            .await?;
            bump_for_new_message(conn, conversation_id, sender.user_id()).await?;
            Ok::<_, ApiError>((message, sender_nickname, recipients))
        })
        .await?;

    publish_conversation_change(&state, conversation_id, &recipients);
    alert_new_message(&state, &mut conn, &message, &recipients.users, false).await;

    let reply_to = reply_preview(&mut conn, &message).await?;
    Ok((
        StatusCode::CREATED,
        Json(message_response(
            message,
            sender_nickname,
            reply_to,
            Vec::new(),
            Vec::new(),
        )),
    ))
}

// POST /social/conversations/{id}/messages/{sequence}/reactions
/// Adds the viewer's reaction, or removes it when the same emoji is sent again.
pub(super) async fn toggle_message_reaction(
    State(state): State<AppState>,
    user: CurrentUser,
    Path((conversation_id, sequence)): Path<(Uuid, i64)>,
    Json(request): Json<ToggleMessageReactionRequest>,
) -> ApiResult<Json<Vec<MessageReactionSummary>>> {
    let user_id = user.id();
    let emoji = validate_reaction(&request.emoji)?;
    let mut conn = state.pool.get().await?;
    let live = conversation_live_room(&mut conn, &state.room_repo, conversation_id).await?;
    let live = &live;
    let recipients = conn
        .transaction(async move |conn| -> ApiResult<Recipients> {
            authorize_conversation_access(conn, live, conversation_id, user_id).await?;
            ensure_message_in_conversation(conn, conversation_id, sequence).await?;
            let inserted = diesel::insert_into(message_reactions::table)
                .values((
                    message_reactions::message_sequence.eq(sequence),
                    message_reactions::user_id.eq(user_id),
                    message_reactions::emoji.eq(&emoji),
                ))
                .on_conflict_do_nothing()
                .execute(conn)
                .await?;
            if inserted == 0 {
                diesel::delete(
                    message_reactions::table
                        .filter(message_reactions::message_sequence.eq(sequence))
                        .filter(message_reactions::user_id.eq(user_id))
                        .filter(message_reactions::emoji.eq(&emoji)),
                )
                .execute(conn)
                .await?;
            }
            Ok(conversation_participants(conn, live, conversation_id).await?)
        })
        .await?;

    publish_conversation_change(&state, conversation_id, &recipients);

    Ok(Json(
        reaction_summaries(&mut conn, Some(user_id), &[sequence])
            .await?
            .remove(&sequence)
            .unwrap_or_default(),
    ))
}

// GET /social/conversations/{id}/messages
/// A page of messages, newest first, with how far the other participants have received and read them. The
/// latest page, without `before`, also marks the conversation read. A guest may read only the meeting chat of
/// the room they are in. In a meeting chat, each of the reader's own messages carries its own receipts.
pub(super) async fn list_messages(
    State(state): State<AppState>,
    actor: ChatActor,
    Path(conversation_id): Path<Uuid>,
    Query(query): Query<ListConversationMessagesQuery>,
) -> ApiResult<Json<ConversationMessagesResponse>> {
    let is_latest_page = query.before.is_none();
    let (before, limit) = validate_message_page(query)?;
    let mut conn = state.pool.get().await?;
    let live = conversation_live_room(&mut conn, &state.room_repo, conversation_id).await?;
    let kind = authorize_chat_actor(
        &mut conn,
        &live,
        conversation_id,
        &actor,
        ConversationAccess::Read,
    )
    .await?;

    // Capture this before reading the latest page advances the read state. The client needs the
    // exact boundary even when the unread range spans more than one history page.
    let first_unread_sequence = if is_latest_page {
        let unread = conversation_messages::table
            .filter(conversation_messages::conversation_id.eq(conversation_id))
            .into_boxed();
        let unread = match &actor {
            ChatActor::User(user) => {
                let last_read_sequence = conversation_read_states::table
                    .find((conversation_id, user.id()))
                    .select(conversation_read_states::last_read_sequence)
                    .first::<i64>(&mut conn)
                    .await
                    .optional()?
                    .unwrap_or(0);
                unread
                    .filter(conversation_messages::sender_id.is_distinct_from(user.id()))
                    .filter(conversation_messages::sequence.gt(last_read_sequence))
            }
            ChatActor::Guest(guest) => {
                let last_read_sequence =
                    guest_last_read_sequence(&mut conn, conversation_id, guest.guest_id()).await?;
                unread
                    .filter(
                        conversation_messages::sender_guest_id.is_distinct_from(guest.guest_id()),
                    )
                    .filter(conversation_messages::sequence.gt(last_read_sequence))
            }
        };
        unread
            .select(diesel::dsl::min(conversation_messages::sequence))
            .first::<Option<i64>>(&mut conn)
            .await?
    } else {
        None
    };

    let mut message_query = conversation_messages::table
        .filter(conversation_messages::conversation_id.eq(conversation_id))
        .into_boxed();
    if let Some(before) = before {
        message_query = message_query.filter(conversation_messages::sequence.lt(before));
    }
    // Guests have no account, so their messages have no user row.
    let mut messages: Vec<(ConversationMessage, Option<String>)> = message_query
        .left_join(users::table.on(users::id.nullable().eq(conversation_messages::sender_id)))
        .order(conversation_messages::sequence.desc())
        .limit(limit + 1)
        .select((ConversationMessage::as_select(), users::nickname.nullable()))
        .load(&mut conn)
        .await?;
    let next_before = if messages.len() as i64 > limit {
        messages.truncate(limit as usize);
        messages.last().map(|(message, _)| message.sequence)
    } else {
        None
    };

    if is_latest_page {
        let latest_sequence = messages
            .as_slice()
            .first()
            .map(|(message, _)| message.sequence)
            .unwrap_or(0);
        let advanced = match &actor {
            ChatActor::User(user) => {
                mark_read(&mut conn, conversation_id, user.id(), latest_sequence).await?
            }
            ChatActor::Guest(guest) => {
                mark_guest_read(
                    &mut conn,
                    conversation_id,
                    guest.guest_id(),
                    latest_sequence,
                )
                .await?
            }
        };
        if advanced {
            // The senders' message status changes.
            publish_progress_change(&state, &mut conn, &[conversation_id], actor.user_id()).await?;
        }
    }
    let receipts = match &actor {
        ChatActor::User(user) => {
            conversation_receipts(&mut conn, conversation_id, user.id()).await?
        }
        // A guest only ever reads a meeting chat, which has no members whose progress counts.
        ChatActor::Guest(_) => message_receipts(&[]),
    };
    let mut own_receipts = if kind == ConversationKind::Meeting {
        let shown = messages.iter().map(|(message, _)| message);
        own_meeting_message_receipts(&mut conn, conversation_id, &actor, shown).await?
    } else {
        HashMap::new()
    };

    let sequences = messages
        .iter()
        .map(|(message, _)| message.sequence)
        .collect::<Vec<_>>();
    let reply_sequences = messages
        .iter()
        .filter_map(|(message, _)| message.reply_to_sequence)
        .collect::<Vec<_>>();
    let replies = reply_previews(&mut conn, conversation_id, &reply_sequences).await?;
    let mut reactions = reaction_summaries(&mut conn, actor.user_id(), &sequences).await?;
    let mut attachments = message_attachments(&mut conn, conversation_id, &sequences).await?;

    Ok(Json(ConversationMessagesResponse {
        messages: messages
            .into_iter()
            .map(|(message, sender_nickname)| {
                let sender_nickname = sender_nickname.unwrap_or_default();
                let reply_to = message
                    .reply_to_sequence
                    .and_then(|sequence| replies.get(&sequence).cloned());
                let message_reactions = reactions.remove(&message.sequence).unwrap_or_default();
                let message_attachments = attachments.remove(&message.sequence).unwrap_or_default();
                let receipts = own_receipts.remove(&message.sequence);
                ConversationMessageResponse {
                    receipts,
                    ..message_response(
                        message,
                        sender_nickname,
                        reply_to,
                        message_reactions,
                        message_attachments,
                    )
                }
            })
            .collect(),
        next_before,
        first_unread_sequence,
        delivered_through_sequence: receipts.delivered_through_sequence,
        read_through_sequence: receipts.read_through_sequence,
    }))
}

#[derive(QueryableByName)]
struct ReactionRow {
    #[diesel(sql_type = BigInt)]
    message_sequence: i64,
    #[diesel(sql_type = Text)]
    emoji: String,
    #[diesel(sql_type = BigInt)]
    count: i64,
    #[diesel(sql_type = Bool)]
    reacted_by_me: bool,
}

/// The reactions of the messages, with which of them the viewer added. A guest (`None`) cannot react.
async fn reaction_summaries(
    conn: &mut AsyncPgConnection,
    viewer_id: Option<Uuid>,
    sequences: &[i64],
) -> QueryResult<HashMap<i64, Vec<MessageReactionSummary>>> {
    if sequences.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<ReactionRow> = sql_query(
        "SELECT message_sequence, emoji, COUNT(*)::BIGINT AS count,
                COALESCE(BOOL_OR(user_id = $1), FALSE) AS reacted_by_me
         FROM message_reactions
         WHERE message_sequence = ANY($2)
         GROUP BY message_sequence, emoji
         ORDER BY message_sequence, MIN(created_at), emoji",
    )
    .bind::<Nullable<SqlUuid>, _>(viewer_id)
    .bind::<Array<BigInt>, _>(sequences.to_vec())
    .load(conn)
    .await?;

    let mut summaries: HashMap<i64, Vec<MessageReactionSummary>> = HashMap::new();
    for row in rows {
        summaries
            .entry(row.message_sequence)
            .or_default()
            .push(MessageReactionSummary {
                emoji: row.emoji,
                count: row.count,
                reacted_by_me: row.reacted_by_me,
            });
    }
    Ok(summaries)
}

async fn message_attachments(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    sequences: &[i64],
) -> QueryResult<HashMap<i64, Vec<MessageAttachmentResponse>>> {
    if sequences.is_empty() {
        return Ok(HashMap::new());
    }
    let attachments = conversation_message_attachments::table
        .inner_join(conversation_messages::table.on(
            conversation_messages::sequence.eq(conversation_message_attachments::message_sequence),
        ))
        .filter(conversation_messages::conversation_id.eq(conversation_id))
        .filter(conversation_message_attachments::message_sequence.eq_any(sequences))
        .order(conversation_message_attachments::created_at.asc())
        .select(ConversationMessageAttachment::as_select())
        .load(conn)
        .await?;
    let mut responses = HashMap::new();
    for attachment in attachments {
        responses
            .entry(attachment.message_sequence)
            .or_insert_with(Vec::new)
            .push(MessageAttachmentResponse {
                id: attachment.id,
                file_name: attachment.file_name,
                content_type: attachment.content_type,
                byte_size: attachment.byte_size,
                url: attachment_url(conversation_id, attachment.id),
                voice: VoiceMessageDetails::from_columns(
                    attachment.voice_duration_ms,
                    attachment.voice_waveform,
                ),
            });
    }
    Ok(responses)
}

fn validate_message_content(content: &str) -> ApiResult<String> {
    let content = content.trim();
    if !(1..=2000).contains(&content.chars().count()) {
        return Err(ApiError::bad_request(
            "Message content must contain 1 to 2000 characters",
        ));
    }
    Ok(content.to_string())
}

fn validate_message_page(query: ListConversationMessagesQuery) -> ApiResult<(Option<i64>, i64)> {
    if query.before.is_some_and(|sequence| sequence <= 0) {
        return Err(ApiError::bad_request(
            "before must be a positive server sequence",
        ));
    }
    let limit = query.limit.unwrap_or(50);
    if !(1..=50).contains(&limit) {
        return Err(ApiError::bad_request("limit must be between 1 and 50"));
    }
    Ok((query.before, limit))
}

#[cfg(test)]
mod tests {
    use axum::{http::StatusCode, response::IntoResponse};

    use super::{ListConversationMessagesQuery, validate_message_content, validate_message_page};

    #[test]
    fn trims_message_content_without_changing_internal_newlines() {
        assert_eq!(
            validate_message_content("  first line\nsecond line  ").unwrap(),
            "first line\nsecond line"
        );
    }

    #[test]
    fn rejects_empty_and_oversized_message_content() {
        assert_eq!(validate_message_content("a").unwrap(), "a");
        assert_eq!(
            validate_message_content(&"a".repeat(2000)).unwrap().len(),
            2000
        );
        assert_eq!(
            validate_message_content(" \n\t ")
                .unwrap_err()
                .into_response()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            validate_message_content(&"a".repeat(2001))
                .unwrap_err()
                .into_response()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn validates_cursor_pagination_bounds() {
        assert_eq!(
            validate_message_page(ListConversationMessagesQuery {
                before: Some(42),
                limit: None,
            })
            .unwrap(),
            (Some(42), 50)
        );
        assert_eq!(
            validate_message_page(ListConversationMessagesQuery {
                before: None,
                limit: Some(50),
            })
            .unwrap(),
            (None, 50)
        );
        assert!(
            validate_message_page(ListConversationMessagesQuery {
                before: Some(0),
                limit: None,
            })
            .is_err()
        );
        assert!(
            validate_message_page(ListConversationMessagesQuery {
                before: None,
                limit: Some(0),
            })
            .is_err()
        );
        assert!(
            validate_message_page(ListConversationMessagesQuery {
                before: None,
                limit: Some(51),
            })
            .is_err()
        );
    }
}
