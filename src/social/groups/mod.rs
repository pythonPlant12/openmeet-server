//! Groups: creating, finding, joining, and changing groups, the access policy, group codes, and group
//! avatars. Nested features handle `members` and their roles, and `invitations` into password groups.
//! Owns no tables: group rows and memberships are conversations, written through
//! `social::conversations::services`.

mod access;
mod codes;
mod handlers;
pub(crate) mod invitations;
mod members;
pub(crate) mod models;
mod paging;
mod routes;
mod serializers;
pub(crate) mod services;

pub(crate) use routes::routes;
