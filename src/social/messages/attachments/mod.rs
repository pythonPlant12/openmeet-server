//! Message attachments and voice messages: sending a message with files, and downloading an attachment.
//! The files live in object storage; the `conversation_message_attachments` rows belong to the parent
//! messages feature.

mod handlers;
mod routes;

pub(crate) use routes::routes;
