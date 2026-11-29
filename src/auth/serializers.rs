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

// Response DTOs
#[derive(Debug, Serialize)]
pub(super) struct UserResponse {
    pub(super) id: String,
    pub(super) email: String,
    pub(super) name: String,
    pub(super) nickname: String,
    pub(super) role: String,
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
        }
    }
}
