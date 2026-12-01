use axum::{Router, routing::post};

use super::handlers::update_presence;
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new().route("/", post(update_presence))
}
