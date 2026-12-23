use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::services::MessageAttachmentResponse;
use crate::social::conversations::services::MessageReceipts;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateConversationMessageRequest {
    pub(super) content: String,
    /// Quotes an earlier message of the same conversation.
    pub(super) reply_to_sequence: Option<i64>,
    /// `content` is Markdown from the formatting editor. Clients without it send plain text.
    #[serde(default)]
    pub(super) formatted: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct EditConversationMessageRequest {
    pub(super) content: String,
    #[serde(default)]
    pub(super) formatted: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct ToggleMessageReactionRequest {
    pub(super) emoji: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct ListConversationMessagesQuery {
    pub(super) before: Option<i64>,
    pub(super) limit: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ConversationMessageResponse {
    pub(super) sequence: i64,
    pub(super) conversation_id: Uuid,
    /// The sender's account, or a guest's in-room ID when `sender_is_guest`.
    pub(super) sender_id: Uuid,
    /// A guest in a meeting sent it: they have no account, only the display name they joined with.
    pub(super) sender_is_guest: bool,
    pub(super) sender_name: String,
    pub(super) sender_nickname: String,
    pub(super) content: String,
    pub(super) formatted: bool,
    pub(super) created_at: DateTime<Utc>,
    pub(super) edited_at: Option<DateTime<Utc>>,
    pub(super) reply_to: Option<MessageReplyPreview>,
    pub(super) reactions: Vec<MessageReactionSummary>,
    pub(super) attachments: Vec<MessageAttachmentResponse>,
    /// Set on the reader's own meeting chat messages: the receipts of the people that message went to, which
    /// replace the conversation's receipts for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) receipts: Option<MessageReceipts>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MessageReplyPreview {
    pub(super) sequence: i64,
    /// The sender's account, or a guest's in-room ID when `sender_is_guest`.
    pub(super) sender_id: Uuid,
    pub(super) sender_is_guest: bool,
    pub(super) sender_name: String,
    pub(super) sender_nickname: String,
    /// A short excerpt; the full quoted message stays in the conversation history.
    pub(super) content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) attachment_file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) attachment_count: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MessageReactionSummary {
    pub(super) emoji: String,
    pub(super) count: i64,
    pub(super) reacted_by_me: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ConversationMessagesResponse {
    pub(super) messages: Vec<ConversationMessageResponse>,
    pub(super) next_before: Option<i64>,
    pub(super) first_unread_sequence: Option<i64>,
    /// Every other participant has received the messages up to this sequence.
    pub(super) delivered_through_sequence: i64,
    /// Every other participant has read the messages up to this sequence.
    pub(super) read_through_sequence: i64,
    /// Messages the reader had read that were edited since, oldest first. Set on the latest page only.
    pub(super) unread_edit_sequences: Vec<i64>,
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::MessageReplyPreview;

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
