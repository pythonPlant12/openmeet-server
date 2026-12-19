use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::{Json, extract::State, http::StatusCode};
use chrono::{Duration, NaiveDateTime, Utc};
use diesel::{define_sql_function, prelude::*, sql_types::Text};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::{
    CurrentUser, JwtConfig,
    google::{GoogleProfile, GoogleSignInError, nickname_candidate},
    models::{
        DELETED_USER_ID, GOOGLE_PROVIDER, NewEmailToken, NewRefreshToken, NewUser, NewUserIdentity,
        User,
    },
    permissions::services::{Permission, has_permission, require_permission},
    serializers::{
        AuthResponse, ForgotPasswordRequest, GoogleSignInRequest, LoginRequest, RefreshRequest,
        RegisterRequest, ResetPasswordRequest, TokenResponse, UserResponse, VerifyEmailRequest,
    },
    services::{end_sessions, normalize_nickname},
};
use crate::{
    AppState,
    common::{ApiError, ApiResult},
    email::Email,
    schema::{email_tokens, refresh_tokens, user_identities, users},
    social::users::services::{check_avatar, replace_avatar},
};

define_sql_function!(fn lower(value: Text) -> Text);

/// Passwords are checked for length only; Argon2 makes long passwords slow, hence the upper bound.
const PASSWORD_CHARS: std::ops::RangeInclusive<usize> = 6..=128;
/// A user waits this long before asking for another verification or reset email.
const EMAIL_RESEND_SECONDS: i64 = 60;
/// Tries at a free nickname for a new Google account before giving up.
const NICKNAME_ATTEMPTS: u32 = 5;
const INVALID_PASSWORD: &str = "Password must be 6 to 128 characters";

/// What an emailed single-use link lets its holder do.
#[derive(Debug, Clone, Copy)]
enum EmailTokenPurpose {
    VerifyEmail,
    ResetPassword,
}

impl EmailTokenPurpose {
    fn as_db_value(self) -> &'static str {
        match self {
            Self::VerifyEmail => "verify_email",
            Self::ResetPassword => "reset_password",
        }
    }

    fn lifetime(self) -> Duration {
        match self {
            Self::VerifyEmail => Duration::hours(24),
            Self::ResetPassword => Duration::hours(1),
        }
    }

    /// The lifetime as the emails state it.
    fn lifetime_text(self) -> &'static str {
        match self {
            Self::VerifyEmail => "24 hours",
            Self::ResetPassword => "1 hour",
        }
    }
}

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
        password_hash: Some(password_hash),
        role: "user".to_string(),
        email_verified_at: None,
    };

    let user: User = diesel::insert_into(users::table)
        .values(&new_user)
        .returning(User::as_returning())
        .get_result(&mut conn)
        .await
        .map_err(ApiError::when_unique_violation(
            "Email or nickname already exists",
        ))?;

    // The account works before the email is confirmed, so a failure here only delays the email; the
    // user can ask for it again from their profile.
    if let Err(error) = send_verification_email(&state, &mut conn, &user).await {
        tracing::warn!(?error, user_id = %user.id, "Failed to send verification email after registration");
    }

    let (access_token, refresh_token) = create_tokens(&state.jwt, &user, &mut conn).await?;

    Ok(Json(AuthResponse {
        user: user.into(),
        access_token,
        refresh_token,
    }))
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

    // A Google-only account has no password, which also reads as wrong credentials.
    let password_hash = user
        .password_hash
        .as_deref()
        .ok_or_else(|| ApiError::unauthorized("Invalid credentials"))?;
    let parsed_hash = PasswordHash::new(password_hash).map_err(ApiError::internal)?;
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

// POST /auth/google
pub(super) async fn google_sign_in(
    State(state): State<AppState>,
    Json(req): Json<GoogleSignInRequest>,
) -> ApiResult<Json<AuthResponse>> {
    let verifier = state.google.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Google sign-in is not configured",
        )
    })?;
    let profile = verifier
        .verify(&req.credential)
        .await
        .map_err(|error| match error {
            GoogleSignInError::InvalidToken => ApiError::unauthorized("Invalid Google sign-in"),
            GoogleSignInError::UnverifiedEmail => {
                ApiError::forbidden("Your Google account has no verified email address")
            }
            GoogleSignInError::KeysUnavailable(error) => {
                tracing::error!(%error, "Failed to fetch Google signing keys");
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Google sign-in is temporarily unavailable",
                )
            }
        })?;

    let mut conn = state.pool.get().await?;
    let (mut user, is_new_link) = google_account(&mut conn, &profile).await?;
    require_permission(&mut conn, user.id, Permission::AppLogin).await?;

    // The Google picture fills an empty avatar once, when the Google account is first linked. Later
    // sign-ins leave it alone, so a user who removes it does not get it back.
    if is_new_link
        && user.avatar_key.is_none()
        && let Some(picture) = profile.picture.as_deref()
    {
        user = import_google_picture(&state, &mut conn, user, picture).await;
    }

    let (access_token, refresh_token) = create_tokens(&state.jwt, &user, &mut conn).await?;

    Ok(Json(AuthResponse {
        user: user.into(),
        access_token,
        refresh_token,
    }))
}

// POST /auth/email/verify
pub(super) async fn verify_email(
    State(state): State<AppState>,
    Json(req): Json<VerifyEmailRequest>,
) -> ApiResult<StatusCode> {
    let mut conn = state.pool.get().await?;
    let user_id = consume_email_token(&mut conn, &req.token, EmailTokenPurpose::VerifyEmail)
        .await?
        .ok_or_else(|| ApiError::bad_request("This verification link is invalid or has expired"))?;
    mark_email_verified(&mut conn, user_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

// POST /auth/email/verification
pub(super) async fn send_email_verification(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<StatusCode> {
    let mut conn = state.pool.get().await?;
    let user: User = users::table
        .find(user.id())
        .select(User::as_select())
        .first(&mut conn)
        .await
        .map_err(ApiError::when_not_found("User not found"))?;

    if user.email_verified_at.is_some() {
        return Err(ApiError::conflict("Your email address is already verified"));
    }
    if email_sent_recently(&mut conn, user.id, EmailTokenPurpose::VerifyEmail).await? {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Wait a minute before asking for another email",
        ));
    }

    send_verification_email(&state, &mut conn, &user).await?;
    Ok(StatusCode::NO_CONTENT)
}

// POST /auth/password/forgot
pub(super) async fn forgot_password(
    State(state): State<AppState>,
    Json(req): Json<ForgotPasswordRequest>,
) -> ApiResult<StatusCode> {
    let email = req.email.trim();
    if email.is_empty() {
        return Err(ApiError::bad_request("Email is required"));
    }
    let mut conn = state.pool.get().await?;

    // The answer is the same whether or not the account exists, so this endpoint does not reveal which
    // emails are registered. An exact match wins over one that differs only in case.
    let user: Option<User> = users::table
        .filter(lower(users::email).eq(email.to_lowercase()))
        .filter(users::id.ne(DELETED_USER_ID))
        .order((users::email.eq(email)).desc())
        .select(User::as_select())
        .first(&mut conn)
        .await
        .optional()?;

    let purpose = EmailTokenPurpose::ResetPassword;
    if let Some(user) = user
        && !email_sent_recently(&mut conn, user.id, purpose).await?
    {
        let token = issue_email_token(&mut conn, user.id, purpose).await?;
        state.email.send(
            &user.email,
            Email::ResetPassword {
                name: user.name,
                link: state.email.link(&format!("/reset-password?token={token}")),
                expires_in: purpose.lifetime_text(),
            },
        );
    }

    Ok(StatusCode::NO_CONTENT)
}

// POST /auth/password/reset
pub(super) async fn reset_password(
    State(state): State<AppState>,
    Json(req): Json<ResetPasswordRequest>,
) -> ApiResult<StatusCode> {
    const INVALID_LINK: &str = "This password reset link is invalid or has expired";
    if !PASSWORD_CHARS.contains(&req.password.chars().count()) {
        return Err(ApiError::bad_request(INVALID_PASSWORD));
    }
    let mut conn = state.pool.get().await?;

    // Check the link before hashing, so random tokens cannot make the server run Argon2.
    let token_hash = JwtConfig::hash_refresh_token(&req.token);
    let purpose = EmailTokenPurpose::ResetPassword.as_db_value();
    let is_valid = diesel::select(diesel::dsl::exists(
        email_tokens::table
            .filter(email_tokens::token_hash.eq(&token_hash))
            .filter(email_tokens::purpose.eq(purpose))
            .filter(email_tokens::expires_at.gt(Utc::now().naive_utc())),
    ))
    .get_result::<bool>(&mut conn)
    .await?;
    if !is_valid {
        return Err(ApiError::bad_request(INVALID_LINK));
    }

    let password_hash = hash_password(req.password).await?;
    conn.transaction(async move |conn| -> ApiResult<()> {
        // The token is consumed inside the transaction, so two requests with one link set one password.
        let user_id = consume_email_token(conn, &req.token, EmailTokenPurpose::ResetPassword)
            .await?
            .ok_or_else(|| ApiError::bad_request(INVALID_LINK))?;
        diesel::update(users::table.find(user_id))
            .set((
                users::password_hash.eq(Some(password_hash)),
                users::updated_at.eq(Utc::now().naive_utc()),
            ))
            .execute(conn)
            .await?;
        // Opening the emailed link proves the user owns the address.
        mark_email_verified(conn, user_id).await?;
        // A reset usually means the old password is lost or known to someone else, so every device
        // signs in again.
        end_sessions(conn, user_id).await?;
        Ok(())
    })
    .await?;

    Ok(StatusCode::NO_CONTENT)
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
        end_sessions(&mut conn, user_id).await.ok();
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

/// The OpenMeet account for a Google profile, and whether the Google account was linked just now.
///
/// 1. A linked Google account signs in to its OpenMeet account.
/// 2. Otherwise an account with the same email gets the Google account linked. Google has verified
///    the email, which proves the same ownership as the verification link.
/// 3. Otherwise a new account is created from the Google profile.
async fn google_account(
    conn: &mut AsyncPgConnection,
    profile: &GoogleProfile,
) -> ApiResult<(User, bool)> {
    let linked: Option<User> = user_identities::table
        .inner_join(users::table)
        .filter(user_identities::provider.eq(GOOGLE_PROVIDER))
        .filter(user_identities::provider_subject.eq(&profile.subject))
        .select(User::as_select())
        .first(conn)
        .await
        .optional()?;
    if let Some(user) = linked {
        return Ok((user, false));
    }

    let existing: Option<User> = users::table
        .filter(lower(users::email).eq(&profile.email))
        .filter(users::id.ne(DELETED_USER_ID))
        .order(users::created_at.asc())
        .select(User::as_select())
        .first(conn)
        .await
        .optional()?;
    let user = match existing {
        Some(user) => link_google_account(conn, user, profile).await?,
        None => create_google_user(conn, profile).await?,
    };
    Ok((user, true))
}

async fn link_google_account(
    conn: &mut AsyncPgConnection,
    user: User,
    profile: &GoogleProfile,
) -> ApiResult<User> {
    let subject = profile.subject.clone();
    conn.transaction(async move |conn| -> ApiResult<User> {
        diesel::insert_into(user_identities::table)
            .values(NewUserIdentity {
                user_id: user.id,
                provider: GOOGLE_PROVIDER,
                provider_subject: &subject,
            })
            .execute(conn)
            .await
            .map_err(ApiError::when_unique_violation(
                "This email belongs to an account linked to another Google account",
            ))?;

        if user.email_verified_at.is_some() {
            return Ok(user);
        }
        // Nobody had proven they own this unverified email, so whoever registered it may not be the
        // Google account's owner. Their password and sessions end; the owner can set a new password
        // through a reset link.
        let user = diesel::update(users::table.find(user.id))
            .set((
                users::password_hash.eq(None::<String>),
                users::email_verified_at.eq(Some(Utc::now().naive_utc())),
                users::updated_at.eq(Utc::now().naive_utc()),
            ))
            .returning(User::as_returning())
            .get_result(conn)
            .await?;
        end_sessions(conn, user.id).await?;
        Ok(user)
    })
    .await
}

async fn create_google_user(
    conn: &mut AsyncPgConnection,
    profile: &GoogleProfile,
) -> ApiResult<User> {
    let mut nickname = None;
    for attempt in 0..NICKNAME_ATTEMPTS {
        let candidate = nickname_candidate(&profile.email, attempt);
        let taken = diesel::select(diesel::dsl::exists(
            users::table.filter(users::nickname.eq(&candidate)),
        ))
        .get_result::<bool>(conn)
        .await?;
        if !taken {
            nickname = Some(candidate);
            break;
        }
    }
    let nickname =
        nickname.ok_or_else(|| ApiError::internal("no free nickname for a new Google account"))?;

    let new_user = NewUser {
        email: profile.email.clone(),
        name: profile.name.clone(),
        nickname,
        password_hash: None,
        role: "user".to_string(),
        email_verified_at: Some(Utc::now().naive_utc()),
    };
    let subject = profile.subject.clone();
    // Two sign-ins at once can race to create the same account or take the same nickname; the loser
    // gets a conflict and can sign in again.
    const RACE: &str = "This account is being created. Try signing in again.";
    conn.transaction(async move |conn| -> ApiResult<User> {
        let user: User = diesel::insert_into(users::table)
            .values(&new_user)
            .returning(User::as_returning())
            .get_result(conn)
            .await
            .map_err(ApiError::when_unique_violation(RACE))?;
        diesel::insert_into(user_identities::table)
            .values(NewUserIdentity {
                user_id: user.id,
                provider: GOOGLE_PROVIDER,
                provider_subject: &subject,
            })
            .execute(conn)
            .await
            .map_err(ApiError::when_unique_violation(RACE))?;
        Ok(user)
    })
    .await
}

/// Stores the Google profile picture as the user's avatar. A picture that cannot be downloaded or
/// stored is logged and skipped, because it must not block sign-in.
async fn import_google_picture(
    state: &AppState,
    conn: &mut AsyncPgConnection,
    user: User,
    picture: &str,
) -> User {
    let Some(verifier) = state.google.as_ref() else {
        return user;
    };
    let Some((content_type, bytes)) = verifier.download_picture(picture).await else {
        return user;
    };
    let avatar = match check_avatar(content_type.as_deref(), bytes) {
        Ok(avatar) => avatar,
        Err(error) => {
            tracing::warn!(?error, user_id = %user.id, "Skipped unusable Google profile picture");
            return user;
        }
    };
    match replace_avatar(conn, state.object_storage.as_ref(), user.id, avatar).await {
        Ok(user) => user,
        Err(error) => {
            tracing::warn!(?error, user_id = %user.id, "Failed to store Google profile picture");
            user
        }
    }
}

async fn send_verification_email(
    state: &AppState,
    conn: &mut AsyncPgConnection,
    user: &User,
) -> ApiResult<()> {
    let purpose = EmailTokenPurpose::VerifyEmail;
    let token = issue_email_token(conn, user.id, purpose).await?;
    state.email.send(
        &user.email,
        Email::VerifyEmail {
            name: user.name.clone(),
            link: state.email.link(&format!("/verify-email?token={token}")),
            expires_in: purpose.lifetime_text(),
        },
    );
    Ok(())
}

/// Creates a single-use token for an emailed link and returns it. Earlier tokens of the same purpose
/// stop working, so only the newest email's link is valid.
async fn issue_email_token(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    purpose: EmailTokenPurpose,
) -> ApiResult<String> {
    // Two random UUIDs give 244 random bits in a URL-safe string.
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    diesel::delete(
        email_tokens::table
            .filter(email_tokens::user_id.eq(user_id))
            .filter(email_tokens::purpose.eq(purpose.as_db_value())),
    )
    .execute(conn)
    .await?;
    diesel::insert_into(email_tokens::table)
        .values(NewEmailToken {
            user_id,
            purpose: purpose.as_db_value(),
            token_hash: JwtConfig::hash_refresh_token(&token),
            expires_at: (Utc::now() + purpose.lifetime()).naive_utc(),
        })
        .execute(conn)
        .await?;
    Ok(token)
}

/// Deletes the token and returns its user, or `None` when the token is unknown, expired, or for
/// another purpose. Deleting it in the same statement makes the link single-use.
async fn consume_email_token(
    conn: &mut AsyncPgConnection,
    token: &str,
    purpose: EmailTokenPurpose,
) -> ApiResult<Option<Uuid>> {
    let consumed: Option<(Uuid, NaiveDateTime)> = diesel::delete(
        email_tokens::table
            .filter(email_tokens::token_hash.eq(JwtConfig::hash_refresh_token(token)))
            .filter(email_tokens::purpose.eq(purpose.as_db_value())),
    )
    .returning((email_tokens::user_id, email_tokens::expires_at))
    .get_result(conn)
    .await
    .optional()?;
    Ok(consumed
        .filter(|(_, expires_at)| *expires_at > Utc::now().naive_utc())
        .map(|(user_id, _)| user_id))
}

async fn email_sent_recently(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    purpose: EmailTokenPurpose,
) -> ApiResult<bool> {
    let since = (Utc::now() - Duration::seconds(EMAIL_RESEND_SECONDS)).naive_utc();
    Ok(diesel::select(diesel::dsl::exists(
        email_tokens::table
            .filter(email_tokens::user_id.eq(user_id))
            .filter(email_tokens::purpose.eq(purpose.as_db_value()))
            .filter(email_tokens::created_at.gt(since)),
    ))
    .get_result(conn)
    .await?)
}

async fn mark_email_verified(conn: &mut AsyncPgConnection, user_id: Uuid) -> ApiResult<()> {
    diesel::update(
        users::table
            .find(user_id)
            .filter(users::email_verified_at.is_null()),
    )
    .set((
        users::email_verified_at.eq(Some(Utc::now().naive_utc())),
        users::updated_at.eq(Utc::now().naive_utc()),
    ))
    .execute(conn)
    .await?;
    // Any verification links still in other emails are no longer needed.
    diesel::delete(
        email_tokens::table
            .filter(email_tokens::user_id.eq(user_id))
            .filter(email_tokens::purpose.eq(EmailTokenPurpose::VerifyEmail.as_db_value())),
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Hashes off the async runtime, because Argon2 takes tens of milliseconds of CPU.
async fn hash_password(password: String) -> ApiResult<String> {
    tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(password.as_bytes())
            .map(|hash| hash.to_string())
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)
}
