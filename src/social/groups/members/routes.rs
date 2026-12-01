use axum::{
    Router,
    routing::{delete, get, post},
};

use super::handlers::{
    add_group_member, leave_group, list_group_candidates, list_group_members, remove_group_member,
    update_group_member_role,
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/{id}/leave", post(leave_group))
        .route(
            "/{id}/members",
            get(list_group_members).post(add_group_member),
        )
        .route("/{id}/candidates", get(list_group_candidates))
        .route("/{id}/members/{user_id}", delete(remove_group_member))
        .route(
            "/{id}/members/{user_id}/role",
            post(update_group_member_role),
        )
}
