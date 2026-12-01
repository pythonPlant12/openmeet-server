//! Admin API for the openmeet-admin panel: `/admin/me`, the overview, and the router that mounts every
//! feature's admin routes. The permission gate is the `auth::AdminUser` extractor, so every admin route
//! needs `admin.access`, and each handler checks the further permission it needs. Owns no tables.

mod handlers;
mod routes;
mod serializers;

pub(crate) use routes::routes;
