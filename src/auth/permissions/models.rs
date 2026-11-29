//! The permission catalog. Each variant is a row of the `permissions` table, which the roles migration
//! seeds; the code, not the database, decides which permissions exist.

use crate::common::ApiError;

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
