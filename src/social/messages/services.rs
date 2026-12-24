//! What other features use from messages: the attachment JSON and URL, which shared media answers with
//! too, message excerpts, reaction validation, the sender ID of a message, and the message writes and reads
//! that account deletion makes. Also sending a message, which the attachments feature shares: the sender
//! check, the insert with its meeting chat recipients, the message JSON, and telling the participants.

use std::collections::HashMap;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

// The plain text of a message, as quotes, alerts, and the conversations list show it.
pub(crate) use super::formatting::plain_text;
use super::{
    models::{ConversationMessage, NewConversationMessage},
    recipients::record_meeting_message_recipients,
};
use crate::{
    AppState,
    auth::{
        ChatActor,
        models::DELETED_USER_ID,
        permissions::services::{Permission, require_permission},
    },
    common::{ApiError, ApiResult},
    rooms::meetings::services::{LiveRoom, notify_meeting_chat_guests},
    schema::{
        conversation_members, conversation_message_attachments, conversation_messages,
        conversations, message_edit_unreads, users,
    },
    social::{
        conversations::{
            models::Conversation,
            services::{ConversationKind, MessageReceipts, group_avatar_url, mark_delivered},
        },
        events::services::{SocialAlert, SocialResource},
        users::services::user_avatar_url,
    },
};

/// The most lines a message may hold: 2000 of text or code, and some for the marks around code. The client's
/// `message-format.ts` holds the same limits.
const MAX_MESSAGE_LINES: usize = 2010;
/// Bounds the size of a message whose lines are very long. The `conversation_messages_content_length` constraint
/// holds the same limit.
pub(crate) const MAX_MESSAGE_CHARS: usize = 200_000;
const REPLY_PREVIEW_CHARACTERS: usize = 140;
const MAX_REACTION_BYTES: usize = 32;
const DELETED_USER_NAME: &str = "Deleted user";

/// One message attachment. Shared media answers with this shape too, so it lives here rather than in the
/// feature's private serializers: one type keeps the chat and the media tabs from drifting apart.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageAttachmentResponse {
    pub(crate) id: Uuid,
    pub(crate) file_name: String,
    pub(crate) content_type: String,
    pub(crate) byte_size: i64,
    pub(crate) url: String,
    /// Recorded length and loudness of a voice message, so players need not decode the audio.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) voice: Option<VoiceMessageDetails>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VoiceMessageDetails {
    pub(crate) duration_ms: i32,
    /// Loudness bars from 0 to 255, oldest first.
    pub(crate) waveform: Vec<u8>,
}

impl VoiceMessageDetails {
    /// The voice details stored with an attachment, or `None` for an attachment that is not a voice
    /// message.
    pub(crate) fn from_columns(
        duration_ms: Option<i32>,
        waveform: Option<Vec<u8>>,
    ) -> Option<Self> {
        Some(Self {
            duration_ms: duration_ms?,
            waveform: waveform?,
        })
    }
}

/// The ID a message's sender is known by in responses: their account, or, for a guest's message in a meeting
/// chat, the guest's in-room ID. Every stored message has one of the two.
pub(crate) fn sender_key(sender_id: Option<Uuid>, sender_guest_id: Option<Uuid>) -> Uuid {
    sender_id.or(sender_guest_id).unwrap_or(DELETED_USER_ID)
}

/// The URL an attachment downloads from.
pub(crate) fn attachment_url(conversation_id: Uuid, attachment_id: Uuid) -> String {
    format!("/social/conversations/{conversation_id}/attachments/{attachment_id}")
}

/// The trimmed text of a message, which may be empty beside attachments, when it is within the limits.
pub(crate) fn validate_message_size(content: &str) -> ApiResult<&str> {
    let content = content.trim();
    if content.lines().count() > MAX_MESSAGE_LINES || content.chars().count() > MAX_MESSAGE_CHARS {
        return Err(ApiError::bad_request(format!(
            "Message content must not exceed {MAX_MESSAGE_LINES} lines or {MAX_MESSAGE_CHARS} characters"
        )));
    }
    Ok(content)
}

/// The start of a message for a quote or an alert, with an ellipsis when it is cut.
pub(crate) fn excerpt(content: &str) -> String {
    let mut characters = content.chars();
    let mut preview: String = characters.by_ref().take(REPLY_PREVIEW_CHARACTERS).collect();
    if characters.next().is_some() {
        preview.push('…');
    }
    preview
}

/// Marks every edited message of the conversation as seen by the user, as marking the conversation read does.
/// Returns whether any was unread. The caller has authorized the user.
pub(crate) async fn mark_all_edits_read(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    user_id: Uuid,
) -> QueryResult<bool> {
    let in_conversation = conversation_messages::table
        .filter(conversation_messages::conversation_id.eq(conversation_id))
        .select(conversation_messages::sequence);
    let deleted = diesel::delete(
        message_edit_unreads::table
            .filter(message_edit_unreads::user_id.eq(user_id))
            .filter(message_edit_unreads::message_sequence.eq_any(in_conversation)),
    )
    .execute(conn)
    .await?;
    Ok(deleted > 0)
}

/// Reactions are emoji: short, with no letters, spaces, or control characters. Returns the trimmed emoji.
pub(crate) fn validate_reaction(emoji: &str) -> ApiResult<String> {
    let emoji = emoji.trim();
    let valid = !emoji.is_empty()
        && emoji.len() <= MAX_REACTION_BYTES
        && emoji.chars().all(|character| {
            !character.is_alphanumeric() && !character.is_whitespace() && !character.is_control()
        });
    if valid {
        Ok(emoji.to_string())
    } else {
        Err(ApiError::bad_request("Reaction must be a single emoji"))
    }
}

/// The storage keys of every attachment in the conversations, so the caller can delete the files once
/// the conversations, which the attachment rows go with, are gone.
pub(crate) async fn attachment_keys_in_conversations(
    conn: &mut AsyncPgConnection,
    conversation_ids: &[Uuid],
) -> QueryResult<Vec<String>> {
    conversation_message_attachments::table
        .inner_join(conversation_messages::table.on(
            conversation_messages::sequence.eq(conversation_message_attachments::message_sequence),
        ))
        .filter(conversation_messages::conversation_id.eq_any(conversation_ids))
        .select(conversation_message_attachments::storage_key)
        .load(conn)
        .await
}

/// Account deletion: the user's messages in the conversations that stay move to the deleted-account
/// placeholder, so other members keep their history. The user's reactions go with the `users` row
/// through their foreign key. The caller has authorized the deletion and runs this in its transaction.
pub(crate) async fn delete_user_data(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<()> {
    diesel::update(
        conversation_messages::table.filter(conversation_messages::sender_id.eq(user_id)),
    )
    .set((
        conversation_messages::sender_id.eq(DELETED_USER_ID),
        conversation_messages::sender_name.eq(DELETED_USER_NAME),
    ))
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConversationMessageResponse {
    pub(crate) sequence: i64,
    pub(crate) conversation_id: Uuid,
    /// The sender's account, or a guest's in-room ID when `sender_is_guest`.
    pub(crate) sender_id: Uuid,
    /// A guest in a meeting sent it: they have no account, only the display name they joined with.
    pub(crate) sender_is_guest: bool,
    pub(crate) sender_name: String,
    pub(crate) sender_nickname: String,
    pub(crate) content: String,
    pub(crate) formatted: bool,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) edited_at: Option<DateTime<Utc>>,
    pub(crate) reply_to: Option<MessageReplyPreview>,
    pub(crate) reactions: Vec<MessageReactionSummary>,
    pub(crate) attachments: Vec<MessageAttachmentResponse>,
    /// Set on the reader's own meeting chat messages: the receipts of the people that message went to, which
    /// replace the conversation's receipts for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) receipts: Option<MessageReceipts>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageReplyPreview {
    pub(crate) sequence: i64,
    /// The sender's account, or a guest's in-room ID when `sender_is_guest`.
    pub(crate) sender_id: Uuid,
    pub(crate) sender_is_guest: bool,
    pub(crate) sender_name: String,
    pub(crate) sender_nickname: String,
    /// A short excerpt; the full quoted message stays in the conversation history.
    pub(crate) content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) attachment_file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) attachment_count: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageReactionSummary {
    pub(crate) emoji: String,
    pub(crate) count: i64,
    pub(crate) reacted_by_me: bool,
}

/// What a message says: its text, and whether that text is Markdown.
pub(crate) struct MessageText {
    pub(crate) content: String,
    pub(crate) formatted: bool,
}

/// Inserts the message under the sender's current name: a signed-in user's, or a guest's display name with
/// their in-room ID and no account. Returns it with the sender's nickname, empty for a guest. The caller has
/// authorized the sender and checked the reply target. A signed-in sender's own device has the message, so
/// their delivery progress rises to it without a report. A meeting chat message also keeps its recipients,
/// everyone else in its room (`live`, read before the transaction), for its message status.
pub(crate) async fn insert_message(
    conn: &mut AsyncPgConnection,
    live: &LiveRoom,
    conversation_id: Uuid,
    sender: &ChatActor,
    recipients: &Recipients,
    text: MessageText,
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
            content: text.content,
            reply_to_sequence,
            formatted: text.formatted,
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
pub(crate) async fn authorize_sender(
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
pub(crate) async fn ensure_message_in_conversation(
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
pub(crate) async fn reply_preview(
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

pub(crate) async fn reply_previews(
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
        bool,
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
            conversation_messages::formatted,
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
            |(
                sequence,
                sender_id,
                sender_guest_id,
                sender_name,
                sender_nickname,
                content,
                formatted,
            )| {
                (
                    sequence,
                    MessageReplyPreview {
                        sequence,
                        sender_id: sender_key(sender_id, sender_guest_id),
                        sender_is_guest: sender_id.is_none(),
                        sender_name,
                        sender_nickname: sender_nickname.unwrap_or_default(),
                        content: excerpt(&plain_text(&content, formatted)),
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

/// Why an alert is sent: a new message, or an edit of one the recipient had read.
#[derive(Clone, Copy)]
pub(crate) enum MessageAlertKind {
    New { has_attachments: bool },
    Edited,
}

/// Alerts the other participants about a new or edited message. Runs after the commit, so a failure here
/// never fails the send or edit. A meeting chat alerts nobody: its readers are in the room, where the chat button
/// counts new messages.
pub(crate) async fn alert_message(
    state: &AppState,
    conn: &mut AsyncPgConnection,
    message: &ConversationMessage,
    participants: &[Uuid],
    kind: MessageAlertKind,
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
                preview: excerpt(&plain_text(&message.content, message.formatted)),
                has_attachments: matches!(
                    kind,
                    MessageAlertKind::New {
                        has_attachments: true
                    }
                ),
                edited: matches!(kind, MessageAlertKind::Edited),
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
pub(crate) struct Recipients {
    pub(crate) users: Vec<Uuid>,
    pub(crate) meeting_room_id: Option<String>,
}

/// Everyone in the conversation: the two users of a direct conversation, a group's members, or the people
/// in a meeting chat's room (`live`).
pub(crate) async fn conversation_participants(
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
pub(crate) fn publish_conversation_change(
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

pub(crate) fn message_response(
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
        formatted: message.formatted,
        created_at: message.created_at,
        edited_at: message.edited_at,
        reply_to,
        reactions,
        attachments,
        receipts: None,
    }
}

#[cfg(test)]
mod tests {
    use axum::{http::StatusCode, response::IntoResponse};

    use uuid::Uuid;

    use super::{
        MAX_MESSAGE_CHARS, MAX_MESSAGE_LINES, MessageReplyPreview, excerpt, validate_message_size,
        validate_reaction,
    };

    #[test]
    fn limits_a_message_by_its_lines_and_its_size() {
        assert_eq!(validate_message_size("  ").unwrap(), "");
        assert!(validate_message_size(&"a\n".repeat(MAX_MESSAGE_LINES)).is_ok());
        assert!(validate_message_size(&"a\n".repeat(MAX_MESSAGE_LINES + 1)).is_err());
        assert!(validate_message_size(&"é".repeat(MAX_MESSAGE_CHARS)).is_ok());
        assert!(validate_message_size(&"é".repeat(MAX_MESSAGE_CHARS + 1)).is_err());
    }

    #[test]
    fn accepts_emoji_reactions_only() {
        for emoji in ["👍", "❤️", "👨‍👩‍👧", "🇪🇸"] {
            assert_eq!(validate_reaction(emoji).unwrap(), emoji);
        }
        for invalid in ["", "  ", "lol", "a👍", "👍 👍", &"👍".repeat(9)] {
            assert_eq!(
                validate_reaction(invalid)
                    .unwrap_err()
                    .into_response()
                    .status(),
                StatusCode::BAD_REQUEST
            );
        }
    }

    #[test]
    fn shortens_long_quotes_with_an_ellipsis() {
        assert_eq!(excerpt("short"), "short");
        let long = "a".repeat(200);
        assert_eq!(excerpt(&long).chars().count(), 141);
        assert!(excerpt(&long).ends_with('…'));
    }

    #[test]
    fn serializes_reply_attachment_metadata_only_when_present() {
        let mut preview = MessageReplyPreview {
            sequence: 1,
            sender_id: Uuid::nil(),
            sender_is_guest: false,
            sender_name: "Ada".to_string(),
            sender_nickname: "ada".to_string(),
            content: "Attachment".to_string(),
            attachment_file_name: None,
            attachment_count: None,
        };

        let without_attachments = serde_json::to_value(&preview).unwrap();
        assert!(without_attachments.get("attachmentFileName").is_none());
        assert!(without_attachments.get("attachmentCount").is_none());

        preview.attachment_file_name = Some("report.pdf".to_string());
        preview.attachment_count = Some(2);
        assert_eq!(
            serde_json::to_value(preview).unwrap(),
            serde_json::json!({
                "sequence": 1,
                "senderId": "00000000-0000-0000-0000-000000000000",
                "senderIsGuest": false,
                "senderName": "Ada",
                "senderNickname": "ada",
                "content": "Attachment",
                "attachmentFileName": "report.pdf",
                "attachmentCount": 2,
            })
        );
    }
}
