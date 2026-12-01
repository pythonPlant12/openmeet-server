use chrono::{DateTime, Utc};
use diesel::prelude::*;
use uuid::Uuid;

use crate::schema::{call_session_members, call_sessions, revoked_sfu_rooms};

/// A call on a conversation, with its own SFU room. It stays `active` until it expires, its caller
/// cancels it, or its meeting ends.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = call_sessions)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct CallSession {
    pub(crate) id: Uuid,
    pub(crate) conversation_id: Uuid,
    pub(crate) initiator_id: Uuid,
    pub(crate) sfu_room_id: String,
    pub(crate) status: String,
    pub(crate) expires_at: DateTime<Utc>,
    pub(crate) created_at: DateTime<Utc>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = call_sessions)]
pub(crate) struct NewCallSession {
    pub(crate) conversation_id: Uuid,
    pub(crate) initiator_id: Uuid,
    pub(crate) sfu_room_id: String,
    pub(crate) expires_at: DateTime<Utc>,
}

/// A person a call rang, and how they answered: `pending`, `accepted`, or `declined`.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = call_session_members)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct CallSessionMember {
    pub(crate) call_session_id: Uuid,
    pub(crate) user_id: Uuid,
    pub(crate) status: String,
    pub(crate) responded_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = call_session_members)]
pub(crate) struct NewCallSessionMember {
    pub(crate) call_session_id: Uuid,
    pub(crate) user_id: Uuid,
    pub(crate) status: String,
    pub(crate) responded_at: Option<DateTime<Utc>>,
}

/// A tombstone for the SFU room of a deleted conversation's call, so nobody can enter it again.
#[derive(Debug, Insertable)]
#[diesel(table_name = revoked_sfu_rooms)]
pub(crate) struct NewRevokedSfuRoom<'a> {
    pub(crate) sfu_room_id: &'a str,
}
