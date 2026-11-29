//! What other features use from users: avatar storage and upload checks (groups store group avatars the
//! same way), avatar URLs, and the people-search query rules that group and meeting candidate searches
//! share.

pub(crate) use super::avatars::{
    AvatarQuery, MAX_AVATAR_UPLOAD_BYTES, avatar_response, delete_avatar, parse_avatar_upload,
    store_avatar, user_avatar_url,
};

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
    use super::validated_user_search_query;

    #[test]
    fn validates_user_search_queries() {
        assert_eq!(validated_user_search_query("  Ada  "), Some("Ada"));
        assert_eq!(validated_user_search_query(" "), None);
        assert_eq!(validated_user_search_query("a"), None);
        assert_eq!(validated_user_search_query(&"a".repeat(81)), None);
    }
}
