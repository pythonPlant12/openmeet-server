use axum::{Router, routing::get};

use super::handlers::social_events_handler;
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new().route("/", get(social_events_handler))
}
