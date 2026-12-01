//! Badge counts for the workspace sidebar: conversations with unread messages or pending requests,
//! incoming friend requests, and missed calls the user has not read yet. Owns no tables; it only reads.

mod handlers;
mod routes;
mod serializers;

pub(crate) use routes::routes;
