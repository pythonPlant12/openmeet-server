use axum::{Router, routing::get};

use super::handlers::get_badges;
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new().route("/", get(get_badges))
}
