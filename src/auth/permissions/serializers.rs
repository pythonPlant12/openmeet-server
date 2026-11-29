use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PermissionResponse {
    pub(super) key: String,
    pub(super) description: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RoleResponse {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) is_system: bool,
    /// The admin role's permissions cannot change.
    pub(super) is_locked: bool,
    pub(super) permissions: Vec<String>,
    pub(super) user_count: i64,
    pub(super) created_at: DateTime<Utc>,
    pub(super) updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
pub(super) struct CreateRoleRequest {
    pub(super) name: String,
    #[serde(default)]
    pub(super) description: String,
    #[serde(default)]
    pub(super) permissions: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct UpdateRoleRequest {
    pub(super) description: Option<String>,
    pub(super) permissions: Option<Vec<String>>,
}
