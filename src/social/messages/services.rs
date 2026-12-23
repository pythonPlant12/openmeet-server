//! What other features use from messages: the attachment JSON and URL, which shared media answers with
//! too, message excerpts, reaction validation, the sender ID of a message, and the message writes and reads
//! that account deletion makes.

// The plain text of a message, as quotes, alerts, and the conversations list show it.
pub(crate) use super::formatting::plain_text;

use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    auth::models::DELETED_USER_ID,
    common::{ApiError, ApiResult},
    schema::{conversation_message_attachments, conversation_messages, message_edit_unreads},
};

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

#[cfg(test)]
mod tests {
    use axum::{http::StatusCode, response::IntoResponse};

    use super::{excerpt, validate_reaction};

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
}
