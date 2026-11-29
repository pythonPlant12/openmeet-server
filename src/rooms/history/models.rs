use chrono::{DateTime, Utc};
use diesel::prelude::*;
use uuid::Uuid;

use crate::schema::meeting_sessions;

/// One live period of an SFU room, from its first join to its last leave. `ended_at` is unset while the
/// room is live.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = meeting_sessions)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct MeetingSession {
    pub(crate) id: Uuid,
    pub(crate) sfu_room_id: String,
    pub(crate) started_at: DateTime<Utc>,
    pub(crate) ended_at: Option<DateTime<Utc>>,
}
