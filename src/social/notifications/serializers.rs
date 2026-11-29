use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct NotificationResponse {
    pub(super) id: Uuid,
    pub(super) kind: String,
    pub(super) actor_id: Uuid,
    pub(super) actor_name: String,
    pub(super) data: serde_json::Value,
    pub(super) created_at: DateTime<Utc>,
}
