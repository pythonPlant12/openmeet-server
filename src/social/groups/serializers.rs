use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::services::GroupAccessPolicy;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateGroupRequest {
    pub(super) title: String,
    pub(super) access_policy: GroupAccessPolicy,
    pub(super) password: Option<String>,
    #[serde(default)]
    pub(super) member_ids: Vec<Uuid>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UpdateGroupRequest {
    pub(super) title: Option<String>,
    pub(super) access_policy: Option<GroupAccessPolicy>,
    pub(super) password: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UpdateGroupPolicyRequest {
    pub(super) access_policy: GroupAccessPolicy,
    pub(super) password: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct JoinGroupRequest {
    pub(super) password: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GroupCodeInfoRequest {
    pub(super) group_code: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct JoinGroupByCodeRequest {
    pub(super) group_code: String,
    pub(super) password: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GroupInfoResponse {
    pub(super) id: Uuid,
    pub(super) title: String,
    pub(super) group_code: String,
    pub(super) avatar_url: Option<String>,
    pub(super) access_policy: GroupAccessPolicy,
    pub(super) member_count: i64,
    pub(super) is_member: bool,
    pub(super) role: Option<String>,
    pub(super) can_join: bool,
    pub(super) created_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GroupSearchQuery {
    pub(super) query: String,
    pub(super) offset: Option<i64>,
}

/// A group the user is not in, found by name or group code.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GroupSearchResult {
    pub(super) id: Uuid,
    pub(super) title: String,
    pub(super) group_code: String,
    pub(super) avatar_url: Option<String>,
    pub(super) access_policy: GroupAccessPolicy,
    pub(super) member_count: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GroupSearchPage {
    pub(super) results: Vec<GroupSearchResult>,
    pub(super) next_offset: Option<i64>,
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
