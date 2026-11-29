use axum::{Router, routing::post};

use super::{
    badges, call_session_routes, conversation_routes, events, friends, gifs, link_previews,
    notifications, presence, start_call_session, users,
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .nest("/friends", friends::routes())
        .merge(users::routes())
        .nest("/presence", presence::routes())
        .nest("/events", events::routes())
        .nest("/notifications", notifications::routes())
        .nest("/badges", badges::routes())
        .route(
            "/conversations/{id}/call-sessions",
            post(start_call_session),
        )
        .nest("/call-sessions", call_session_routes())
        .nest("/link-previews", link_previews::routes())
        .nest("/gifs", gifs::routes())
        .nest("/conversations", conversation_routes())
}
