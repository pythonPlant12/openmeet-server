//! The error type every handler returns. The body stays plain text, the contract the clients read today.

use std::fmt::Display;

use axum::{
    extract::multipart::MultipartError,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use diesel::result::{DatabaseErrorKind, Error as DieselError};

use crate::db::PoolError;

/// The body of every `500`. Clients show one message for every internal failure, and the cause goes
/// only to the log.
pub const INTERNAL_SERVER_ERROR_MESSAGE: &str = "Internal server error";

pub type ApiResult<T> = Result<T, ApiError>;

/// A failed request: a status and the plain-text body the client receives.
///
/// Database and pool errors convert with `?` and become a logged `500`. A `NotFound` that means
/// something specific, such as a missing friendship, is mapped explicitly with [`ApiError::not_found`]
/// so it keeps its message.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    /// Logs the cause inside the request's span and returns a `500` that does not reveal it.
    pub fn internal(error: impl Display) -> Self {
        tracing::error!(%error, "request failed");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            INTERNAL_SERVER_ERROR_MESSAGE,
        )
    }

    /// For `map_err` on a query whose `NotFound` has a specific meaning: `NotFound` becomes a `404` with
    /// `message`, and any other error becomes the shared `500`.
    pub fn when_not_found(message: &'static str) -> impl FnOnce(DieselError) -> Self {
        move |error| match error {
            DieselError::NotFound => Self::not_found(message),
            error => error.into(),
        }
    }

    /// For `map_err` on a write that a unique constraint can reject: the violation becomes a `409` with
    /// `message`, and any other error becomes the shared `500`.
    pub fn when_unique_violation(message: &'static str) -> impl FnOnce(DieselError) -> Self {
        move |error| match error {
            DieselError::DatabaseError(DatabaseErrorKind::UniqueViolation, _) => {
                Self::conflict(message)
            }
            error => error.into(),
        }
    }

    /// For `map_err` on reading a multipart upload: logs the cause and returns `400` with `message`.
    pub fn invalid_upload(message: &'static str) -> impl FnOnce(MultipartError) -> Self {
        move |error| {
            tracing::warn!(%error, "{message}");
            Self::bad_request(message)
        }
    }

    /// For `map_err` on an object storage call: logs the cause and returns `503` with `message`.
    pub fn storage_unavailable<E: Display>(message: &'static str) -> impl FnOnce(E) -> Self {
        move |error| {
            tracing::error!(%error, "{message}");
            Self::new(StatusCode::SERVICE_UNAVAILABLE, message)
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, self.message).into_response()
    }
}

impl From<diesel::result::Error> for ApiError {
    fn from(error: diesel::result::Error) -> Self {
        Self::internal(error)
    }
}

impl From<PoolError> for ApiError {
    fn from(error: PoolError) -> Self {
        Self::internal(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_violation() -> DieselError {
        DieselError::DatabaseError(
            DatabaseErrorKind::UniqueViolation,
            Box::new(String::from("duplicate key")),
        )
    }

    #[test]
    fn a_specific_not_found_keeps_its_message_and_other_errors_are_500() {
        let missing = ApiError::when_not_found("Friendship not found")(DieselError::NotFound);
        let failed =
            ApiError::when_not_found("Friendship not found")(DieselError::BrokenTransactionManager);

        assert_eq!(
            (missing.status, missing.message.as_str()),
            (StatusCode::NOT_FOUND, "Friendship not found")
        );
        assert_eq!(
            (failed.status, failed.message.as_str()),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                INTERNAL_SERVER_ERROR_MESSAGE
            )
        );
    }

    #[test]
    fn a_unique_violation_is_a_conflict_and_other_errors_are_500() {
        let duplicate =
            ApiError::when_unique_violation("Nickname already exists")(unique_violation());
        let missing =
            ApiError::when_unique_violation("Nickname already exists")(DieselError::NotFound);

        assert_eq!(
            (duplicate.status, duplicate.message.as_str()),
            (StatusCode::CONFLICT, "Nickname already exists")
        );
        assert_eq!(missing.status, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
