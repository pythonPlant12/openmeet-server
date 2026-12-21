use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::services::UserStatus;

#[derive(Debug, Deserialize)]
pub(super) struct SearchUsersQuery {
    pub(super) query: String,
}

/// People search exposes public identity only; emails stay private.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UserDiscoveryResponse {
    pub(super) id: Uuid,
    pub(super) name: String,
    pub(super) nickname: String,
    pub(super) avatar_url: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) enum ProfileRelationship {
    Owner,
    Friend,
    /// Not friends: only public fields are filled in.
    None,
}

/// The viewer's friendship with the profile's person. Always `none` on the viewer's own profile.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) enum FriendshipStatus {
    None,
    /// The viewer sent a friend request that waits for an answer.
    RequestSent,
    /// The person sent the viewer a friend request that waits for an answer.
    RequestReceived,
    Friends,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UserProfile {
    pub(super) id: Uuid,
    pub(super) name: String,
    pub(super) nickname: String,
    pub(super) email: String,
    pub(super) avatar_url: Option<String>,
    pub(super) status: UserStatus,
    pub(super) status_message: String,
    pub(super) created_at: NaiveDateTime,
    pub(super) last_seen_at: Option<DateTime<Utc>>,
    pub(super) is_online: bool,
    pub(super) relationship: ProfileRelationship,
    pub(super) friendship: FriendshipStatus,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UpdateSelfProfileRequest {
    pub(super) name: Option<String>,
    pub(super) nickname: Option<String>,
    pub(super) status: Option<UserStatus>,
    pub(super) status_message: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UsersQuery {
    pub(super) search: Option<String>,
    pub(super) role: Option<String>,
    pub(super) page: Option<i64>,
    pub(super) page_size: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UsersPage {
    pub(super) users: Vec<ManagedUserResponse>,
    pub(super) total: i64,
    pub(super) page: i64,
    pub(super) page_size: i64,
}

/// A user as the admin panel lists and manages them.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ManagedUserResponse {
    pub(super) id: Uuid,
    pub(super) email: String,
    pub(super) name: String,
    pub(super) nickname: String,
    pub(super) role: String,
    pub(super) status: String,
    /// `users.created_at` is a naive UTC timestamp.
    pub(super) created_at: NaiveDateTime,
    pub(super) last_seen_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize)]
pub(super) struct UpdateUserRequest {
    pub(super) role: String,
}
