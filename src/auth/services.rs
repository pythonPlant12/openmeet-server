use chrono::Utc;
use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::{CurrentUser, JwtConfig, models::User};
use crate::{
    db::DbPool,
    schema::{refresh_tokens, users},
};

/// Why [`authenticate`] refused an access token.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TokenRejection {
    /// The token is invalid or expired, or its account no longer exists.
    Invalid,
    /// The account could not be checked because the database is unavailable.
    Unverifiable,
}

/// Authenticates an access token that does not arrive in an HTTP header, such as the token a signaling
/// client sends after the WebSocket opens. Returns the signed-in user and their account.
pub(crate) async fn authenticate(
    jwt: &JwtConfig,
    pool: &DbPool,
    access_token: &str,
) -> Result<(CurrentUser, User), TokenRejection> {
    let user_id = jwt
        .validate_access_token(access_token)
        .map_err(|_| TokenRejection::Invalid)?;
    let mut conn = pool.get().await.map_err(|_| TokenRejection::Unverifiable)?;
    let user = users::table
        .find(user_id)
        .select(User::as_select())
        .first(&mut conn)
        .await
        .map_err(|_| TokenRejection::Invalid)?;
    Ok((CurrentUser::new(user.id), user))
}

/// The nickname in its stored form: trimmed and lowercased. `None` unless it is 3 to 50 lowercase
/// letters, digits, or underscores. Registration and profile edits both apply this rule.
pub(crate) fn normalize_nickname(value: &str) -> Option<String> {
    let nickname = value.trim().to_lowercase();
    ((3..=50).contains(&nickname.len())
        && nickname.bytes().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == b'_'
        }))
    .then_some(nickname)
}

/// Gives the user `role`, which must name a row in `roles`. The caller has authorized the change.
pub(crate) async fn set_role(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    role: &str,
) -> QueryResult<()> {
    diesel::update(users::table.find(user_id))
        .set((
            users::role.eq(role),
            users::updated_at.eq(Utc::now().naive_utc()),
        ))
        .execute(conn)
        .await
        .map(|_| ())
}

/// Deletes the user's refresh tokens, so they are signed out when their current access token expires.
/// The caller has authorized it.
pub(crate) async fn end_sessions(conn: &mut AsyncPgConnection, user_id: Uuid) -> QueryResult<()> {
    diesel::delete(refresh_tokens::table.filter(refresh_tokens::user_id.eq(user_id)))
        .execute(conn)
        .await
        .map(|_| ())
}

/// Deletes the user's account row, and with it their refresh tokens, for account deletion. The caller
/// has authorized the deletion, removed the rows that still reference the user, and runs this last
/// inside its transaction.
pub(crate) async fn delete_user_data(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<()> {
    diesel::delete(users::table.find(user_id))
        .execute(conn)
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::db::create_pool;

    const UNREACHABLE_DATABASE_URL: &str = "postgres://openmeet:openmeet@127.0.0.1:1/openmeet";

    #[test]
    fn me_is_never_a_nickname() {
        // The client routes `/account/me` to the user's own account and `/account/{nickname}` to profiles.
        // Nicknames have at least 3 characters (also a database CHECK), so `me` can never be one.
        assert_eq!(normalize_nickname("me"), None);
        assert_eq!(normalize_nickname(" ME "), None);
    }

    #[tokio::test]
    async fn an_invalid_token_is_refused_before_the_database() {
        let jwt = JwtConfig::new("authenticate-test-secret", 15, 7);
        let pool = create_pool(UNREACHABLE_DATABASE_URL);

        let result = authenticate(&jwt, &pool, "not-a-token").await;

        assert_eq!(result.unwrap_err(), TokenRejection::Invalid);
    }

    #[tokio::test]
    async fn a_valid_token_without_a_database_is_unverifiable() {
        let jwt = JwtConfig::new("authenticate-test-secret", 15, 7);
        let pool = create_pool(UNREACHABLE_DATABASE_URL);
        let token = jwt.create_access_token(Uuid::new_v4()).unwrap();

        let result = authenticate(&jwt, &pool, &token).await;

        assert_eq!(result.unwrap_err(), TokenRejection::Unverifiable);
    }
}
