use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub(super) struct SearchQuery {
    pub(super) q: String,
    pub(super) limit: Option<u8>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ImageQuery {
    /// `preview` for the picker's small rendition; anything else serves the full GIF.
    pub(super) size: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct Gif {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) width: u32,
    pub(super) height: u32,
}
