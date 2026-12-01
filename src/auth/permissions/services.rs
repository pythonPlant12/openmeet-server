use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use crate::{
    common::{ApiError, ApiResult},
    schema::{role_permissions, users},
};

/// The permission catalog. Each variant is a row of the `permissions` table, which the roles migration
/// seeds; the code, not the database, decides which permissions exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Permission {
    AppLogin,
    MeetingsCreate,
    MessagesSend,
    AdminAccess,
    AdminUsersManage,
    AdminUsersDelete,
    AdminRolesManage,
}

impl Permission {
    pub(crate) const ALL: [Permission; 7] = [
        Permission::AppLogin,
        Permission::MeetingsCreate,
        Permission::MessagesSend,
        Permission::AdminAccess,
        Permission::AdminUsersManage,
        Permission::AdminUsersDelete,
        Permission::AdminRolesManage,
    ];

    pub(crate) const fn key(self) -> &'static str {
        match self {
            Permission::AppLogin => "app.login",
            Permission::MeetingsCreate => "meetings.create",
            Permission::MessagesSend => "messages.send",
            Permission::AdminAccess => "admin.access",
            Permission::AdminUsersManage => "admin.users.manage",
            Permission::AdminUsersDelete => "admin.users.delete",
            Permission::AdminRolesManage => "admin.roles.manage",
        }
    }

    pub(crate) fn from_key(key: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|permission| permission.key() == key)
    }

    /// The `403` a request gets when the user's role does not hold this permission.
    pub(crate) fn denied(self) -> ApiError {
        ApiError::forbidden(self.denied_message())
    }

    fn denied_message(self) -> &'static str {
        match self {
            Permission::AppLogin => "This account is suspended",
            Permission::MeetingsCreate => "You are not allowed to create meeting rooms",
            Permission::MessagesSend => "You are not allowed to send messages",
            Permission::AdminAccess
            | Permission::AdminUsersManage
            | Permission::AdminUsersDelete
            | Permission::AdminRolesManage => "You are not allowed to do this",
        }
    }
}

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

#[cfg(test)]
mod tests {
    use super::Permission;

    #[test]
    fn permission_keys_round_trip() {
        for permission in Permission::ALL {
            assert_eq!(Permission::from_key(permission.key()), Some(permission));
        }
        assert_eq!(Permission::from_key("admin.everything"), None);
    }

    #[test]
    fn migrations_seed_every_permission() {
        let migration = [
            include_str!("../../../migrations/20261011000000_create_roles_and_permissions/up.sql"),
            include_str!("../../../migrations/20261122000000_add_account_deletion/up.sql"),
        ]
        .concat();
        for permission in Permission::ALL {
            assert!(
                migration.contains(&format!("('{}',", permission.key())),
                "{} is missing from the permission migrations",
                permission.key()
            );
        }
    }
}
