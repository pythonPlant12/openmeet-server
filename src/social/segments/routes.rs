use axum::{
    Router,
    routing::{get, patch, post},
};

use super::handlers::{
    add_conversation, create_segment, delete_segment, list_segments, remove_conversation,
    rename_segment,
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_segments).post(create_segment))
        .route("/{id}", patch(rename_segment).delete(delete_segment))
        .route(
            "/{id}/conversations/{conversation_id}",
            post(add_conversation).delete(remove_conversation),
        )
}
