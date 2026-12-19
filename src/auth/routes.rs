use axum::{
    Router,
    routing::{get, post},
};

use super::handlers::{
    forgot_password, google_sign_in, login, logout, me, refresh, register, reset_password,
    send_email_verification, verify_email,
};
use crate::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/register", post(register))
        .route("/login", post(login))
        .route("/google", post(google_sign_in))
        .route("/refresh", post(refresh))
        .route("/logout", post(logout))
        .route("/me", get(me))
        .route("/email/verify", post(verify_email))
        .route("/email/verification", post(send_email_verification))
        .route("/password/forgot", post(forgot_password))
        .route("/password/reset", post(reset_password))
}
