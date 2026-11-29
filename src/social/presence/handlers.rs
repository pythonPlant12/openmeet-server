use axum::{extract::State, http::StatusCode};
use chrono::Utc;
use diesel::prelude::*;
use diesel_async::RunQueryDsl;

use crate::{AppState, auth::CurrentUser, common::ApiResult, schema::user_presence};

// POST /social/presence
pub(super) async fn update_presence(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let now = Utc::now();

    diesel::insert_into(user_presence::table)
        .values((
            user_presence::user_id.eq(user_id),
            user_presence::last_seen_at.eq(now),
        ))
        .on_conflict(user_presence::user_id)
        .do_update()
        .set(user_presence::last_seen_at.eq(now))
        .execute(&mut conn)
        .await?;

    Ok(StatusCode::NO_CONTENT)
}
