use axum::{
    Json,
    extract::{Multipart, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::{
    models::UserDiscovery,
    serializers::{
        FriendshipStatus, ProfileRelationship, SearchUsersQuery, UpdateSelfProfileRequest,
        UserDiscoveryResponse, UserProfile,
    },
    services::{
        AvatarQuery, USER_NOT_FOUND, UserStatus, avatar_response, delete_avatar,
        parse_avatar_upload, replace_avatar, user_avatar_url, user_not_found, user_search_pattern,
        validated_user_search_query,
    },
};
use crate::{
    AppState,
    auth::{
        CurrentUser,
        models::{DELETED_USER_ID, User},
        services::normalize_nickname,
    },
    common::{ApiError, ApiResult},
    schema::{friendships, user_presence, users},
    social::{
        events::services::SocialResource,
        friends,
        presence::services::{Relationship, visible_presence},
    },
};

// GET /social/users
pub(super) async fn search_users(
    State(state): State<AppState>,
    user: CurrentUser,
    Query(query): Query<SearchUsersQuery>,
) -> ApiResult<Json<Vec<UserDiscoveryResponse>>> {
    let query = validated_user_search_query(&query.query)?;
    let pattern = user_search_pattern(query);
    let mut conn = state.pool.get().await?;

    let users: Vec<UserDiscovery> = users::table
        .filter(users::id.ne_all([user.id(), DELETED_USER_ID]))
        .filter(
            users::name
                .ilike(&pattern)
                .or(users::nickname.ilike(&pattern))
                .or(users::email.ilike(&pattern)),
        )
        .order((users::name.asc(), users::nickname.asc()))
        .limit(10)
        .select(UserDiscovery::as_select())
        .load(&mut conn)
        .await?;

    Ok(Json(
        users
            .into_iter()
            .map(|user| UserDiscoveryResponse {
                avatar_url: user
                    .avatar_key
                    .as_deref()
                    .map(|key| user_avatar_url(user.id, key)),
                id: user.id,
                name: user.name,
                nickname: user.nickname,
            })
            .collect(),
    ))
}

// GET /social/users/{id}/profile
pub(super) async fn get_user_profile(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(target_user_id): Path<Uuid>,
) -> ApiResult<Json<UserProfile>> {
    let mut conn = state.pool.get().await?;
    let target: User = users::table
        .filter(users::id.eq(target_user_id))
        .select(User::as_select())
        .first(&mut conn)
        .await
        .map_err(ApiError::when_not_found(USER_NOT_FOUND))?;
    Ok(Json(viewer_profile(&mut conn, user.id(), target).await?))
}

// GET /social/users/by-nickname/{nickname}/profile
pub(super) async fn get_user_profile_by_nickname(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(nickname): Path<String>,
) -> ApiResult<Json<UserProfile>> {
    // Nicknames are stored normalized, so a profile link matches whatever case it was typed in.
    let nickname = normalize_nickname(&nickname).ok_or_else(user_not_found)?;
    let mut conn = state.pool.get().await?;
    let target: User = users::table
        .filter(users::nickname.eq(nickname))
        .filter(users::id.ne(DELETED_USER_ID))
        .select(User::as_select())
        .first(&mut conn)
        .await
        .map_err(ApiError::when_not_found(USER_NOT_FOUND))?;
    Ok(Json(viewer_profile(&mut conn, user.id(), target).await?))
}

// GET /social/users/{id}/avatar
pub(super) async fn get_user_avatar(
    State(state): State<AppState>,
    // Avatars are public identity, like the name and nickname that people search already shows, so any
    // signed-in user may load one.
    _user: CurrentUser,
    headers: HeaderMap,
    Path(user_id): Path<Uuid>,
    Query(query): Query<AvatarQuery>,
) -> ApiResult<Response> {
    let mut conn = state.pool.get().await?;
    let avatar_key = users::table
        .filter(users::id.eq(user_id))
        .select(users::avatar_key)
        .first::<Option<String>>(&mut conn)
        .await
        .map_err(ApiError::when_not_found(USER_NOT_FOUND))?
        .ok_or_else(|| ApiError::not_found("Avatar not found"))?;
    avatar_response(
        state.object_storage.as_ref(),
        &headers,
        &avatar_key,
        query.size,
    )
    .await
}

// GET /social/me/profile
pub(super) async fn get_self_profile(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<Json<UserProfile>> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let user: User = users::table
        .filter(users::id.eq(user_id))
        .select(User::as_select())
        .first(&mut conn)
        .await
        .map_err(ApiError::when_not_found(USER_NOT_FOUND))?;
    let last_seen_at = last_seen_at(&mut conn, user_id).await?;

    Ok(Json(profile_response(
        user,
        last_seen_at,
        ProfileRelationship::Owner,
        FriendshipStatus::None,
    )?))
}

// PATCH /social/me/profile
pub(super) async fn update_self_profile(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(request): Json<UpdateSelfProfileRequest>,
) -> ApiResult<Json<UserProfile>> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let existing: User = users::table
        .filter(users::id.eq(user_id))
        .select(User::as_select())
        .first(&mut conn)
        .await
        .map_err(ApiError::when_not_found(USER_NOT_FOUND))?;

    let name = match request.name {
        Some(name) => normalize_name(&name)
            .ok_or_else(|| ApiError::bad_request("Name must be 1 to 255 characters"))?,
        None => existing.name,
    };
    let nickname = match request.nickname {
        Some(nickname) => normalize_nickname(&nickname).ok_or_else(|| {
            ApiError::bad_request(
                "Nickname must be 3 to 50 lowercase letters, numbers, or underscores",
            )
        })?,
        None => existing.nickname,
    };
    let status = request
        .status
        .map(UserStatus::as_db_value)
        .unwrap_or(&existing.status)
        .to_string();
    let status_message = match request.status_message {
        Some(status_message) => normalize_status_message(&status_message).ok_or_else(|| {
            ApiError::bad_request("Status message must be at most 255 characters")
        })?,
        None => existing.status_message,
    };

    let user: User = diesel::update(users::table.filter(users::id.eq(user_id)))
        .set((
            users::name.eq(name),
            users::nickname.eq(nickname),
            users::status.eq(status),
            users::status_message.eq(status_message),
            users::updated_at.eq(Utc::now().naive_utc()),
        ))
        .returning(User::as_returning())
        .get_result(&mut conn)
        .await
        .map_err(ApiError::when_unique_violation("Nickname already exists"))?;

    // Friends see this user's name, nickname, and status in their lists, so refresh them.
    match friends::services::accepted_friend_ids(&mut conn, user_id).await {
        Ok(friend_ids) => state
            .social_events
            .publish(friend_ids, SocialResource::Friends),
        Err(error) => {
            tracing::warn!(%error, %user_id, "Failed to notify friends of profile change")
        }
    }

    Ok(Json(profile_response(
        user,
        None,
        ProfileRelationship::Owner,
        FriendshipStatus::None,
    )?))
}

// POST /social/me/profile/avatar
pub(super) async fn upload_avatar(
    State(state): State<AppState>,
    user: CurrentUser,
    multipart: Multipart,
) -> ApiResult<Json<UserProfile>> {
    let avatar = parse_avatar_upload(multipart).await?;
    let mut conn = state.pool.get().await?;
    let user = replace_avatar(&mut conn, state.object_storage.as_ref(), user.id(), avatar).await?;

    Ok(Json(profile_response(
        user,
        None,
        ProfileRelationship::Owner,
        FriendshipStatus::None,
    )?))
}

// DELETE /social/me/profile/avatar
pub(super) async fn remove_avatar(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let avatar_key = users::table
        .filter(users::id.eq(user_id))
        .select(users::avatar_key)
        .first::<Option<String>>(&mut conn)
        .await
        .map_err(ApiError::when_not_found(USER_NOT_FOUND))?;
    let Some(avatar_key) = avatar_key else {
        return Ok(StatusCode::NO_CONTENT);
    };

    let cleared = diesel::update(
        users::table
            .filter(users::id.eq(user_id))
            .filter(users::avatar_key.eq(Some(&avatar_key))),
    )
    .set((
        users::avatar_key.eq(None::<String>),
        users::updated_at.eq(Utc::now().naive_utc()),
    ))
    .execute(&mut conn)
    .await?;
    if cleared == 0 {
        return Ok(StatusCode::NO_CONTENT);
    }
    if let Err(error) = delete_avatar(state.object_storage.as_ref(), &avatar_key).await {
        tracing::warn!(%error, %user_id, %avatar_key, "Failed to remove deleted avatar");
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The person's profile as the viewer may see it.
async fn viewer_profile(
    conn: &mut AsyncPgConnection,
    viewer_id: Uuid,
    user: User,
) -> ApiResult<UserProfile> {
    let (relationship, friendship) = if user.id == viewer_id {
        (ProfileRelationship::Owner, FriendshipStatus::None)
    } else {
        let friendship = friendship_status(
            viewer_id,
            friendship_between(conn, viewer_id, user.id).await?,
        );
        let relationship = if friendship == FriendshipStatus::Friends {
            ProfileRelationship::Friend
        } else {
            ProfileRelationship::None
        };
        (relationship, friendship)
    };
    let last_seen_at = if relationship == ProfileRelationship::None
        && friendship != FriendshipStatus::RequestReceived
    {
        None
    } else {
        last_seen_at(conn, user.id).await?
    };
    profile_response(user, last_seen_at, relationship, friendship)
}

fn profile_response(
    user: User,
    last_seen_at: Option<DateTime<Utc>>,
    relationship: ProfileRelationship,
    friendship: FriendshipStatus,
) -> ApiResult<UserProfile> {
    let has_incoming_friend_request = friendship == FriendshipStatus::RequestReceived;
    let status = UserStatus::from_db_value(&user.status).ok_or_else(|| {
        ApiError::internal(format!(
            "invalid persisted status {:?} for user {}",
            user.status, user.id
        ))
    })?;
    let viewer = profile_presence_relationship(relationship, has_incoming_friend_request);
    let presence =
        viewer.and_then(|viewer| visible_presence(user.id, status, last_seen_at, viewer));
    let is_public_view = relationship == ProfileRelationship::None;

    Ok(UserProfile {
        avatar_url: user
            .avatar_key
            .as_ref()
            .map(|key| user_avatar_url(user.id, key)),
        id: user.id,
        name: user.name,
        nickname: user.nickname,
        email: if is_public_view {
            String::new()
        } else {
            user.email
        },
        status: presence.map_or(UserStatus::Offline, |presence| presence.status),
        status_message: if is_public_view {
            String::new()
        } else {
            user.status_message
        },
        created_at: user.created_at,
        is_online: presence.is_some_and(|presence| presence.is_online),
        last_seen_at: if is_public_view {
            None
        } else {
            presence.and(last_seen_at)
        },
        relationship,
        friendship,
    })
}

fn profile_presence_relationship(
    relationship: ProfileRelationship,
    has_incoming_friend_request: bool,
) -> Option<Relationship> {
    match relationship {
        ProfileRelationship::Owner => Some(Relationship::SELF),
        ProfileRelationship::Friend => Some(Relationship::FRIEND),
        ProfileRelationship::None if has_incoming_friend_request => {
            Some(Relationship::INCOMING_FRIEND_REQUEST)
        }
        ProfileRelationship::None => None,
    }
}

async fn last_seen_at(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<Option<DateTime<Utc>>> {
    user_presence::table
        .filter(user_presence::user_id.eq(user_id))
        .select(user_presence::last_seen_at)
        .first::<DateTime<Utc>>(conn)
        .await
        .optional()
}

/// The friendship row between the two users, as its requester and status. A pair has at most one.
async fn friendship_between(
    conn: &mut AsyncPgConnection,
    viewer_id: Uuid,
    other_user_id: Uuid,
) -> QueryResult<Option<(Uuid, String)>> {
    friendships::table
        .filter(
            friendships::requester_id
                .eq(viewer_id)
                .and(friendships::addressee_id.eq(other_user_id))
                .or(friendships::requester_id
                    .eq(other_user_id)
                    .and(friendships::addressee_id.eq(viewer_id))),
        )
        .select((friendships::requester_id, friendships::status))
        .first::<(Uuid, String)>(conn)
        .await
        .optional()
}

fn friendship_status(viewer_id: Uuid, friendship: Option<(Uuid, String)>) -> FriendshipStatus {
    match friendship {
        None => FriendshipStatus::None,
        Some((_, status)) if status == friends::services::FRIENDSHIP_ACCEPTED => {
            FriendshipStatus::Friends
        }
        Some((requester_id, _)) if requester_id == viewer_id => FriendshipStatus::RequestSent,
        Some(_) => FriendshipStatus::RequestReceived,
    }
}

fn normalize_name(value: &str) -> Option<String> {
    let value = value.trim();
    (1..=255)
        .contains(&value.chars().count())
        .then(|| value.to_string())
}

fn normalize_status_message(value: &str) -> Option<String> {
    let value = value.trim();
    (value.chars().count() <= 255).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::{friendship_status, normalize_name, normalize_status_message, profile_response};
    use chrono::Utc;
    use uuid::Uuid;

    use crate::{
        auth::{models::User, services::normalize_nickname},
        social::users::{
            serializers::{FriendshipStatus, ProfileRelationship},
            services::UserStatus,
        },
    };

    #[test]
    fn validates_editable_profile_fields() {
        assert_eq!(
            normalize_name("  Ada Lovelace  "),
            Some("Ada Lovelace".to_string())
        );
        assert_eq!(normalize_name(" "), None);
        assert_eq!(normalize_nickname("Ada_42"), Some("ada_42".to_string()));
        assert_eq!(normalize_nickname("ada-name"), None);
        assert_eq!(normalize_status_message(&"a".repeat(255)).is_some(), true);
        assert_eq!(normalize_status_message(&"a".repeat(256)), None);
    }

    #[test]
    fn exposes_incoming_request_presence_without_unredacting_profile() {
        let last_seen_at = Utc::now();
        let incoming_request = profile_response(
            profile_test_user(),
            Some(last_seen_at),
            ProfileRelationship::None,
            FriendshipStatus::RequestReceived,
        )
        .unwrap();

        assert_eq!(incoming_request.relationship, ProfileRelationship::None);
        assert_eq!(incoming_request.status, UserStatus::Away);
        assert!(incoming_request.is_online);
        assert_eq!(incoming_request.email, "");
        assert_eq!(incoming_request.status_message, "");
        assert_eq!(incoming_request.last_seen_at, None);

        let outgoing_request = profile_response(
            profile_test_user(),
            Some(last_seen_at),
            ProfileRelationship::None,
            FriendshipStatus::RequestSent,
        )
        .unwrap();
        assert_eq!(outgoing_request.status, UserStatus::Offline);
        assert!(!outgoing_request.is_online);
    }

    #[test]
    fn friendship_follows_the_request_direction() {
        let viewer = Uuid::new_v4();
        let other = Uuid::new_v4();

        assert_eq!(friendship_status(viewer, None), FriendshipStatus::None);
        assert_eq!(
            friendship_status(viewer, Some((viewer, "pending".to_string()))),
            FriendshipStatus::RequestSent
        );
        assert_eq!(
            friendship_status(viewer, Some((other, "pending".to_string()))),
            FriendshipStatus::RequestReceived
        );
        assert_eq!(
            friendship_status(viewer, Some((viewer, "accepted".to_string()))),
            FriendshipStatus::Friends
        );
        assert_eq!(
            friendship_status(viewer, Some((other, "accepted".to_string()))),
            FriendshipStatus::Friends
        );
    }

    fn profile_test_user() -> User {
        let now = Utc::now().naive_utc();
        User {
            id: Uuid::new_v4(),
            email: "ada@example.com".to_string(),
            name: "Ada Lovelace".to_string(),
            nickname: "ada".to_string(),
            avatar_key: None,
            password_hash: Some("hash".to_string()),
            role: "user".to_string(),
            status: "away".to_string(),
            status_message: "Working".to_string(),
            created_at: now,
            email_verified_at: None,
        }
    }
}
