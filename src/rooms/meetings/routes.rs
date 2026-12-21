use axum::{
    Router,
    routing::{get, post},
};

use super::handlers::{
    check_meeting_room_password, create_meeting_room, get_meeting_room, invite_to_meeting_room,
    list_invitation_candidates, open_meeting_chat, update_meeting_room,
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/", post(create_meeting_room))
        .route(
            "/{room_id}",
            get(get_meeting_room).patch(update_meeting_room),
        )
        .route("/{room_id}/password", post(check_meeting_room_password))
        .route("/{room_id}/candidates", get(list_invitation_candidates))
        .route("/{room_id}/invitations", post(invite_to_meeting_room))
        .route("/{room_id}/chat", post(open_meeting_chat))
}
