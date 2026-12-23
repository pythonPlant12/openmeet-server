use serde::{Deserialize, Serialize};

use super::services::ConversationMessageResponse;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateConversationMessageRequest {
    pub(super) content: String,
    /// Quotes an earlier message of the same conversation.
    pub(super) reply_to_sequence: Option<i64>,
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
pub(super) struct ConversationMessagesResponse {
    pub(super) messages: Vec<ConversationMessageResponse>,
    pub(super) next_before: Option<i64>,
    pub(super) first_unread_sequence: Option<i64>,
    /// Every other participant has received the messages up to this sequence.
    pub(super) delivered_through_sequence: i64,
    /// Every other participant has read the messages up to this sequence.
    pub(super) read_through_sequence: i64,
}
