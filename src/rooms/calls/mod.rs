//! Calls: rooms started from a conversation. A call rings the conversation's members, who answer, decline,
//! or join it while it is live, and signaling admits only its accepted members through
//! `services::authorize_sfu_room`. Owns the `call_sessions`, `call_session_members`, and
//! `revoked_sfu_rooms` tables; groups and account deletion write them through `services`.

mod handlers;
pub(crate) mod models;
mod routes;
mod serializers;
pub(crate) mod services;

pub(crate) use routes::routes;
