//! What other features use from users: avatar storage and upload checks (groups store group avatars the
//! same way), avatar URLs, the people-search query rules that group and meeting candidate searches
//! share, and the check that a user exists before someone adds or messages them.

use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

pub(crate) use super::avatars::{
    AvatarQuery, MAX_AVATAR_UPLOAD_BYTES, avatar_response, delete_avatar, parse_avatar_upload,
    store_avatar, user_avatar_url,
};
use crate::{
    auth::models::DELETED_USER_ID,
    common::{ApiError, ApiResult},
    schema::users,
};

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
        .map_err(|error| match error {
            diesel::result::Error::NotFound => ApiError::not_found("User not found"),
            error => error.into(),
        })
}

/// The trimmed search text, or `None` when it is not 2 to 80 characters.
pub(crate) fn validated_user_search_query(query: &str) -> Option<&str> {
    let query = query.trim();
    (2..=80).contains(&query.chars().count()).then_some(query)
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
    use super::{user_search_pattern, validated_user_search_query};

    #[test]
    fn validates_user_search_queries() {
        assert_eq!(validated_user_search_query("  Ada  "), Some("Ada"));
        assert_eq!(validated_user_search_query(" "), None);
        assert_eq!(validated_user_search_query("a"), None);
        assert_eq!(validated_user_search_query(&"a".repeat(81)), None);
    }

    #[test]
    fn search_patterns_match_like_wildcards_literally() {
        assert_eq!(user_search_pattern(r"50%_off\"), r"%50\%\_off\\%");
    }
}
