//! Meeting history. The SFU reports joins and leaves to `MeetingRecorder`, which stores one session per
//! live period of a room; the API reads those sessions back for history, chat link cards, and statuses.
//! Owns the `meeting_sessions`, `meeting_participants`, and `call_read_states` tables.

mod handlers;
pub(crate) mod models;
mod recorder;
mod routes;
mod serializers;
pub(crate) mod services;

pub use recorder::MeetingRecorder;
pub(crate) use routes::routes;
