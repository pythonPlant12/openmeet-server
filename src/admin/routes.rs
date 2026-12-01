use axum::{Router, routing::get};

use super::handlers::{get_overview, me};
use crate::{AppState, auth, rooms, social};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/me", get(me))
        .route("/overview", get(get_overview))
        .merge(social::users::admin_routes())
        .merge(auth::permissions::admin_routes())
        .merge(rooms::meetings::admin_routes())
}
