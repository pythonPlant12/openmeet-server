//! Friendships: friend requests, accepting them, and removing friends. Owns the `friendships` table.

mod handlers;
pub(crate) mod models;
mod routes;
mod serializers;
pub(crate) mod services;

pub(crate) use routes::routes;
