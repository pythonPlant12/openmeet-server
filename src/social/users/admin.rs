//! The user-management admin API: list users, change a user's role, and delete an account. Every route
//! needs `admin.access`; role changes need `admin.users.manage` and deletion needs `admin.users.delete`.
//! An admin manages only users whose roles hold nothing the admin lacks.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, patch},
};
use chrono::{DateTime, NaiveDateTime, Utc};
use diesel::{dsl::count_star, prelude::*};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::{
    deletion::delete_account,
    serializers::{ManagedUserResponse, UpdateUserRequest, UsersPage, UsersQuery},
};
use crate::{
    AppState,
    auth::{
        self, AdminUser,
        models::DELETED_USER_ID,
        permissions::{models::Permission, services::role_permission_keys},
    },
    common::{ApiError, ApiResult},
    schema::{roles, user_presence, users},
};

const DEFAULT_PAGE_SIZE: i64 = 25;
const MAX_PAGE_SIZE: i64 = 100;
const MAX_SEARCH_LENGTH: usize = 100;

pub(crate) fn admin_routes() -> Router<AppState> {
    Router::new()
        .route("/users", get(list_users))
        .route("/users/{id}", patch(update_user).delete(delete_user))
}

type ManagedUserRow = (
    Uuid,
    String,
    String,
    String,
    String,
    String,
    NaiveDateTime,
    Option<DateTime<Utc>>,
);

impl From<ManagedUserRow> for ManagedUserResponse {
    fn from(row: ManagedUserRow) -> Self {
        let (id, email, name, nickname, role, status, created_at, last_seen_at) = row;
        Self {
            id,
            email,
            name,
            nickname,
            role,
            status,
            created_at,
            last_seen_at,
        }
    }
}

macro_rules! managed_user_columns {
    () => {
        (
            users::id,
            users::email,
            users::name,
            users::nickname,
            users::role,
            users::status,
            users::created_at,
            user_presence::last_seen_at.nullable(),
        )
    };
}

// GET /admin/users
async fn list_users(
    State(state): State<AppState>,
    _admin: AdminUser,
    Query(query): Query<UsersQuery>,
) -> ApiResult<Json<UsersPage>> {
    let mut conn = state.pool.get().await?;
    let page = query.page.unwrap_or(1).max(1);
    let page_size = query
        .page_size
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .clamp(1, MAX_PAGE_SIZE);
    let search = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|search| !search.is_empty())
        .map(|search| {
            let search: String = search.chars().take(MAX_SEARCH_LENGTH).collect();
            format!("%{}%", escape_like(&search))
        });
    let role = query.role.filter(|role| !role.is_empty());

    let filtered = || {
        let mut statement = users::table
            .left_join(user_presence::table.on(user_presence::user_id.eq(users::id)))
            .filter(users::id.ne(DELETED_USER_ID))
            .into_boxed();
        if let Some(pattern) = &search {
            statement = statement.filter(
                users::email
                    .ilike(pattern.clone())
                    .or(users::name.ilike(pattern.clone()))
                    .or(users::nickname.ilike(pattern.clone())),
            );
        }
        if let Some(role) = &role {
            statement = statement.filter(users::role.eq(role.clone()));
        }
        statement
    };

    let total = filtered()
        .select(count_star())
        .get_result(&mut conn)
        .await?;
    let users = filtered()
        .select(managed_user_columns!())
        .order((users::created_at.desc(), users::id.asc()))
        .limit(page_size)
        .offset((page - 1) * page_size)
        .load::<ManagedUserRow>(&mut conn)
        .await?
        .into_iter()
        .map(ManagedUserResponse::from)
        .collect();

    Ok(Json(UsersPage {
        users,
        total,
        page,
        page_size,
    }))
}

// PATCH /admin/users/{id}
async fn update_user(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(user_id): Path<Uuid>,
    Json(request): Json<UpdateUserRequest>,
) -> ApiResult<Json<ManagedUserResponse>> {
    admin.require(Permission::AdminUsersManage)?;
    let mut conn = state.pool.get().await?;
    if admin.id() == user_id {
        return Err(ApiError::bad_request("You cannot change your own role"));
    }

    let current_role = managed_user_role(&mut conn, user_id).await?;
    let role_exists: bool = diesel::select(diesel::dsl::exists(
        roles::table.filter(roles::name.eq(&request.role)),
    ))
    .get_result(&mut conn)
    .await?;
    if !role_exists {
        return Err(ApiError::bad_request("Role does not exist"));
    }

    // Only manage users whose current and new roles hold nothing the admin lacks.
    let current_permissions = role_permission_keys(&mut conn, &current_role).await?;
    let new_permissions = role_permission_keys(&mut conn, &request.role).await?;
    admin.require_all(&current_permissions)?;
    admin.require_all(&new_permissions)?;

    auth::services::set_role(&mut conn, user_id, &request.role).await?;
    if !new_permissions
        .iter()
        .any(|key| key == Permission::AppLogin.key())
    {
        auth::services::end_sessions(&mut conn, user_id).await?;
    }
    tracing::info!(admin_id = %admin.id(), %user_id, role = %request.role, "Admin changed user role");

    Ok(Json(load_user(&mut conn, user_id).await?))
}

// DELETE /admin/users/{id}
async fn delete_user(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(user_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    admin.require(Permission::AdminUsersDelete)?;
    let mut conn = state.pool.get().await?;
    if admin.id() == user_id {
        return Err(ApiError::bad_request("You cannot delete your own account"));
    }

    // Only delete users whose role holds nothing the admin lacks, as for role changes.
    let role = managed_user_role(&mut conn, user_id).await?;
    let permissions = role_permission_keys(&mut conn, &role).await?;
    admin.require_all(&permissions)?;
    drop(conn);

    delete_account(&state, user_id).await?;
    tracing::info!(admin_id = %admin.id(), %user_id, "Admin deleted user account");
    Ok(StatusCode::NO_CONTENT)
}

/// The role of a user the admin panel may manage. The deleted user placeholder is not one.
async fn managed_user_role(conn: &mut AsyncPgConnection, user_id: Uuid) -> ApiResult<String> {
    users::table
        .find(user_id)
        .filter(users::id.ne(DELETED_USER_ID))
        .select(users::role)
        .first(conn)
        .await
        .optional()?
        .ok_or_else(|| ApiError::not_found("User not found"))
}

async fn load_user(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<ManagedUserResponse> {
    users::table
        .left_join(user_presence::table.on(user_presence::user_id.eq(users::id)))
        .filter(users::id.eq(user_id))
        .select(managed_user_columns!())
        .first::<ManagedUserRow>(conn)
        .await
        .map(ManagedUserResponse::from)
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

#[cfg(test)]
mod tests {
    use super::escape_like;

    #[test]
    fn escapes_like_wildcards() {
        assert_eq!(escape_like(r"50%_off\"), r"50\%\_off\\");
    }
}
