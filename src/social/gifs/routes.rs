use axum::{Router, routing::get};

use super::handlers::{get_gif_image, search_gifs};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(search_gifs))
        .route("/{id}/image", get(get_gif_image))
}
