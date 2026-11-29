//! Call logic other features call: SFU room authorization for signaling, live calls for the conversation
//! list, the missed-call condition for badges and history, and the call reads, call writes, and SFU room
//! revocation that groups and account deletion need.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use diesel::{
    deserialize::QueryableByName,
    prelude::*,
    sql_query,
    sql_types::{Bool, Nullable, Text, Uuid as SqlUuid},
};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde::Serialize;
use uuid::Uuid;

use super::models::NewRevokedSfuRoom;
use crate::{
    AppState,
    auth::models::DELETED_USER_ID,
    db::DbPool,
    schema::{call_session_members, call_sessions, revoked_sfu_rooms},
};

/// SQL condition, with `{room}` standing for the call's SFU room ID, that holds once the call is over: its
/// room had a meeting and none is live now. A caller who reconnects makes the room live again, so this
/// stays a query-time rule instead of a stored status.
pub(super) const CALL_ROOM_ENDED_SQL: &str = "(EXISTS (SELECT 1 FROM meeting_sessions AS ended_room \
     WHERE ended_room.sfu_room_id = {room}) \
     AND NOT EXISTS (SELECT 1 FROM meeting_sessions AS live_room \
     WHERE live_room.sfu_room_id = {room} AND live_room.ended_at IS NULL))";

/// SQL condition for a call `s` that `member` missed: they never answered it, the call was someone
/// else's, and it is over (its meeting ended or it expired). Declined calls are not missed.
pub(crate) fn missed_call_sql() -> String {
    format!(
        "(member.status = 'pending' AND s.initiator_id <> member.user_id \
         AND (s.status <> 'active' OR s.expires_at <= NOW() OR {}))",
        CALL_ROOM_ENDED_SQL.replace("{room}", "s.sfu_room_id")
    )
}

/// A call that members of the conversation can join right now, with the users connected to it. The
/// conversation list embeds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LiveCallResponse {
    pub(crate) id: Uuid,
    pub(crate) member_ids: Vec<Uuid>,
}

/// One connected person (or nobody, when `user_id` is empty) of a conversation's live call.
#[derive(Debug, QueryableByName)]
struct LiveCallRow {
    #[diesel(sql_type = SqlUuid)]
    conversation_id: Uuid,
    #[diesel(sql_type = SqlUuid)]
    call_session_id: Uuid,
    #[diesel(sql_type = Nullable<SqlUuid>)]
    user_id: Option<Uuid>,
}

/// The live call of each conversation that has one: an active session whose meeting has not ended, with the
/// users connected to its room. A session nobody has entered yet is live with nobody in it.
/// The caller has authorized the user for these conversations.
pub(crate) async fn live_calls_for_conversations(
    conn: &mut AsyncPgConnection,
    conversation_ids: &[Uuid],
    now: DateTime<Utc>,
) -> QueryResult<HashMap<Uuid, LiveCallResponse>> {
    if conversation_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<LiveCallRow> = sql_query(format!(
        "SELECT s.conversation_id, s.id AS call_session_id, present.user_id
         FROM call_sessions AS s
         LEFT JOIN meeting_sessions AS live_room
           ON live_room.sfu_room_id = s.sfu_room_id AND live_room.ended_at IS NULL
         LEFT JOIN meeting_participants AS present
           ON present.meeting_session_id = live_room.id AND present.left_at IS NULL
         WHERE s.conversation_id = ANY($1) AND s.status = 'active' AND s.expires_at > $2 AND NOT {}
         ORDER BY present.joined_at",
        CALL_ROOM_ENDED_SQL.replace("{room}", "s.sfu_room_id")
    ))
    .bind::<diesel::sql_types::Array<SqlUuid>, _>(conversation_ids)
    .bind::<diesel::sql_types::Timestamptz, _>(now)
    .load(conn)
    .await?;
    Ok(collect_live_calls(rows))
}

fn collect_live_calls(rows: Vec<LiveCallRow>) -> HashMap<Uuid, LiveCallResponse> {
    let mut live = HashMap::new();
    for row in rows {
        let call = live
            .entry(row.conversation_id)
            .or_insert_with(|| LiveCallResponse {
                id: row.call_session_id,
                member_ids: Vec::new(),
            });
        if let Some(user_id) = row.user_id
            && !call.member_ids.contains(&user_id)
        {
            call.member_ids.push(user_id);
        }
    }
    live
}

/// Whether signaling lets someone into an SFU room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SfuRoomAuthorization {
    /// Not a call's room: the meeting-room rules decide.
    Legacy,
    /// An accepted member of the live call who still belongs to its conversation.
    Authorized,
    Denied,
}

#[derive(QueryableByName)]
struct SfuRoomAuthorizationSnapshot {
    #[diesel(sql_type = Bool)]
    is_revoked: bool,
    #[diesel(sql_type = Bool)]
    is_call_session_room: bool,
    #[diesel(sql_type = Bool)]
    is_authorized: bool,
}

/// `$1` is the SFU room ID and `$2` the user, or null for a guest. A call's room admits only a user who
/// accepted the live call and is still in its conversation: one of a direct conversation's two users, or a
/// current group member.
const SFU_ROOM_AUTHORIZATION_SQL: &str = "SELECT
            EXISTS (
                SELECT 1
                FROM revoked_sfu_rooms AS revoked
                WHERE revoked.sfu_room_id = $1
            ) AS is_revoked,
            EXISTS (
                SELECT 1
                FROM call_sessions AS session
                WHERE session.sfu_room_id = $1
            ) AS is_call_session_room,
            CASE WHEN $2::uuid IS NULL THEN FALSE ELSE EXISTS (
                SELECT 1
                FROM call_sessions AS session
                INNER JOIN call_session_members AS member
                    ON member.call_session_id = session.id
                INNER JOIN conversations AS conversation
                    ON conversation.id = session.conversation_id
                WHERE session.sfu_room_id = $1
                  AND session.status = 'active'
                  AND session.expires_at > NOW()
                  AND member.user_id = $2
                  AND member.status = 'accepted'
                  AND (
                    (
                        conversation.kind = 'direct'
                        AND $2 IN (
                            conversation.direct_user_low_id,
                            conversation.direct_user_high_id
                        )
                    )
                    OR (
                        conversation.kind = 'group'
                        AND EXISTS (
                            SELECT 1
                            FROM conversation_members AS current_member
                            WHERE current_member.conversation_id = conversation.id
                              AND current_member.user_id = $2
                        )
                    )
                  )
            ) END AS is_authorized";

/// Classifies an SFU room and authorizes accepted call-session participants, for signaling joins.
pub(crate) async fn authorize_sfu_room(
    pool: &DbPool,
    sfu_room_id: &str,
    user_id: Option<Uuid>,
) -> anyhow::Result<SfuRoomAuthorization> {
    let mut conn = pool.get().await?;
    let snapshot: SfuRoomAuthorizationSnapshot = sql_query(SFU_ROOM_AUTHORIZATION_SQL)
        .bind::<Text, _>(sfu_room_id)
        .bind::<Nullable<SqlUuid>, _>(user_id)
        .get_result(&mut conn)
        .await?;

    Ok(classify_sfu_room_authorization(
        snapshot.is_revoked,
        snapshot.is_call_session_room,
        user_id,
        snapshot.is_authorized,
    ))
}

fn classify_sfu_room_authorization(
    is_revoked: bool,
    is_call_session_room: bool,
    user_id: Option<Uuid>,
    has_accepted_membership: bool,
) -> SfuRoomAuthorization {
    if is_revoked {
        SfuRoomAuthorization::Denied
    } else if !is_call_session_room {
        SfuRoomAuthorization::Legacy
    } else if user_id.is_some() && has_accepted_membership {
        SfuRoomAuthorization::Authorized
    } else {
        SfuRoomAuthorization::Denied
    }
}

/// Declines the user's memberships in the group's calls, for a member who leaves or is removed, and
/// returns the calls' SFU rooms so the caller can disconnect them. The caller has authorized the change and
/// runs this inside its transaction.
pub(crate) async fn revoke_group_call_memberships(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    user_id: Uuid,
) -> QueryResult<Vec<String>> {
    // Expired calls can retain active SFU peers until every participant leaves.
    let revocable_sessions = call_sessions::table
        .filter(call_sessions::conversation_id.eq(group_id))
        .filter(call_sessions::status.eq_any(["active", "expired"]));
    let room_ids = revocable_sessions
        .select(call_sessions::sfu_room_id)
        .load::<String>(conn)
        .await?;

    diesel::update(
        call_session_members::table
            .filter(call_session_members::user_id.eq(user_id))
            .filter(call_session_members::status.ne("declined"))
            .filter(
                call_session_members::call_session_id.eq_any(
                    call_sessions::table
                        .filter(call_sessions::conversation_id.eq(group_id))
                        .filter(call_sessions::status.eq_any(["active", "expired"]))
                        .select(call_sessions::id),
                ),
            ),
    )
    .set((
        call_session_members::status.eq("declined"),
        call_session_members::responded_at.eq(Some(Utc::now())),
    ))
    .execute(conn)
    .await?;

    Ok(room_ids)
}

/// The SFU rooms of some calls and everyone those calls rang.
#[derive(Debug, Default)]
pub(crate) struct CallRooms {
    pub(crate) room_ids: Vec<String>,
    pub(crate) member_ids: Vec<Uuid>,
}

/// Every call of the conversations, for a caller that is about to delete them: the rooms to revoke and the
/// members to tell. The caller has authorized the deletion and runs this inside its transaction.
pub(crate) async fn conversation_call_rooms(
    conn: &mut AsyncPgConnection,
    conversation_ids: &[Uuid],
) -> QueryResult<CallRooms> {
    let member_ids = call_session_members::table
        .inner_join(call_sessions::table)
        .filter(call_sessions::conversation_id.eq_any(conversation_ids))
        .select(call_session_members::user_id)
        .distinct()
        .load(conn)
        .await?;
    let room_ids = call_sessions::table
        .filter(call_sessions::conversation_id.eq_any(conversation_ids))
        .select(call_sessions::sfu_room_id)
        .load(conn)
        .await?;
    Ok(CallRooms {
        room_ids,
        member_ids,
    })
}

/// The calls in the conversations that the user is a member of and that can still hold SFU peers, active
/// or expired, with every member of those calls. Account deletion uses it for the groups that remain, where
/// only the deleted user leaves. The caller has authorized the deletion.
pub(crate) async fn user_call_rooms(
    conn: &mut AsyncPgConnection,
    conversation_ids: &[Uuid],
    user_id: Uuid,
) -> QueryResult<CallRooms> {
    // Expired calls can still hold SFU peers until every participant leaves.
    let (call_ids, room_ids): (Vec<Uuid>, Vec<String>) = call_sessions::table
        .inner_join(call_session_members::table)
        .filter(call_sessions::conversation_id.eq_any(conversation_ids))
        .filter(call_sessions::status.eq_any(["active", "expired"]))
        .filter(call_session_members::user_id.eq(user_id))
        .select((call_sessions::id, call_sessions::sfu_room_id))
        .load::<(Uuid, String)>(conn)
        .await?
        .into_iter()
        .unzip();
    let member_ids = call_session_members::table
        .filter(call_session_members::call_session_id.eq_any(&call_ids))
        .select(call_session_members::user_id)
        .load(conn)
        .await?;
    Ok(CallRooms {
        room_ids,
        member_ids,
    })
}

/// Records the SFU rooms of a deleted conversation's calls as revoked, so signaling never admits anyone to
/// them again. Call it before the conversation goes, while its calls still name their rooms. The caller has
/// authorized the deletion and runs this inside its transaction.
pub(crate) async fn revoke_sfu_rooms(
    conn: &mut AsyncPgConnection,
    room_ids: &[String],
) -> QueryResult<()> {
    let tombstones = room_ids
        .iter()
        .map(|sfu_room_id| NewRevokedSfuRoom { sfu_room_id })
        .collect::<Vec<_>>();
    if !tombstones.is_empty() {
        diesel::insert_into(revoked_sfu_rooms::table)
            .values(&tombstones)
            .on_conflict_do_nothing()
            .execute(conn)
            .await?;
    }
    Ok(())
}

/// Moves the calls the user started to the placeholder account, for account deletion, so the other members
/// keep them. Their call memberships go with the account. The caller has authorized the deletion and runs
/// this inside its transaction.
pub(crate) async fn delete_user_data(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<()> {
    diesel::update(call_sessions::table.filter(call_sessions::initiator_id.eq(user_id)))
        .set(call_sessions::initiator_id.eq(DELETED_USER_ID))
        .execute(conn)
        .await?;
    Ok(())
}

/// Removes the user's peers from the in-memory SFU rooms and keeps them out, after their call memberships
/// were revoked.
pub(crate) async fn disconnect_user_from_sfu_rooms(
    state: &AppState,
    room_ids: &[String],
    user_id: Uuid,
) {
    for room_id in room_ids.iter().collect::<HashSet<_>>() {
        if let Err(error) = state.room_repo.deny_room_user(room_id, user_id).await {
            tracing::error!(%error, %room_id, %user_id, "Failed to deny SFU room user");
            continue;
        }
        let Some(room_lock) = state.room_repo.get_room(room_id).await else {
            continue;
        };
        let mut room = room_lock.write().await;
        let participant_ids = room
            .participants
            .iter()
            .filter(|(_, participant)| participant.participant.user_id == Some(user_id))
            .map(|(participant_id, _)| participant_id.clone())
            .collect::<Vec<_>>();
        for participant_id in participant_ids {
            room.remove_participant(&participant_id).await;
        }
    }
}

/// Revokes the in-memory SFU rooms and removes every peer, after [`revoke_sfu_rooms`] recorded them.
pub(crate) async fn revoke_and_close_sfu_rooms(state: &AppState, room_ids: &[String]) {
    for room_id in room_ids.iter().collect::<HashSet<_>>() {
        let room_lock = match state.room_repo.revoke_room(room_id).await {
            Ok(room_lock) => room_lock,
            Err(error) => {
                tracing::error!(%error, %room_id, "Failed to revoke in-memory SFU room");
                continue;
            }
        };
        let Some(room_lock) = room_lock else {
            continue;
        };

        let mut room = room_lock.write().await;
        let participant_ids = room.participants.keys().cloned().collect::<Vec<_>>();
        for participant_id in participant_ids {
            room.remove_participant(&participant_id).await;
        }
        drop(room);

        metrics::counter!("sfu_rooms_deleted_total").increment(1);
        metrics::gauge!("sfu_active_rooms").decrement(1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CALL_ROOM_ENDED_SQL, LiveCallRow, SFU_ROOM_AUTHORIZATION_SQL, SfuRoomAuthorization,
        classify_sfu_room_authorization, collect_live_calls,
    };
    use uuid::Uuid;

    #[test]
    fn live_calls_list_each_connected_member_once_and_never_a_guest() {
        let group = Uuid::new_v4();
        let direct = Uuid::new_v4();
        let group_call = Uuid::new_v4();
        let direct_call = Uuid::new_v4();
        let ada = Uuid::new_v4();
        let bob = Uuid::new_v4();
        let rows = vec![
            LiveCallRow {
                conversation_id: group,
                call_session_id: group_call,
                user_id: Some(ada),
            },
            LiveCallRow {
                conversation_id: group,
                call_session_id: group_call,
                user_id: Some(bob),
            },
            // Two devices of one person, and a guest without an account.
            LiveCallRow {
                conversation_id: group,
                call_session_id: group_call,
                user_id: Some(ada),
            },
            LiveCallRow {
                conversation_id: group,
                call_session_id: group_call,
                user_id: None,
            },
            // A call nobody has entered yet is still live, with nobody in it.
            LiveCallRow {
                conversation_id: direct,
                call_session_id: direct_call,
                user_id: None,
            },
        ];

        let live = collect_live_calls(rows);

        let group_live = &live[&group];
        assert_eq!(group_live.id, group_call);
        assert_eq!(group_live.member_ids, vec![ada, bob]);
        let direct_live = &live[&direct];
        assert_eq!(direct_live.id, direct_call);
        assert!(direct_live.member_ids.is_empty());
    }

    #[test]
    fn a_call_ends_only_after_its_room_had_a_meeting_and_none_is_live() {
        let sql = CALL_ROOM_ENDED_SQL.replace("{room}", "s.sfu_room_id");
        assert!(sql.contains("EXISTS (SELECT 1 FROM meeting_sessions AS ended_room"));
        assert!(sql.contains("NOT EXISTS (SELECT 1 FROM meeting_sessions AS live_room"));
        assert!(sql.contains("live_room.ended_at IS NULL"));
        assert_eq!(sql.matches("s.sfu_room_id").count(), 2);
    }

    #[test]
    fn a_call_room_admits_only_accepted_members_still_in_the_conversation() {
        let sql = SFU_ROOM_AUTHORIZATION_SQL;
        // A guest never has a call membership.
        assert!(sql.contains("CASE WHEN $2::uuid IS NULL THEN FALSE"));
        assert!(sql.contains("member.user_id = $2"));
        assert!(sql.contains("member.status = 'accepted'"));
        assert!(sql.contains("session.status = 'active'"));
        // Someone who left the conversation after answering is no longer let in.
        assert!(sql.contains("conversation.direct_user_low_id"));
        assert!(sql.contains("conversation.direct_user_high_id"));
        assert!(sql.contains("current_member.user_id = $2"));
    }

    #[test]
    fn classifies_legacy_and_call_session_room_admission() {
        let user_id = Uuid::new_v4();

        assert_eq!(
            classify_sfu_room_authorization(false, false, None, false),
            SfuRoomAuthorization::Legacy
        );
        assert_eq!(
            classify_sfu_room_authorization(false, true, None, false),
            SfuRoomAuthorization::Denied
        );
        assert_eq!(
            classify_sfu_room_authorization(false, true, Some(user_id), false),
            SfuRoomAuthorization::Denied
        );
        assert_eq!(
            classify_sfu_room_authorization(false, true, Some(user_id), true),
            SfuRoomAuthorization::Authorized
        );
    }

    #[test]
    fn revoked_room_is_denied_before_legacy_classification() {
        assert_eq!(
            classify_sfu_room_authorization(true, false, Some(Uuid::new_v4()), false),
            SfuRoomAuthorization::Denied
        );
        assert_eq!(
            classify_sfu_room_authorization(true, true, Some(Uuid::new_v4()), true),
            SfuRoomAuthorization::Denied
        );
    }
}
