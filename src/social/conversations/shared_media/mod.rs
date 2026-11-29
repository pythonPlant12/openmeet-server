//! Shared media for a conversation, as on a contact or group profile: photos and videos, files, voice
//! messages, links, and GIFs, each newest first. Attachments are sorted by how the chat shows them: GIFs
//! and voice messages are named by the client that creates them, so they are told apart by file name.
//! Owns no tables; it reads the messages feature's attachments.

mod handlers;
mod routes;
mod serializers;

pub(crate) use routes::routes;
