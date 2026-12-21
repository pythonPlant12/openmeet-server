use axum::{
    Router,
    routing::{get, post},
};

use super::{
    handlers::{
        get_conversation, hide_direct_conversation, list_conversations,
        list_direct_message_requests, mark_conversation_read, mark_conversation_unread,
        mark_conversations_delivered, open_direct_conversation, pin_conversation,
        respond_to_direct_message_request, unpin_conversation,
    },
    shared_media,
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_conversations))
        .route("/delivered", post(mark_conversations_delivered))
        .route("/direct/requests", get(list_direct_message_requests))
        .route("/direct/{user_id}", post(open_direct_conversation))
        .route(
            "/direct/requests/{id}/respond",
            post(respond_to_direct_message_request),
        )
        .merge(shared_media::routes())
        .route("/{id}/read", post(mark_conversation_read))
        .route("/{id}/unread", post(mark_conversation_unread))
        .route("/{id}/pin", post(pin_conversation))
        .route("/{id}/unpin", post(unpin_conversation))
        .route(
            "/{id}",
            get(get_conversation).delete(hide_direct_conversation),
        )
}
