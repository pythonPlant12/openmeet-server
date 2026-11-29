use axum::{Router, routing::get};

use super::handlers::{get_link_preview, get_link_preview_image};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(get_link_preview))
        .route("/image", get(get_link_preview_image))
}
