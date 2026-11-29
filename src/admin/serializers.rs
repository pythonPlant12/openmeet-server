use serde::Serialize;
use uuid::Uuid;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AdminMeResponse {
    pub(super) id: Uuid,
    pub(super) email: String,
    pub(super) name: String,
    pub(super) nickname: String,
    pub(super) role: String,
    pub(super) permissions: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OverviewResponse {
    pub(super) users_total: i64,
    pub(super) users_new_last_7_days: i64,
    pub(super) users_online: i64,
    pub(super) live_rooms: i64,
    pub(super) live_participants: i64,
    pub(super) meetings_last_24_hours: i64,
    pub(super) messages_last_24_hours: i64,
    pub(super) users_by_role: Vec<RoleCount>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RoleCount {
    pub(super) role: String,
    pub(super) users: i64,
}
