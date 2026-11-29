use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::{Json, extract::State, http::StatusCode};
use chrono::Utc;
use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};

use super::{
    CurrentUser, JwtConfig,
    models::{NewRefreshToken, NewUser, User},
    permissions::{
        models::Permission,
        services::{has_permission, require_permission},
    },
    serializers::{
        AuthResponse, LoginRequest, RefreshRequest, RegisterRequest, TokenResponse, UserResponse,
    },
};
use crate::{
    AppState,
    common::{ApiError, ApiResult},
    schema::{refresh_tokens, users},
};

// POST /auth/register
pub(super) async fn register(
    State(state): State<AppState>,
    Json(req): Json<RegisterRequest>,
) -> ApiResult<Json<AuthResponse>> {
    let nickname = normalize_nickname(&req.nickname).ok_or_else(|| {
        ApiError::bad_request("Nickname must be 3 to 50 lowercase letters, numbers, or underscores")
    })?;
    let mut conn = state.pool.get().await?;

    let password_hash = Argon2::default()
        .hash_password(req.password.as_bytes())
        .map_err(ApiError::internal)?
        .to_string();

    let new_user = NewUser {
        email: req.email.clone(),
        name: req.name,
        nickname,
        password_hash,
        role: "user".to_string(),
    };

    let user: User = diesel::insert_into(users::table)
        .values(&new_user)
        .returning(User::as_returning())
        .get_result(&mut conn)
        .await
        .map_err(|error| match error {
            diesel::result::Error::DatabaseError(
                diesel::result::DatabaseErrorKind::UniqueViolation,
                _,
            ) => ApiError::new(StatusCode::CONFLICT, "Email or nickname already exists"),
            error => error.into(),
        })?;

    let (access_token, refresh_token) = create_tokens(&state.jwt, &user, &mut conn).await?;

    Ok(Json(AuthResponse {
        user: user.into(),
        access_token,
        refresh_token,
    }))
}

fn normalize_nickname(value: &str) -> Option<String> {
    let nickname = value.trim().to_lowercase();
    ((3..=50).contains(&nickname.len())
        && nickname.bytes().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == b'_'
        }))
    .then_some(nickname)
}

// POST /auth/login
pub(super) async fn login(
    State(state): State<AppState>,
    Json(req): Json<LoginRequest>,
) -> ApiResult<Json<AuthResponse>> {
    let mut conn = state.pool.get().await?;

    // Any lookup failure reads as wrong credentials, so the response does not reveal which emails exist.
    let user: User = users::table
        .filter(users::email.eq(&req.email))
        .select(User::as_select())
        .first(&mut conn)
        .await
        .map_err(|_| ApiError::unauthorized("Invalid credentials"))?;

    let parsed_hash = PasswordHash::new(&user.password_hash).map_err(ApiError::internal)?;
    Argon2::default()
        .verify_password(req.password.as_bytes(), &parsed_hash)
        .map_err(|_| ApiError::unauthorized("Invalid credentials"))?;

    require_permission(&mut conn, user.id, Permission::AppLogin).await?;

    let (access_token, refresh_token) = create_tokens(&state.jwt, &user, &mut conn).await?;

    Ok(Json(AuthResponse {
        user: user.into(),
        access_token,
        refresh_token,
    }))
}

// POST /auth/refresh
pub(super) async fn refresh(
    State(state): State<AppState>,
    Json(req): Json<RefreshRequest>,
) -> ApiResult<Json<TokenResponse>> {
    let mut conn = state.pool.get().await?;

    let token_hash = JwtConfig::hash_refresh_token(&req.refresh_token);

    let (token_id, user_id, expires_at): (uuid::Uuid, uuid::Uuid, chrono::NaiveDateTime) =
        refresh_tokens::table
            .filter(refresh_tokens::token_hash.eq(&token_hash))
            .select((
                refresh_tokens::id,
                refresh_tokens::user_id,
                refresh_tokens::expires_at,
            ))
            .first(&mut conn)
            .await
            .map_err(|_| ApiError::unauthorized("Invalid refresh token"))?;

    if expires_at < Utc::now().naive_utc() {
        diesel::delete(refresh_tokens::table.filter(refresh_tokens::id.eq(token_id)))
            .execute(&mut conn)
            .await
            .ok();
        return Err(ApiError::unauthorized("Refresh token expired"));
    }

    // A role that loses app.login ends every session at its next refresh.
    if !has_permission(&mut conn, user_id, Permission::AppLogin).await? {
        diesel::delete(refresh_tokens::table.filter(refresh_tokens::user_id.eq(user_id)))
            .execute(&mut conn)
            .await
            .ok();
        return Err(ApiError::unauthorized("This account is suspended"));
    }

    let access_token = state
        .jwt
        .create_access_token(user_id)
        .map_err(ApiError::internal)?;

    Ok(Json(TokenResponse { access_token }))
}

// POST /auth/logout
pub(super) async fn logout(
    State(state): State<AppState>,
    Json(req): Json<RefreshRequest>,
) -> ApiResult<StatusCode> {
    let mut conn = state.pool.get().await?;

    let token_hash = JwtConfig::hash_refresh_token(&req.refresh_token);

    // Deleting the refresh token ends the session.
    diesel::delete(refresh_tokens::table.filter(refresh_tokens::token_hash.eq(&token_hash)))
        .execute(&mut conn)
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

// GET /auth/me
pub(super) async fn me(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<Json<UserResponse>> {
    let mut conn = state.pool.get().await?;

    let user: User = users::table
        .find(user.id())
        .select(User::as_select())
        .first(&mut conn)
        .await
        .map_err(|_| ApiError::not_found("User not found"))?;

    Ok(Json(user.into()))
}

/// Creates an access token and a refresh token, and stores the refresh token's hash.
async fn create_tokens(
    jwt: &JwtConfig,
    user: &User,
    conn: &mut AsyncPgConnection,
) -> ApiResult<(String, String)> {
    let access_token = jwt
        .create_access_token(user.id)
        .map_err(ApiError::internal)?;

    let refresh_token = JwtConfig::create_refresh_token();
    let new_refresh_token = NewRefreshToken {
        user_id: user.id,
        token_hash: JwtConfig::hash_refresh_token(&refresh_token),
        expires_at: jwt.refresh_token_expires_at(),
    };

    diesel::insert_into(refresh_tokens::table)
        .values(&new_refresh_token)
        .execute(conn)
        .await?;

    Ok((access_token, refresh_token))
}
