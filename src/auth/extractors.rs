//! The signed-in user, the signed-in admin, and the meeting chat actor (a signed-in user or a connected guest),
//! as Axum extractors. Their fields are private and only `auth` constructs them, so a function that takes one
//! has proof that authentication ran.
//!
//! List the extractor before the path, query, and body extractors: then a request without a valid token
//! gets 401 before its inputs are read.

use std::collections::HashSet;

use axum::{
    extract::{FromRequestParts, OptionalFromRequestParts},
    http::{HeaderMap, header, request::Parts},
};
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use uuid::Uuid;

use super::{
    JwtConfig,
    guest_passes::MeetingChatGuest,
    permissions::services::{Permission, user_permissions},
};
use crate::{
    AppState,
    common::{ApiError, ApiResult},
    rooms::meetings::services::LiveRoom,
    schema::users,
};

/// The user whose valid access token the request carries. Extracting it rejects with 401 when the
/// `Authorization` header is missing, is not a bearer token, or holds an invalid or expired token.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CurrentUser {
    id: Uuid,
}

impl CurrentUser {
    pub(super) fn new(id: Uuid) -> Self {
        Self { id }
    }

    pub(crate) fn id(&self) -> Uuid {
        self.id
    }
}

impl FromRequestParts<AppState> for CurrentUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> ApiResult<Self> {
        user_id_from_headers(&state.jwt, &parts.headers).map(Self::new)
    }
}

/// `Option<CurrentUser>`: a request without an `Authorization` header is a guest. A header that is
/// present but invalid is still a 401, so the client refreshes its token instead of being treated as a
/// guest.
impl OptionalFromRequestParts<AppState> for CurrentUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> ApiResult<Option<Self>> {
        if parts.headers.contains_key(header::AUTHORIZATION) {
            user_id_from_headers(&state.jwt, &parts.headers).map(|id| Some(Self::new(id)))
        } else {
            Ok(None)
        }
    }
}

/// Who uses a meeting chat route: a signed-in user with a valid access token, or a guest whose live guest pass
/// the request carries as `Authorization: Guest <token>`. Only the routes a meeting chat needs take it:
/// opening the room's meeting chat, the conversation itself, reading and sending messages, uploading and
/// downloading attachments, and marking it read. Every other route takes [`CurrentUser`], which rejects the
/// `Guest` scheme with 401 before it looks at the token.
///
/// A guest pass is accepted only while its connection is still in the room. The route still checks that the
/// conversation is the meeting chat of that room.
#[derive(Debug, Clone)]
pub(crate) enum ChatActor {
    User(CurrentUser),
    Guest(MeetingChatGuest),
}

impl ChatActor {
    /// The signed-in user's ID, or `None` for a guest.
    pub(crate) fn user_id(&self) -> Option<Uuid> {
        match self {
            Self::User(user) => Some(user.id()),
            Self::Guest(_) => None,
        }
    }

    /// The guest's in-room ID, or `None` for a signed-in user.
    pub(crate) fn guest_id(&self) -> Option<Uuid> {
        match self {
            Self::User(_) => None,
            Self::Guest(guest) => Some(guest.guest_id()),
        }
    }

    /// Whether this actor sent a message with these sender columns (exactly one of them is set).
    pub(crate) fn is_sender(&self, sender_id: Option<Uuid>, sender_guest_id: Option<Uuid>) -> bool {
        sender_id == self.user_id() && sender_guest_id == self.guest_id()
    }

    /// Checks again that a guest's pass is live and their connection still in the room (`live`, read for the
    /// conversation's room just before), for a write that commits after a slow request such as an upload,
    /// during which the guest may have left. Fails with 401 like the extractor. A signed-in user always passes.
    /// It waits for nothing, so it may run inside a transaction.
    pub(crate) fn ensure_still_connected(
        &self,
        state: &AppState,
        live: &LiveRoom,
    ) -> ApiResult<()> {
        match self {
            Self::User(_) => Ok(()),
            Self::Guest(guest) if state.guest_passes.is_live(guest) && live.has_guest(guest) => {
                Ok(())
            }
            Self::Guest(_) => Err(guest_pass_rejection()),
        }
    }
}

const GUEST_SCHEME: &str = "Guest ";

impl FromRequestParts<AppState> for ChatActor {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> ApiResult<Self> {
        let guest_token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|authorization| authorization.strip_prefix(GUEST_SCHEME));
        let Some(token) = guest_token else {
            return user_id_from_headers(&state.jwt, &parts.headers)
                .map(|id| Self::User(CurrentUser::new(id)));
        };
        let guest = state
            .guest_passes
            .find(token)
            .ok_or_else(guest_pass_rejection)?;
        if !is_in_room(state, &guest).await {
            // The connection left the room without closing, for example when the room was closed.
            state.guest_passes.revoke(&guest.guest_id().to_string());
            return Err(guest_pass_rejection());
        }
        Ok(Self::Guest(guest))
    }
}

fn guest_pass_rejection() -> ApiError {
    ApiError::unauthorized("Invalid or expired guest pass")
}

/// Whether the guest's connection is still a participant of their room. The read lock is held only for the
/// lookup.
async fn is_in_room(state: &AppState, guest: &MeetingChatGuest) -> bool {
    let Some(room) = state.room_repo.get_room(guest.room_id()).await else {
        return false;
    };
    room.read()
        .await
        .has_active_participant(&guest.guest_id().to_string(), None)
}

/// A signed-in user whose role holds `admin.access`, with that role and its permissions. Extracting it
/// rejects with 401 for a bad token or an unknown user, with 500 when the database fails, and with 403
/// without `admin.access`. A handler that needs more states it with [`AdminUser::require`].
#[derive(Debug, Clone)]
pub(crate) struct AdminUser {
    id: Uuid,
    role: String,
    permissions: HashSet<String>,
}

impl AdminUser {
    #[cfg(test)]
    pub(crate) fn for_test(id: Uuid, role: &str, permissions: &[Permission]) -> Self {
        Self {
            id,
            role: role.to_string(),
            permissions: permissions
                .iter()
                .map(|permission| permission.key().to_string())
                .collect(),
        }
    }

    pub(crate) fn id(&self) -> Uuid {
        self.id
    }

    pub(crate) fn role(&self) -> &str {
        &self.role
    }

    /// The permission keys of the admin's role, sorted.
    pub(crate) fn permission_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.permissions.iter().cloned().collect();
        keys.sort();
        keys
    }

    /// Fails with 403 when the admin's role does not hold `permission`.
    pub(crate) fn require(&self, permission: Permission) -> ApiResult<()> {
        if self.permissions.contains(permission.key()) {
            Ok(())
        } else {
            Err(permission.denied())
        }
    }

    /// Fails with 403 unless the admin holds every permission in `keys`. An admin may only hand out or
    /// take away permissions they hold, so a manage permission cannot escalate itself.
    pub(crate) fn require_all<K: AsRef<str>>(
        &self,
        keys: impl IntoIterator<Item = K>,
    ) -> ApiResult<()> {
        if keys
            .into_iter()
            .all(|key| self.permissions.contains(key.as_ref()))
        {
            Ok(())
        } else {
            Err(Permission::AdminAccess.denied())
        }
    }
}

impl FromRequestParts<AppState> for AdminUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> ApiResult<Self> {
        let id = user_id_from_headers(&state.jwt, &parts.headers)?;
        let mut conn = state.pool.get().await?;
        let role = admin_role(
            users::table
                .find(id)
                .select(users::role)
                .first(&mut conn)
                .await,
        )?;
        let permissions = user_permissions(&mut conn, id).await?.into_iter().collect();
        let admin = Self {
            id,
            role,
            permissions,
        };
        admin.require(Permission::AdminAccess)?;
        Ok(admin)
    }
}

/// The role of the token's account. A token for an account that no longer exists is treated like a bad
/// token; a database failure is the shared 500.
fn admin_role(lookup: QueryResult<String>) -> ApiResult<String> {
    lookup
        .optional()?
        .ok_or_else(|| ApiError::unauthorized("User not found"))
}

fn user_id_from_headers(jwt: &JwtConfig, headers: &HeaderMap) -> ApiResult<Uuid> {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| ApiError::unauthorized("Missing authorization header"))?;
    let token = authorization
        .strip_prefix("Bearer ")
        .ok_or_else(|| ApiError::unauthorized("Invalid authorization format"))?;
    jwt.validate_access_token(token)
        .map_err(|_| ApiError::unauthorized("Invalid or expired token"))
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        response::IntoResponse,
    };
    use uuid::Uuid;

    use super::*;

    fn jwt() -> JwtConfig {
        JwtConfig::new("extractor-test-secret", 15, 7)
    }

    fn headers(authorization: Option<&str>) -> HeaderMap {
        let mut request = Request::builder();
        if let Some(value) = authorization {
            request = request.header(header::AUTHORIZATION, value);
        }
        request.body(Body::empty()).unwrap().into_parts().0.headers
    }

    async fn rejection(result: ApiResult<Uuid>) -> (StatusCode, String) {
        let response = result.unwrap_err().into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[test]
    fn a_valid_bearer_token_yields_its_user() {
        let user_id = Uuid::new_v4();
        let token = jwt().create_access_token(user_id).unwrap();

        let found = user_id_from_headers(&jwt(), &headers(Some(&format!("Bearer {token}"))));

        assert_eq!(found.unwrap(), user_id);
    }

    #[tokio::test]
    async fn bad_authorization_headers_get_the_client_refresh_401s() {
        let cases = [
            (None, "Missing authorization header"),
            (
                Some("Basic YWRhOnNlY3JldA=="),
                "Invalid authorization format",
            ),
            (Some("Bearer not-a-token"), "Invalid or expired token"),
        ];
        for (authorization, message) in cases {
            let result = user_id_from_headers(&jwt(), &headers(authorization));
            assert_eq!(
                rejection(result).await,
                (StatusCode::UNAUTHORIZED, message.to_string()),
                "{authorization:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_token_from_another_secret_is_rejected() {
        let token = JwtConfig::new("another-secret", 15, 7)
            .create_access_token(Uuid::new_v4())
            .unwrap();

        let result = user_id_from_headers(&jwt(), &headers(Some(&format!("Bearer {token}"))));

        assert_eq!(rejection(result).await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn an_unknown_admin_account_is_a_bad_token_but_a_database_failure_is_a_500() {
        let missing = admin_role(Err(diesel::result::Error::NotFound)).unwrap_err();
        let failed = admin_role(Err(diesel::result::Error::BrokenTransactionManager)).unwrap_err();

        assert_eq!(
            rejection(Err::<Uuid, _>(missing)).await,
            (StatusCode::UNAUTHORIZED, "User not found".to_string())
        );
        assert_eq!(
            rejection(Err::<Uuid, _>(failed)).await,
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string()
            )
        );
    }

    #[test]
    fn admins_need_each_permission_they_use() {
        let admin = AdminUser::for_test(
            Uuid::new_v4(),
            "moderator",
            &[Permission::AdminAccess, Permission::AdminUsersManage],
        );

        assert!(admin.require(Permission::AdminUsersManage).is_ok());
        assert!(admin.require(Permission::AdminRolesManage).is_err());
        assert_eq!(
            admin.permission_keys(),
            ["admin.access", "admin.users.manage"]
        );
    }

    #[tokio::test]
    async fn admins_cannot_hand_out_permissions_they_lack() {
        let admin = AdminUser::for_test(
            Uuid::new_v4(),
            "moderator",
            &[Permission::AdminAccess, Permission::AppLogin],
        );

        assert!(admin.require_all(["app.login", "admin.access"]).is_ok());
        assert!(admin.require_all(Vec::<String>::new()).is_ok());
        let denied = admin
            .require_all(["app.login", "messages.send"])
            .unwrap_err()
            .into_response();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(denied.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body, "You are not allowed to do this");
    }
}
