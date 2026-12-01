use axum::{
    Router,
    routing::{get, post},
};

use super::handlers::{
    get_meeting_session, get_room_presence, get_room_summary, list_meeting_sessions,
    mark_meeting_read, mark_meeting_unread,
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_meeting_sessions))
        .route("/{id}", get(get_meeting_session))
        .route("/{id}/read", post(mark_meeting_read))
        .route("/{id}/unread", post(mark_meeting_unread))
        .route("/rooms/{room_ref}/summary", get(get_room_summary))
        .route("/rooms/{room_id}/presence", get(get_room_presence))
}
