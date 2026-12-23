use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::Utc;
use diesel::{
    prelude::*,
    sql_query,
    sql_types::{BigInt, Nullable, Text, Uuid as SqlUuid},
};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde_json::json;
use uuid::Uuid;

use super::{
    models::{InvitationCandidateRow, MeetingRoom},
    serializers::{
        CandidatesQuery, InvitationCandidate, InviteRequest, MeetingRoomAccessResponse,
        MeetingRoomSettingsRequest, PasswordRequest,
    },
    services::{
        LiveRoom, MeetingRoomAdmission, admission_for, admit_to_meeting_room,
        authorize_meeting_chat, authorize_meeting_chat_guest, find_room, is_eligible,
        is_valid_room_id, meeting_chat_creator, notify_meeting_chat_guests,
    },
};
use crate::{
    AppState,
    auth::{
        ChatActor, CurrentUser,
        models::DELETED_USER_ID,
        permissions::services::{Permission, require_permission},
    },
    common::{ApiError, ApiResult},
    schema::{
        call_sessions, meeting_participants, meeting_room_invitations, meeting_rooms,
        meeting_sessions, users,
    },
    social::{
        conversations::services::{
            ConversationAccess, ConversationResponse, guest_conversation, meeting_chat,
            user_conversation,
        },
        events::services::SocialResource,
        groups::services::{GroupAccessPolicy, hash_group_password},
        notifications::services::create_notification,
        users::services::{
            user_avatar_url, user_not_found, user_search_pattern, validated_user_search_query,
        },
    },
};

const MAX_CANDIDATES: i64 = 20;

// POST /social/meeting-rooms
pub(super) async fn create_meeting_room(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(request): Json<MeetingRoomSettingsRequest>,
) -> ApiResult<Json<MeetingRoomAccessResponse>> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    require_permission(&mut conn, user_id, Permission::MeetingsCreate).await?;
    let password_hash = validated_password_hash(request.access_policy, request.password).await?;
    let room_id = Uuid::new_v4().to_string();
    diesel::insert_into(meeting_rooms::table)
        .values((
            meeting_rooms::room_id.eq(&room_id),
            meeting_rooms::owner_id.eq(user_id),
            meeting_rooms::access_policy.eq(request.access_policy.as_db_value()),
            meeting_rooms::password_hash.eq(password_hash),
        ))
        .execute(&mut conn)
        .await?;
    access_response(&mut conn, &room_id, Some(user_id))
        .await
        .map(Json)
}

// POST /social/meeting-rooms/{room_id}/chat
/// The meeting chat of the room, for people in the room (signed-in or guests) and, read-only, for signed-in
/// people who joined it before (meeting history). Only a signed-in person in the live room creates it on first
/// use; anyone else gets 404 while the room has none. Its messages go through the conversation routes, which
/// check access. A guest may open only the meeting chat of the room they are in.
pub(super) async fn open_meeting_chat(
    State(state): State<AppState>,
    actor: ChatActor,
    Path(room_id): Path<String>,
) -> ApiResult<Json<ConversationResponse>> {
    validate_room_id(&room_id)?;
    if let ChatActor::Guest(guest) = &actor {
        authorize_meeting_chat_guest(&room_id, guest)?;
    }
    let live = LiveRoom::read(&state.room_repo, &room_id).await;
    let mut conn = state.pool.get().await?;
    // Authorized before anything about the room is revealed, such as whether it is a call's.
    if let ChatActor::User(user) = &actor {
        authorize_meeting_chat(
            &mut conn,
            &live,
            &room_id,
            user.id(),
            ConversationAccess::Read,
        )
        .await?;
    }
    let is_call_room = diesel::select(diesel::dsl::exists(
        call_sessions::table.filter(call_sessions::sfu_room_id.eq(&room_id)),
    ))
    .get_result::<bool>(&mut conn)
    .await?;
    if is_call_room {
        return Err(ApiError::not_found(
            "A call uses the chat of its conversation",
        ));
    }
    let opener = actor.user_id();
    let creator = meeting_chat_creator(
        opener,
        opener.is_some_and(|user_id| live.has_user(&room_id, user_id)),
    );
    let (chat, created) = meeting_chat(&mut conn, &room_id, creator)
        .await?
        .ok_or_else(|| ApiError::not_found("This meeting has no chat yet"))?;
    if created {
        // Guests already in the room open it now.
        notify_meeting_chat_guests(&state.room_repo, &room_id, chat.id);
    }
    match &actor {
        ChatActor::User(user) => Ok(Json(
            user_conversation(&mut conn, &live, chat.id, user.id()).await?,
        )),
        ChatActor::Guest(guest) => Ok(Json(guest_conversation(&mut conn, chat.id, guest).await?)),
    }
}

// GET /social/meeting-rooms/{room_id}
/// Access check before joining. It works without a session, so guests learn whether they need a password.
pub(super) async fn get_meeting_room(
    State(state): State<AppState>,
    user: Option<CurrentUser>,
    Path(room_id): Path<String>,
) -> ApiResult<Json<MeetingRoomAccessResponse>> {
    let user_id = user.map(|user| user.id());
    validate_room_id(&room_id)?;
    let mut conn = state.pool.get().await?;
    access_response(&mut conn, &room_id, user_id)
        .await
        .map(Json)
}

// POST /social/meeting-rooms/{room_id}/password
pub(super) async fn check_meeting_room_password(
    State(state): State<AppState>,
    user: Option<CurrentUser>,
    Path(room_id): Path<String>,
    Json(request): Json<PasswordRequest>,
) -> ApiResult<StatusCode> {
    let user_id = user.map(|user| user.id());
    validate_room_id(&room_id)?;
    match admit_to_meeting_room(&state.pool, &room_id, user_id, Some(&request.password))
        .await
        .map_err(ApiError::internal)?
    {
        MeetingRoomAdmission::Allowed => Ok(StatusCode::NO_CONTENT),
        admission => Err(ApiError::forbidden(admission.message())),
    }
}

// PATCH /social/meeting-rooms/{room_id}
pub(super) async fn update_meeting_room(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(room_id): Path<String>,
    Json(request): Json<MeetingRoomSettingsRequest>,
) -> ApiResult<Json<MeetingRoomAccessResponse>> {
    let user_id = user.id();
    validate_room_id(&room_id)?;
    let mut conn = state.pool.get().await?;
    let room = find_room(&mut conn, &room_id)
        .await?
        .filter(|room| room.owner_id == user_id)
        .ok_or_else(|| ApiError::forbidden("Only the host can change meeting access"))?;

    // Keeping a password policy without a new password keeps the current password.
    let password_hash = if request.access_policy == GroupAccessPolicy::Password
        && room.policy() == GroupAccessPolicy::Password
        && request.password.is_none()
    {
        room.password_hash
    } else {
        validated_password_hash(request.access_policy, request.password).await?
    };
    diesel::update(meeting_rooms::table.find(&room_id))
        .set((
            meeting_rooms::access_policy.eq(request.access_policy.as_db_value()),
            meeting_rooms::password_hash.eq(password_hash),
            meeting_rooms::updated_at.eq(Utc::now()),
        ))
        .execute(&mut conn)
        .await?;
    access_response(&mut conn, &room_id, Some(user_id))
        .await
        .map(Json)
}

// GET /social/meeting-rooms/{room_id}/candidates
/// People the viewer can invite: their friends by default, or anyone matching the search, limited to who
/// the room's policy admits.
pub(super) async fn list_invitation_candidates(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(room_id): Path<String>,
    Query(query): Query<CandidatesQuery>,
) -> ApiResult<Json<Vec<InvitationCandidate>>> {
    let user_id = user.id();
    validate_room_id(&room_id)?;
    let mut conn = state.pool.get().await?;
    let room = find_room(&mut conn, &room_id).await?;
    ensure_can_invite(&mut conn, room.as_ref(), &room_id, user_id).await?;

    let search = query.query.trim();
    let pattern = if search.is_empty() {
        None
    } else {
        Some(user_search_pattern(validated_user_search_query(search)?))
    };
    let (policy, owner_id) = room
        .as_ref()
        .map_or((GroupAccessPolicy::Open, user_id), |room| {
            (room.policy(), room.owner_id)
        });

    // Without a search only the viewer's friends are listed; a search reaches everyone the policy allows.
    let rows: Vec<InvitationCandidateRow> = sql_query(
        "WITH viewer_friends AS (
             SELECT CASE WHEN requester_id = $1 THEN addressee_id ELSE requester_id END AS id
             FROM friendships
             WHERE status = 'accepted' AND (requester_id = $1 OR addressee_id = $1)
         ),
         owner_friends AS (
             SELECT CASE WHEN requester_id = $2 THEN addressee_id ELSE requester_id END AS id
             FROM friendships
             WHERE status = 'accepted' AND (requester_id = $2 OR addressee_id = $2)
         )
         SELECT candidate.id, candidate.name, candidate.nickname, candidate.avatar_key,
                candidate.id IN (SELECT id FROM viewer_friends) AS is_friend,
                EXISTS (
                    SELECT 1 FROM meeting_room_invitations AS invitation
                    WHERE invitation.room_id = $4 AND invitation.user_id = candidate.id
                ) AS invited
         FROM users AS candidate
         WHERE candidate.id <> $1
           AND candidate.id <> $2
           AND CASE WHEN $3::text IS NULL
               THEN candidate.id IN (SELECT id FROM viewer_friends)
               ELSE candidate.name ILIKE $3 OR candidate.nickname ILIKE $3 OR candidate.email ILIKE $3
           END
           AND CASE $5
               WHEN 'friends_only' THEN candidate.id IN (SELECT id FROM owner_friends)
               WHEN 'friends_of_friends' THEN candidate.id IN (SELECT id FROM owner_friends)
                   OR EXISTS (
                       SELECT 1 FROM friendships AS link
                       WHERE link.status = 'accepted'
                         AND ((link.requester_id = candidate.id AND link.addressee_id IN (SELECT id FROM owner_friends))
                           OR (link.addressee_id = candidate.id AND link.requester_id IN (SELECT id FROM owner_friends)))
                   )
               ELSE TRUE
           END
         ORDER BY is_friend DESC, candidate.name ASC
         LIMIT $6",
    )
    .bind::<SqlUuid, _>(user_id)
    .bind::<SqlUuid, _>(owner_id)
    .bind::<Nullable<Text>, _>(pattern)
    .bind::<Text, _>(&room_id)
    .bind::<Text, _>(policy.as_db_value())
    .bind::<BigInt, _>(MAX_CANDIDATES)
    .load(&mut conn)
    .await?;

    Ok(Json(
        rows.into_iter()
            .map(|row| InvitationCandidate {
                avatar_url: row
                    .avatar_key
                    .as_deref()
                    .map(|key| user_avatar_url(row.id, key)),
                id: row.id,
                name: row.name,
                nickname: row.nickname,
                is_friend: row.is_friend,
                invited: row.invited,
            })
            .collect(),
    ))
}

// POST /social/meeting-rooms/{room_id}/invitations
pub(super) async fn invite_to_meeting_room(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(room_id): Path<String>,
    Json(request): Json<InviteRequest>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    validate_room_id(&room_id)?;
    if request.user_id == user_id {
        return Err(ApiError::bad_request("You are already in this meeting"));
    }
    let mut conn = state.pool.get().await?;
    let room = find_room(&mut conn, &room_id).await?;
    ensure_can_invite(&mut conn, room.as_ref(), &room_id, user_id).await?;

    let invitee_exists = users::table
        .find(request.user_id)
        .filter(users::id.ne(DELETED_USER_ID))
        .select(users::id)
        .first::<Uuid>(&mut conn)
        .await
        .optional()?
        .is_some();
    if !invitee_exists {
        return Err(user_not_found());
    }
    if let Some(room) = &room {
        let policy = room.policy();
        if request.user_id != room.owner_id
            && !is_eligible(&mut conn, policy, room.owner_id, request.user_id).await?
        {
            return Err(ApiError::forbidden(
                "This person cannot join under the meeting's access settings",
            ));
        }
        diesel::insert_into(meeting_room_invitations::table)
            .values((
                meeting_room_invitations::room_id.eq(&room_id),
                meeting_room_invitations::user_id.eq(request.user_id),
                meeting_room_invitations::invited_by.eq(user_id),
            ))
            .on_conflict_do_nothing()
            .execute(&mut conn)
            .await?;
    }

    create_notification(
        &mut conn,
        request.user_id,
        user_id,
        "meetingInvitation",
        json!({ "roomId": room_id }),
    )
    .await?;
    state
        .social_events
        .publish([request.user_id], SocialResource::Notifications);
    Ok(StatusCode::NO_CONTENT)
}

/// Inviting needs a session and either ownership or being in the live meeting right now.
async fn ensure_can_invite(
    conn: &mut AsyncPgConnection,
    room: Option<&MeetingRoom>,
    room_id: &str,
    user_id: Uuid,
) -> ApiResult<()> {
    if room.is_some_and(|room| room.owner_id == user_id) {
        return Ok(());
    }
    let in_meeting = meeting_participants::table
        .inner_join(meeting_sessions::table)
        .filter(meeting_sessions::sfu_room_id.eq(room_id))
        .filter(meeting_sessions::ended_at.is_null())
        .filter(meeting_participants::left_at.is_null())
        .filter(meeting_participants::user_id.eq(user_id))
        .select(meeting_participants::id)
        .first::<Uuid>(conn)
        .await
        .optional()?
        .is_some();
    if in_meeting {
        Ok(())
    } else {
        Err(ApiError::forbidden("Join the meeting to invite people"))
    }
}

async fn access_response(
    conn: &mut AsyncPgConnection,
    room_id: &str,
    user_id: Option<Uuid>,
) -> ApiResult<MeetingRoomAccessResponse> {
    let Some(room) = find_room(conn, room_id).await? else {
        return Ok(MeetingRoomAccessResponse {
            room_id: room_id.to_string(),
            managed: false,
            access_policy: GroupAccessPolicy::Open,
            is_owner: false,
            can_join: true,
            requires_password: false,
            owner_name: None,
            denied_reason: None,
        });
    };
    let admission = admission_for(conn, &room, user_id).await?;
    let owner_name = if user_id.is_some() {
        users::table
            .find(room.owner_id)
            .select(users::name)
            .first::<String>(conn)
            .await
            .optional()?
    } else {
        None
    };
    Ok(MeetingRoomAccessResponse {
        room_id: room.room_id.clone(),
        managed: true,
        access_policy: room.policy(),
        is_owner: user_id == Some(room.owner_id),
        can_join: admission == MeetingRoomAdmission::Allowed,
        requires_password: admission == MeetingRoomAdmission::PasswordRequired,
        owner_name,
        denied_reason: matches!(admission, MeetingRoomAdmission::Denied(_))
            .then(|| admission.message().to_string()),
    })
}

async fn validated_password_hash(
    policy: GroupAccessPolicy,
    password: Option<String>,
) -> ApiResult<Option<String>> {
    match (policy, password) {
        (GroupAccessPolicy::Password, Some(password)) if (4..=256).contains(&password.len()) => {
            Ok(hash_group_password(Some(password)).await?)
        }
        (GroupAccessPolicy::Password, _) => Err(ApiError::bad_request(
            "Meeting passwords must contain 4 to 256 characters",
        )),
        (_, None) => Ok(None),
        _ => Err(ApiError::bad_request(
            "Only password meetings may include a password",
        )),
    }
}

fn validate_room_id(room_id: &str) -> ApiResult<()> {
    if is_valid_room_id(room_id) {
        Ok(())
    } else {
        Err(ApiError::bad_request("Invalid room ID"))
    }
}
