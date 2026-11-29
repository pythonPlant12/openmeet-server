use diesel::prelude::*;
use diesel_async::RunQueryDsl;

use super::{CurrentUser, JwtConfig, models::User};
use crate::{db::DbPool, schema::users};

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

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::db::create_pool;

    const UNREACHABLE_DATABASE_URL: &str = "postgres://openmeet:openmeet@127.0.0.1:1/openmeet";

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
