//! Messages: sending, editing, and listing a conversation's messages, replies, and reactions, with attachments and
//! voice messages as the nested messages/attachments feature. Owns the `conversation_messages`,
//! `conversation_message_attachments`, `message_reactions`, `meeting_message_recipients`, and
//! `message_edit_unreads` tables.
//! Shared media reads them, and account deletion writes them through `services`.

mod attachments;
mod edits;
mod formatting;
mod handlers;
pub(crate) mod models;
mod recipients;
mod routes;
mod serializers;
pub(crate) mod services;

pub(crate) use routes::routes;
