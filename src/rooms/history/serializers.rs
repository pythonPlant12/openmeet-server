use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::social::{groups::services::GroupAccessPolicy, users::services::UserStatus};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MeetingSessionsQuery {
    pub(super) before: Option<DateTime<Utc>>,
    pub(super) limit: Option<i64>,
}

/// One person in a meeting. Reconnects create several connections, so people are grouped by account,
/// and guests by display name.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct MeetingPerson {
    pub(super) user_id: Option<Uuid>,
    pub(super) name: String,
    pub(super) nickname: Option<String>,
    pub(super) avatar_url: Option<String>,
    pub(super) joined_at: DateTime<Utc>,
    /// `None` while the person is still connected.
    pub(super) left_at: Option<DateTime<Utc>>,
    pub(super) is_you: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MeetingSessionResponse {
    pub(super) id: Uuid,
    pub(super) room_id: String,
    /// Set for calls started from a conversation; their meeting links use the call session ID.
    pub(super) call_session_id: Option<Uuid>,
    pub(super) conversation_id: Option<Uuid>,
    /// Who could join a hosted meeting; `None` for conversation calls and meetings without a host.
    pub(super) access_policy: Option<GroupAccessPolicy>,
    pub(super) started_at: DateTime<Utc>,
    pub(super) ended_at: Option<DateTime<Utc>>,
    pub(super) participant_count: usize,
    pub(super) participants: Vec<MeetingPerson>,
    /// A call that rang for you and that you never answered.
    pub(super) missed: bool,
    /// A missed call you have not opened or marked read yet.
    pub(super) unread: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MeetingSessionsPage {
    pub(super) meetings: Vec<MeetingSessionResponse>,
    pub(super) next_before: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) enum RoomStatus {
    Live,
    Ended,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RoomSummaryResponse {
    pub(super) status: RoomStatus,
    pub(super) started_at: DateTime<Utc>,
    pub(super) ended_at: Option<DateTime<Utc>>,
    pub(super) participant_count: usize,
    pub(super) live_participant_count: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ParticipantPresenceResponse {
    pub(super) participant_id: String,
    pub(super) user_id: Uuid,
    /// Hidden when the person does not share their status with meeting peers.
    pub(super) status: Option<UserStatus>,
    /// Avatars show beside names in the meeting, as they do in its history.
    pub(super) avatar_url: Option<String>,
}
