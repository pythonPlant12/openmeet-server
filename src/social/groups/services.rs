//! What other features use from groups: the password hashing that meeting rooms share.

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};

use crate::common::{ApiError, ApiResult};

/// The Argon2 hash of a group or meeting-room password, or `None` without a password.
pub(crate) async fn hash_group_password(password: Option<String>) -> ApiResult<Option<String>> {
    let Some(password) = password else {
        return Ok(None);
    };
    let password_hash = tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(password.as_bytes())
            .map(|hash| hash.to_string())
            .map_err(ApiError::internal)
    })
    .await
    .map_err(ApiError::internal)??;
    Ok(Some(password_hash))
}

/// Whether the password matches the stored hash. A missing hash or password never matches.
pub(crate) async fn verify_group_password(
    password_hash: Option<String>,
    password: Option<String>,
) -> ApiResult<bool> {
    let (Some(password_hash), Some(password)) = (password_hash, password) else {
        return Ok(false);
    };
    tokio::task::spawn_blocking(move || {
        let parsed_hash = PasswordHash::new(&password_hash).map_err(ApiError::internal)?;
        Ok(Argon2::default()
            .verify_password(password.as_bytes(), &parsed_hash)
            .is_ok())
    })
    .await
    .map_err(ApiError::internal)?
}
