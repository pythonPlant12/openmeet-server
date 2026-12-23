//! Conversations: the conversation list, direct conversations and direct-message requests, read, unread,
//! hidden, and pinned states, and shared media. Owns the `conversations`, `conversation_members`,
//! `conversation_read_states`, `conversation_guest_read_states`, `conversation_hidden_states`,
//! `conversation_pins`, and `direct_message_requests` tables. Groups,
//! messages, and account deletion write them through `services`.

mod handlers;
pub(crate) mod models;
mod routes;
mod serializers;
pub(crate) mod services;
mod shared_media;

pub(crate) use routes::routes;
