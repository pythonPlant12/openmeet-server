use chrono::{DateTime, Utc};
use diesel::prelude::*;
use uuid::Uuid;

use crate::schema::notifications;

/// Something `actor_id` did that `recipient_id` should see, such as a friend request. `kind` names it,
/// and `data` holds the IDs the client needs to act on it. It is unread until `read_at` is set.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = notifications)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct Notification {
    pub(crate) id: Uuid,
    pub(crate) recipient_id: Uuid,
    pub(crate) actor_id: Uuid,
    pub(crate) kind: String,
    pub(crate) data: serde_json::Value,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) read_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = notifications)]
pub(crate) struct NewNotification<'a> {
    pub(crate) recipient_id: Uuid,
    pub(crate) actor_id: Uuid,
    pub(crate) kind: &'a str,
    pub(crate) data: serde_json::Value,
}
