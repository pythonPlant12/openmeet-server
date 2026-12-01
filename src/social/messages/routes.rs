use axum::{
    Router,
    routing::{get, post},
};

use super::{
    attachments,
    handlers::{create_message, list_messages, toggle_message_reaction},
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/{id}/messages", get(list_messages).post(create_message))
        .merge(attachments::routes())
        .route(
            "/{id}/messages/{sequence}/reactions",
            post(toggle_message_reaction),
        )
}
