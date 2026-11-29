//! Admin API for the openmeet-admin panel. Every route needs the `admin.access` permission; routes that
//! change users or roles also need the matching manage permission, and deleting a user needs `admin.users.delete`.

mod accounts;
mod overview;
mod rooms;

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, patch},
};
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use serde::Serialize;
use uuid::Uuid;

use crate::{
    AppState,
    auth::{self, AdminUser},
    schema::users,
};

type ApiResult<T> = Result<Json<T>, (StatusCode, String)>;

pub fn admin_routes() -> Router<AppState> {
    Router::new()
        .route("/me", get(me))
        .route("/overview", get(overview::get_overview))
        .route("/rooms", get(rooms::list_live_rooms))
        .route("/users", get(accounts::list_users))
        .route(
            "/users/{id}",
            patch(accounts::update_user).delete(accounts::delete_user),
        )
        .merge(auth::permissions::admin_routes())
}

fn internal_error(error: impl std::fmt::Display) -> (StatusCode, String) {
    tracing::error!(%error, "Admin API error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal server error".to_string(),
    )
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminMeResponse {
    id: Uuid,
    email: String,
    name: String,
    nickname: String,
    role: String,
    permissions: Vec<String>,
}

// GET /admin/me
async fn me(State(state): State<AppState>, admin: AdminUser) -> ApiResult<AdminMeResponse> {
    let mut conn = state.pool.get().await.map_err(internal_error)?;
    let (email, name, nickname): (String, String, String) = users::table
        .find(admin.id())
        .select((users::email, users::name, users::nickname))
        .first(&mut conn)
        .await
        .map_err(internal_error)?;
    Ok(Json(AdminMeResponse {
        id: admin.id(),
        email,
        name,
        nickname,
        role: admin.role().to_string(),
        permissions: admin.permission_keys(),
    }))
}
