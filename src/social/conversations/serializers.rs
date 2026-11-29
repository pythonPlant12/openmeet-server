use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::services::ConversationResponse;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RespondToDirectMessageRequest {
    pub(super) accept: bool,
}

/// The result of opening a direct conversation: `available` with the conversation, `pending` while the
/// other user has not answered the request, or `declined`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OpenDirectConversationResponse {
    pub(super) state: String,
    pub(super) conversation: Option<ConversationResponse>,
    pub(super) request_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DirectMessageRequestResponse {
    pub(super) id: Uuid,
    pub(super) requester_id: Uuid,
    pub(super) created_at: DateTime<Utc>,
}
