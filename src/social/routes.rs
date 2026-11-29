use axum::Router;

use super::{
    badges, conversations, events, friends, gifs, groups::group_and_message_routes, link_previews,
    messages, notifications, presence, users,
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
        .nest("/link-previews", link_previews::routes())
        .nest("/gifs", gifs::routes())
        .nest(
            "/conversations",
            conversations::routes()
                .merge(group_and_message_routes())
                .merge(messages::routes()),
        )
}
