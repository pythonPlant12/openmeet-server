use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::social::users::services::UserStatus;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateFriendRequest {
    pub(super) email: Option<String>,
    /// Lets people who already see each other, such as group participants, connect without an email.
    pub(super) user_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FriendSummary {
    pub(super) id: Uuid,
    pub(super) name: String,
    pub(super) nickname: String,
    pub(super) email: String,
    pub(super) avatar_url: Option<String>,
    pub(super) is_online: bool,
    /// Hidden (`null`) unless the viewer may see this user's status.
    pub(super) status: Option<UserStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) friendship_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FriendRequestItem {
    pub(super) id: Uuid,
    pub(super) user: FriendSummary,
    pub(super) created_at: DateTime<Utc>,
}

/// A friend request the viewer sent that waits for an answer. It names the addressee by ID only: the
/// viewer may not know their email, and their presence stays hidden until they accept.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OutgoingFriendRequest {
    pub(super) id: Uuid,
    pub(super) user_id: Uuid,
    pub(super) created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FriendsResponse {
    pub(super) friends: Vec<FriendSummary>,
    pub(super) incoming_requests: Vec<FriendRequestItem>,
    pub(super) outgoing_requests: Vec<OutgoingFriendRequest>,
}
