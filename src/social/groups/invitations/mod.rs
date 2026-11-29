//! Invitations into password-protected groups. Admins invite a person, and the invitee joins by
//! accepting the invitation with the group password, so the password stays the admission gate. Owns the
//! `group_invitations` table.

mod handlers;
pub(crate) mod models;
mod routes;
mod serializers;
pub(crate) mod services;

pub(crate) use routes::routes;
