//! Link previews for chat messages. The server fetches the page, so users never contact third-party sites
//! from the chat and the page's Open Graph image is served through `/image`. Owns no tables.

mod fetcher;
mod handlers;
mod routes;
mod serializers;

pub(crate) use routes::routes;
