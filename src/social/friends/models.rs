use chrono::{DateTime, Utc};
use diesel::prelude::*;
use uuid::Uuid;

use crate::schema::friendships;

/// A friend request (`pending`) or a friendship (`accepted`) between two users. There is at most one
/// row per pair, whichever of the two sent the request.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = friendships)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct Friendship {
    pub(crate) id: Uuid,
    pub(crate) requester_id: Uuid,
    pub(crate) addressee_id: Uuid,
    pub(crate) status: String,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) updated_at: DateTime<Utc>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = friendships)]
pub(crate) struct NewFriendship {
    pub(crate) requester_id: Uuid,
    pub(crate) addressee_id: Uuid,
}
