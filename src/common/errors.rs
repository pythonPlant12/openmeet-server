//! The error type every handler returns. The body stays plain text, the contract the clients read today.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};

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

    /// Logs the cause inside the request's span and returns a `500` that does not reveal it.
    pub fn internal(error: impl std::fmt::Display) -> Self {
        tracing::error!(%error, "request failed");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            INTERNAL_SERVER_ERROR_MESSAGE,
        )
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

/// Lets handlers that return `ApiError` call code that still returns `(StatusCode, String)`, and the
/// other way round, while features move to `ApiError`. Both conversions go once every feature has moved.
impl From<(StatusCode, String)> for ApiError {
    fn from((status, message): (StatusCode, String)) -> Self {
        Self::new(status, message)
    }
}

impl From<ApiError> for (StatusCode, String) {
    fn from(error: ApiError) -> Self {
        (error.status, error.message)
    }
}
