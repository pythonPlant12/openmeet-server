//! The roles admin API: list the permission catalog, and create, edit, and delete roles. Every route
//! needs `admin.access`, and changes need `admin.roles.manage`.

use std::collections::{BTreeSet, HashMap};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, patch},
};
use chrono::{DateTime, Utc};
use diesel::{dsl::count_star, prelude::*};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use super::{
    models::Permission,
    serializers::{CreateRoleRequest, PermissionResponse, RoleResponse, UpdateRoleRequest},
    services::role_permission_keys,
};
use crate::{
    AppState,
    auth::{AdminUser, models::DELETED_USER_ID},
    common::{ApiError, ApiResult},
    schema::{permissions, role_permissions, roles, users},
};

/// The admin role keeps every permission, so the panel always has someone who can manage it.
const ADMIN_ROLE: &str = "admin";
const MAX_DESCRIPTION_LENGTH: usize = 255;

pub(crate) fn admin_routes() -> Router<AppState> {
    Router::new()
        .route("/permissions", get(list_permissions))
        .route("/roles", get(list_roles).post(create_role))
        .route("/roles/{name}", patch(update_role).delete(delete_role))
}

// GET /admin/permissions
async fn list_permissions(
    State(state): State<AppState>,
    _admin: AdminUser,
) -> ApiResult<Json<Vec<PermissionResponse>>> {
    let mut conn = state.pool.get().await?;
    let rows: Vec<(String, String)> = permissions::table
        .select((permissions::key, permissions::description))
        .load(&mut conn)
        .await?;
    let mut descriptions: HashMap<String, String> = rows.into_iter().collect();

    // Keep the catalog order from the code: app permissions first, then admin permissions.
    Ok(Json(
        Permission::ALL
            .into_iter()
            .filter_map(|permission| {
                descriptions
                    .remove(permission.key())
                    .map(|description| PermissionResponse {
                        key: permission.key().to_string(),
                        description,
                    })
            })
            .collect(),
    ))
}

// GET /admin/roles
async fn list_roles(
    State(state): State<AppState>,
    _admin: AdminUser,
) -> ApiResult<Json<Vec<RoleResponse>>> {
    let mut conn = state.pool.get().await?;
    load_roles(&mut conn, None).await.map(Json)
}

// POST /admin/roles
async fn create_role(
    State(state): State<AppState>,
    admin: AdminUser,
    Json(request): Json<CreateRoleRequest>,
) -> ApiResult<(StatusCode, Json<RoleResponse>)> {
    admin.require(Permission::AdminRolesManage)?;
    let mut conn = state.pool.get().await?;
    let name = validate_role_name(&request.name)?;
    let description = validate_description(&request.description)?;
    let permissions = validate_permissions(&request.permissions)?;
    admin.require_all(&permissions)?;

    let role_name = name.clone();
    conn.transaction(async move |conn| {
        diesel::insert_into(roles::table)
            .values((
                roles::name.eq(&role_name),
                roles::description.eq(&description),
            ))
            .execute(conn)
            .await?;
        replace_permissions(conn, &role_name, &permissions).await
    })
    .await
    .map_err(|error| match error {
        diesel::result::Error::DatabaseError(
            diesel::result::DatabaseErrorKind::UniqueViolation,
            _,
        ) => ApiError::new(StatusCode::CONFLICT, "A role with this name already exists"),
        error => error.into(),
    })?;
    tracing::info!(admin_id = %admin.id(), role = %name, "Admin created role");

    let role = load_role(&mut conn, &name).await?;
    Ok((StatusCode::CREATED, Json(role)))
}

// PATCH /admin/roles/{name}
async fn update_role(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(name): Path<String>,
    Json(request): Json<UpdateRoleRequest>,
) -> ApiResult<Json<RoleResponse>> {
    admin.require(Permission::AdminRolesManage)?;
    let mut conn = state.pool.get().await?;
    ensure_role_exists(&mut conn, &name).await?;
    let description = request
        .description
        .as_deref()
        .map(validate_description)
        .transpose()?;
    let permissions = request
        .permissions
        .as_deref()
        .map(validate_permissions)
        .transpose()?;

    if let Some(permissions) = &permissions {
        if name == ADMIN_ROLE {
            return Err(ApiError::bad_request(
                "The admin role always has every permission",
            ));
        }
        // Editing your own role could remove your own access to the panel.
        if name == admin.role() {
            return Err(ApiError::bad_request(
                "You cannot change the permissions of your own role",
            ));
        }
        let current = role_permission_keys(&mut conn, &name).await?;
        admin.require_all(permissions)?;
        admin.require_all(&current)?;
    }

    let role_name = name.clone();
    conn.transaction(async move |conn| {
        if let Some(description) = &description {
            diesel::update(roles::table.find(&role_name))
                .set(roles::description.eq(description))
                .execute(conn)
                .await?;
        }
        if let Some(permissions) = &permissions {
            replace_permissions(conn, &role_name, permissions).await?;
        }
        diesel::update(roles::table.find(&role_name))
            .set(roles::updated_at.eq(Utc::now()))
            .execute(conn)
            .await
            .map(|_| ())
    })
    .await?;
    tracing::info!(admin_id = %admin.id(), role = %name, "Admin updated role");

    load_role(&mut conn, &name).await.map(Json)
}

// DELETE /admin/roles/{name}
async fn delete_role(
    State(state): State<AppState>,
    admin: AdminUser,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    admin.require(Permission::AdminRolesManage)?;
    let mut conn = state.pool.get().await?;
    let is_system: bool = roles::table
        .find(&name)
        .select(roles::is_system)
        .first(&mut conn)
        .await
        .optional()?
        .ok_or_else(role_not_found)?;
    if is_system {
        return Err(ApiError::bad_request("System roles cannot be deleted"));
    }
    let current = role_permission_keys(&mut conn, &name).await?;
    admin.require_all(&current)?;

    let assigned: i64 = users::table
        .filter(users::role.eq(&name))
        .select(count_star())
        .get_result(&mut conn)
        .await?;
    if assigned > 0 {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!("Move the {assigned} users with this role to another role first"),
        ));
    }

    // users.role restricts deletes, so a user assigned after the count above makes this fail safely.
    diesel::delete(roles::table.find(&name))
        .execute(&mut conn)
        .await
        .map_err(|error| match error {
            diesel::result::Error::DatabaseError(
                diesel::result::DatabaseErrorKind::ForeignKeyViolation,
                _,
            ) => ApiError::new(StatusCode::CONFLICT, "Users still have this role"),
            error => error.into(),
        })?;
    tracing::info!(admin_id = %admin.id(), role = %name, "Admin deleted role");

    Ok(StatusCode::NO_CONTENT)
}

async fn replace_permissions(
    conn: &mut AsyncPgConnection,
    role: &str,
    permissions: &BTreeSet<String>,
) -> QueryResult<()> {
    diesel::delete(role_permissions::table.filter(role_permissions::role_name.eq(role)))
        .execute(conn)
        .await?;
    let rows: Vec<_> = permissions
        .iter()
        .map(|key| {
            (
                role_permissions::role_name.eq(role),
                role_permissions::permission_key.eq(key),
            )
        })
        .collect();
    if !rows.is_empty() {
        diesel::insert_into(role_permissions::table)
            .values(&rows)
            .execute(conn)
            .await?;
    }
    Ok(())
}

async fn ensure_role_exists(conn: &mut AsyncPgConnection, name: &str) -> ApiResult<()> {
    let exists: bool = diesel::select(diesel::dsl::exists(roles::table.find(name)))
        .get_result(conn)
        .await?;
    if exists {
        Ok(())
    } else {
        Err(role_not_found())
    }
}

async fn load_role(conn: &mut AsyncPgConnection, name: &str) -> ApiResult<RoleResponse> {
    load_roles(conn, Some(name))
        .await?
        .pop()
        .ok_or_else(role_not_found)
}

async fn load_roles(
    conn: &mut AsyncPgConnection,
    only: Option<&str>,
) -> ApiResult<Vec<RoleResponse>> {
    let mut statement = roles::table
        .select((
            roles::name,
            roles::description,
            roles::is_system,
            roles::created_at,
            roles::updated_at,
        ))
        .order((roles::is_system.desc(), roles::name.asc()))
        .into_boxed();
    if let Some(name) = only {
        statement = statement.filter(roles::name.eq(name));
    }
    let rows: Vec<(String, String, bool, DateTime<Utc>, DateTime<Utc>)> =
        statement.load(conn).await?;
    let names: Vec<&String> = rows.iter().map(|(name, ..)| name).collect();

    let mut permissions: HashMap<String, Vec<String>> = HashMap::new();
    let permission_rows: Vec<(String, String)> = role_permissions::table
        .filter(role_permissions::role_name.eq_any(&names))
        .select((
            role_permissions::role_name,
            role_permissions::permission_key,
        ))
        .order(role_permissions::permission_key.asc())
        .load(conn)
        .await?;
    for (role, key) in permission_rows {
        permissions.entry(role).or_default().push(key);
    }
    let user_counts: HashMap<String, i64> = users::table
        .filter(users::id.ne(DELETED_USER_ID))
        .filter(users::role.eq_any(&names))
        .group_by(users::role)
        .select((users::role, count_star()))
        .load::<(String, i64)>(conn)
        .await?
        .into_iter()
        .collect();

    Ok(rows
        .into_iter()
        .map(
            |(name, description, is_system, created_at, updated_at)| RoleResponse {
                is_locked: name == ADMIN_ROLE,
                permissions: permissions.remove(&name).unwrap_or_default(),
                user_count: user_counts.get(&name).copied().unwrap_or(0),
                name,
                description,
                is_system,
                created_at,
                updated_at,
            },
        )
        .collect())
}

fn validate_role_name(name: &str) -> ApiResult<String> {
    let name = name.trim().to_lowercase();
    let mut characters = name.chars();
    let valid = (2..=50).contains(&name.len())
        && characters
            .next()
            .is_some_and(|first| first.is_ascii_lowercase())
        && characters.all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || character == '_'
                || character == '-'
        });
    if valid {
        Ok(name)
    } else {
        Err(ApiError::bad_request(
            "Role names are 2 to 50 lowercase letters, numbers, hyphens, or underscores and start with a letter",
        ))
    }
}

fn validate_description(description: &str) -> ApiResult<String> {
    let description = description.trim();
    if description.chars().count() > MAX_DESCRIPTION_LENGTH {
        return Err(ApiError::bad_request(format!(
            "Descriptions are at most {MAX_DESCRIPTION_LENGTH} characters"
        )));
    }
    Ok(description.to_string())
}

fn validate_permissions(keys: &[String]) -> ApiResult<BTreeSet<String>> {
    keys.iter()
        .map(|key| {
            Permission::from_key(key)
                .map(|permission| permission.key().to_string())
                .ok_or_else(|| ApiError::bad_request(format!("Unknown permission: {key}")))
        })
        .collect()
}

fn role_not_found() -> ApiError {
    ApiError::not_found("Role not found")
}

#[cfg(test)]
mod tests {
    use super::{validate_permissions, validate_role_name};

    #[test]
    fn role_names_are_normalized_slugs() {
        assert_eq!(validate_role_name(" Moderator ").unwrap(), "moderator");
        assert_eq!(
            validate_role_name("support-tier_2").unwrap(),
            "support-tier_2"
        );
        assert!(validate_role_name("a").is_err());
        assert!(validate_role_name("2fast").is_err());
        assert!(validate_role_name("has space").is_err());
        assert!(validate_role_name(&"a".repeat(51)).is_err());
    }

    #[test]
    fn unknown_permissions_are_rejected_and_duplicates_collapse() {
        let keys = vec!["app.login".to_string(), "app.login".to_string()];
        assert_eq!(validate_permissions(&keys).unwrap().len(), 1);
        assert!(validate_permissions(&["admin.everything".to_string()]).is_err());
    }
}
