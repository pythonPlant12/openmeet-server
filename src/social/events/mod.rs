//! Live updates: the event hub other features publish refreshes and alerts through, and the
//! `/social/events` WebSocket that delivers them to signed-in users. Owns no tables.

mod handlers;
mod routes;
mod serializers;
pub(crate) mod services;

pub(crate) use routes::routes;
