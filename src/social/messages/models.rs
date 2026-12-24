use chrono::{DateTime, Utc};
use diesel::prelude::*;
use uuid::Uuid;

use crate::schema::{conversation_message_attachments, conversation_messages};

/// A message in a conversation. `sequence` is global and increasing, so it orders a conversation's
/// messages and serves as their ID. `sender_name` is the name at sending time. A guest's message in a
/// meeting chat has no `sender_id`; `sender_guest_id` holds the guest's in-room ID instead.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = conversation_messages)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct ConversationMessage {
    pub(crate) sequence: i64,
    pub(crate) conversation_id: Uuid,
    pub(crate) sender_id: Option<Uuid>,
    pub(crate) sender_name: String,
    pub(crate) content: String,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) reply_to_sequence: Option<i64>,
    pub(crate) sender_guest_id: Option<Uuid>,
    /// `content` is Markdown from the formatting editor; otherwise it is shown exactly as typed.
    pub(crate) formatted: bool,
    pub(crate) edited_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = conversation_messages)]
pub(crate) struct NewConversationMessage {
    pub(crate) conversation_id: Uuid,
    pub(crate) sender_id: Option<Uuid>,
    pub(crate) sender_guest_id: Option<Uuid>,
    pub(crate) sender_name: String,
    pub(crate) content: String,
    pub(crate) reply_to_sequence: Option<i64>,
    pub(crate) formatted: bool,
}

/// A file attached to a message, stored under `storage_key`. Voice messages also record their length and
/// loudness bars.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = conversation_message_attachments)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct ConversationMessageAttachment {
    pub(crate) id: Uuid,
    pub(crate) message_sequence: i64,
    pub(crate) storage_key: String,
    pub(crate) file_name: String,
    pub(crate) content_type: String,
    pub(crate) byte_size: i64,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) voice_duration_ms: Option<i32>,
    pub(crate) voice_waveform: Option<Vec<u8>>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = conversation_message_attachments)]
pub(crate) struct NewConversationMessageAttachment {
    pub(crate) id: Uuid,
    pub(crate) message_sequence: i64,
    pub(crate) storage_key: String,
    pub(crate) file_name: String,
    pub(crate) content_type: String,
    pub(crate) byte_size: i64,
    pub(crate) voice_duration_ms: Option<i32>,
    pub(crate) voice_waveform: Option<Vec<u8>>,
}
