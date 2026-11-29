use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};

use super::{
    badges::badge_routes,
    call_session_routes, conversation_routes, friends,
    gifs::gif_routes,
    handlers::{
        MAX_AVATAR_UPLOAD_BYTES, get_self_profile, get_user_avatar, get_user_profile,
        remove_avatar, search_users, update_presence, update_self_profile, upload_avatar,
    },
    link_previews::link_preview_routes,
    meeting_rooms::meeting_room_routes,
    meetings::meeting_session_routes,
    notification_routes, social_events_handler, start_call_session,
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .nest("/friends", friends::routes())
        .route("/users", get(search_users))
        .route("/users/{id}/profile", get(get_user_profile))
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
        .route("/presence", post(update_presence))
        .route("/events", get(social_events_handler))
        .nest("/notifications", notification_routes())
        .nest("/badges", badge_routes())
        .route(
            "/conversations/{id}/call-sessions",
            post(start_call_session),
        )
        .nest("/call-sessions", call_session_routes())
        .nest("/meeting-sessions", meeting_session_routes())
        .nest("/meeting-rooms", meeting_room_routes())
        .nest("/link-previews", link_preview_routes())
        .nest("/gifs", gif_routes())
        .nest("/conversations", conversation_routes())
}
