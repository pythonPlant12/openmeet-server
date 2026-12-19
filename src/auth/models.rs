use chrono::NaiveDateTime;
use diesel::prelude::*;
use uuid::Uuid;

use crate::schema::{email_tokens, refresh_tokens, user_identities, users};

/// The placeholder account that keeps a deleted user's group messages and calls. It never signs in, and
/// user lists and lookups leave it out. The account deletion migration creates it.
pub(crate) const DELETED_USER_ID: Uuid = Uuid::nil();

// User - maps to a row in `users` table
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = users)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct User {
    pub(crate) id: Uuid,
    pub(crate) email: String,
    pub(crate) name: String,
    pub(crate) nickname: String,
    pub(crate) avatar_key: Option<String>,
    /// `None` for an account that signs in only through Google.
    pub(crate) password_hash: Option<String>,
    pub(crate) role: String,
    pub(crate) status: String,
    pub(crate) status_message: String,
    pub(crate) created_at: NaiveDateTime,
    pub(crate) email_verified_at: Option<NaiveDateTime>,
}

// NewUser - for inserting (DB generates id/timestamps)
#[derive(Debug, Insertable)]
#[diesel(table_name = users)]
pub(crate) struct NewUser {
    pub(crate) email: String,
    pub(crate) name: String,
    pub(crate) nickname: String,
    pub(crate) password_hash: Option<String>,
    pub(crate) role: String,
    pub(crate) email_verified_at: Option<NaiveDateTime>,
}

// A refresh token is stored as a hash so logout and suspension can invalidate it.
#[derive(Debug, Insertable)]
#[diesel(table_name = refresh_tokens)]
pub(crate) struct NewRefreshToken {
    pub(crate) user_id: Uuid,
    pub(crate) token_hash: String,
    pub(crate) expires_at: NaiveDateTime,
}

/// The external sign-in providers that `user_identities.provider` accepts.
pub(crate) const GOOGLE_PROVIDER: &str = "google";

// An external sign-in identity, keyed by the provider's stable subject.
#[derive(Debug, Insertable)]
#[diesel(table_name = user_identities)]
pub(crate) struct NewUserIdentity<'a> {
    pub(crate) user_id: Uuid,
    pub(crate) provider: &'a str,
    pub(crate) provider_subject: &'a str,
}

// A single-use emailed link, stored as a hash like a refresh token.
#[derive(Debug, Insertable)]
#[diesel(table_name = email_tokens)]
pub(crate) struct NewEmailToken {
    pub(crate) user_id: Uuid,
    pub(crate) purpose: &'static str,
    pub(crate) token_hash: String,
    pub(crate) expires_at: NaiveDateTime,
}
