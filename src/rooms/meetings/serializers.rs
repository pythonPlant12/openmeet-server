use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::social::groups::services::GroupAccessPolicy;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MeetingRoomSettingsRequest {
    pub(super) access_policy: GroupAccessPolicy,
    pub(super) password: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct PasswordRequest {
    pub(super) password: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct CandidatesQuery {
    #[serde(default)]
    pub(super) query: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InviteRequest {
    pub(super) user_id: Uuid,
}

/// What one viewer may do in a room. Guests see the policy but never the owner's identity details.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MeetingRoomAccessResponse {
    pub(super) room_id: String,
    /// False for rooms without an owner; they are open and have no settings.
    pub(super) managed: bool,
    pub(super) access_policy: GroupAccessPolicy,
    pub(super) is_owner: bool,
    pub(super) can_join: bool,
    pub(super) requires_password: bool,
    pub(super) owner_name: Option<String>,
    /// Why the viewer cannot join, when they cannot.
    pub(super) denied_reason: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InvitationCandidate {
    pub(super) id: Uuid,
    pub(super) name: String,
    pub(super) nickname: String,
    pub(super) avatar_url: Option<String>,
    pub(super) is_friend: bool,
    pub(super) invited: bool,
}

/// A room with an open meeting session, for the admin panel.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LiveRoom {
    pub(super) room_id: String,
    pub(super) session_id: Uuid,
    pub(super) started_at: DateTime<Utc>,
    pub(super) kind: RoomKind,
    pub(super) access_policy: Option<String>,
    pub(super) owner: Option<UserSummary>,
    pub(super) participants: Vec<LiveParticipant>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum RoomKind {
    /// A room created from the meeting-room API, with an owner and access policy.
    Meeting,
    /// A conversation call.
    Call,
    /// A room joined by link without a stored meeting room.
    Instant,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UserSummary {
    pub(super) id: Uuid,
    pub(super) name: String,
    pub(super) nickname: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LiveParticipant {
    pub(super) participant_id: String,
    pub(super) display_name: String,
    pub(super) user: Option<UserSummary>,
    pub(super) joined_at: DateTime<Utc>,
}
