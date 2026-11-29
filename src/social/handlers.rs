use axum::{
    Json,
    extract::{Multipart, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use uuid::Uuid;

use crate::{
    AppState,
    auth::{
        extractors::extract_user_id,
        models::{DELETED_USER_ID, User},
    },
    schema::{friendships, user_presence, users},
    social::{
        avatars::{AvatarQuery, avatar_response, delete_avatar, store_avatar, user_avatar_url},
        events::services::SocialResource,
        friends,
        models::{
            ProfileRelationship, SearchUsersQuery, UpdateSelfProfileRequest, UserDiscovery,
            UserDiscoveryResponse, UserProfile, UserStatus,
        },
        presence::{self, Relationship},
    },
};

type ApiResult<T> = Result<Json<T>, (StatusCode, String)>;
type EmptyResult = Result<StatusCode, (StatusCode, String)>;

const MAX_AVATAR_BYTES: usize = 5 * 1024 * 1024;
pub(super) const MAX_AVATAR_UPLOAD_BYTES: usize = MAX_AVATAR_BYTES + 1024 * 1024;

pub(super) struct AvatarUpload {
    pub content_type: String,
    pub extension: &'static str,
    pub bytes: Vec<u8>,
}

pub async fn search_users(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SearchUsersQuery>,
) -> ApiResult<Vec<UserDiscoveryResponse>> {
    let user_id = extract_user_id(&state.jwt, &headers)?;
    let query = validated_user_search_query(&query.query).ok_or((
        StatusCode::BAD_REQUEST,
        "Query must be 2 to 80 characters".to_string(),
    ))?;
    let pattern = user_search_pattern(&query);
    let mut conn = state.pool.get().await.map_err(internal_error)?;

    let users: Vec<UserDiscovery> = users::table
        .filter(users::id.ne_all([user_id, DELETED_USER_ID]))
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
        .await
        .map_err(internal_error)?;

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

pub async fn get_user_profile(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(target_user_id): Path<Uuid>,
) -> ApiResult<UserProfile> {
    let user_id = extract_user_id(&state.jwt, &headers)?;
    let mut conn = state.pool.get().await.map_err(internal_error)?;

    let user: User = users::table
        .filter(users::id.eq(target_user_id))
        .select(User::as_select())
        .first(&mut conn)
        .await
        .map_err(|error| match error {
            diesel::result::Error::NotFound => {
                (StatusCode::NOT_FOUND, "User not found".to_string())
            }
            _ => internal_error(error),
        })?;
    let relationship = if user_id == target_user_id {
        ProfileRelationship::Owner
    } else if friends::services::are_friends(&mut conn, user_id, target_user_id)
        .await
        .map_err(internal_error)?
    {
        ProfileRelationship::Friend
    } else {
        ProfileRelationship::None
    };
    let has_incoming_friend_request = relationship == ProfileRelationship::None
        && has_incoming_friend_request(&mut conn, user_id, target_user_id).await?;
    let last_seen_at = if relationship == ProfileRelationship::None && !has_incoming_friend_request
    {
        None
    } else {
        last_seen_at(&mut conn, target_user_id).await?
    };
    Ok(Json(profile_response(
        user,
        last_seen_at,
        relationship,
        has_incoming_friend_request,
    )?))
}

pub async fn get_user_avatar(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(user_id): Path<Uuid>,
    Query(query): Query<AvatarQuery>,
) -> Result<Response, (StatusCode, String)> {
    // Avatars are public identity, like the name and nickname that people search already shows.
    extract_user_id(&state.jwt, &headers)?;
    let mut conn = state.pool.get().await.map_err(internal_error)?;
    let avatar_key = users::table
        .filter(users::id.eq(user_id))
        .select(users::avatar_key)
        .first::<Option<String>>(&mut conn)
        .await
        .map_err(user_not_found)?
        .ok_or((StatusCode::NOT_FOUND, "Avatar not found".to_string()))?;
    avatar_response(
        state.avatar_storage.as_ref(),
        &headers,
        &avatar_key,
        query.size,
    )
    .await
}

pub async fn get_self_profile(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<UserProfile> {
    let user_id = extract_user_id(&state.jwt, &headers)?;
    let mut conn = state.pool.get().await.map_err(internal_error)?;
    let user: User = users::table
        .filter(users::id.eq(user_id))
        .select(User::as_select())
        .first(&mut conn)
        .await
        .map_err(user_not_found)?;
    let last_seen_at = last_seen_at(&mut conn, user_id).await?;

    Ok(Json(profile_response(
        user,
        last_seen_at,
        ProfileRelationship::Owner,
        false,
    )?))
}

pub async fn update_self_profile(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<UpdateSelfProfileRequest>,
) -> ApiResult<UserProfile> {
    let user_id = extract_user_id(&state.jwt, &headers)?;
    let mut conn = state.pool.get().await.map_err(internal_error)?;
    let existing: User = users::table
        .filter(users::id.eq(user_id))
        .select(User::as_select())
        .first(&mut conn)
        .await
        .map_err(user_not_found)?;

    let name = match request.name {
        Some(name) => normalize_name(&name).ok_or((
            StatusCode::BAD_REQUEST,
            "Name must be 1 to 255 characters".to_string(),
        ))?,
        None => existing.name,
    };
    let nickname = match request.nickname {
        Some(nickname) => normalize_nickname(&nickname).ok_or((
            StatusCode::BAD_REQUEST,
            "Nickname must be 3 to 50 lowercase letters, numbers, or underscores".to_string(),
        ))?,
        None => existing.nickname,
    };
    let status = request
        .status
        .map(UserStatus::as_db_value)
        .unwrap_or(&existing.status)
        .to_string();
    let status_message = match request.status_message {
        Some(status_message) => normalize_status_message(&status_message).ok_or((
            StatusCode::BAD_REQUEST,
            "Status message must be at most 255 characters".to_string(),
        ))?,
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
        .map_err(|error| match error {
            diesel::result::Error::DatabaseError(
                diesel::result::DatabaseErrorKind::UniqueViolation,
                _,
            ) => (StatusCode::CONFLICT, "Nickname already exists".to_string()),
            _ => internal_error(error),
        })?;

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
        false,
    )?))
}

pub async fn upload_avatar(
    State(state): State<AppState>,
    headers: HeaderMap,
    multipart: Multipart,
) -> ApiResult<UserProfile> {
    let user_id = extract_user_id(&state.jwt, &headers)?;
    let avatar = parse_avatar_upload(multipart).await?;
    let mut conn = state.pool.get().await.map_err(internal_error)?;
    let previous_avatar_key = users::table
        .filter(users::id.eq(user_id))
        .select(users::avatar_key)
        .first::<Option<String>>(&mut conn)
        .await
        .map_err(user_not_found)?;
    let key = format!("avatars/{user_id}/{}.{}", Uuid::new_v4(), avatar.extension);
    store_avatar(
        state.avatar_storage.as_ref(),
        &key,
        &avatar.content_type,
        avatar.bytes,
    )
    .await?;

    let update_result: Result<User, diesel::result::Error> =
        diesel::update(users::table.filter(users::id.eq(user_id)))
            .set((
                users::avatar_key.eq(Some(&key)),
                users::updated_at.eq(Utc::now().naive_utc()),
            ))
            .returning(User::as_returning())
            .get_result(&mut conn)
            .await;
    let user = match update_result {
        Ok(user) => user,
        Err(error) => {
            if let Err(delete_error) = delete_avatar(state.avatar_storage.as_ref(), &key).await {
                tracing::error!(%delete_error, avatar_key = %key, "Failed to remove orphaned avatar");
            }
            return Err(user_not_found(error));
        }
    };

    if let Some(previous_key) = previous_avatar_key
        .as_deref()
        .filter(|previous| *previous != key.as_str())
    {
        if let Err(error) = delete_avatar(state.avatar_storage.as_ref(), previous_key).await {
            tracing::warn!(%error, avatar_key = %previous_key, "Failed to remove replaced avatar");
        }
    }

    Ok(Json(profile_response(
        user,
        None,
        ProfileRelationship::Owner,
        false,
    )?))
}

pub(super) async fn remove_avatar(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> EmptyResult {
    let user_id = extract_user_id(&state.jwt, &headers)?;
    let mut conn = state.pool.get().await.map_err(internal_error)?;
    let avatar_key = users::table
        .filter(users::id.eq(user_id))
        .select(users::avatar_key)
        .first::<Option<String>>(&mut conn)
        .await
        .map_err(user_not_found)?;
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
    .await
    .map_err(internal_error)?;
    if cleared == 0 {
        return Ok(StatusCode::NO_CONTENT);
    }
    if let Err(error) = delete_avatar(state.avatar_storage.as_ref(), &avatar_key).await {
        tracing::warn!(%error, %user_id, %avatar_key, "Failed to remove deleted avatar");
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn update_presence(State(state): State<AppState>, headers: HeaderMap) -> EmptyResult {
    let user_id = extract_user_id(&state.jwt, &headers)?;
    let mut conn = state.pool.get().await.map_err(internal_error)?;
    let now = Utc::now();

    diesel::insert_into(user_presence::table)
        .values((
            user_presence::user_id.eq(user_id),
            user_presence::last_seen_at.eq(now),
        ))
        .on_conflict(user_presence::user_id)
        .do_update()
        .set(user_presence::last_seen_at.eq(now))
        .execute(&mut conn)
        .await
        .map_err(internal_error)?;

    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn is_valid_room_id(room_id: &str) -> bool {
    !room_id.is_empty()
        && room_id.len() <= 128
        && room_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

fn profile_response(
    user: User,
    last_seen_at: Option<DateTime<Utc>>,
    relationship: ProfileRelationship,
    has_incoming_friend_request: bool,
) -> Result<UserProfile, (StatusCode, String)> {
    let status = UserStatus::from_db_value(&user.status).ok_or_else(|| {
        tracing::error!(user_id = %user.id, status = %user.status, "Invalid persisted user status");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Profile unavailable".to_string(),
        )
    })?;
    let viewer = profile_presence_relationship(relationship, has_incoming_friend_request);
    let presence =
        viewer.and_then(|viewer| presence::visible_presence(user.id, status, last_seen_at, viewer));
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
    conn: &mut diesel_async::AsyncPgConnection,
    user_id: Uuid,
) -> Result<Option<DateTime<Utc>>, (StatusCode, String)> {
    user_presence::table
        .filter(user_presence::user_id.eq(user_id))
        .select(user_presence::last_seen_at)
        .first::<DateTime<Utc>>(conn)
        .await
        .optional()
        .map_err(internal_error)
}

fn normalize_name(value: &str) -> Option<String> {
    let value = value.trim();
    (1..=255)
        .contains(&value.chars().count())
        .then(|| value.to_string())
}

fn normalize_nickname(value: &str) -> Option<String> {
    let nickname = value.trim().to_lowercase();
    ((3..=50).contains(&nickname.len())
        && nickname.bytes().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == b'_'
        }))
    .then_some(nickname)
}

fn normalize_status_message(value: &str) -> Option<String> {
    let value = value.trim();
    (value.chars().count() <= 255).then(|| value.to_string())
}

fn avatar_extension(content_type: &str) -> Option<&'static str> {
    match image_media_type(content_type).as_str() {
        "image/jpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        _ => None,
    }
}

fn has_image_signature(content_type: &str, bytes: &[u8]) -> bool {
    match image_media_type(content_type).as_str() {
        "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        _ => false,
    }
}

fn valid_avatar_size(size: usize) -> bool {
    (1..=MAX_AVATAR_BYTES).contains(&size)
}

fn image_media_type(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

pub(super) async fn parse_avatar_upload(
    mut multipart: Multipart,
) -> Result<AvatarUpload, (StatusCode, String)> {
    let mut avatar = None;

    while let Some(field) = multipart.next_field().await.map_err(multipart_error)? {
        if field.name() != Some("avatar") || avatar.is_some() {
            return Err((
                StatusCode::BAD_REQUEST,
                "Submit exactly one avatar file".to_string(),
            ));
        }
        let content_type = field.content_type().map(str::to_owned).ok_or((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Avatar content type is required".to_string(),
        ))?;
        let extension = avatar_extension(&content_type).ok_or((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Avatar must be a JPEG, PNG, WebP, or GIF image".to_string(),
        ))?;
        let bytes = field.bytes().await.map_err(multipart_error)?;
        if !valid_avatar_size(bytes.len()) {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "Avatar must be between 1 byte and 5 MiB".to_string(),
            ));
        }
        if !has_image_signature(&content_type, &bytes) {
            return Err((
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Avatar contents do not match its image type".to_string(),
            ));
        }
        avatar = Some(AvatarUpload {
            content_type,
            extension,
            bytes: bytes.to_vec(),
        });
    }

    avatar.ok_or((
        StatusCode::BAD_REQUEST,
        "Avatar file is required".to_string(),
    ))
}

async fn has_incoming_friend_request(
    conn: &mut diesel_async::AsyncPgConnection,
    viewer_id: Uuid,
    requester_id: Uuid,
) -> Result<bool, (StatusCode, String)> {
    friendships::table
        .filter(friendships::status.eq("pending"))
        .filter(friendships::requester_id.eq(requester_id))
        .filter(friendships::addressee_id.eq(viewer_id))
        .select(friendships::id)
        .first::<Uuid>(conn)
        .await
        .optional()
        .map(|friendship| friendship.is_some())
        .map_err(internal_error)
}

fn multipart_error(error: axum::extract::multipart::MultipartError) -> (StatusCode, String) {
    tracing::warn!(%error, "Invalid avatar upload");
    (StatusCode::BAD_REQUEST, "Invalid avatar upload".to_string())
}

pub(super) fn storage_error(error: anyhow::Error) -> (StatusCode, String) {
    tracing::error!(%error, "Avatar storage error");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Avatar storage is unavailable".to_string(),
    )
}

fn user_not_found(error: diesel::result::Error) -> (StatusCode, String) {
    match error {
        diesel::result::Error::NotFound => (StatusCode::NOT_FOUND, "User not found".to_string()),
        _ => internal_error(error),
    }
}

pub(super) fn validated_user_search_query(query: &str) -> Option<&str> {
    let query = query.trim();
    (2..=80).contains(&query.chars().count()).then_some(query)
}

/// Builds an `ILIKE` pattern that matches the query literally.
pub(super) fn user_search_pattern(query: &str) -> String {
    format!(
        "%{}%",
        query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

fn internal_error(error: impl std::fmt::Display) -> (StatusCode, String) {
    tracing::error!("Social API error: {error}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Request failed".to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_AVATAR_BYTES, avatar_extension, has_image_signature, is_valid_room_id, normalize_name,
        normalize_nickname, normalize_status_message, profile_response, valid_avatar_size,
        validated_user_search_query,
    };
    use chrono::Utc;
    use uuid::Uuid;

    use crate::{
        auth::models::User,
        social::models::{ProfileRelationship, UserStatus},
    };

    #[test]
    fn validates_room_ids() {
        assert!(is_valid_room_id("abc-123_room"));
        assert!(!is_valid_room_id(""));
        assert!(!is_valid_room_id("room with spaces"));
        assert!(!is_valid_room_id(&"a".repeat(129)));
    }

    #[test]
    fn validates_user_search_queries() {
        assert_eq!(validated_user_search_query("  Ada  "), Some("Ada"));
        assert_eq!(validated_user_search_query(" "), None);
        assert_eq!(validated_user_search_query("a"), None);
        assert_eq!(validated_user_search_query(&"a".repeat(81)), None);
    }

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
    fn limits_avatar_content_types() {
        assert_eq!(avatar_extension("image/png"), Some("png"));
        assert_eq!(avatar_extension("image/svg+xml"), None);
        assert_eq!(avatar_extension("application/octet-stream"), None);
    }

    #[test]
    fn accepts_avatar_files_through_five_mebibytes() {
        assert!(valid_avatar_size(1));
        assert!(valid_avatar_size(MAX_AVATAR_BYTES));
        assert!(!valid_avatar_size(0));
        assert!(!valid_avatar_size(MAX_AVATAR_BYTES + 1));
    }

    #[test]
    fn rejects_mime_declared_images_without_matching_signatures() {
        assert!(has_image_signature("image/png", b"\x89PNG\r\n\x1a\n"));
        assert!(!has_image_signature("image/png", b"not an image"));
        assert!(has_image_signature("image/webp", b"RIFFxxxxWEBP"));
    }

    #[test]
    fn accepts_image_content_type_parameters() {
        assert_eq!(avatar_extension("image/png; charset=binary"), Some("png"));
        assert!(has_image_signature(
            "image/png; charset=binary",
            b"\x89PNG\r\n\x1a\nimage data"
        ));
    }

    #[test]
    fn exposes_incoming_request_presence_without_unredacting_profile() {
        let last_seen_at = Utc::now();
        let incoming_request = profile_response(
            profile_test_user(),
            Some(last_seen_at),
            ProfileRelationship::None,
            true,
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
            false,
        )
        .unwrap();
        assert_eq!(outgoing_request.status, UserStatus::Offline);
        assert!(!outgoing_request.is_online);
    }

    fn profile_test_user() -> User {
        let now = Utc::now().naive_utc();
        User {
            id: Uuid::new_v4(),
            email: "ada@example.com".to_string(),
            name: "Ada Lovelace".to_string(),
            nickname: "ada".to_string(),
            avatar_key: None,
            password_hash: "hash".to_string(),
            role: "user".to_string(),
            status: "away".to_string(),
            status_message: "Working".to_string(),
            created_at: now,
            updated_at: now,
        }
    }
}
