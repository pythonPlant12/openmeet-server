//! Rooms: where people meet. Meetings are joined by link, calls are started from a conversation, and
//! meeting history records each time a room was live. Their URLs stay under `/social`.

pub(crate) mod calls;
pub(crate) mod history;
pub(crate) mod meetings;
mod routes;

pub use history::MeetingRecorder;
pub use meetings::services::MeetingChatGuestUpdates;
pub(crate) use routes::routes;
