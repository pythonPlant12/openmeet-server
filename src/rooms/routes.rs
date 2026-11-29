use axum::Router;

use super::meetings;
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new().nest("/meeting-rooms", meetings::routes())
}
