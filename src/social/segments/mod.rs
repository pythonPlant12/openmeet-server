//! Segments: a user's own named sets of conversations, shown as chips above the chat list. Owns the
//! `chat_segments` and `chat_segment_conversations` tables.

mod handlers;
pub(crate) mod models;
mod routes;
mod serializers;
pub(crate) mod services;

pub(crate) use routes::routes;
