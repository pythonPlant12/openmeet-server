//! The admin live-rooms API. Live rooms are as recorded by the meeting history recorder: one open
//! meeting session per SFU room, with the connections that have not left yet. The recorder applies events
//! asynchronously, so a join or leave can appear here a moment after it happens in the SFU. Needs only
//! `admin.access`.

use std::collections::{HashMap, HashSet};

use axum::{Json, Router, extract::State, routing::get};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use uuid::Uuid;

use super::serializers::{LiveParticipant, LiveRoom, RoomKind, UserSummary};
use crate::{
    AppState,
    auth::AdminUser,
    common::ApiResult,
    schema::{call_sessions, meeting_participants, meeting_rooms, meeting_sessions, users},
};

pub(crate) fn admin_routes() -> Router<AppState> {
    Router::new().route("/rooms", get(list_live_rooms))
}

// GET /admin/rooms
async fn list_live_rooms(
    State(state): State<AppState>,
    _admin: AdminUser,
) -> ApiResult<Json<Vec<LiveRoom>>> {
    let mut conn = state.pool.get().await?;

    let sessions: Vec<(Uuid, String, DateTime<Utc>)> = meeting_sessions::table
        .filter(meeting_sessions::ended_at.is_null())
        .select((
            meeting_sessions::id,
            meeting_sessions::sfu_room_id,
            meeting_sessions::started_at,
        ))
        .order(meeting_sessions::started_at.desc())
        .load(&mut conn)
        .await?;
    let session_ids: Vec<Uuid> = sessions.iter().map(|(id, _, _)| *id).collect();
    let room_ids: Vec<&String> = sessions.iter().map(|(_, room_id, _)| room_id).collect();

    let participant_rows: Vec<(
        Uuid,
        String,
        String,
        DateTime<Utc>,
        Option<(Uuid, String, String)>,
    )> = meeting_participants::table
        .left_join(users::table)
        .filter(meeting_participants::meeting_session_id.eq_any(&session_ids))
        .filter(meeting_participants::left_at.is_null())
        .select((
            meeting_participants::meeting_session_id,
            meeting_participants::participant_id,
            meeting_participants::display_name,
            meeting_participants::joined_at,
            (users::id, users::name, users::nickname).nullable(),
        ))
        .order(meeting_participants::joined_at.asc())
        .load(&mut conn)
        .await?;
    let mut participants: HashMap<Uuid, Vec<LiveParticipant>> = HashMap::new();
    for (session_id, participant_id, display_name, joined_at, user) in participant_rows {
        participants
            .entry(session_id)
            .or_default()
            .push(LiveParticipant {
                participant_id,
                display_name,
                user: user.map(user_summary),
                joined_at,
            });
    }

    let meeting_rows: Vec<(String, String, (Uuid, String, String))> = meeting_rooms::table
        .inner_join(users::table)
        .filter(meeting_rooms::room_id.eq_any(&room_ids))
        .select((
            meeting_rooms::room_id,
            meeting_rooms::access_policy,
            (users::id, users::name, users::nickname),
        ))
        .load(&mut conn)
        .await?;
    let meetings: HashMap<String, (String, UserSummary)> = meeting_rows
        .into_iter()
        .map(|(room_id, policy, owner)| (room_id, (policy, user_summary(owner))))
        .collect();

    let call_room_ids: HashSet<String> = call_sessions::table
        .filter(call_sessions::sfu_room_id.eq_any(&room_ids))
        .select(call_sessions::sfu_room_id)
        .load::<String>(&mut conn)
        .await?
        .into_iter()
        .collect();

    let rooms = sessions
        .into_iter()
        .map(|(session_id, room_id, started_at)| {
            let meeting = meetings.get(&room_id);
            let kind = if meeting.is_some() {
                RoomKind::Meeting
            } else if call_room_ids.contains(&room_id) {
                RoomKind::Call
            } else {
                RoomKind::Instant
            };
            LiveRoom {
                session_id,
                started_at,
                kind,
                access_policy: meeting.map(|(policy, _)| policy.clone()),
                owner: meeting.map(|(_, owner)| owner.clone()),
                participants: participants.remove(&session_id).unwrap_or_default(),
                room_id,
            }
        })
        .collect();

    Ok(Json(rooms))
}

fn user_summary((id, name, nickname): (Uuid, String, String)) -> UserSummary {
    UserSummary { id, name, nickname }
}
