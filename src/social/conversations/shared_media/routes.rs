use axum::{Router, routing::get};

use super::handlers::{list_shared_media, shared_media_counts};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/{id}/shared", get(list_shared_media))
        .route("/{id}/shared/counts", get(shared_media_counts))
}
