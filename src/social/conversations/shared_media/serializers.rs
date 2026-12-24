use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::social::messages::services::MessageAttachmentResponse;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum SharedMediaKind {
    Media,
    Files,
    Voice,
    Links,
    Gifs,
}

#[derive(Debug, Deserialize)]
pub(super) struct SharedMediaQuery {
    pub(super) kind: SharedMediaKind,
    pub(super) before: Option<i64>,
    pub(super) limit: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SharedMediaItem {
    pub(super) sequence: i64,
    /// The sender's account, or a guest's in-room ID when `sender_is_guest`.
    pub(super) sender_id: Uuid,
    /// A guest in a meeting sent it: they have no account, only the display name they joined with.
    pub(super) sender_is_guest: bool,
    pub(super) sender_name: String,
    pub(super) created_at: DateTime<Utc>,
    /// Set for every kind except links.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) attachment: Option<MessageAttachmentResponse>,
    /// The message text, set for links only; the client finds the links in it as the chat does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) content: Option<String>,
    /// `content` is in the formatted messages' stored form.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) formatted: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SharedMediaPage {
    pub(super) items: Vec<SharedMediaItem>,
    /// Pass as `before` for older items; absent on the last page.
    pub(super) next_before: Option<i64>,
}

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct SharedMediaCounts {
    pub(super) media: i64,
    pub(super) files: i64,
    pub(super) voice: i64,
    pub(super) links: i64,
    pub(super) gifs: i64,
}

#[cfg(test)]
mod tests {
    use super::SharedMediaKind;

    #[test]
    fn reads_tab_names_from_the_query_string() {
        let kind: SharedMediaKind = serde_json::from_str("\"gifs\"").unwrap();
        assert_eq!(kind, SharedMediaKind::Gifs);
        assert!(serde_json::from_str::<SharedMediaKind>("\"music\"").is_err());
    }
}
