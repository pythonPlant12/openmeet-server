//! Sign-in (password and Google), tokens, email verification, password reset, the signed-in user and
//! admin extractors, and the guest passes of meeting chats. The nested `permissions` feature owns roles and
//! permissions.

pub(crate) mod extractors;
mod google;
pub(crate) mod guest_passes;
mod handlers;
mod jwt;
pub(crate) mod models;
pub(crate) mod permissions;
mod routes;
mod serializers;
pub(crate) mod services;

pub use google::GoogleVerifier;
pub use guest_passes::GuestPasses;
pub use jwt::JwtConfig;

pub(crate) use extractors::{AdminUser, ChatActor, CurrentUser};
pub(crate) use routes::routes;
