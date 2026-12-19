//! What other features use from users: the status a user picks, avatar storage, upload checks, avatar
//! replacement (auth stores the Google profile picture through it), and the avatar query and response (groups store and serve group avatars the same way), avatar URLs, the
//! people-search query rules that group and meeting candidate searches share, and the check that a user
//! exists before someone adds or messages them.

use axum::{
    body::Body,
    extract::Multipart,
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use chrono::Utc;
use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::avatars::{AvatarSize, avatar_etag, check_avatar_bytes, check_avatar_type, load_avatar};
pub(crate) use super::avatars::{
    AvatarUpload, MAX_AVATAR_UPLOAD_BYTES, delete_avatar, store_avatar, user_avatar_url,
};
use crate::{
    auth::models::{DELETED_USER_ID, User},
    common::{ApiError, ApiResult, http::has_matching_if_none_match},
    schema::users,
    storage::ObjectStorage,
};

const AVATAR_CACHE_CONTROL: &str = "private, no-cache, max-age=0, must-revalidate";

/// The status a user picks, stored in `users.status` and sent to clients in camelCase.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum UserStatus {
    Available,
    Away,
    DoNotDisturb,
    Sleeping,
    /// Appear offline: other people never see this user as online.
    Offline,
}

impl UserStatus {
    pub(crate) fn as_db_value(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Away => "away",
            Self::DoNotDisturb => "do_not_disturb",
            Self::Sleeping => "sleeping",
            Self::Offline => "offline",
        }
    }

    pub(crate) fn from_db_value(value: &str) -> Option<Self> {
        match value {
            "available" => Some(Self::Available),
            "away" => Some(Self::Away),
            "do_not_disturb" => Some(Self::DoNotDisturb),
            "sleeping" => Some(Self::Sleeping),
            "offline" => Some(Self::Offline),
            _ => None,
        }
    }
}

/// The message of the 404 for an unknown user, for `ApiError::when_not_found`.
pub(crate) const USER_NOT_FOUND: &str = "User not found";

/// The 404 for an unknown user.
pub(crate) fn user_not_found() -> ApiError {
    ApiError::not_found(USER_NOT_FOUND)
}

/// The `size` query of a user or group avatar request.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct AvatarQuery {
    #[serde(default)]
    pub(crate) size: AvatarSize,
}

/// Serves an avatar in the requested size with an ETag, or `304` when the client already has it.
pub(crate) async fn avatar_response(
    storage: &dyn ObjectStorage,
    headers: &HeaderMap,
    avatar_key: &str,
    size: AvatarSize,
) -> ApiResult<Response> {
    let etag = avatar_etag(avatar_key, size);
    if has_matching_if_none_match(headers, &etag) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, AVATAR_CACHE_CONTROL)
            .body(Body::empty())
            .map_err(ApiError::internal);
    }

    let (content_type, bytes) = load_avatar(storage, avatar_key, size).await?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ETAG, etag)
        .header(header::CACHE_CONTROL, AVATAR_CACHE_CONTROL)
        .body(Body::from(bytes))
        .map_err(ApiError::internal)
}

/// Reads the one `avatar` field of a multipart upload and checks its type, size, and signature before
/// anything is stored.
pub(crate) async fn parse_avatar_upload(mut multipart: Multipart) -> ApiResult<AvatarUpload> {
    const INVALID_UPLOAD: &str = "Invalid avatar upload";
    let mut avatar = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(ApiError::invalid_upload(INVALID_UPLOAD))?
    {
        if field.name() != Some("avatar") || avatar.is_some() {
            return Err(ApiError::bad_request("Submit exactly one avatar file"));
        }
        let (content_type, extension) = check_avatar_type(field.content_type())?;
        let bytes = field
            .bytes()
            .await
            .map_err(ApiError::invalid_upload(INVALID_UPLOAD))?;
        check_avatar_bytes(&content_type, &bytes)?;
        avatar = Some(AvatarUpload {
            content_type,
            extension,
            bytes: bytes.to_vec(),
        });
    }

    avatar.ok_or_else(|| ApiError::bad_request("Avatar file is required"))
}

/// Checks an avatar that did not come through the upload form, such as a Google profile picture, with
/// the same type, size, and signature rules as an upload.
pub(crate) fn check_avatar(content_type: Option<&str>, bytes: Vec<u8>) -> ApiResult<AvatarUpload> {
    let (content_type, extension) = check_avatar_type(content_type)?;
    check_avatar_bytes(&content_type, &bytes)?;
    Ok(AvatarUpload {
        content_type,
        extension,
        bytes,
    })
}

/// Stores `avatar` as the user's avatar, points `users.avatar_key` at it, and removes the avatar it
/// replaces. A failed database update removes the new files, so no orphaned avatar remains. The caller
/// has authorized the change.
pub(crate) async fn replace_avatar(
    conn: &mut AsyncPgConnection,
    storage: &dyn ObjectStorage,
    user_id: Uuid,
    avatar: AvatarUpload,
) -> ApiResult<User> {
    let previous_avatar_key = users::table
        .filter(users::id.eq(user_id))
        .select(users::avatar_key)
        .first::<Option<String>>(conn)
        .await
        .map_err(ApiError::when_not_found(USER_NOT_FOUND))?;
    let key = format!("avatars/{user_id}/{}.{}", Uuid::new_v4(), avatar.extension);
    store_avatar(storage, &key, &avatar.content_type, avatar.bytes).await?;

    let update_result: QueryResult<User> =
        diesel::update(users::table.filter(users::id.eq(user_id)))
            .set((
                users::avatar_key.eq(Some(&key)),
                users::updated_at.eq(Utc::now().naive_utc()),
            ))
            .returning(User::as_returning())
            .get_result(conn)
            .await;
    let user = match update_result {
        Ok(user) => user,
        Err(error) => {
            if let Err(delete_error) = delete_avatar(storage, &key).await {
                tracing::error!(%delete_error, avatar_key = %key, "Failed to remove orphaned avatar");
            }
            return Err(ApiError::when_not_found(USER_NOT_FOUND)(error));
        }
    };

    if let Some(previous_key) = previous_avatar_key
        .as_deref()
        .filter(|previous| *previous != key.as_str())
        && let Err(error) = delete_avatar(storage, previous_key).await
    {
        tracing::warn!(%error, avatar_key = %previous_key, "Failed to remove replaced avatar");
    }

    Ok(user)
}

/// Fails with 404 "User not found" unless the user exists. The deleted-account placeholder does not count.
pub(crate) async fn ensure_user_exists(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> ApiResult<()> {
    users::table
        .find(user_id)
        .filter(users::id.ne(DELETED_USER_ID))
        .select(users::id)
        .first::<Uuid>(conn)
        .await
        .map(|_| ())
        .map_err(ApiError::when_not_found(USER_NOT_FOUND))
}

/// The trimmed search text. Fails with 400 when it is not 2 to 80 characters.
pub(crate) fn validated_user_search_query(query: &str) -> ApiResult<&str> {
    let query = query.trim();
    if (2..=80).contains(&query.chars().count()) {
        Ok(query)
    } else {
        Err(ApiError::bad_request("Query must be 2 to 80 characters"))
    }
}

/// Builds an `ILIKE` pattern that matches the query literally.
pub(crate) fn user_search_pattern(query: &str) -> String {
    format!(
        "%{}%",
        query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

#[cfg(test)]
mod tests {
    use super::{UserStatus, user_search_pattern, validated_user_search_query};

    #[test]
    fn validates_user_search_queries() {
        assert_eq!(validated_user_search_query("  Ada  ").ok(), Some("Ada"));
        assert_eq!(validated_user_search_query(" ").ok(), None);
        assert_eq!(validated_user_search_query("a").ok(), None);
        assert_eq!(validated_user_search_query(&"a".repeat(81)).ok(), None);
    }

    #[test]
    fn search_patterns_match_like_wildcards_literally() {
        assert_eq!(user_search_pattern(r"50%_off\"), r"%50\%\_off\\%");
    }

    #[test]
    fn validates_persisted_user_statuses() {
        assert_eq!(
            UserStatus::from_db_value("available"),
            Some(UserStatus::Available)
        );
        assert_eq!(UserStatus::from_db_value("away"), Some(UserStatus::Away));
        assert_eq!(
            UserStatus::from_db_value("do_not_disturb"),
            Some(UserStatus::DoNotDisturb)
        );
        assert_eq!(
            UserStatus::from_db_value("offline"),
            Some(UserStatus::Offline)
        );
        assert_eq!(UserStatus::from_db_value("busy"), None);
        assert_eq!(UserStatus::from_db_value("doNotDisturb"), None);
    }

    #[test]
    fn serializes_user_statuses_for_profile_api() {
        assert_eq!(
            serde_json::to_value(UserStatus::DoNotDisturb).unwrap(),
            "doNotDisturb"
        );
    }
}
