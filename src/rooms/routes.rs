use axum::Router;

use super::{history, meetings};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .nest("/meeting-rooms", meetings::routes())
        .nest("/meeting-sessions", history::routes())
}
