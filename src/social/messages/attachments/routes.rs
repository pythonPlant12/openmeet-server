use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};

use super::handlers::{
    MAX_ATTACHMENT_REQUEST_BYTES, create_message_with_attachments, get_message_attachment,
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/{id}/messages/attachments",
            post(create_message_with_attachments)
                .layer(DefaultBodyLimit::max(MAX_ATTACHMENT_REQUEST_BYTES)),
        )
        .route(
            "/{id}/attachments/{attachment_id}",
            get(get_message_attachment),
        )
}
