use std::collections::{HashMap, HashSet};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use diesel::{
    prelude::*,
    sql_types::{Array, Bool, Text, Uuid as SqlUuid},
};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::{
    models::MeetingSession,
    serializers::{
        MeetingPerson, MeetingSessionResponse, MeetingSessionsPage, MeetingSessionsQuery,
        ParticipantPresenceResponse, RoomStatus, RoomSummaryResponse,
    },
};
use crate::{
    AppState,
    auth::CurrentUser,
    common::{ApiError, ApiResult},
    rooms::{
        calls::services::missed_call_sql,
        meetings::services::{is_valid_room_id, room_policies},
    },
    schema::{call_read_states, call_sessions, meeting_participants, meeting_sessions, users},
    social::{
        events::services::SocialResource,
        presence::services::{Relationship, can_see, visibility_for},
        users::{models::UserStatus, services::user_avatar_url},
    },
};

const DEFAULT_PAGE_SIZE: i64 = 20;
const MAX_PAGE_SIZE: i64 = 50;
/// History rows name a few other people; the detail view lists everyone.
const PREVIEW_PEOPLE: usize = 4;
/// Upper bound on connection rows read for one meeting, so a very busy room cannot load unbounded rows.
const MAX_MEETING_CONNECTIONS: i64 = 2_000;

/// One SFU connection of a meeting, joined with the account it belongs to, if any.
struct Connection {
    session_id: Uuid,
    user_id: Option<Uuid>,
    display_name: String,
    joined_at: DateTime<Utc>,
    left_at: Option<DateTime<Utc>>,
    account_name: Option<String>,
    nickname: Option<String>,
    avatar_key: Option<String>,
}

// GET /social/meeting-sessions
pub(super) async fn list_meeting_sessions(
    State(state): State<AppState>,
    user: CurrentUser,
    Query(query): Query<MeetingSessionsQuery>,
) -> ApiResult<Json<MeetingSessionsPage>> {
    let user_id = user.id();
    let limit = query
        .limit
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .clamp(1, MAX_PAGE_SIZE);
    let mut conn = state.pool.get().await?;

    let attended = meeting_participants::table
        .filter(meeting_participants::user_id.eq(user_id))
        .select(meeting_participants::meeting_session_id);
    // Calls that rang for the user and that they missed belong in their history too.
    let missed_room = diesel::dsl::sql::<Bool>(
        "meeting_sessions.sfu_room_id IN (
            SELECT s.sfu_room_id FROM call_sessions AS s
            JOIN call_session_members AS member ON member.call_session_id = s.id
            WHERE member.user_id = ",
    )
    .bind::<SqlUuid, _>(user_id)
    .sql(&format!(" AND {})", missed_call_sql()));
    let mut sessions_query = meeting_sessions::table
        .filter(meeting_sessions::id.eq_any(attended).or(missed_room))
        .order(meeting_sessions::started_at.desc())
        .limit(limit + 1)
        .select(MeetingSession::as_select())
        .into_boxed();
    if let Some(before) = query.before {
        sessions_query = sessions_query.filter(meeting_sessions::started_at.lt(before));
    }
    let mut sessions: Vec<MeetingSession> = sessions_query.load(&mut conn).await?;
    let next_before = (sessions.len() as i64 > limit)
        .then(|| {
            sessions.truncate(limit as usize);
            sessions.last().map(|session| session.started_at)
        })
        .flatten();

    let mut meetings =
        meeting_responses(&mut conn, sessions, user_id, Some(PREVIEW_PEOPLE)).await?;
    apply_missed_flags(&mut conn, user_id, &mut meetings).await?;
    Ok(Json(MeetingSessionsPage {
        meetings,
        next_before,
    }))
}

// GET /social/meeting-sessions/{id}
pub(super) async fn get_meeting_session(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(session_id): Path<Uuid>,
) -> ApiResult<Json<MeetingSessionResponse>> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let attended = meeting_participants::table
        .filter(meeting_participants::meeting_session_id.eq(session_id))
        .filter(meeting_participants::user_id.eq(user_id))
        .select(meeting_participants::id)
        .first::<Uuid>(&mut conn)
        .await
        .optional()?
        .is_some();
    let session = meeting_sessions::table
        .find(session_id)
        .select(MeetingSession::as_select())
        .first(&mut conn)
        .await
        .optional()?
        .ok_or_else(meeting_not_found)?;
    // Meetings someone neither attended nor missed a call for look the same as meetings that do not exist.
    if !attended
        && missed_calls(&mut conn, user_id, vec![session.sfu_room_id.clone()])
            .await?
            .is_empty()
    {
        return Err(meeting_not_found());
    }

    let mut meetings = meeting_responses(&mut conn, vec![session], user_id, None).await?;
    apply_missed_flags(&mut conn, user_id, &mut meetings).await?;
    meetings.pop().map(Json).ok_or_else(meeting_not_found)
}

// GET /social/meeting-sessions/rooms/{room_ref}/summary: the live state of the meeting a chat link points
// at. Only counts and times are returned, never names, so anyone holding the link learns no more than
// opening it would show.
pub(super) async fn get_room_summary(
    State(state): State<AppState>,
    _user: CurrentUser,
    Path(room_ref): Path<String>,
) -> ApiResult<Json<RoomSummaryResponse>> {
    validate_room_id(&room_ref)?;
    let mut conn = state.pool.get().await?;

    let mut session = latest_session(&mut conn, &room_ref).await?;
    // Conversation calls are linked by call session ID, which maps to a separate SFU room ID.
    if session.is_none() {
        if let Ok(call_session_id) = Uuid::parse_str(&room_ref) {
            let sfu_room_id = call_sessions::table
                .find(call_session_id)
                .select(call_sessions::sfu_room_id)
                .first::<String>(&mut conn)
                .await
                .optional()?;
            if let Some(sfu_room_id) = sfu_room_id {
                session = latest_session(&mut conn, &sfu_room_id).await?;
            }
        }
    }
    let session = session.ok_or_else(meeting_not_found)?;

    let connections = load_connections(&mut conn, &[session.id]).await?;
    let people = group_people(&connections, None);
    Ok(Json(RoomSummaryResponse {
        status: if session.ended_at.is_some() {
            RoomStatus::Ended
        } else {
            RoomStatus::Live
        },
        started_at: session.started_at,
        ended_at: session.ended_at,
        participant_count: people.len(),
        live_participant_count: people
            .iter()
            .filter(|person| person.left_at.is_none())
            .count(),
    }))
}

// GET /social/meeting-sessions/rooms/{room_id}/presence: statuses of the registered people connected to a
// live room, for the viewer's own meeting only.
pub(super) async fn get_room_presence(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(room_id): Path<String>,
) -> ApiResult<Json<Vec<ParticipantPresenceResponse>>> {
    let user_id = user.id();
    validate_room_id(&room_id)?;
    let mut conn = state.pool.get().await?;
    let session_id = meeting_sessions::table
        .filter(meeting_sessions::sfu_room_id.eq(&room_id))
        .filter(meeting_sessions::ended_at.is_null())
        .select(meeting_sessions::id)
        .first::<Uuid>(&mut conn)
        .await
        .optional()?
        .ok_or_else(meeting_not_found)?;

    let connected: Vec<(String, Uuid)> = meeting_participants::table
        .filter(meeting_participants::meeting_session_id.eq(session_id))
        .filter(meeting_participants::left_at.is_null())
        .filter(meeting_participants::user_id.is_not_null())
        .select((
            meeting_participants::participant_id,
            meeting_participants::user_id.assume_not_null(),
        ))
        .load(&mut conn)
        .await?;
    if !connected
        .iter()
        .any(|(_, connected_user_id)| *connected_user_id == user_id)
    {
        return Err(meeting_not_found());
    }

    let user_ids = connected
        .iter()
        .map(|(_, connected_user_id)| *connected_user_id)
        .collect::<HashSet<_>>();
    let accounts: HashMap<Uuid, (Option<UserStatus>, Option<String>)> = users::table
        .filter(users::id.eq_any(user_ids))
        .select((users::id, users::status, users::avatar_key))
        .load::<(Uuid, String, Option<String>)>(&mut conn)
        .await?
        .into_iter()
        .map(|(id, status, avatar_key)| {
            (
                id,
                (
                    UserStatus::from_db_value(&status),
                    avatar_key.map(|key| user_avatar_url(id, &key)),
                ),
            )
        })
        .collect();

    Ok(Json(
        connected
            .into_iter()
            .filter_map(|(participant_id, connected_user_id)| {
                let relationship = if connected_user_id == user_id {
                    Relationship::SELF
                } else {
                    Relationship::MEETING_PEER
                };
                let (status, avatar_url) = accounts.get(&connected_user_id)?;
                let status =
                    status.filter(|_| can_see(visibility_for(connected_user_id), relationship));
                Some(ParticipantPresenceResponse {
                    participant_id,
                    user_id: connected_user_id,
                    status,
                    avatar_url: avatar_url.clone(),
                })
            })
            .collect(),
    ))
}

async fn latest_session(
    conn: &mut AsyncPgConnection,
    sfu_room_id: &str,
) -> ApiResult<Option<MeetingSession>> {
    meeting_sessions::table
        .filter(meeting_sessions::sfu_room_id.eq(sfu_room_id))
        .order(meeting_sessions::started_at.desc())
        .select(MeetingSession::as_select())
        .first(conn)
        .await
        .optional()
        .map_err(ApiError::from)
}

async fn load_connections(
    conn: &mut AsyncPgConnection,
    session_ids: &[Uuid],
) -> ApiResult<Vec<Connection>> {
    let rows = meeting_participants::table
        .left_join(users::table)
        .filter(meeting_participants::meeting_session_id.eq_any(session_ids))
        .order(meeting_participants::joined_at.asc())
        .limit(MAX_MEETING_CONNECTIONS * session_ids.len().max(1) as i64)
        .select((
            meeting_participants::meeting_session_id,
            meeting_participants::user_id,
            meeting_participants::display_name,
            meeting_participants::joined_at,
            meeting_participants::left_at,
            users::name.nullable(),
            users::nickname.nullable(),
            users::avatar_key.nullable(),
        ))
        .load::<(
            Uuid,
            Option<Uuid>,
            String,
            DateTime<Utc>,
            Option<DateTime<Utc>>,
            Option<String>,
            Option<String>,
            Option<String>,
        )>(conn)
        .await?;

    Ok(rows
        .into_iter()
        .map(
            |(
                session_id,
                user_id,
                display_name,
                joined_at,
                left_at,
                account_name,
                nickname,
                avatar_key,
            )| Connection {
                session_id,
                user_id,
                display_name,
                joined_at,
                left_at,
                account_name,
                nickname,
                avatar_key,
            },
        )
        .collect())
}

/// Groups one meeting's connections (ordered by join time) into people, in the order they first joined.
fn group_people(connections: &[Connection], viewer_id: Option<Uuid>) -> Vec<MeetingPerson> {
    let mut people: Vec<MeetingPerson> = Vec::new();
    let mut index_by_key: HashMap<String, usize> = HashMap::new();
    for connection in connections {
        let key = match connection.user_id {
            Some(user_id) => format!("user:{user_id}"),
            None => format!("guest:{}", connection.display_name.trim().to_lowercase()),
        };
        if let Some(&index) = index_by_key.get(&key) {
            let person = &mut people[index];
            person.left_at = match (person.left_at, connection.left_at) {
                (Some(previous), Some(current)) => Some(previous.max(current)),
                _ => None,
            };
            continue;
        }
        index_by_key.insert(key, people.len());
        people.push(MeetingPerson {
            user_id: connection.user_id,
            name: connection
                .account_name
                .clone()
                .unwrap_or_else(|| connection.display_name.clone()),
            nickname: connection.nickname.clone(),
            avatar_url: connection
                .user_id
                .zip(connection.avatar_key.as_deref())
                .map(|(user_id, key)| user_avatar_url(user_id, key)),
            joined_at: connection.joined_at,
            left_at: connection.left_at,
            is_you: viewer_id.is_some() && connection.user_id == viewer_id,
        });
    }
    people
}

async fn meeting_responses(
    conn: &mut AsyncPgConnection,
    sessions: Vec<MeetingSession>,
    viewer_id: Uuid,
    preview_people: Option<usize>,
) -> ApiResult<Vec<MeetingSessionResponse>> {
    if sessions.is_empty() {
        return Ok(Vec::new());
    }
    let session_ids = sessions
        .iter()
        .map(|session| session.id)
        .collect::<Vec<_>>();
    let room_ids = sessions
        .iter()
        .map(|session| session.sfu_room_id.clone())
        .collect::<Vec<_>>();
    let calls: HashMap<String, (Uuid, Uuid)> = call_sessions::table
        .filter(call_sessions::sfu_room_id.eq_any(&room_ids))
        .select((
            call_sessions::sfu_room_id,
            call_sessions::id,
            call_sessions::conversation_id,
        ))
        .load::<(String, Uuid, Uuid)>(conn)
        .await?
        .into_iter()
        .map(|(room_id, id, conversation_id)| (room_id, (id, conversation_id)))
        .collect();

    let policies = room_policies(conn, &room_ids).await?;

    let mut connections_by_session: HashMap<Uuid, Vec<Connection>> = HashMap::new();
    for connection in load_connections(conn, &session_ids).await? {
        connections_by_session
            .entry(connection.session_id)
            .or_default()
            .push(connection);
    }

    Ok(sessions
        .into_iter()
        .map(|session| {
            let people = group_people(
                connections_by_session
                    .get(&session.id)
                    .map(Vec::as_slice)
                    .unwrap_or_default(),
                Some(viewer_id),
            );
            let participant_count = people.len();
            let participants = match preview_people {
                // Previews name the other people, which is what identifies a call in a list.
                Some(limit) => people
                    .into_iter()
                    .filter(|person| !person.is_you)
                    .take(limit)
                    .collect(),
                None => people,
            };
            let call = calls.get(&session.sfu_room_id);
            MeetingSessionResponse {
                id: session.id,
                call_session_id: call.map(|(id, _)| *id),
                conversation_id: call.map(|(_, conversation_id)| *conversation_id),
                access_policy: policies.get(&session.sfu_room_id).copied(),
                room_id: session.sfu_room_id,
                started_at: session.started_at,
                ended_at: session.ended_at,
                participant_count,
                participants,
                missed: false,
                unread: false,
            }
        })
        .collect())
}

#[derive(QueryableByName)]
struct MissedCall {
    #[diesel(sql_type = Text)]
    sfu_room_id: String,
    #[diesel(sql_type = SqlUuid)]
    call_session_id: Uuid,
    #[diesel(sql_type = Bool)]
    unread: bool,
}

/// Calls in these rooms that rang for the user and that they missed, keyed by room.
async fn missed_calls(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    room_ids: Vec<String>,
) -> ApiResult<HashMap<String, MissedCall>> {
    if room_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<MissedCall> = diesel::sql_query(format!(
        "SELECT s.sfu_room_id, s.id AS call_session_id,
                NOT EXISTS (
                    SELECT 1 FROM call_read_states AS r
                    WHERE r.call_session_id = s.id AND r.user_id = $1) AS unread
         FROM call_sessions AS s
         JOIN call_session_members AS member ON member.call_session_id = s.id
         WHERE member.user_id = $1 AND s.sfu_room_id = ANY($2) AND {}",
        missed_call_sql()
    ))
    .bind::<SqlUuid, _>(user_id)
    .bind::<Array<Text>, _>(room_ids)
    .load(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.sfu_room_id.clone(), row))
        .collect())
}

/// Marks meetings the user did not attend but whose call they missed.
async fn apply_missed_flags(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    meetings: &mut [MeetingSessionResponse],
) -> ApiResult<()> {
    let attended: HashSet<Uuid> = meeting_participants::table
        .filter(meeting_participants::user_id.eq(user_id))
        .filter(
            meeting_participants::meeting_session_id.eq_any(
                meetings
                    .iter()
                    .map(|meeting| meeting.id)
                    .collect::<Vec<_>>(),
            ),
        )
        .select(meeting_participants::meeting_session_id)
        .load::<Uuid>(conn)
        .await?
        .into_iter()
        .collect();
    let missed = missed_calls(
        conn,
        user_id,
        meetings
            .iter()
            .filter(|meeting| !attended.contains(&meeting.id))
            .map(|meeting| meeting.room_id.clone())
            .collect(),
    )
    .await?;
    for meeting in meetings.iter_mut() {
        if attended.contains(&meeting.id) {
            continue;
        }
        if let Some(call) = missed.get(&meeting.room_id) {
            meeting.missed = true;
            meeting.unread = call.unread;
        }
    }
    Ok(())
}

// POST /social/meeting-sessions/{id}/read: opening a missed call or swiping it read clears its dot and its
// place in the Calls badge.
pub(super) async fn mark_meeting_read(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(session_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let room_id = meeting_sessions::table
        .find(session_id)
        .select(meeting_sessions::sfu_room_id)
        .first::<String>(&mut conn)
        .await
        .optional()?
        .ok_or_else(meeting_not_found)?;
    let Some(call) = missed_calls(&mut conn, user_id, vec![room_id])
        .await?
        .into_values()
        .next()
    else {
        // Only missed calls have a read state; anything else is already read.
        return Ok(StatusCode::NO_CONTENT);
    };
    diesel::insert_into(call_read_states::table)
        .values((
            call_read_states::call_session_id.eq(call.call_session_id),
            call_read_states::user_id.eq(user_id),
        ))
        .on_conflict_do_nothing()
        .execute(&mut conn)
        .await?;
    // Other open tabs update their dot and badge.
    state
        .social_events
        .publish([user_id], SocialResource::Calls);
    Ok(StatusCode::NO_CONTENT)
}

// POST /social/meeting-sessions/{id}/unread: only missed calls may be returned to unread. Attended or
// responded calls are never unread events.
pub(super) async fn mark_meeting_unread(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(session_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let room_id = meeting_sessions::table
        .find(session_id)
        .select(meeting_sessions::sfu_room_id)
        .first::<String>(&mut conn)
        .await
        .optional()?
        .ok_or_else(meeting_not_found)?;
    let Some(call) = missed_calls(&mut conn, user_id, vec![room_id])
        .await?
        .into_values()
        .next()
    else {
        return Err(ApiError::bad_request("Only missed calls can be unread"));
    };
    diesel::delete(
        call_read_states::table
            .filter(call_read_states::call_session_id.eq(call.call_session_id))
            .filter(call_read_states::user_id.eq(user_id)),
    )
    .execute(&mut conn)
    .await?;
    state
        .social_events
        .publish([user_id], SocialResource::Calls);
    Ok(StatusCode::NO_CONTENT)
}

fn meeting_not_found() -> ApiError {
    ApiError::not_found("Meeting not found")
}

fn validate_room_id(room_id: &str) -> ApiResult<()> {
    if is_valid_room_id(room_id) {
        Ok(())
    } else {
        Err(ApiError::bad_request("Invalid room ID"))
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Duration};
    use uuid::Uuid;

    use super::{Connection, group_people};

    fn connection(
        user_id: Option<Uuid>,
        display_name: &str,
        joined_minutes: i64,
        left_minutes: Option<i64>,
    ) -> Connection {
        let start = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        Connection {
            session_id: Uuid::nil(),
            user_id,
            display_name: display_name.to_string(),
            joined_at: start + Duration::minutes(joined_minutes),
            left_at: left_minutes.map(|minutes| start + Duration::minutes(minutes)),
            account_name: user_id.map(|_| format!("{display_name} Account")),
            nickname: None,
            avatar_key: None,
        }
    }

    #[test]
    fn groups_reconnects_by_account_and_guests_by_name() {
        let ada = Uuid::new_v4();
        let people = group_people(
            &[
                connection(Some(ada), "Ada", 0, Some(5)),
                connection(None, "Guest", 1, Some(3)),
                connection(Some(ada), "Ada", 6, Some(20)),
                connection(None, " guest ", 4, Some(10)),
            ],
            Some(ada),
        );

        assert_eq!(people.len(), 2);
        assert_eq!(people[0].name, "Ada Account");
        assert!(people[0].is_you);
        assert_eq!(
            people[0].left_at.unwrap() - people[0].joined_at,
            Duration::minutes(20)
        );
        assert_eq!(people[1].user_id, None);
        assert!(!people[1].is_you);
    }

    #[test]
    fn a_person_with_an_open_connection_has_not_left() {
        let user = Uuid::new_v4();
        let people = group_people(
            &[
                connection(Some(user), "Ada", 0, Some(5)),
                connection(Some(user), "Ada", 6, None),
            ],
            None,
        );

        assert_eq!(people[0].left_at, None);
    }
}
