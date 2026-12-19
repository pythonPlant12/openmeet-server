use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateSegmentRequest {
    pub(super) title: String,
    /// Conversations the new segment starts with, for example the chat whose menu created it.
    #[serde(default)]
    pub(super) conversation_ids: Vec<Uuid>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RenameSegmentRequest {
    pub(super) title: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SegmentResponse {
    pub(super) id: Uuid,
    pub(super) title: String,
    pub(super) conversation_ids: Vec<Uuid>,
}
