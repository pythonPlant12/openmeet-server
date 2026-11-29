//! Rooms: where people meet. Meetings are joined by link, and meeting history records each time a room
//! was live. Their URLs stay under `/social`.

pub(crate) mod history;
pub(crate) mod meetings;
mod routes;

pub use history::MeetingRecorder;
pub(crate) use routes::routes;
