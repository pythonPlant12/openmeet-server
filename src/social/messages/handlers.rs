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
    models::{ConversationMessage, ConversationMessageAttachment, NewConversationMessage},
    recipients::{own_meeting_message_receipts, record_meeting_message_recipients},
    serializers::{
        ConversationMessageResponse, ConversationMessagesResponse,
        CreateConversationMessageRequest, ListConversationMessagesQuery, MessageReactionSummary,
        MessageReplyPreview, ToggleMessageReactionRequest,
    },
    services::{
        MessageAttachmentResponse, VoiceMessageDetails, attachment_url, excerpt, sender_key,
        validate_reaction,
    },
};
use crate::{
    AppState,
    auth::{
        ChatActor, CurrentUser,
        permissions::services::{Permission, require_permission},
    },
    common::{ApiError, ApiResult},
    rooms::meetings::services::{LiveRoom, notify_meeting_chat_guests},
    schema::{
        conversation_members, conversation_message_attachments, conversation_messages,
        conversation_read_states, conversations, message_reactions, users,
    },
    social::{
        conversations::{
            models::Conversation,
            services::{
                ConversationAccess, ConversationKind, authorize_chat_actor,
                authorize_conversation_access, bump_for_new_message, conversation_live_room,
                conversation_receipts, group_avatar_url, guest_last_read_sequence, mark_delivered,
                mark_guest_read, mark_read, message_receipts, publish_progress_change,
            },
        },
        events::services::{SocialAlert, SocialResource},
        users::services::user_avatar_url,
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

/// Inserts the message under the sender's current name: a signed-in user's, or a guest's display name with
/// their in-room ID and no account. Returns it with the sender's nickname, empty for a guest. The caller has
/// authorized the sender and checked the reply target. A signed-in sender's own device has the message, so
/// their delivery progress rises to it without a report. A meeting chat message also keeps its recipients,
/// everyone else in its room (`live`, read before the transaction), for its message status.
pub(super) async fn insert_message(
    conn: &mut AsyncPgConnection,
    live: &LiveRoom,
    conversation_id: Uuid,
    sender: &ChatActor,
    recipients: &Recipients,
    content: String,
    reply_to_sequence: Option<i64>,
) -> QueryResult<(ConversationMessage, String)> {
    let (sender_id, sender_guest_id, sender_name, sender_nickname) = match sender {
        ChatActor::User(user) => {
            let (name, nickname) = users::table
                .find(user.id())
                .select((users::name, users::nickname))
                .first::<(String, String)>(conn)
                .await?;
            (Some(user.id()), None, name, nickname)
        }
        ChatActor::Guest(guest) => (
            None,
            Some(guest.guest_id()),
            guest.name().to_string(),
            String::new(),
        ),
    };
    let message = diesel::insert_into(conversation_messages::table)
        .values(NewConversationMessage {
            conversation_id,
            sender_id,
            sender_guest_id,
            sender_name,
            content,
            reply_to_sequence,
        })
        .returning(ConversationMessage::as_returning())
        .get_result(conn)
        .await?;
    if let Some(sender_id) = sender_id {
        mark_delivered(conn, conversation_id, sender_id, message.sequence).await?;
    }
    if recipients.meeting_room_id.is_some() {
        record_meeting_message_recipients(conn, live, message.sequence, sender).await?;
    }
    Ok((message, sender_nickname))
}

/// What the sender needs before sending: a signed-in user the permission to send messages, a guest room in
/// their message budget.
pub(super) async fn authorize_sender(
    state: &AppState,
    conn: &mut AsyncPgConnection,
    sender: &ChatActor,
) -> ApiResult<()> {
    match sender {
        ChatActor::User(user) => {
            require_permission(conn, user.id(), Permission::MessagesSend).await
        }
        ChatActor::Guest(guest) if state.guest_passes.allow_message(guest) => Ok(()),
        ChatActor::Guest(_) => Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many messages. Wait a moment.",
        )),
    }
}

/// Fails with 404 when the conversation has no message with this sequence.
pub(super) async fn ensure_message_in_conversation(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    sequence: i64,
) -> ApiResult<()> {
    conversation_messages::table
        .filter(conversation_messages::sequence.eq(sequence))
        .filter(conversation_messages::conversation_id.eq(conversation_id))
        .select(conversation_messages::sequence)
        .first::<i64>(conn)
        .await
        .optional()?
        .map(|_| ())
        .ok_or_else(|| ApiError::not_found("Message not found"))
}

/// The quote of the message a new message replies to, if it replies to one.
pub(super) async fn reply_preview(
    conn: &mut AsyncPgConnection,
    message: &ConversationMessage,
) -> QueryResult<Option<MessageReplyPreview>> {
    let Some(sequence) = message.reply_to_sequence else {
        return Ok(None);
    };
    Ok(reply_previews(conn, message.conversation_id, &[sequence])
        .await?
        .remove(&sequence))
}

async fn reply_previews(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    sequences: &[i64],
) -> QueryResult<HashMap<i64, MessageReplyPreview>> {
    if sequences.is_empty() {
        return Ok(HashMap::new());
    }
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        i64,
        Option<Uuid>,
        Option<Uuid>,
        String,
        Option<String>,
        String,
    )> = conversation_messages::table
        .left_join(users::table.on(users::id.nullable().eq(conversation_messages::sender_id)))
        .filter(conversation_messages::conversation_id.eq(conversation_id))
        .filter(conversation_messages::sequence.eq_any(sequences))
        .select((
            conversation_messages::sequence,
            conversation_messages::sender_id,
            conversation_messages::sender_guest_id,
            conversation_messages::sender_name,
            users::nickname.nullable(),
            conversation_messages::content,
        ))
        .load(conn)
        .await?;
    let attachments: Vec<(i64, String)> = conversation_message_attachments::table
        .inner_join(conversation_messages::table.on(
            conversation_messages::sequence.eq(conversation_message_attachments::message_sequence),
        ))
        .filter(conversation_messages::conversation_id.eq(conversation_id))
        .filter(conversation_message_attachments::message_sequence.eq_any(sequences))
        .order((
            conversation_message_attachments::message_sequence.asc(),
            conversation_message_attachments::created_at.asc(),
            conversation_message_attachments::id.asc(),
        ))
        .select((
            conversation_message_attachments::message_sequence,
            conversation_message_attachments::file_name,
        ))
        .load(conn)
        .await?;
    let mut attachment_metadata: HashMap<i64, (String, i64)> = HashMap::new();
    for (sequence, file_name) in attachments {
        attachment_metadata
            .entry(sequence)
            .and_modify(|(_, count)| *count += 1)
            .or_insert((file_name, 1));
    }
    Ok(rows
        .into_iter()
        .map(
            |(sequence, sender_id, sender_guest_id, sender_name, sender_nickname, content)| {
                (
                    sequence,
                    MessageReplyPreview {
                        sequence,
                        sender_id: sender_key(sender_id, sender_guest_id),
                        sender_is_guest: sender_id.is_none(),
                        sender_name,
                        sender_nickname: sender_nickname.unwrap_or_default(),
                        content: excerpt(&content),
                        attachment_file_name: attachment_metadata
                            .get(&sequence)
                            .map(|(file_name, _)| file_name.clone()),
                        attachment_count: attachment_metadata
                            .get(&sequence)
                            .map(|(_, count)| *count),
                    },
                )
            },
        )
        .collect())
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

/// Alerts the other participants about a new message. Runs after the commit, so a failure here
/// never fails the send. A meeting chat alerts nobody: its readers are in the room, where the chat button
/// counts new messages.
pub(super) async fn alert_new_message(
    state: &AppState,
    conn: &mut AsyncPgConnection,
    message: &ConversationMessage,
    participants: &[Uuid],
    has_attachments: bool,
) {
    let conversation = conversations::table
        .find(message.conversation_id)
        .first::<Conversation>(conn)
        .await
        .inspect_err(|error| {
            tracing::warn!(%error, conversation_id = %message.conversation_id, "Failed to load conversation for alert");
        })
        .ok();
    if conversation.as_ref().is_some_and(|conversation| {
        ConversationKind::of(conversation) == Some(ConversationKind::Meeting)
    }) {
        return;
    }
    // Only a guest's message, which is always in a meeting chat, has no account.
    let Some(sender_id) = message.sender_id else {
        return;
    };
    let avatar_url = match &conversation {
        Some(conversation)
            if ConversationKind::of(conversation) == Some(ConversationKind::Group) =>
        {
            group_avatar_url(conversation)
        }
        _ => sender_avatar_url(conn, sender_id).await,
    };
    let conversation_title = conversation.and_then(|conversation| conversation.title);
    let recipients = participants
        .iter()
        .copied()
        .filter(|participant_id| *participant_id != sender_id);
    state
        .social_events
        .alert(
            conn,
            recipients,
            SocialAlert::Message {
                conversation_id: message.conversation_id,
                sequence: message.sequence,
                sender_id,
                sender_name: message.sender_name.clone(),
                conversation_title,
                avatar_url,
                preview: excerpt(&message.content),
                has_attachments,
            },
        )
        .await;
}

async fn sender_avatar_url(conn: &mut AsyncPgConnection, sender_id: Uuid) -> Option<String> {
    users::table
        .find(sender_id)
        .select(users::avatar_key)
        .first::<Option<String>>(conn)
        .await
        .inspect_err(
            |error| tracing::warn!(%error, %sender_id, "Failed to load sender avatar for alert"),
        )
        .ok()
        .flatten()
        .map(|key| user_avatar_url(sender_id, &key))
}

/// Who hears about a change in a conversation: its signed-in users, and for a meeting chat also the guests
/// in its room.
pub(super) struct Recipients {
    pub(super) users: Vec<Uuid>,
    pub(super) meeting_room_id: Option<String>,
}

/// Everyone in the conversation: the two users of a direct conversation, a group's members, or the people
/// in a meeting chat's room (`live`).
pub(super) async fn conversation_participants(
    conn: &mut AsyncPgConnection,
    live: &LiveRoom,
    conversation_id: Uuid,
) -> QueryResult<Recipients> {
    let conversation: Conversation = conversations::table
        .find(conversation_id)
        .select(Conversation::as_select())
        .first(conn)
        .await?;

    let users = if conversation.meeting_room_id.is_some() {
        live.users()
    } else if ConversationKind::of(&conversation) == Some(ConversationKind::Direct) {
        [
            conversation.direct_user_low_id,
            conversation.direct_user_high_id,
        ]
        .into_iter()
        .flatten()
        .collect()
    } else {
        conversation_members::table
            .filter(conversation_members::conversation_id.eq(conversation_id))
            .select(conversation_members::user_id)
            .load(conn)
            .await?
    };
    Ok(Recipients {
        users,
        meeting_room_id: conversation.meeting_room_id,
    })
}

/// Tells everyone in the conversation that it changed: signed-in users through their social events, and the
/// guests in a meeting chat's room over signaling.
pub(super) fn publish_conversation_change(
    state: &AppState,
    conversation_id: Uuid,
    recipients: &Recipients,
) {
    state.social_events.publish(
        recipients.users.iter().copied(),
        SocialResource::Conversations,
    );
    if let Some(room_id) = recipients.meeting_room_id.as_deref() {
        notify_meeting_chat_guests(&state.room_repo, room_id, conversation_id);
    }
}

pub(super) fn message_response(
    message: ConversationMessage,
    sender_nickname: String,
    reply_to: Option<MessageReplyPreview>,
    reactions: Vec<MessageReactionSummary>,
    attachments: Vec<MessageAttachmentResponse>,
) -> ConversationMessageResponse {
    ConversationMessageResponse {
        sequence: message.sequence,
        conversation_id: message.conversation_id,
        sender_id: sender_key(message.sender_id, message.sender_guest_id),
        sender_is_guest: message.sender_id.is_none(),
        sender_name: message.sender_name,
        sender_nickname,
        content: message.content,
        created_at: message.created_at,
        reply_to,
        reactions,
        attachments,
        receipts: None,
    }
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
