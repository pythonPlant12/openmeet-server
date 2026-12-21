use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};

use super::{
    avatars::MAX_AVATAR_UPLOAD_BYTES,
    handlers::{
        get_self_profile, get_user_avatar, get_user_profile, get_user_profile_by_nickname,
        remove_avatar, search_users, update_self_profile, upload_avatar,
    },
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/users", get(search_users))
        .route("/users/{id}/profile", get(get_user_profile))
        .route(
            "/users/by-nickname/{nickname}/profile",
            get(get_user_profile_by_nickname),
        )
        .route("/users/{id}/avatar", get(get_user_avatar))
        .route(
            "/me/profile",
            get(get_self_profile).patch(update_self_profile),
        )
        .route(
            "/me/profile/avatar",
            post(upload_avatar)
                .delete(remove_avatar)
                .layer(DefaultBodyLimit::max(MAX_AVATAR_UPLOAD_BYTES)),
        )
}
