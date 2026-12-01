use reqwest::Url;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub(super) struct LinkPreviewQuery {
    pub(super) url: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct LinkPreview {
    pub(super) url: String,
    pub(super) title: Option<String>,
    pub(super) description: Option<String>,
    pub(super) site_name: Option<String>,
    /// Whether `/image?url=` serves an image for this page.
    pub(super) has_image: bool,
    #[serde(skip)]
    pub(super) image_url: Option<Url>,
}
