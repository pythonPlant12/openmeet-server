use chrono::{DateTime, Utc};
use diesel::prelude::*;
use uuid::Uuid;

use crate::schema::user_presence;

/// When the user's client last sent a presence heartbeat. There is at most one row per user.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = user_presence)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct UserPresence {
    pub(crate) user_id: Uuid,
    pub(crate) last_seen_at: DateTime<Utc>,
}
