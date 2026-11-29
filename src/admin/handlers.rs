use axum::{Json, extract::State};
use chrono::{Duration, Utc};
use diesel::{dsl::count_star, prelude::*};
use diesel_async::RunQueryDsl;

use super::serializers::{AdminMeResponse, OverviewResponse, RoleCount};
use crate::{
    AppState,
    auth::{AdminUser, models::DELETED_USER_ID},
    common::ApiResult,
    schema::{conversation_messages, meeting_participants, meeting_sessions, user_presence, users},
    social::presence::services::ONLINE_WINDOW_SECONDS,
};

// GET /admin/me
pub(super) async fn me(
    State(state): State<AppState>,
    admin: AdminUser,
) -> ApiResult<Json<AdminMeResponse>> {
    let mut conn = state.pool.get().await?;
    let (email, name, nickname): (String, String, String) = users::table
        .find(admin.id())
        .select((users::email, users::name, users::nickname))
        .first(&mut conn)
        .await?;
    Ok(Json(AdminMeResponse {
        id: admin.id(),
        email,
        name,
        nickname,
        role: admin.role().to_string(),
        permissions: admin.permission_keys(),
    }))
}

// GET /admin/overview
pub(super) async fn get_overview(
    State(state): State<AppState>,
    _admin: AdminUser,
) -> ApiResult<Json<OverviewResponse>> {
    let mut conn = state.pool.get().await?;
    let now = Utc::now();
    let day_ago = now - Duration::hours(24);

    let users_total = users::table
        .filter(users::id.ne(DELETED_USER_ID))
        .select(count_star())
        .get_result(&mut conn)
        .await?;
    // users.created_at is a naive UTC timestamp.
    let users_new_last_7_days = users::table
        .filter(users::id.ne(DELETED_USER_ID))
        .filter(users::created_at.gt((now - Duration::days(7)).naive_utc()))
        .select(count_star())
        .get_result(&mut conn)
        .await?;
    let users_online = user_presence::table
        .filter(user_presence::last_seen_at.gt(now - Duration::seconds(ONLINE_WINDOW_SECONDS)))
        .select(count_star())
        .get_result(&mut conn)
        .await?;
    let live_rooms = meeting_sessions::table
        .filter(meeting_sessions::ended_at.is_null())
        .select(count_star())
        .get_result(&mut conn)
        .await?;
    let live_participants = meeting_participants::table
        .inner_join(meeting_sessions::table)
        .filter(meeting_sessions::ended_at.is_null())
        .filter(meeting_participants::left_at.is_null())
        .select(count_star())
        .get_result(&mut conn)
        .await?;
    let meetings_last_24_hours = meeting_sessions::table
        .filter(meeting_sessions::started_at.gt(day_ago))
        .select(count_star())
        .get_result(&mut conn)
        .await?;
    let messages_last_24_hours = conversation_messages::table
        .filter(conversation_messages::created_at.gt(day_ago))
        .select(count_star())
        .get_result(&mut conn)
        .await?;
    let users_by_role = users::table
        .filter(users::id.ne(DELETED_USER_ID))
        .group_by(users::role)
        .select((users::role, count_star()))
        .order(users::role.asc())
        .load::<(String, i64)>(&mut conn)
        .await?
        .into_iter()
        .map(|(role, users)| RoleCount { role, users })
        .collect();

    Ok(Json(OverviewResponse {
        users_total,
        users_new_last_7_days,
        users_online,
        live_rooms,
        live_participants,
        meetings_last_24_hours,
        messages_last_24_hours,
        users_by_role,
    }))
}
