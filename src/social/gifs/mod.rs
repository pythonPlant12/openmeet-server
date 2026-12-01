//! GIF search for the chat `/giphy` command. The server calls Giphy, so the API key stays private, and it
//! serves the GIF images itself, so, as with link previews, users never contact a third party from the chat.
//! Owns no tables.
//!
//! The operator configures the endpoints in env as complete URLs: `GIPHY_SEARCH_URL`, `GIPHY_MEDIA_URL`,
//! and the key in `GIPHY_API_KEY`. If any of them is missing, both routes answer `503 GIF search is not
//! configured` and contact nothing. Users still can't direct either endpoint: search sends their text only
//! as a query parameter, and images are built from a GIF ID that must be alphanumeric. Image redirects are
//! followed only over https within the media URL's domain.

mod giphy;
mod handlers;
mod routes;
mod serializers;

pub(crate) use routes::routes;
