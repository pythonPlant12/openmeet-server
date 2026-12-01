use axum::{
    Router,
    routing::{get, post},
};

use super::handlers::{
    accept_group_invitation, create_group_invitation, decline_group_invitation,
    list_group_invitations,
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/{id}/invitations", post(create_group_invitation))
        .route("/invitations", get(list_group_invitations))
        .route("/invitations/{id}/accept", post(accept_group_invitation))
        .route("/invitations/{id}/decline", post(decline_group_invitation))
}
