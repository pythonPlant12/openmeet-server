//! Roles and permissions. `users.role` names a row in `roles`, and `role_permissions` lists what that
//! role may do. The permission catalog is fixed in `models` and seeded by the roles migration; the admin
//! panel only changes which roles hold which permissions.

mod admin;
pub(crate) mod models;
mod serializers;
pub(crate) mod services;

pub(crate) use admin::admin_routes;
