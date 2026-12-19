//! Sign-in (password and Google), tokens, email verification, password reset, and the signed-in user
//! and admin extractors. The nested `permissions` feature owns roles and permissions.

pub(crate) mod extractors;
mod google;
mod handlers;
mod jwt;
pub(crate) mod models;
pub(crate) mod permissions;
mod routes;
mod serializers;
pub(crate) mod services;

pub use google::GoogleVerifier;
pub use jwt::JwtConfig;

pub(crate) use extractors::{AdminUser, CurrentUser};
pub(crate) use routes::routes;
