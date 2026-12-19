use serde::{Deserialize, Serialize};

use super::models::User;

// Request DTOs
#[derive(Debug, Deserialize)]
pub(super) struct RegisterRequest {
    pub(super) email: String,
    pub(super) name: String,
    pub(super) nickname: String,
    pub(super) password: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct LoginRequest {
    pub(super) email: String,
    pub(super) password: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct RefreshRequest {
    pub(super) refresh_token: String,
}

/// The ID token that Google Identity Services gives the browser.
#[derive(Debug, Deserialize)]
pub(super) struct GoogleSignInRequest {
    pub(super) credential: String,
}

/// The token from an emailed verification link.
#[derive(Debug, Deserialize)]
pub(super) struct VerifyEmailRequest {
    pub(super) token: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct ForgotPasswordRequest {
    pub(super) email: String,
}

/// The token from an emailed reset link and the new password.
#[derive(Debug, Deserialize)]
pub(super) struct ResetPasswordRequest {
    pub(super) token: String,
    pub(super) password: String,
}

// Response DTOs
#[derive(Debug, Serialize)]
pub(super) struct UserResponse {
    pub(super) id: String,
    pub(super) email: String,
    pub(super) name: String,
    pub(super) nickname: String,
    pub(super) role: String,
    pub(super) email_verified: bool,
    /// `false` for an account that signs in only through Google, until it sets a password.
    pub(super) has_password: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct AuthResponse {
    pub(super) user: UserResponse,
    pub(super) access_token: String,
    pub(super) refresh_token: String,
}

#[derive(Debug, Serialize)]
pub(super) struct TokenResponse {
    pub(super) access_token: String,
}

impl From<User> for UserResponse {
    fn from(user: User) -> Self {
        Self {
            id: user.id.to_string(),
            email: user.email,
            name: user.name,
            nickname: user.nickname,
            role: user.role,
            email_verified: user.email_verified_at.is_some(),
            has_password: user.password_hash.is_some(),
        }
    }
}
