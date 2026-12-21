use chrono::{DateTime, Utc};
use diesel::prelude::*;
use uuid::Uuid;

use crate::schema::{conversation_members, conversations, direct_message_requests};

/// A direct conversation between two users, a group, or a meeting chat. A direct conversation names its two
/// users in the pair columns and has no member rows; a group has a title, an access policy, a code, and
/// member rows; a meeting chat names its meeting room and has no member rows.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = conversations)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct Conversation {
    pub(crate) id: Uuid,
    pub(crate) kind: String,
    pub(crate) creator_id: Uuid,
    pub(crate) title: Option<String>,
    pub(crate) access_policy: Option<String>,
    pub(crate) password_hash: Option<String>,
    pub(crate) direct_user_low_id: Option<Uuid>,
    pub(crate) direct_user_high_id: Option<Uuid>,
    pub(crate) group_code: Option<String>,
    pub(crate) legacy_group_code: Option<String>,
    pub(crate) avatar_key: Option<String>,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) updated_at: DateTime<Utc>,
    /// The room ID of a meeting chat's meeting; `None` for other kinds.
    pub(crate) meeting_room_id: Option<String>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = conversations)]
pub(crate) struct NewConversation {
    pub(crate) id: Uuid,
    pub(crate) kind: String,
    pub(crate) creator_id: Uuid,
    pub(crate) title: Option<String>,
    pub(crate) access_policy: Option<String>,
    pub(crate) password_hash: Option<String>,
    pub(crate) direct_user_low_id: Option<Uuid>,
    pub(crate) direct_user_high_id: Option<Uuid>,
    pub(crate) group_code: Option<String>,
    pub(crate) legacy_group_code: Option<String>,
    pub(crate) avatar_key: Option<String>,
}

/// A group member with their role: `creator`, `admin`, or `member`.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = conversation_members)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct ConversationMember {
    pub(crate) conversation_id: Uuid,
    pub(crate) user_id: Uuid,
    pub(crate) role: String,
    pub(crate) joined_at: DateTime<Utc>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = conversation_members)]
pub(crate) struct NewConversationMember {
    pub(crate) conversation_id: Uuid,
    pub(crate) user_id: Uuid,
    pub(crate) role: String,
}

/// A request to open a direct conversation with someone who is not a friend: `pending`, `accepted`, or
/// `declined`.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = direct_message_requests)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct DirectMessageRequest {
    pub(crate) id: Uuid,
    pub(crate) requester_id: Uuid,
    pub(crate) recipient_id: Uuid,
    pub(crate) status: String,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) updated_at: DateTime<Utc>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = direct_message_requests)]
pub(crate) struct NewDirectMessageRequest {
    pub(crate) requester_id: Uuid,
    pub(crate) recipient_id: Uuid,
}
