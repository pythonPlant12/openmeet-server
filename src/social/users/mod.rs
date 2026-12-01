//! People: search, profiles, the signed-in user's own profile, user avatars with thumbnails, account
//! deletion, and the admin user-management API. Owns no tables. `auth` owns `users`; this feature writes
//! only its profile columns (name, nickname, status, status message, and avatar).

mod admin;
mod avatars;
mod deletion;
mod handlers;
pub(crate) mod models;
mod routes;
mod serializers;
pub(crate) mod services;

pub(crate) use admin::admin_routes;
pub(crate) use routes::routes;
