//! The recorder fed by the SFU: it turns join and leave events into meeting sessions and participants.

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::{
    db::DbPool,
    schema::{call_session_members, call_sessions, meeting_participants, meeting_sessions},
    social::events::services::{SocialEventHub, SocialResource},
};

enum MeetingEvent {
    Joined {
        room_id: String,
        participant_id: String,
        user_id: Option<Uuid>,
        display_name: String,
        at: DateTime<Utc>,
    },
    Left {
        participant_id: String,
        at: DateTime<Utc>,
    },
    /// Answered once every earlier event is applied.
    Settled(oneshot::Sender<()>),
}

/// How long [`MeetingRecorder::settled`] waits for a busy or stuck recorder.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Records meeting sessions from SFU join and leave events. One worker applies the events in order, so
/// signaling never waits for the database and never holds a room lock across a query.
#[derive(Clone)]
pub struct MeetingRecorder {
    sender: mpsc::UnboundedSender<MeetingEvent>,
}

impl MeetingRecorder {
    pub fn start(pool: DbPool, social_events: SocialEventHub) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(run_recorder(pool, social_events, receiver));
        Self { sender }
    }

    pub fn participant_joined(
        &self,
        room_id: &str,
        participant_id: &str,
        user_id: Option<Uuid>,
        display_name: &str,
    ) {
        let _ = self.sender.send(MeetingEvent::Joined {
            room_id: room_id.to_string(),
            participant_id: participant_id.to_string(),
            user_id,
            display_name: display_name.to_string(),
            at: Utc::now(),
        });
    }

    /// Waits until every join and leave reported before this call is recorded, or a short timeout passes. A
    /// request that checks who is in a room calls it first, so a person who has just joined finds themselves
    /// there.
    pub async fn settled(&self) {
        let (sender, receiver) = oneshot::channel();
        if self.sender.send(MeetingEvent::Settled(sender)).is_ok() {
            let _ = tokio::time::timeout(SETTLE_TIMEOUT, receiver).await;
        }
    }

    /// Safe to call for connections that never joined a room; the worker ignores unknown IDs.
    pub fn participant_left(&self, participant_id: &str) {
        let _ = self.sender.send(MeetingEvent::Left {
            participant_id: participant_id.to_string(),
            at: Utc::now(),
        });
    }
}

#[derive(Default)]
struct LiveMeetings {
    rooms: HashMap<String, LiveMeeting>,
    participant_rooms: HashMap<String, String>,
}

struct LiveMeeting {
    session_id: Uuid,
    participant_ids: HashSet<String>,
}

async fn run_recorder(
    pool: DbPool,
    social_events: SocialEventHub,
    mut events: mpsc::UnboundedReceiver<MeetingEvent>,
) {
    // Rooms live in memory, so sessions a previous process left open can never receive their leaves.
    if let Err(error) = close_abandoned_sessions(&pool).await {
        tracing::warn!(%error, "Failed to close abandoned meeting sessions");
    }

    let mut live = LiveMeetings::default();
    while let Some(event) = events.recv().await {
        let result = match event {
            MeetingEvent::Joined {
                room_id,
                participant_id,
                user_id,
                display_name,
                at,
            } => {
                record_join(
                    &pool,
                    &social_events,
                    &mut live,
                    room_id,
                    participant_id,
                    user_id,
                    display_name,
                    at,
                )
                .await
            }
            MeetingEvent::Left { participant_id, at } => {
                record_leave(&pool, &social_events, &mut live, &participant_id, at).await
            }
            MeetingEvent::Settled(done) => {
                let _ = done.send(());
                Ok(())
            }
        };
        if let Err(error) = result {
            tracing::warn!(%error, "Failed to record meeting event");
        }
    }
}

async fn close_abandoned_sessions(pool: &DbPool) -> anyhow::Result<()> {
    let mut conn = pool.get().await?;
    diesel::sql_query(
        "UPDATE meeting_participants SET left_at = GREATEST(joined_at, NOW()) WHERE left_at IS NULL",
    )
    .execute(&mut conn)
    .await?;
    diesel::sql_query(
        "UPDATE meeting_sessions SET ended_at = GREATEST(started_at, NOW()) WHERE ended_at IS NULL",
    )
    .execute(&mut conn)
    .await?;
    Ok(())
}

async fn record_join(
    pool: &DbPool,
    social_events: &SocialEventHub,
    live: &mut LiveMeetings,
    room_id: String,
    participant_id: String,
    user_id: Option<Uuid>,
    display_name: String,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    let mut conn = pool.get().await?;
    let session_id = match live.rooms.get(&room_id) {
        Some(meeting) => meeting.session_id,
        None => {
            // A failed earlier write can leave the room's previous session open; it has ended by now.
            diesel::update(
                meeting_sessions::table
                    .filter(meeting_sessions::sfu_room_id.eq(&room_id))
                    .filter(meeting_sessions::ended_at.is_null()),
            )
            .set(meeting_sessions::ended_at.eq(at))
            .execute(&mut conn)
            .await?;
            let session_id = diesel::insert_into(meeting_sessions::table)
                .values((
                    meeting_sessions::sfu_room_id.eq(&room_id),
                    meeting_sessions::started_at.eq(at),
                ))
                .returning(meeting_sessions::id)
                .get_result::<Uuid>(&mut conn)
                .await?;
            live.rooms.insert(
                room_id.clone(),
                LiveMeeting {
                    session_id,
                    participant_ids: HashSet::new(),
                },
            );
            session_id
        }
    };

    let inserted = diesel::insert_into(meeting_participants::table)
        .values((
            meeting_participants::meeting_session_id.eq(session_id),
            meeting_participants::participant_id.eq(&participant_id),
            meeting_participants::user_id.eq(user_id),
            meeting_participants::display_name.eq(&display_name),
            meeting_participants::joined_at.eq(at),
        ))
        .on_conflict_do_nothing()
        .execute(&mut conn)
        .await;
    if let Err(error) = inserted {
        // Without a participant the session would never see a leave, so do not keep it live.
        if live
            .rooms
            .get(&room_id)
            .is_some_and(|meeting| meeting.participant_ids.is_empty())
        {
            live.rooms.remove(&room_id);
            diesel::update(meeting_sessions::table.find(session_id))
                .set(meeting_sessions::ended_at.eq(at))
                .execute(&mut conn)
                .await?;
        }
        return Err(error.into());
    }

    if let Some(meeting) = live.rooms.get_mut(&room_id) {
        meeting.participant_ids.insert(participant_id.clone());
    }
    live.participant_rooms
        .insert(participant_id, room_id.clone());
    // Members see who is in the live call, so every join is announced, not only the call's end.
    notify_call_members(&mut conn, social_events, &room_id).await?;
    Ok(())
}

async fn record_leave(
    pool: &DbPool,
    social_events: &SocialEventHub,
    live: &mut LiveMeetings,
    participant_id: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    let Some(room_id) = live.participant_rooms.remove(participant_id) else {
        return Ok(());
    };
    let Some(meeting) = live.rooms.get_mut(&room_id) else {
        return Ok(());
    };
    meeting.participant_ids.remove(participant_id);
    let session_id = meeting.session_id;
    let meeting_ended = meeting.participant_ids.is_empty();
    if meeting_ended {
        live.rooms.remove(&room_id);
    }

    let mut conn = pool.get().await?;
    diesel::update(
        meeting_participants::table
            .filter(meeting_participants::meeting_session_id.eq(session_id))
            .filter(meeting_participants::participant_id.eq(participant_id))
            .filter(meeting_participants::left_at.is_null()),
    )
    .set(meeting_participants::left_at.eq(at))
    .execute(&mut conn)
    .await?;
    if meeting_ended {
        diesel::update(
            meeting_sessions::table
                .find(session_id)
                .filter(meeting_sessions::ended_at.is_null()),
        )
        .set(meeting_sessions::ended_at.eq(at))
        .execute(&mut conn)
        .await?;
    }
    // Every leave is announced: members see who is still in the live call, and when it ends the call stops
    // ringing and members who never answered have a missed call.
    notify_call_members(&mut conn, social_events, &room_id).await?;
    Ok(())
}

/// A call stops ringing when its meeting ends, and members who never answered now have a missed call.
async fn notify_call_members(
    conn: &mut AsyncPgConnection,
    social_events: &SocialEventHub,
    room_id: &str,
) -> anyhow::Result<()> {
    let member_ids: Vec<Uuid> = call_session_members::table
        .inner_join(call_sessions::table)
        .filter(call_sessions::sfu_room_id.eq(room_id))
        .filter(call_sessions::status.eq("active"))
        .select(call_session_members::user_id)
        .load(conn)
        .await?;
    social_events.publish(member_ids, SocialResource::Calls);
    Ok(())
}
