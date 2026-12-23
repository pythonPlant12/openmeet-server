//! Meeting history queries and writes that other features call.

use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use crate::schema::{call_read_states, meeting_participants, meeting_sessions};

/// Whether the user joined any session of the room, live or ended.
pub(crate) async fn has_joined(
    conn: &mut AsyncPgConnection,
    room_id: &str,
    user_id: Uuid,
) -> QueryResult<bool> {
    diesel::select(diesel::dsl::exists(
        meeting_participants::table
            .inner_join(meeting_sessions::table)
            .filter(meeting_sessions::sfu_room_id.eq(room_id))
            .filter(meeting_participants::user_id.eq(user_id)),
    ))
    .get_result(conn)
    .await
}

/// Removes the user from meeting history, for account deletion: their missed-call read states go, and
/// their connections stay as guests under their display name, so other people keep the meeting. The
/// caller has authorized the deletion and runs this inside its transaction.
pub(crate) async fn delete_user_data(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<()> {
    diesel::delete(call_read_states::table.filter(call_read_states::user_id.eq(user_id)))
        .execute(conn)
        .await?;
    diesel::update(meeting_participants::table.filter(meeting_participants::user_id.eq(user_id)))
        .set(meeting_participants::user_id.eq(None::<Uuid>))
        .execute(conn)
        .await?;
    Ok(())
}
