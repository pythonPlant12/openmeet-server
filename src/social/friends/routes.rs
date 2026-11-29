use axum::{
    Router,
    routing::{delete, get, post},
};

use super::handlers::{
    accept_friend_request, create_friend_request, delete_friendship, list_friends,
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_friends).post(create_friend_request))
        .route("/{id}", delete(delete_friendship))
        .route("/{id}/accept", post(accept_friend_request))
}
