use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{delete, get, post},
};

use super::{
    handlers::{
        create_group, delete_group, get_group_avatar, get_group_info, get_group_info_by_code,
        join_group, join_group_by_code, list_groups, remove_group_avatar, search_groups,
        unlock_group_info, update_group, update_group_policy, upload_group_avatar,
    },
    invitations, members,
};
use crate::{AppState, social::users::services::MAX_AVATAR_UPLOAD_BYTES};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_groups).post(create_group))
        .route("/code/info", post(get_group_info_by_code))
        .route("/code/join", post(join_group_by_code))
        .route("/search", get(search_groups))
        .route("/{id}/info", get(get_group_info))
        .route("/{id}/unlock", post(unlock_group_info))
        .route("/{id}/join", post(join_group))
        .route("/{id}/policy", post(update_group_policy))
        .route(
            "/{id}/avatar",
            get(get_group_avatar)
                .post(upload_group_avatar)
                .delete(remove_group_avatar)
                .layer(DefaultBodyLimit::max(MAX_AVATAR_UPLOAD_BYTES)),
        )
        .merge(members::routes())
        .merge(invitations::routes())
        .route("/{id}", delete(delete_group).patch(update_group))
}
