//! Notifications: the unread list and marking one read. Other features create them through `services`.
//! Owns the `notifications` table.

mod handlers;
pub(crate) mod models;
mod routes;
mod serializers;
pub(crate) mod services;

pub(crate) use routes::routes;
