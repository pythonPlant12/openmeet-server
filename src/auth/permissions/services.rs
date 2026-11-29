use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::models::Permission;
use crate::{
    common::ApiResult,
    schema::{role_permissions, users},
};

/// Whether the user's role holds `permission`. A building block: the caller decides what a `false`
/// means for its request.
pub(crate) async fn has_permission(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    permission: Permission,
) -> QueryResult<bool> {
    diesel::select(diesel::dsl::exists(
        users::table
            .inner_join(role_permissions::table.on(role_permissions::role_name.eq(users::role)))
            .filter(users::id.eq(user_id))
            .filter(role_permissions::permission_key.eq(permission.key())),
    ))
    .get_result(conn)
    .await
}

/// Fails with 403 and the permission's denied message when the user's role does not hold `permission`.
pub(crate) async fn require_permission(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    permission: Permission,
) -> ApiResult<()> {
    if has_permission(conn, user_id, permission).await? {
        Ok(())
    } else {
        Err(permission.denied())
    }
}

/// Every permission key the user's role holds, sorted.
pub(crate) async fn user_permissions(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<Vec<String>> {
    users::table
        .inner_join(role_permissions::table.on(role_permissions::role_name.eq(users::role)))
        .filter(users::id.eq(user_id))
        .select(role_permissions::permission_key)
        .order(role_permissions::permission_key.asc())
        .load(conn)
        .await
}

/// Every permission key `role` holds, sorted.
pub(crate) async fn role_permission_keys(
    conn: &mut AsyncPgConnection,
    role: &str,
) -> QueryResult<Vec<String>> {
    role_permissions::table
        .filter(role_permissions::role_name.eq(role))
        .select(role_permissions::permission_key)
        .order(role_permissions::permission_key.asc())
        .load(conn)
        .await
}
