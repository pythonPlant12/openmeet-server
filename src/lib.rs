pub mod admin;
pub mod auth;
pub mod common;
pub mod db;
pub mod email;
pub mod rooms;
pub mod schema;
pub mod sfu;
pub mod signaling;
pub mod social;
pub mod storage;

use std::sync::Arc;

use axum::{Router, routing::get};
use metrics_exporter_prometheus::PrometheusHandle;

use auth::{GoogleVerifier, GuestPasses, JwtConfig};
use common::http::{cors_layer, with_request_tracing};
use db::DbPool;
use email::EmailService;
use rooms::{MeetingChatGuestUpdates, MeetingRecorder};
use sfu::repository::RoomRepository;
use signaling::handler::websocket_handler;
use social::SocialEventHub;
use storage::ObjectStorage;

#[derive(Clone)]
pub struct AppState {
    pub pool: DbPool,
    pub jwt: JwtConfig,
    pub room_repo: Arc<dyn RoomRepository>,
    pub metrics_handle: PrometheusHandle,
    pub enforce_room_access: bool,
    pub object_storage: Arc<dyn ObjectStorage>,
    pub social_events: SocialEventHub,
    pub meeting_recorder: MeetingRecorder,
    pub email: EmailService,
    /// `None` when `GOOGLE_CLIENT_ID` is not set; Google sign-in then answers 503.
    pub google: Option<GoogleVerifier>,
    /// The meeting chat passes of connected guests, issued and revoked by signaling.
    pub guest_passes: GuestPasses,
    /// Rooms whose guests are about to hear that the meeting chat changed.
    pub meeting_chat_guest_updates: MeetingChatGuestUpdates,
}

impl axum::extract::FromRef<AppState> for Arc<dyn RoomRepository> {
    fn from_ref(state: &AppState) -> Self {
        Arc::clone(&state.room_repo)
    }
}

pub fn build_router(state: AppState) -> Router {
    let router = Router::new()
        .route("/health", get(health_check))
        .route("/ws", get(websocket_handler))
        .route("/metrics", get(metrics_handler))
        .nest("/admin", admin::routes())
        .nest("/auth", auth::routes())
        // Room URLs kept the `/social` prefix they had before rooms became their own context.
        .nest("/social", social::routes().merge(rooms::routes()))
        .layer(cors_layer());

    with_request_tracing(router).with_state(state)
}

async fn health_check() -> &'static str {
    "OK"
}

async fn metrics_handler(axum::extract::State(state): axum::extract::State<AppState>) -> String {
    state.metrics_handle.render()
}
