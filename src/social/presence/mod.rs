//! Online presence: heartbeats, user statuses, and who may see them. Owns the `user_presence` table.

mod handlers;
pub(crate) mod models;
mod routes;
pub(crate) mod services;

pub(crate) use routes::routes;
