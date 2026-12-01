use axum::{
    Router,
    routing::{get, post},
};

use super::handlers::{list_notifications, mark_notification_read};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_notifications))
        .route("/{id}/read", post(mark_notification_read))
}
