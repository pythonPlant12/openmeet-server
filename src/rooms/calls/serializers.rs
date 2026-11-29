use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RespondToCallSessionRequest {
    pub(super) accept: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CallSessionStartResponse {
    pub(super) id: Uuid,
    pub(super) room_id: String,
    pub(super) expires_at: DateTime<Utc>,
    /// True when the conversation already had a live call and the caller joined it instead.
    pub(super) joined: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct IncomingCallSessionResponse {
    pub(super) id: Uuid,
    pub(super) conversation_id: Uuid,
    pub(super) initiator_id: Uuid,
    /// Lets the ringing bar name the caller on any page, without the user's conversation list.
    pub(super) initiator_name: String,
    /// The group's title for a group call; direct calls have none.
    pub(super) conversation_title: Option<String>,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CallSessionJoinResponse {
    pub(super) room_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CallSessionResponse {
    pub(super) accepted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) room_id: Option<String>,
}
