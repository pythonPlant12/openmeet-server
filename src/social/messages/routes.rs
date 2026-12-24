use axum::{
    Router,
    routing::{get, patch, post},
};

use super::{
    attachments,
    handlers::{
        create_message, edit_message, list_messages, mark_message_edit_read,
        toggle_message_reaction,
    },
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/{id}/messages", get(list_messages).post(create_message))
        .route("/{id}/messages/{sequence}", patch(edit_message))
        .route(
            "/{id}/messages/{sequence}/edit/read",
            post(mark_message_edit_read),
        )
        .merge(attachments::routes())
        .route(
            "/{id}/messages/{sequence}/reactions",
            post(toggle_message_reaction),
        )
}
