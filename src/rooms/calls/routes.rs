use axum::{
    Router,
    routing::{get, post},
};

use super::handlers::{
    cancel_call_session, get_call_session, list_incoming_call_sessions, respond_to_call_session,
    start_call_session,
};
use crate::AppState;

/// Merged at the rooms root: a call starts under its conversation's URL, and the rest of its lifecycle
/// lives under `/call-sessions`.
pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/conversations/{id}/call-sessions",
            post(start_call_session),
        )
        .route("/call-sessions/incoming", get(list_incoming_call_sessions))
        .route("/call-sessions/{id}", get(get_call_session))
        .route("/call-sessions/{id}/respond", post(respond_to_call_session))
        .route("/call-sessions/{id}/cancel", post(cancel_call_session))
}
