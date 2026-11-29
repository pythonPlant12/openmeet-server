use chrono::NaiveDateTime;
use diesel::prelude::*;
use serde::Serialize;
use uuid::Uuid;

use crate::schema::{refresh_tokens, users};

/// The placeholder account that keeps a deleted user's group messages and calls. It never signs in, and
/// user lists and lookups leave it out. The account deletion migration creates it.
pub(crate) const DELETED_USER_ID: Uuid = Uuid::nil();

// User - maps to a row in `users` table
#[derive(Debug, Queryable, Selectable, Serialize)]
#[diesel(table_name = users)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct User {
    pub(crate) id: Uuid,
    pub(crate) email: String,
    pub(crate) name: String,
    pub(crate) nickname: String,
    pub(crate) avatar_key: Option<String>,
    #[serde(skip_serializing)]
    pub(crate) password_hash: String,
    pub(crate) role: String,
    pub(crate) status: String,
    pub(crate) status_message: String,
    pub(crate) created_at: NaiveDateTime,
    pub(crate) updated_at: NaiveDateTime,
}

// NewUser - for inserting (DB generates id/timestamps)
#[derive(Debug, Insertable)]
#[diesel(table_name = users)]
pub(crate) struct NewUser {
    pub(crate) email: String,
    pub(crate) name: String,
    pub(crate) nickname: String,
    pub(crate) password_hash: String,
    pub(crate) role: String,
}

// A refresh token is stored as a hash so logout and suspension can invalidate it.
#[derive(Debug, Insertable)]
#[diesel(table_name = refresh_tokens)]
pub(crate) struct NewRefreshToken {
    pub(crate) user_id: Uuid,
    pub(crate) token_hash: String,
    pub(crate) expires_at: NaiveDateTime,
}
