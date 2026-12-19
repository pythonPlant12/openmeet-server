use diesel::prelude::*;
use uuid::Uuid;

use crate::schema::chat_segments;

/// A segment of one user's chat list: the columns the API returns. Its `position` orders the user's
/// segments, oldest first.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = chat_segments)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct ChatSegment {
    pub(crate) id: Uuid,
    pub(crate) title: String,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = chat_segments)]
pub(crate) struct NewChatSegment {
    pub(crate) id: Uuid,
    pub(crate) user_id: Uuid,
    pub(crate) title: String,
    pub(crate) position: i32,
}
