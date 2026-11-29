use chrono::{DateTime, Utc};
use diesel::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{schema::group_invitations, social::users::models::UserStatus};

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum GroupAccessPolicy {
    Open,
    Password,
    FriendsOnly,
    FriendsOfFriends,
}

impl GroupAccessPolicy {
    pub fn as_db_value(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Password => "password",
            Self::FriendsOnly => "friends_only",
            Self::FriendsOfFriends => "friends_of_friends",
        }
    }

    pub fn from_db_value(value: &str) -> Option<Self> {
        match value {
            "open" => Some(Self::Open),
            "password" => Some(Self::Password),
            "friends_only" => Some(Self::FriendsOnly),
            "friends_of_friends" => Some(Self::FriendsOfFriends),
            _ => None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateGroupRequest {
    pub title: String,
    pub access_policy: GroupAccessPolicy,
    pub password: Option<String>,
    #[serde(default)]
    pub member_ids: Vec<Uuid>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateGroupRequest {
    pub title: Option<String>,
    pub access_policy: Option<GroupAccessPolicy>,
    pub password: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateGroupPolicyRequest {
    pub access_policy: GroupAccessPolicy,
    pub password: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddConversationMemberRequest {
    pub user_id: Uuid,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinGroupRequest {
    pub password: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupCodeInfoRequest {
    pub group_code: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinGroupByCodeRequest {
    pub group_code: String,
    pub password: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GroupMemberRole {
    Admin,
    Member,
}

impl GroupMemberRole {
    pub fn as_db_value(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Member => "member",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateConversationMemberRoleRequest {
    pub role: GroupMemberRole,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupInfoResponse {
    pub id: Uuid,
    pub title: String,
    pub group_code: String,
    pub avatar_url: Option<String>,
    pub access_policy: GroupAccessPolicy,
    pub member_count: i64,
    pub is_member: bool,
    pub role: Option<String>,
    pub can_join: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupMemberResponse {
    pub id: Uuid,
    pub name: String,
    pub nickname: String,
    pub avatar_url: Option<String>,
    pub is_online: bool,
    /// Hidden (`null`) unless the viewer may see this member's status.
    pub status: Option<UserStatus>,
    pub role: String,
    pub joined_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupMembersPage {
    pub members: Vec<GroupMemberResponse>,
    pub next_offset: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageQuery {
    pub offset: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupCandidatesQuery {
    pub query: String,
    pub offset: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupCandidate {
    pub id: Uuid,
    pub name: String,
    pub nickname: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupCandidatesPage {
    pub results: Vec<GroupCandidate>,
    pub next_offset: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct GroupSearchQuery {
    pub query: String,
    pub offset: Option<i64>,
}

/// A group the user is not in, found by name or group code.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupSearchResult {
    pub id: Uuid,
    pub title: String,
    pub group_code: String,
    pub avatar_url: Option<String>,
    pub access_policy: GroupAccessPolicy,
    pub member_count: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupSearchPage {
    pub results: Vec<GroupSearchResult>,
    pub next_offset: Option<i64>,
}

#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = group_invitations)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct GroupInvitation {
    pub id: Uuid,
    pub conversation_id: Uuid,
    pub inviter_id: Uuid,
    pub invitee_id: Uuid,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub responded_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = group_invitations)]
pub struct NewGroupInvitation {
    pub conversation_id: Uuid,
    pub inviter_id: Uuid,
    pub invitee_id: Uuid,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateGroupInvitationRequest {
    pub user_id: Uuid,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptGroupInvitationRequest {
    pub password: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupInvitationResponse {
    pub id: Uuid,
    pub group_id: Uuid,
    pub group_title: String,
    pub group_avatar_url: Option<String>,
    pub access_policy: GroupAccessPolicy,
    pub inviter_id: Uuid,
    pub inviter_name: String,
    pub created_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::{CreateGroupRequest, GroupCodeInfoRequest, JoinGroupByCodeRequest};

    #[test]
    fn defaults_initial_group_members_to_empty() {
        let request: CreateGroupRequest = serde_json::from_value(serde_json::json!({
            "title": "Harbor",
            "accessPolicy": "open",
            "password": null
        }))
        .unwrap();

        assert!(request.member_ids.is_empty());
    }

    #[test]
    fn deserializes_group_code_requests_from_json_bodies() {
        let info: GroupCodeInfoRequest = serde_json::from_value(serde_json::json!({
            "groupCode": "calm-harbor-123abc"
        }))
        .unwrap();
        let join: JoinGroupByCodeRequest = serde_json::from_value(serde_json::json!({
            "groupCode": "calm-harbor-123abc",
            "password": "secret-password"
        }))
        .unwrap();

        assert_eq!(info.group_code, "calm-harbor-123abc");
        assert_eq!(join.group_code, "calm-harbor-123abc");
        assert_eq!(join.password.as_deref(), Some("secret-password"));
        assert!(
            serde_json::from_value::<GroupCodeInfoRequest>(serde_json::json!({
                "group_code": "calm-harbor-123abc"
            }))
            .is_err()
        );
    }
}
