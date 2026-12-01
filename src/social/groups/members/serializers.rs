use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::social::users::services::UserStatus;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AddConversationMemberRequest {
    pub(super) user_id: Uuid,
}

/// The role a group creator gives a member. Nobody is made creator this way.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum GroupMemberRole {
    Admin,
    Member,
}

impl GroupMemberRole {
    pub(super) fn as_db_value(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Member => "member",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UpdateConversationMemberRoleRequest {
    pub(super) role: GroupMemberRole,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GroupMemberResponse {
    pub(super) id: Uuid,
    pub(super) name: String,
    pub(super) nickname: String,
    pub(super) avatar_url: Option<String>,
    pub(super) is_online: bool,
    /// Hidden (`null`) unless the viewer may see this member's status.
    pub(super) status: Option<UserStatus>,
    pub(super) role: String,
    pub(super) joined_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GroupMembersPage {
    pub(super) members: Vec<GroupMemberResponse>,
    pub(super) next_offset: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PageQuery {
    pub(super) offset: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GroupCandidatesQuery {
    pub(super) query: String,
    pub(super) offset: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GroupCandidate {
    pub(super) id: Uuid,
    pub(super) name: String,
    pub(super) nickname: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GroupCandidatesPage {
    pub(super) results: Vec<GroupCandidate>,
    pub(super) next_offset: Option<i64>,
}
