use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::social::groups::services::GroupAccessPolicy;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateGroupInvitationRequest {
    pub(super) user_id: Uuid,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AcceptGroupInvitationRequest {
    pub(super) password: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GroupInvitationResponse {
    pub(super) id: Uuid,
    pub(super) group_id: Uuid,
    pub(super) group_title: String,
    pub(super) group_avatar_url: Option<String>,
    pub(super) access_policy: GroupAccessPolicy,
    pub(super) inviter_id: Uuid,
    pub(super) inviter_name: String,
    pub(super) created_at: DateTime<Utc>,
}
