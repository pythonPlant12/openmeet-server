use std::collections::HashMap;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use chrono::{DateTime, Duration, Utc};
use diesel::{
    prelude::*,
    result::Error as DieselError,
    sql_types::{Bool, Uuid as SqlUuid},
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::{
    models::{CallSession, CallSessionMember, NewCallSession, NewCallSessionMember},
    serializers::{
        CallSessionJoinResponse, CallSessionResponse, CallSessionStartResponse,
        IncomingCallSessionResponse, RespondToCallSessionRequest,
    },
    services::CALL_ROOM_ENDED_SQL,
};
use crate::{
    AppState,
    auth::CurrentUser,
    common::{ApiError, ApiResult},
    schema::{call_session_members, call_sessions, conversation_members, conversations, users},
    social::{
        conversations::{
            models::Conversation,
            services::{ConversationKind, group_avatar_url},
        },
        events::services::{AlertCallKind, SocialAlert, SocialResource},
        users::services::user_avatar_url,
    },
};

const CALL_SESSION_TTL: Duration = Duration::hours(1);

/// SQL condition, with `{room}` standing for the call's SFU room ID and `{user}` for a user, that holds
/// while anyone other than that user (a member or a guest) is in the call's live meeting.
const CALL_ROOM_HAS_OTHERS_SQL: &str = "EXISTS (SELECT 1 FROM meeting_participants AS present \
     JOIN meeting_sessions AS present_room ON present_room.id = present.meeting_session_id \
     WHERE present_room.sfu_room_id = {room} AND present_room.ended_at IS NULL \
     AND present.left_at IS NULL AND (present.user_id IS NULL OR present.user_id <> {user}))";

fn call_room_ended() -> diesel::expression::SqlLiteral<Bool> {
    diesel::dsl::sql::<Bool>(&CALL_ROOM_ENDED_SQL.replace("{room}", "call_sessions.sfu_room_id"))
}

/// What starting a call on a conversation does: create a new session, or join the live one. A live call
/// is joined by any member, whatever they answered to its ring, and nobody is rung again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallSessionStart {
    Created,
    Joined(JoinedMemberChange),
}

/// How the caller's member row changes when they join a live call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinedMemberChange {
    /// No row yet: the caller was added to the group after the call began.
    Insert,
    /// A pending or declined row becomes accepted.
    Accept,
    /// Already accepted: the caller is coming back to the call.
    Unchanged,
}

fn classify_call_session_start(
    has_live_session: bool,
    member_status: Option<&str>,
) -> CallSessionStart {
    if !has_live_session {
        return CallSessionStart::Created;
    }
    CallSessionStart::Joined(match member_status {
        None => JoinedMemberChange::Insert,
        Some("accepted") => JoinedMemberChange::Unchanged,
        Some(_) => JoinedMemberChange::Accept,
    })
}

// POST /social/conversations/{id}/call-sessions
pub(super) async fn start_call_session(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(conversation_id): Path<Uuid>,
) -> ApiResult<Json<CallSessionStartResponse>> {
    let user_id = user.id();
    let now = Utc::now();
    let mut conn = state.pool.get().await?;
    let (session, recipients, conversation_title, joined) = conn
        .transaction(
            async move |conn| -> ApiResult<(CallSession, Vec<Uuid>, Option<String>, bool)> {
                let conversation = load_conversation_for_update(conn, conversation_id).await?;
                let participant_ids = snapshot_participants(conn, &conversation, user_id).await?;

                expire_call_sessions(conn, now).await?;
                // A call whose meeting has ended no longer blocks a new one.
                diesel::update(
                    call_sessions::table
                        .filter(call_sessions::conversation_id.eq(conversation_id))
                        .filter(call_sessions::status.eq("active"))
                        .filter(call_room_ended()),
                )
                .set(call_sessions::status.eq("expired"))
                .execute(conn)
                .await?;
                let live_session: Option<CallSession> = call_sessions::table
                    .filter(call_sessions::conversation_id.eq(conversation_id))
                    .filter(call_sessions::status.eq("active"))
                    .for_update()
                    .select(CallSession::as_select())
                    .first(conn)
                    .await
                    .optional()?;
                let member_status = match &live_session {
                    Some(live) => call_session_members::table
                        .filter(call_session_members::call_session_id.eq(live.id))
                        .filter(call_session_members::user_id.eq(user_id))
                        .select(call_session_members::status)
                        .first::<String>(conn)
                        .await
                        .optional()?,
                    None => None,
                };
                // The live call is joined silently: the caller becomes accepted and nobody is rung again.
                if let Some(live) = live_session {
                    match classify_call_session_start(true, member_status.as_deref()) {
                        CallSessionStart::Joined(JoinedMemberChange::Insert) => {
                            diesel::insert_into(call_session_members::table)
                                .values(NewCallSessionMember {
                                    call_session_id: live.id,
                                    user_id,
                                    status: "accepted".to_string(),
                                    responded_at: Some(now),
                                })
                                .execute(conn)
                                .await?;
                        }
                        CallSessionStart::Joined(JoinedMemberChange::Accept) => {
                            diesel::update(
                                call_session_members::table
                                    .filter(call_session_members::call_session_id.eq(live.id))
                                    .filter(call_session_members::user_id.eq(user_id)),
                            )
                            .set((
                                call_session_members::status.eq("accepted"),
                                call_session_members::responded_at.eq(Some(now)),
                            ))
                            .execute(conn)
                            .await?;
                        }
                        CallSessionStart::Joined(JoinedMemberChange::Unchanged)
                        | CallSessionStart::Created => {}
                    }
                    let recipients = call_session_member_ids(conn, live.id).await?;
                    return Ok((live, recipients, conversation.title, true));
                }

                let session: CallSession = diesel::insert_into(call_sessions::table)
                    .values(NewCallSession {
                        conversation_id,
                        initiator_id: user_id,
                        sfu_room_id: Uuid::new_v4().to_string(),
                        expires_at: now + CALL_SESSION_TTL,
                    })
                    .returning(CallSession::as_returning())
                    .get_result(conn)
                    .await?;
                let members = participant_ids
                    .iter()
                    .copied()
                    .map(|participant_id| NewCallSessionMember {
                        call_session_id: session.id,
                        user_id: participant_id,
                        status: if participant_id == user_id {
                            "accepted".to_string()
                        } else {
                            "pending".to_string()
                        },
                        responded_at: (participant_id == user_id).then_some(now),
                    })
                    .collect::<Vec<_>>();
                diesel::insert_into(call_session_members::table)
                    .values(&members)
                    .execute(conn)
                    .await?;

                Ok((session, participant_ids, conversation.title, false))
            },
        )
        .await?;

    // Joining tells members the call changed (the ring for the joiner stops) but rings nobody.
    state
        .social_events
        .publish(recipients.iter().copied(), SocialResource::Calls);
    if joined {
        return Ok(Json(CallSessionStartResponse {
            id: session.id,
            room_id: session.sfu_room_id,
            expires_at: session.expires_at,
            joined: true,
        }));
    }
    alert_incoming_call(
        &state,
        &mut conn,
        user_id,
        recipients
            .into_iter()
            .filter(|recipient| *recipient != user_id),
        IncomingCallAlert {
            call_id: session.id,
            call_kind: AlertCallKind::Session,
            conversation_id: Some(conversation_id),
            conversation_title,
            expires_at: session.expires_at,
        },
    )
    .await;

    Ok(Json(CallSessionStartResponse {
        id: session.id,
        room_id: session.sfu_room_id,
        expires_at: session.expires_at,
        joined: false,
    }))
}

struct IncomingCallAlert {
    call_id: Uuid,
    call_kind: AlertCallKind,
    conversation_id: Option<Uuid>,
    conversation_title: Option<String>,
    expires_at: DateTime<Utc>,
}

/// Rings the callees' devices. Runs after the call is saved, so a failure here only logs.
async fn alert_incoming_call(
    state: &AppState,
    conn: &mut AsyncPgConnection,
    caller_id: Uuid,
    callees: impl IntoIterator<Item = Uuid>,
    call: IncomingCallAlert,
) {
    let (caller_name, caller_avatar_key) = match users::table
        .find(caller_id)
        .select((users::name, users::avatar_key))
        .first::<(String, Option<String>)>(conn)
        .await
    {
        Ok(caller) => caller,
        Err(error) => {
            tracing::warn!(%error, call_id = %call.call_id, "Failed to load caller for call alert");
            return;
        }
    };
    let avatar_url = match call.conversation_id {
        Some(conversation_id) => conversations::table
            .find(conversation_id)
            .first::<Conversation>(conn)
            .await
            .inspect_err(|error| {
                tracing::warn!(%error, call_id = %call.call_id, "Failed to load group for call alert");
            })
            .ok()
            .and_then(|conversation| {
                if ConversationKind::of(&conversation) == Some(ConversationKind::Group) {
                    group_avatar_url(&conversation)
                } else {
                    caller_avatar_key
                        .as_deref()
                        .map(|key| user_avatar_url(caller_id, key))
                }
            }),
        None => caller_avatar_key.map(|key| user_avatar_url(caller_id, &key)),
    };
    state
        .social_events
        .alert(
            conn,
            callees,
            SocialAlert::IncomingCall {
                call_id: call.call_id,
                call_kind: call.call_kind,
                caller_name,
                conversation_id: call.conversation_id,
                conversation_title: call.conversation_title,
                avatar_url,
                expires_at: call.expires_at,
            },
        )
        .await;
}

// GET /social/call-sessions/incoming
pub(super) async fn list_incoming_call_sessions(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<Json<Vec<IncomingCallSessionResponse>>> {
    let user_id = user.id();
    let now = Utc::now();
    let mut conn = state.pool.get().await?;
    expire_call_sessions(&mut conn, now).await?;

    let sessions: Vec<CallSession> = call_session_members::table
        .inner_join(call_sessions::table)
        .filter(call_session_members::user_id.eq(user_id))
        .filter(call_session_members::status.eq("pending"))
        .filter(call_sessions::status.eq("active"))
        .filter(call_sessions::expires_at.gt(now))
        // Everyone left, so the call stops ringing and counts as missed.
        .filter(diesel::dsl::not(call_room_ended()))
        .order(call_sessions::created_at.desc())
        .select(CallSession::as_select())
        .load(&mut conn)
        .await?;

    let initiator_ids: Vec<Uuid> = sessions
        .iter()
        .map(|session| session.initiator_id)
        .collect();
    let initiator_names: HashMap<Uuid, String> = users::table
        .filter(users::id.eq_any(&initiator_ids))
        .select((users::id, users::name))
        .load::<(Uuid, String)>(&mut conn)
        .await?
        .into_iter()
        .collect();
    let conversation_ids: Vec<Uuid> = sessions
        .iter()
        .map(|session| session.conversation_id)
        .collect();
    let group_titles: HashMap<Uuid, String> = conversations::table
        .filter(conversations::id.eq_any(&conversation_ids))
        .filter(conversations::kind.eq("group"))
        .select((conversations::id, conversations::title))
        .load::<(Uuid, Option<String>)>(&mut conn)
        .await?
        .into_iter()
        .filter_map(|(id, title)| title.map(|title| (id, title)))
        .collect();

    Ok(Json(
        sessions
            .into_iter()
            .map(|session| IncomingCallSessionResponse {
                id: session.id,
                conversation_id: session.conversation_id,
                initiator_id: session.initiator_id,
                initiator_name: initiator_names
                    .get(&session.initiator_id)
                    .cloned()
                    .unwrap_or_default(),
                conversation_title: group_titles.get(&session.conversation_id).cloned(),
                expires_at: session.expires_at,
                created_at: session.created_at,
            })
            .collect(),
    ))
}

// GET /social/call-sessions/{id}
pub(super) async fn get_call_session(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(call_session_id): Path<Uuid>,
) -> ApiResult<Json<CallSessionJoinResponse>> {
    let user_id = user.id();
    let now = Utc::now();
    let mut conn = state.pool.get().await?;
    expire_call_sessions(&mut conn, now).await?;

    // Only an accepted member gets the room: the call's link lets nobody else in.
    let room_id = call_session_members::table
        .inner_join(call_sessions::table)
        .filter(call_session_members::call_session_id.eq(call_session_id))
        .filter(call_session_members::user_id.eq(user_id))
        .filter(call_session_members::status.eq("accepted"))
        .filter(call_sessions::status.eq("active"))
        .filter(call_sessions::expires_at.gt(now))
        .select(call_sessions::sfu_room_id)
        .first::<String>(&mut conn)
        .await
        .map_err(call_session_not_available)?;

    Ok(Json(CallSessionJoinResponse { room_id }))
}

/// The caller leaves a call. When nobody else is in it, it stops ringing for everyone and counts as
/// missed for those who never answered; this covers a caller who quits before joining the meeting,
/// which never starts the meeting whose end would stop the call. A call someone is still in keeps
/// ringing and ends when its last person leaves (the meeting history recorder's `record_leave`). Anyone
/// else's request, or a request for a call that already ended, changes nothing.
// POST /social/call-sessions/{id}/cancel
pub(super) async fn cancel_call_session(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(call_session_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let room_has_others = CALL_ROOM_HAS_OTHERS_SQL.replace("{room}", "call_sessions.sfu_room_id");
    let (before_user, after_user) = room_has_others
        .split_once("{user}")
        .expect("the condition names the user");
    let cancelled = diesel::update(
        call_sessions::table
            .filter(call_sessions::id.eq(call_session_id))
            .filter(call_sessions::initiator_id.eq(user_id))
            .filter(call_sessions::status.eq("active"))
            .filter(diesel::dsl::not(
                diesel::dsl::sql::<Bool>(before_user)
                    .bind::<SqlUuid, _>(user_id)
                    .sql(after_user),
            )),
    )
    .set(call_sessions::status.eq("expired"))
    .returning(call_sessions::id)
    .get_result::<Uuid>(&mut conn)
    .await
    .optional()?;

    if cancelled.is_some() {
        let recipients = call_session_member_ids(&mut conn, call_session_id).await?;
        state
            .social_events
            .publish(recipients, SocialResource::Calls);
    }
    Ok(StatusCode::NO_CONTENT)
}

// POST /social/call-sessions/{id}/respond
pub(super) async fn respond_to_call_session(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(call_session_id): Path<Uuid>,
    Json(request): Json<RespondToCallSessionRequest>,
) -> ApiResult<Json<CallSessionResponse>> {
    let user_id = user.id();
    let now = Utc::now();
    let mut conn = state.pool.get().await?;
    let (room_id, recipients) = conn
        .transaction(
            async move |conn| -> ApiResult<(Option<String>, Vec<Uuid>)> {
                expire_call_sessions(conn, now).await?;
                let session: CallSession = call_sessions::table
                    .find(call_session_id)
                    .filter(call_sessions::status.eq("active"))
                    .filter(call_sessions::expires_at.gt(now))
                    .for_update()
                    .select(CallSession::as_select())
                    .first(conn)
                    .await
                    .map_err(call_session_not_available)?;
                let member: CallSessionMember = call_session_members::table
                    .filter(call_session_members::call_session_id.eq(call_session_id))
                    .filter(call_session_members::user_id.eq(user_id))
                    .filter(call_session_members::status.eq("pending"))
                    .for_update()
                    .select(CallSessionMember::as_select())
                    .first(conn)
                    .await
                    .map_err(call_session_not_available)?;
                let recipients = call_session_member_ids(conn, call_session_id).await?;
                let status = if request.accept {
                    "accepted"
                } else {
                    "declined"
                };
                diesel::update(
                    call_session_members::table
                        .filter(call_session_members::call_session_id.eq(member.call_session_id))
                        .filter(call_session_members::user_id.eq(member.user_id)),
                )
                .set((
                    call_session_members::status.eq(status),
                    call_session_members::responded_at.eq(Some(now)),
                ))
                .execute(conn)
                .await?;

                if request.accept {
                    Ok((Some(session.sfu_room_id), recipients))
                } else {
                    Ok((None, recipients))
                }
            },
        )
        .await?;

    state
        .social_events
        .publish(recipients, SocialResource::Calls);

    Ok(Json(call_session_response(request.accept, room_id)))
}

fn call_session_not_available(error: DieselError) -> ApiError {
    match error {
        DieselError::NotFound => ApiError::not_found("Call session is not available"),
        error => error.into(),
    }
}

async fn call_session_member_ids(
    conn: &mut AsyncPgConnection,
    call_session_id: Uuid,
) -> QueryResult<Vec<Uuid>> {
    call_session_members::table
        .filter(call_session_members::call_session_id.eq(call_session_id))
        .select(call_session_members::user_id)
        .load(conn)
        .await
}

async fn load_conversation_for_update(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
) -> ApiResult<Conversation> {
    conversations::table
        .find(conversation_id)
        .for_update()
        .select(Conversation::as_select())
        .first(conn)
        .await
        .map_err(ApiError::when_not_found("Conversation not found"))
}

/// The people a new call on the conversation rings, including the caller. Fails with 403 when the caller
/// is not in the conversation.
async fn snapshot_participants(
    conn: &mut AsyncPgConnection,
    conversation: &Conversation,
    caller_id: Uuid,
) -> ApiResult<Vec<Uuid>> {
    match ConversationKind::of(conversation) {
        Some(ConversationKind::Direct) => match (
            conversation.direct_user_low_id,
            conversation.direct_user_high_id,
        ) {
            (Some(low_id), Some(high_id)) if is_direct_participant(low_id, high_id, caller_id) => {
                Ok(vec![low_id, high_id])
            }
            _ => Err(ApiError::forbidden("Conversation access denied")),
        },
        Some(ConversationKind::Group) => {
            let member_ids = conversation_members::table
                .filter(conversation_members::conversation_id.eq(conversation.id))
                .select(conversation_members::user_id)
                .load(conn)
                .await?;
            if member_ids.contains(&caller_id) {
                Ok(member_ids)
            } else {
                Err(ApiError::forbidden("Conversation access denied"))
            }
        }
        // A meeting already has its room, so its chat starts no call.
        Some(ConversationKind::Meeting) => {
            Err(ApiError::bad_request("A meeting chat cannot start a call"))
        }
        None => Err(ApiError::internal("invalid conversation kind")),
    }
}

async fn expire_call_sessions(conn: &mut AsyncPgConnection, now: DateTime<Utc>) -> QueryResult<()> {
    diesel::update(
        call_sessions::table
            .filter(call_sessions::status.eq("active"))
            .filter(call_sessions::expires_at.le(now)),
    )
    .set(call_sessions::status.eq("expired"))
    .execute(conn)
    .await?;
    Ok(())
}

fn call_session_response(accepted: bool, room_id: Option<String>) -> CallSessionResponse {
    CallSessionResponse {
        accepted,
        room_id: accepted.then_some(room_id).flatten(),
    }
}

fn is_direct_participant(low_id: Uuid, high_id: Uuid, user_id: Uuid) -> bool {
    user_id == low_id || user_id == high_id
}

#[cfg(test)]
mod tests {
    use super::{
        CALL_ROOM_HAS_OTHERS_SQL, CALL_SESSION_TTL, CallSessionStart, JoinedMemberChange,
        call_session_response, classify_call_session_start, is_direct_participant,
    };
    use uuid::Uuid;

    #[test]
    fn starting_a_call_without_a_live_one_creates_it() {
        assert_eq!(
            classify_call_session_start(false, None),
            CallSessionStart::Created
        );
        // A stale member row from an earlier call never matters once no session is active.
        assert_eq!(
            classify_call_session_start(false, Some("declined")),
            CallSessionStart::Created
        );
    }

    #[test]
    fn starting_a_call_with_a_live_one_joins_it_whatever_the_ring_status() {
        assert_eq!(
            classify_call_session_start(true, Some("pending")),
            CallSessionStart::Joined(JoinedMemberChange::Accept)
        );
        assert_eq!(
            classify_call_session_start(true, Some("declined")),
            CallSessionStart::Joined(JoinedMemberChange::Accept)
        );
        assert_eq!(
            classify_call_session_start(true, Some("accepted")),
            CallSessionStart::Joined(JoinedMemberChange::Unchanged)
        );
        // A member added to the group after the call began has no row yet.
        assert_eq!(
            classify_call_session_start(true, None),
            CallSessionStart::Joined(JoinedMemberChange::Insert)
        );
    }

    #[test]
    fn a_caller_cancels_only_while_nobody_else_is_in_the_live_meeting() {
        let sql = CALL_ROOM_HAS_OTHERS_SQL
            .replace("{room}", "call_sessions.sfu_room_id")
            .replace("{user}", "'caller'");
        assert!(sql.contains("present_room.sfu_room_id = call_sessions.sfu_room_id"));
        assert!(sql.contains("present_room.ended_at IS NULL"));
        assert!(sql.contains("present.left_at IS NULL"));
        // Guests have no user ID and still count as someone in the call.
        assert!(sql.contains("present.user_id IS NULL OR present.user_id <> 'caller'"));
    }

    #[test]
    fn call_sessions_have_a_bounded_lifetime() {
        assert_eq!(CALL_SESSION_TTL, chrono::Duration::hours(1));
        assert!(CALL_SESSION_TTL > chrono::Duration::zero());
    }

    #[test]
    fn declined_call_response_never_serializes_a_room_id() {
        let response = call_session_response(false, Some("opaque-room".to_string()));

        assert_eq!(
            serde_json::to_value(response).unwrap(),
            serde_json::json!({ "accepted": false })
        );
    }

    #[test]
    fn accepted_call_response_contains_its_room_id() {
        let response = call_session_response(true, Some("opaque-room".to_string()));

        assert_eq!(
            serde_json::to_value(response).unwrap(),
            serde_json::json!({ "accepted": true, "roomId": "opaque-room" })
        );
    }

    #[test]
    fn authorizes_only_users_in_the_direct_conversation_pair() {
        let low_id = Uuid::new_v4();
        let high_id = Uuid::new_v4();

        assert!(is_direct_participant(low_id, high_id, low_id));
        assert!(is_direct_participant(low_id, high_id, high_id));
        assert!(!is_direct_participant(low_id, high_id, Uuid::new_v4()));
    }
}
