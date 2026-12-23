//! Router contract: builds the real application router with a test state and checks what a client sees
//! for every method and path. It needs no network and no database: the pool points at a port that
//! refuses connections, so any request that reaches the database fails fast with a 500.

use std::{
    io,
    sync::{Arc, Mutex, OnceLock},
};

use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderValue, Method, Request, StatusCode, header},
    response::Response,
};
use metrics_exporter_prometheus::PrometheusBuilder;
use tower::ServiceExt;
use uuid::Uuid;

use openmeet_server::{
    AppState,
    auth::{GuestPasses, JwtConfig},
    build_router,
    db::create_pool,
    email::{EmailRenderer, EmailService, LogTransport},
    rooms::MeetingRecorder,
    sfu::{
        participant::{Participant, ParticipantConnection},
        repository::{InMemoryRoomRepository, RoomRepository},
    },
    social::SocialEventHub,
    storage::{ObjectStorage, StoredObject},
};

const UNREACHABLE_DATABASE_URL: &str = "postgres://openmeet:openmeet@127.0.0.1:1/openmeet";
const JWT_SECRET: &str = "router-contract-test-secret";
const ALLOWED_ORIGIN: &str = "http://localhost:5174";
const REQUEST_ID: &str = "x-request-id";
const INTERNAL_SERVER_ERROR: &str = "Internal server error";

struct FakeObjectStorage;

#[async_trait]
impl ObjectStorage for FakeObjectStorage {
    async fn upload(&self, _key: &str, _content_type: &str, _bytes: Vec<u8>) -> anyhow::Result<()> {
        Ok(())
    }

    async fn download(&self, _key: &str) -> anyhow::Result<StoredObject> {
        anyhow::bail!("no avatars in the router contract test")
    }

    async fn delete(&self, _key: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

fn jwt() -> JwtConfig {
    JwtConfig::new(JWT_SECRET, 15, 7)
}

fn test_router() -> Router {
    test_router_with(GuestPasses::new(), Arc::new(InMemoryRoomRepository::new()))
}

fn test_router_with(guest_passes: GuestPasses, room_repo: Arc<InMemoryRoomRepository>) -> Router {
    captured_logs();
    let pool = create_pool(UNREACHABLE_DATABASE_URL);
    let social_events = SocialEventHub::new();
    let meeting_recorder = MeetingRecorder::start(pool.clone(), social_events.clone());
    build_router(AppState {
        pool,
        jwt: jwt(),
        room_repo,
        metrics_handle: PrometheusBuilder::new().build_recorder().handle(),
        enforce_room_access: false,
        object_storage: Arc::new(FakeObjectStorage),
        social_events,
        meeting_recorder,
        email: EmailService::start(
            EmailRenderer::new("OpenMeet", ALLOWED_ORIGIN).unwrap(),
            Arc::new(LogTransport),
        ),
        // Google sign-in is off, as when GOOGLE_CLIENT_ID is not set.
        google: None,
        guest_passes,
    })
}

fn access_token() -> String {
    jwt().create_access_token(Uuid::new_v4()).unwrap()
}

/// What a request carries in its body. Every route gets inputs that pass its path, query, and body
/// extractors, so the route tables reach the auth check whatever order a handler lists its extractors in.
#[derive(Clone, Copy)]
enum Payload {
    None,
    Json(&'static str),
    Multipart,
}

struct Route {
    method: Method,
    path: String,
    payload: Payload,
}

fn route(method: Method, path: impl Into<String>, payload: Payload) -> Route {
    Route {
        method,
        path: path.into(),
        payload,
    }
}

fn get(path: impl Into<String>) -> Route {
    route(Method::GET, path, Payload::None)
}

fn delete(path: impl Into<String>) -> Route {
    route(Method::DELETE, path, Payload::None)
}

fn post(path: impl Into<String>, body: &'static str) -> Route {
    route(Method::POST, path, Payload::Json(body))
}

fn patch(path: impl Into<String>, body: &'static str) -> Route {
    route(Method::PATCH, path, Payload::Json(body))
}

fn multipart(path: impl Into<String>) -> Route {
    route(Method::POST, path, Payload::Multipart)
}

fn request(route: &Route, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(route.method.clone())
        .uri(&route.path);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    match route.payload {
        Payload::None => builder.body(Body::empty()).unwrap(),
        Payload::Json(body) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap(),
        Payload::Multipart => builder
            .header(
                header::CONTENT_TYPE,
                "multipart/form-data; boundary=contract",
            )
            .body(Body::from("--contract--\r\n"))
            .unwrap(),
    }
}

async fn send(router: &Router, request: Request<Body>) -> Response {
    router.clone().oneshot(request).await.unwrap()
}

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn describe(route: &Route) -> String {
    format!("{} {}", route.method, route.path)
}

fn assert_request_id(response: &Response, what: &str) {
    let request_id = response.headers().get(REQUEST_ID);
    assert!(
        request_id.is_some_and(|value| !value.is_empty()),
        "{what}: response has no {REQUEST_ID} header"
    );
}

/// Every route that requires a signed-in user, with inputs that reach the auth check.
fn signed_in_routes() -> Vec<Route> {
    let id = Uuid::new_v4();
    let other = Uuid::new_v4();
    let room = "contract-room";
    vec![
        get("/auth/me"),
        post("/auth/email/verification", "{}"),
        // Friends, users, and the own profile.
        get("/social/friends"),
        post("/social/friends", "{}"),
        delete(format!("/social/friends/{id}")),
        post(format!("/social/friends/{id}/accept"), "{}"),
        get("/social/users?query=ada"),
        get(format!("/social/users/{id}/profile")),
        get("/social/users/by-nickname/ada/profile"),
        get(format!("/social/users/{id}/avatar")),
        get("/social/me/profile"),
        patch("/social/me/profile", "{}"),
        multipart("/social/me/profile/avatar"),
        delete("/social/me/profile/avatar"),
        post("/social/presence", "{}"),
        // Notifications and badges.
        get("/social/notifications"),
        post(format!("/social/notifications/{id}/read"), "{}"),
        get("/social/badges"),
        // Calls.
        post(format!("/social/conversations/{id}/call-sessions"), "{}"),
        get("/social/call-sessions/incoming"),
        get(format!("/social/call-sessions/{id}")),
        post(
            format!("/social/call-sessions/{id}/respond"),
            r#"{"accept":true}"#,
        ),
        post(format!("/social/call-sessions/{id}/cancel"), "{}"),
        // Meeting history.
        get("/social/meeting-sessions"),
        get(format!("/social/meeting-sessions/{id}")),
        post(format!("/social/meeting-sessions/{id}/read"), "{}"),
        post(format!("/social/meeting-sessions/{id}/unread"), "{}"),
        get(format!("/social/meeting-sessions/rooms/{room}/summary")),
        get(format!("/social/meeting-sessions/rooms/{room}/presence")),
        // Meetings.
        post("/social/meeting-rooms", r#"{"accessPolicy":"open"}"#),
        patch(
            format!("/social/meeting-rooms/{room}"),
            r#"{"accessPolicy":"open"}"#,
        ),
        get(format!("/social/meeting-rooms/{room}/candidates")),
        post(
            format!("/social/meeting-rooms/{room}/invitations"),
            r#"{"userId":"00000000-0000-0000-0000-000000000001"}"#,
        ),
        post(format!("/social/meeting-rooms/{room}/chat"), "{}"),
        // Link previews and GIFs.
        get("/social/link-previews?url=https%3A%2F%2Fexample.com"),
        get("/social/link-previews/image?url=https%3A%2F%2Fexample.com"),
        get("/social/gifs?q=cat"),
        get("/social/gifs/abc123/image"),
        // Conversations and groups.
        get("/social/conversations"),
        get(format!("/social/conversations/{id}")),
        get("/social/conversations/groups"),
        post(
            "/social/conversations/groups",
            r#"{"title":"Contract","accessPolicy":"open"}"#,
        ),
        post(
            "/social/conversations/groups/code/info",
            r#"{"groupCode":"ABC123"}"#,
        ),
        post(
            "/social/conversations/groups/code/join",
            r#"{"groupCode":"ABC123"}"#,
        ),
        get("/social/conversations/groups/search?query=contract"),
        get(format!("/social/conversations/groups/{id}/info")),
        post(format!("/social/conversations/groups/{id}/unlock"), "{}"),
        post(format!("/social/conversations/groups/{id}/join"), "{}"),
        post(format!("/social/conversations/groups/{id}/leave"), "{}"),
        post(
            format!("/social/conversations/groups/{id}/policy"),
            r#"{"accessPolicy":"open"}"#,
        ),
        get(format!("/social/conversations/groups/{id}/avatar")),
        multipart(format!("/social/conversations/groups/{id}/avatar")),
        delete(format!("/social/conversations/groups/{id}/avatar")),
        get(format!("/social/conversations/groups/{id}/members")),
        post(
            format!("/social/conversations/groups/{id}/members"),
            r#"{"userId":"00000000-0000-0000-0000-000000000001"}"#,
        ),
        get(format!(
            "/social/conversations/groups/{id}/candidates?query=ada"
        )),
        post(
            format!("/social/conversations/groups/{id}/invitations"),
            r#"{"userId":"00000000-0000-0000-0000-000000000001"}"#,
        ),
        get("/social/conversations/groups/invitations"),
        post(
            format!("/social/conversations/groups/invitations/{id}/accept"),
            "{}",
        ),
        post(
            format!("/social/conversations/groups/invitations/{id}/decline"),
            "{}",
        ),
        delete(format!("/social/conversations/groups/{id}/members/{other}")),
        post(
            format!("/social/conversations/groups/{id}/members/{other}/role"),
            r#"{"role":"admin"}"#,
        ),
        delete(format!("/social/conversations/groups/{id}")),
        patch(format!("/social/conversations/groups/{id}"), "{}"),
        get("/social/conversations/direct/requests"),
        post(format!("/social/conversations/direct/{other}"), "{}"),
        post(
            format!("/social/conversations/direct/requests/{id}/respond"),
            r#"{"accept":true}"#,
        ),
        // Messages and shared media.
        get(format!("/social/conversations/{id}/messages")),
        post(
            format!("/social/conversations/{id}/messages"),
            r#"{"content":"hello"}"#,
        ),
        patch(
            format!("/social/conversations/{id}/messages/1"),
            r#"{"content":"edited"}"#,
        ),
        post(
            format!("/social/conversations/{id}/messages/1/edit/read"),
            "{}",
        ),
        get(format!("/social/conversations/{id}/shared?kind=media")),
        get(format!("/social/conversations/{id}/shared/counts")),
        multipart(format!("/social/conversations/{id}/messages/attachments")),
        get(format!("/social/conversations/{id}/attachments/{other}")),
        post(
            format!("/social/conversations/{id}/messages/1/reactions"),
            r#"{"emoji":"👍"}"#,
        ),
        post(format!("/social/conversations/{id}/read"), "{}"),
        post(format!("/social/conversations/{id}/unread"), "{}"),
        delete(format!("/social/conversations/{id}")),
    ]
}

/// Every admin route, with inputs that reach the admin check.
fn admin_routes() -> Vec<Route> {
    let id = Uuid::new_v4();
    vec![
        get("/admin/me"),
        get("/admin/overview"),
        get("/admin/rooms"),
        get("/admin/users"),
        patch(format!("/admin/users/{id}"), r#"{"role":"user"}"#),
        delete(format!("/admin/users/{id}")),
        get("/admin/permissions"),
        get("/admin/roles"),
        post("/admin/roles", r#"{"name":"contract"}"#),
        patch("/admin/roles/contract", "{}"),
        delete("/admin/roles/contract"),
    ]
}

/// Friend-call invitations and the old meeting history were deleted.
fn deleted_legacy_routes() -> Vec<Route> {
    let id = Uuid::new_v4();
    vec![
        post(
            "/social/calls",
            r#"{"friendId":"00000000-0000-0000-0000-000000000001"}"#,
        ),
        get("/social/calls/incoming"),
        post(format!("/social/calls/{id}/respond"), r#"{"accept":true}"#),
        get("/social/meetings"),
        post("/social/meetings", r#"{"roomId":"contract-room"}"#),
        delete(format!("/social/meetings/{id}")),
    ]
}

#[tokio::test]
async fn signed_in_routes_reject_missing_token_with_401() {
    let router = test_router();
    for route in signed_in_routes() {
        let response = send(&router, request(&route, None)).await;
        let what = describe(&route);
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{what}");
        assert_request_id(&response, &what);
        assert_eq!(
            body_text(response).await,
            "Missing authorization header",
            "{what}"
        );
    }
}

#[tokio::test]
async fn signed_in_routes_reject_invalid_token_with_401() {
    let router = test_router();
    for route in signed_in_routes() {
        let response = send(&router, request(&route, Some("not-a-token"))).await;
        let what = describe(&route);
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{what}");
        assert_eq!(
            body_text(response).await,
            "Invalid or expired token",
            "{what}"
        );
    }
}

#[tokio::test]
async fn admin_routes_reject_missing_token_with_401() {
    let router = test_router();
    for route in admin_routes() {
        let response = send(&router, request(&route, None)).await;
        let what = describe(&route);
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{what}");
        assert_request_id(&response, &what);
        assert_eq!(
            body_text(response).await,
            "Missing authorization header",
            "{what}"
        );
    }
}

#[tokio::test]
async fn admin_routes_reject_invalid_token_with_401() {
    let router = test_router();
    for route in admin_routes() {
        let response = send(&router, request(&route, Some("not-a-token"))).await;
        let what = describe(&route);
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{what}");
        assert_eq!(
            body_text(response).await,
            "Invalid or expired token",
            "{what}"
        );
    }
}

#[tokio::test]
async fn non_bearer_authorization_is_rejected_with_401() {
    let router = test_router();
    for route in [get("/auth/me"), get("/admin/me")] {
        let request = Request::builder()
            .uri(&route.path)
            .header(header::AUTHORIZATION, "Basic YWRhOnNlY3JldA==")
            .body(Body::empty())
            .unwrap();
        let response = send(&router, request).await;
        let what = describe(&route);
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{what}");
        assert_eq!(
            body_text(response).await,
            "Invalid authorization format",
            "{what}"
        );
    }
}

/// Routes that take the signed-in user or admin extractor check the token before they read the path,
/// query, or body, so a request without a token gets 401 even when its inputs are malformed.
#[tokio::test]
async fn extractor_routes_check_the_token_before_their_inputs() {
    let router = test_router();
    for route in [
        patch("/admin/users/not-a-uuid", "{"),
        delete("/admin/users/not-a-uuid"),
        get("/admin/users?page=not-a-number"),
        post("/admin/roles", "{"),
        post("/admin/roles", "{}"),
        patch("/admin/roles/contract", "not json"),
        post("/social/friends", "{"),
        delete("/social/friends/not-a-uuid"),
        post("/social/friends/not-a-uuid/accept", "{}"),
        get("/social/link-previews"),
        get("/social/link-previews/image"),
        post("/social/notifications/not-a-uuid/read", "{}"),
        get("/social/gifs"),
        get("/social/gifs?q=cat&limit=not-a-number"),
        post("/social/meeting-rooms", "{"),
        post("/social/meeting-rooms", "{}"),
        patch("/social/meeting-rooms/contract-room", "{"),
        post("/social/meeting-rooms/contract-room/invitations", "{}"),
        get("/social/meeting-sessions?limit=not-a-number"),
        get("/social/meeting-sessions/not-a-uuid"),
        post("/social/meeting-sessions/not-a-uuid/read", "{}"),
        post("/social/meeting-sessions/not-a-uuid/unread", "{}"),
        get("/social/users"),
        get("/social/users/not-a-uuid/profile"),
        get("/social/users/not-a-uuid/avatar?size=huge"),
        patch("/social/me/profile", "{"),
        post("/social/conversations/direct/not-a-uuid", "{}"),
        post(
            "/social/conversations/direct/requests/not-a-uuid/respond",
            "{",
        ),
        post("/social/conversations/not-a-uuid/read", "{}"),
        post("/social/conversations/not-a-uuid/unread", "{}"),
        delete("/social/conversations/not-a-uuid"),
        get("/social/conversations/not-a-uuid/shared?kind=music"),
        get("/social/conversations/not-a-uuid/shared/counts"),
        post("/social/conversations/not-a-uuid/call-sessions", "{}"),
        get("/social/call-sessions/not-a-uuid"),
        post("/social/call-sessions/not-a-uuid/respond", "{"),
        post("/social/call-sessions/not-a-uuid/cancel", "{}"),
        get("/social/conversations/not-a-uuid/messages?before=not-a-number"),
        post("/social/conversations/not-a-uuid/messages", "{"),
        multipart("/social/conversations/not-a-uuid/messages/attachments"),
        get("/social/conversations/not-a-uuid/attachments/not-a-uuid"),
        post(
            "/social/conversations/not-a-uuid/messages/not-a-number/reactions",
            "{",
        ),
        post("/social/conversations/groups", "{"),
        post("/social/conversations/groups/code/info", "{"),
        post("/social/conversations/groups/code/join", "{}"),
        get("/social/conversations/groups/search"),
        get("/social/conversations/groups/not-a-uuid/info"),
        post("/social/conversations/groups/not-a-uuid/unlock", "{"),
        post("/social/conversations/groups/not-a-uuid/join", "{"),
        post("/social/conversations/groups/not-a-uuid/leave", "{}"),
        post("/social/conversations/groups/not-a-uuid/policy", "{}"),
        get("/social/conversations/groups/not-a-uuid/avatar?size=huge"),
        delete("/social/conversations/groups/not-a-uuid/avatar"),
        get("/social/conversations/groups/not-a-uuid/members?offset=many"),
        post("/social/conversations/groups/not-a-uuid/members", "{}"),
        get("/social/conversations/groups/not-a-uuid/candidates"),
        post("/social/conversations/groups/not-a-uuid/invitations", "{"),
        post(
            "/social/conversations/groups/invitations/not-a-uuid/accept",
            "{",
        ),
        post(
            "/social/conversations/groups/invitations/not-a-uuid/decline",
            "{}",
        ),
        delete("/social/conversations/groups/not-a-uuid/members/not-a-uuid"),
        post(
            "/social/conversations/groups/not-a-uuid/members/not-a-uuid/role",
            "{}",
        ),
        delete("/social/conversations/groups/not-a-uuid"),
        patch("/social/conversations/groups/not-a-uuid", "{"),
    ] {
        let response = send(&router, request(&route, None)).await;
        let what = describe(&route);
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{what}");
        assert_eq!(
            body_text(response).await,
            "Missing authorization header",
            "{what}"
        );
    }
}

#[tokio::test]
async fn deleted_legacy_routes_return_404() {
    let router = test_router();
    let token = access_token();
    for route in deleted_legacy_routes() {
        let response = send(&router, request(&route, Some(&token))).await;
        let what = describe(&route);
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{what}");
        assert_request_id(&response, &what);
    }
}

#[tokio::test]
async fn health_and_metrics_are_public() {
    let router = test_router();

    let response = send(&router, request(&get("/health"), None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_request_id(&response, "GET /health");
    assert_eq!(body_text(response).await, "OK");

    let response = send(&router, request(&get("/metrics"), None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_request_id(&response, "GET /metrics");
}

#[tokio::test]
async fn websocket_routes_accept_upgrades_without_a_token() {
    let router = test_router();
    for path in ["/ws", "/social/events"] {
        let request = Request::builder()
            .uri(path)
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::ORIGIN, ALLOWED_ORIGIN)
            .body(Body::empty())
            .unwrap();
        let response = send(&router, request).await;
        // In-process requests carry no hyper upgrade state, so a valid upgrade request stops at 426.
        // That is past routing and past every check the handshake makes before the socket opens.
        assert_eq!(
            response.status(),
            StatusCode::UPGRADE_REQUIRED,
            "GET {path}"
        );
        assert_request_id(&response, path);
    }
}

#[tokio::test]
async fn auth_routes_are_public() {
    let router = test_router();

    let response = send(
        &router,
        request(
            &post(
                "/auth/register",
                r#"{"email":"ada@example.com","name":"Ada","nickname":"A!","password":"secret"}"#,
            ),
            None,
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_text(response).await,
        "Nickname must be 3 to 50 lowercase letters, numbers, or underscores"
    );

    // Without a database these reach the pool and fail, which shows they skip the token check.
    for route in [
        post(
            "/auth/login",
            r#"{"email":"ada@example.com","password":"secret"}"#,
        ),
        post("/auth/refresh", r#"{"refresh_token":"contract"}"#),
        post("/auth/logout", r#"{"refresh_token":"contract"}"#),
        post("/auth/email/verify", r#"{"token":"contract"}"#),
        post("/auth/password/forgot", r#"{"email":"ada@example.com"}"#),
        post(
            "/auth/password/reset",
            r#"{"token":"contract","password":"secret-password"}"#,
        ),
    ] {
        let response = send(&router, request(&route, None)).await;
        let what = describe(&route);
        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{what}"
        );
        assert_request_id(&response, &what);
        assert_eq!(body_text(response).await, INTERNAL_SERVER_ERROR, "{what}");
    }
}

#[tokio::test]
async fn password_reset_checks_the_password_before_the_database() {
    let router = test_router();

    for password in ["short", &"x".repeat(129)] {
        let body = format!(r#"{{"token":"contract","password":"{password}"}}"#);
        let response = send(
            &router,
            Request::builder()
                .method(Method::POST)
                .uri("/auth/password/reset")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_text(response).await,
            "Password must be 6 to 128 characters"
        );
    }
}

#[tokio::test]
async fn google_sign_in_is_unavailable_without_a_client_id() {
    let router = test_router();

    let response = send(
        &router,
        request(&post("/auth/google", r#"{"credential":"contract"}"#), None),
    )
    .await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body_text(response).await,
        "Google sign-in is not configured"
    );
}

#[tokio::test]
async fn meeting_rooms_admit_guests_without_a_token() {
    let router = test_router();

    // A guest passes the auth check and reaches the room ID check.
    let response = send(&router, request(&get("/social/meeting-rooms/bad.id"), None)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_text(response).await, "Invalid room ID");

    let route = post(
        "/social/meeting-rooms/bad.id/password",
        r#"{"password":"secret"}"#,
    );
    let response = send(&router, request(&route, None)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_text(response).await, "Invalid room ID");

    // A token that is present but invalid is still rejected.
    let response = send(
        &router,
        request(&get("/social/meeting-rooms/contract-room"), Some("bad")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(body_text(response).await, "Invalid or expired token");
}

#[tokio::test]
async fn database_failures_return_the_shared_500_body() {
    let router = test_router();
    let token = access_token();
    let id = Uuid::new_v4();
    // Routes that reach the database. The admin routes fail in the admin extractor, which loads the role
    // and its permissions.
    for route in [
        get("/auth/me"),
        get("/admin/me"),
        get("/admin/overview"),
        get("/admin/roles"),
        delete("/admin/roles/contract"),
        get("/admin/users"),
        patch(format!("/admin/users/{id}"), r#"{"role":"user"}"#),
        delete(format!("/admin/users/{id}")),
        get("/social/users?query=ada"),
        get(format!("/social/users/{id}/profile")),
        get("/social/users/by-nickname/ada/profile"),
        get(format!("/social/users/{id}/avatar")),
        get("/social/me/profile"),
        patch("/social/me/profile", "{}"),
        delete("/social/me/profile/avatar"),
        get("/social/friends"),
        post("/social/friends", r#"{"email":"ada@example.com"}"#),
        delete(format!("/social/friends/{id}")),
        post(format!("/social/friends/{id}/accept"), "{}"),
        post("/social/presence", "{}"),
        get("/social/badges"),
        get("/social/notifications"),
        post(format!("/social/notifications/{id}/read"), "{}"),
        get("/social/conversations"),
        get("/social/conversations/direct/requests"),
        post(format!("/social/conversations/direct/{id}"), "{}"),
        post(
            format!("/social/conversations/direct/requests/{id}/respond"),
            r#"{"accept":true}"#,
        ),
        post(format!("/social/conversations/{id}/read"), "{}"),
        post(format!("/social/conversations/{id}/unread"), "{}"),
        delete(format!("/social/conversations/{id}")),
        get(format!("/social/conversations/{id}/shared?kind=media")),
        get(format!("/social/conversations/{id}/shared/counts")),
        get(format!("/social/conversations/{id}/messages")),
        post(
            format!("/social/conversations/{id}/messages"),
            r#"{"content":"hello"}"#,
        ),
        multipart(format!("/social/conversations/{id}/messages/attachments")),
        get(format!("/social/conversations/{id}/attachments/{id}")),
        post(
            format!("/social/conversations/{id}/messages/1/reactions"),
            r#"{"emoji":"👍"}"#,
        ),
        get("/social/conversations/groups"),
        post(
            "/social/conversations/groups",
            r#"{"title":"Harbor","accessPolicy":"open"}"#,
        ),
        post(
            "/social/conversations/groups/code/info",
            r#"{"groupCode":"calm-harbor"}"#,
        ),
        post(
            "/social/conversations/groups/code/join",
            r#"{"groupCode":"calm-harbor"}"#,
        ),
        get("/social/conversations/groups/search?query=contract"),
        get(format!("/social/conversations/groups/{id}/info")),
        post(format!("/social/conversations/groups/{id}/unlock"), "{}"),
        post(format!("/social/conversations/groups/{id}/join"), "{}"),
        post(format!("/social/conversations/groups/{id}/leave"), "{}"),
        post(
            format!("/social/conversations/groups/{id}/policy"),
            r#"{"accessPolicy":"open"}"#,
        ),
        get(format!("/social/conversations/groups/{id}/avatar")),
        multipart(format!("/social/conversations/groups/{id}/avatar")),
        delete(format!("/social/conversations/groups/{id}/avatar")),
        get(format!("/social/conversations/groups/{id}/members")),
        post(
            format!("/social/conversations/groups/{id}/members"),
            r#"{"userId":"00000000-0000-0000-0000-000000000001"}"#,
        ),
        get(format!(
            "/social/conversations/groups/{id}/candidates?query=ada"
        )),
        post(
            format!("/social/conversations/groups/{id}/invitations"),
            r#"{"userId":"00000000-0000-0000-0000-000000000001"}"#,
        ),
        get("/social/conversations/groups/invitations"),
        post(
            format!("/social/conversations/groups/invitations/{id}/accept"),
            "{}",
        ),
        post(
            format!("/social/conversations/groups/invitations/{id}/decline"),
            "{}",
        ),
        delete(format!("/social/conversations/groups/{id}/members/{id}")),
        post(
            format!("/social/conversations/groups/{id}/members/{id}/role"),
            r#"{"role":"admin"}"#,
        ),
        delete(format!("/social/conversations/groups/{id}")),
        patch(
            format!("/social/conversations/groups/{id}"),
            r#"{"title":"Harbor"}"#,
        ),
        get("/admin/rooms"),
        post("/social/meeting-rooms", r#"{"accessPolicy":"open"}"#),
        get("/social/meeting-rooms/contract-room"),
        patch(
            "/social/meeting-rooms/contract-room",
            r#"{"accessPolicy":"open"}"#,
        ),
        post(
            "/social/meeting-rooms/contract-room/password",
            r#"{"password":"secret"}"#,
        ),
        get("/social/meeting-rooms/contract-room/candidates"),
        post(
            "/social/meeting-rooms/contract-room/invitations",
            r#"{"userId":"00000000-0000-0000-0000-000000000001"}"#,
        ),
        get("/social/meeting-sessions"),
        get(format!("/social/meeting-sessions/{id}")),
        post(format!("/social/meeting-sessions/{id}/read"), "{}"),
        post(format!("/social/meeting-sessions/{id}/unread"), "{}"),
        get("/social/meeting-sessions/rooms/contract-room/summary"),
        get("/social/meeting-sessions/rooms/contract-room/presence"),
        post(format!("/social/conversations/{id}/call-sessions"), "{}"),
        get("/social/call-sessions/incoming"),
        get(format!("/social/call-sessions/{id}")),
        post(
            format!("/social/call-sessions/{id}/respond"),
            r#"{"accept":true}"#,
        ),
        post(format!("/social/call-sessions/{id}/cancel"), "{}"),
    ] {
        let response = send(&router, request(&route, Some(&token))).await;
        let what = describe(&route);
        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{what}"
        );
        assert_request_id(&response, &what);
        assert_eq!(body_text(response).await, INTERNAL_SERVER_ERROR, "{what}");
    }
}

#[tokio::test]
async fn friend_requests_need_an_email_or_a_user_id() {
    let router = test_router();
    let route = post("/social/friends", r#"{"email":"  "}"#);

    let response = send(&router, request(&route, Some(&access_token()))).await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_text(response).await, "Email or user ID is required");
}

/// The upload is checked before the database, so a request without an avatar file never reaches it.
#[tokio::test]
async fn profiles_by_an_invalid_nickname_are_not_found() {
    let router = test_router();
    let token = access_token();

    // A nickname that no account can have is unknown without a database lookup.
    for path in [
        "/social/users/by-nickname/ab/profile",
        "/social/users/by-nickname/not-a-nickname/profile",
    ] {
        let response = send(&router, request(&get(path), Some(&token))).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        assert_eq!(body_text(response).await, "User not found", "{path}");
    }
}

#[tokio::test]
async fn avatar_uploads_need_an_avatar_file() {
    let router = test_router();
    let route = multipart("/social/me/profile/avatar");

    let response = send(&router, request(&route, Some(&access_token()))).await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_text(response).await, "Avatar file is required");
}

/// A link that is not a public web URL is refused before any network request.
#[tokio::test]
async fn link_previews_refuse_non_public_links() {
    let router = test_router();
    let token = access_token();
    for route in [
        get("/social/link-previews?url=http%3A%2F%2F127.0.0.1%2F"),
        get("/social/link-previews/image?url=http%3A%2F%2Flocalhost%2Fadmin"),
    ] {
        let response = send(&router, request(&route, Some(&token))).await;
        let what = describe(&route);
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{what}");
        assert_eq!(body_text(response).await, "Unsupported link", "{what}");
    }
}

/// Room routes check the room ID before they reach the database.
#[tokio::test]
async fn room_history_routes_refuse_invalid_room_ids() {
    let router = test_router();
    let token = access_token();
    for route in [
        get("/social/meeting-sessions/rooms/bad.room/summary"),
        get("/social/meeting-sessions/rooms/bad.room/presence"),
        post("/social/meeting-rooms/bad.room/chat", "{}"),
    ] {
        let response = send(&router, request(&route, Some(&token))).await;
        let what = describe(&route);
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{what}");
        assert_eq!(body_text(response).await, "Invalid room ID", "{what}");
    }
}

/// The test process sets no Giphy env, so both GIF routes fail closed before they contact anything.
#[tokio::test]
async fn gif_routes_without_giphy_env_are_not_configured() {
    let router = test_router();
    let token = access_token();
    for route in [
        get("/social/gifs?q=cat"),
        get("/social/gifs/abc123/image"),
        get("/social/gifs/abc123/image?size=preview"),
    ] {
        let response = send(&router, request(&route, Some(&token))).await;
        let what = describe(&route);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{what}");
        assert_eq!(
            body_text(response).await,
            "GIF search is not configured",
            "{what}"
        );
    }
}

#[tokio::test]
async fn cors_exposes_the_request_id_header() {
    let router = test_router();

    let preflight = Request::builder()
        .method(Method::OPTIONS)
        .uri("/social/badges")
        .header(header::ORIGIN, ALLOWED_ORIGIN)
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
        .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
        .body(Body::empty())
        .unwrap();
    let response = send(&router, preflight).await;
    assert!(response.status().is_success());
    assert_request_id(&response, "OPTIONS /social/badges");
    assert_eq!(
        response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(&HeaderValue::from_static(ALLOWED_ORIGIN))
    );

    let request = Request::builder()
        .uri("/health")
        .header(header::ORIGIN, ALLOWED_ORIGIN)
        .body(Body::empty())
        .unwrap();
    let response = send(&router, request).await;
    let exposed = response
        .headers()
        .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        exposed.split(',').any(|name| name.trim() == REQUEST_ID),
        "exposed headers: {exposed:?}"
    );
}

#[tokio::test]
async fn unknown_paths_return_404_with_a_request_id() {
    let router = test_router();
    let response = send(&router, request(&get("/no-such-route"), None)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_request_id(&response, "GET /no-such-route");
}

#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl io::Write for CapturedLogs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// One global subscriber for the whole test binary. Tests run in parallel, and tracing caches whether a
/// callsite is enabled, so a subscriber scoped to one test can miss spans that another test hit first.
fn captured_logs() -> &'static CapturedLogs {
    static LOGS: OnceLock<CapturedLogs> = OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = CapturedLogs::default();
        let writer = logs.clone();
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .init();
        logs
    })
}

#[tokio::test]
async fn error_logs_carry_the_request_id_method_and_route() {
    let router = test_router();
    let response = send(
        &router,
        request(&get("/social/badges"), Some(&access_token())),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let request_id = response.headers()[REQUEST_ID].to_str().unwrap().to_string();

    let output = String::from_utf8(captured_logs().0.lock().unwrap().clone()).unwrap();
    let line = output
        .lines()
        .find(|line| line.contains(&request_id) && line.contains("ERROR"))
        .unwrap_or_else(|| panic!("no error log line carries the request ID:\n{output}"));
    assert!(line.contains("method=GET"), "{line}");
    assert!(line.contains("route=/social/badges"), "{line}");
}

const GUEST_ROOM: &str = "guest-room";

/// A router with one guest connected to `GUEST_ROOM`, and that guest's pass.
async fn router_with_connected_guest() -> (
    Router,
    GuestPasses,
    Arc<InMemoryRoomRepository>,
    String,
    String,
) {
    let guest_passes = GuestPasses::new();
    let room_repo = Arc::new(InMemoryRoomRepository::new());
    let participant_id = Uuid::new_v4().to_string();
    room_repo.create_room(GUEST_ROOM.to_string()).await.unwrap();
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    room_repo
        .get_room(GUEST_ROOM)
        .await
        .unwrap()
        .write()
        .await
        .add_participant(ParticipantConnection::new(
            Participant::new(participant_id.clone(), "Guest Ada".to_string()),
            sender,
        ));
    let token = guest_passes
        .issue(GUEST_ROOM, &participant_id, "Guest Ada")
        .unwrap();
    let router = test_router_with(guest_passes.clone(), Arc::clone(&room_repo));
    (router, guest_passes, room_repo, participant_id, token)
}

fn guest_request(route: &Route, token: &str) -> Request<Body> {
    let mut request = request(route, None);
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Guest {token}")).unwrap(),
    );
    request
}

/// The only routes a guest pass opens: what a meeting chat needs.
fn meeting_chat_routes(conversation_id: Uuid) -> Vec<Route> {
    let other = Uuid::new_v4();
    vec![
        post(format!("/social/meeting-rooms/{GUEST_ROOM}/chat"), "{}"),
        get(format!("/social/conversations/{conversation_id}")),
        get(format!("/social/conversations/{conversation_id}/messages")),
        post(
            format!("/social/conversations/{conversation_id}/messages"),
            r#"{"content":"hello"}"#,
        ),
        multipart(format!(
            "/social/conversations/{conversation_id}/messages/attachments"
        )),
        get(format!(
            "/social/conversations/{conversation_id}/attachments/{other}"
        )),
        post(
            format!("/social/conversations/{conversation_id}/read"),
            "{}",
        ),
        post("/social/conversations/delivered", "{}"),
    ]
}

fn is_meeting_chat_route(route: &Route) -> bool {
    meeting_chat_routes(Uuid::nil()).iter().any(|chat_route| {
        chat_route.method == route.method && path_shape(&chat_route.path) == path_shape(&route.path)
    })
}

/// A path with its UUIDs and the contract room replaced, so routes compare by shape.
fn path_shape(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            if Uuid::parse_str(segment).is_ok() {
                "{id}"
            } else if segment == GUEST_ROOM || segment == "contract-room" {
                "{room}"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[tokio::test]
async fn a_guest_pass_opens_no_signed_in_or_admin_route_outside_the_meeting_chat() {
    let (router, _, _, _, token) = router_with_connected_guest().await;
    let routes = signed_in_routes()
        .into_iter()
        .filter(|route| !is_meeting_chat_route(route))
        .chain(admin_routes());
    for route in routes {
        let response = send(&router, guest_request(&route, &token)).await;
        let what = describe(&route);
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{what}");
        assert_eq!(
            body_text(response).await,
            "Invalid authorization format",
            "{what}"
        );
    }
}

#[tokio::test]
async fn a_connected_guest_reaches_the_meeting_chat_routes() {
    let (router, _, _, _, token) = router_with_connected_guest().await;
    for route in meeting_chat_routes(Uuid::new_v4()) {
        let response = send(&router, guest_request(&route, &token)).await;
        let what = describe(&route);
        // The pass was accepted, so the request went on to the database, which this test does not have.
        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{what}"
        );
    }
}

#[tokio::test]
async fn a_guest_pass_opens_only_its_own_rooms_meeting_chat() {
    let (router, _, _, _, token) = router_with_connected_guest().await;
    let route = post("/social/meeting-rooms/another-room/chat", "{}");

    let response = send(&router, guest_request(&route, &token)).await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_text(response).await,
        "Join the meeting to use its chat"
    );
}

#[tokio::test]
async fn a_guest_pass_ends_when_the_guest_leaves() {
    let (router, guest_passes, _, participant_id, token) = router_with_connected_guest().await;
    guest_passes.revoke(&participant_id);

    for route in meeting_chat_routes(Uuid::new_v4()) {
        let response = send(&router, guest_request(&route, &token)).await;
        let what = describe(&route);
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{what}");
        assert_eq!(
            body_text(response).await,
            "Invalid or expired guest pass",
            "{what}"
        );
    }
}

#[tokio::test]
async fn a_guest_pass_ends_when_its_connection_is_no_longer_in_the_room() {
    let (router, _, room_repo, participant_id, token) = router_with_connected_guest().await;
    let room = room_repo.get_room(GUEST_ROOM).await.unwrap();
    let connection = room
        .write()
        .await
        .participants
        .remove(&participant_id)
        .unwrap();
    let route = get(format!("/social/conversations/{}", Uuid::new_v4()));

    let response = send(&router, guest_request(&route, &token)).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // The rejected pass is gone for good, even if the same connection turned up in the room again.
    room.write().await.add_participant(connection);
    let response = send(&router, guest_request(&route, &token)).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn unknown_guest_passes_and_access_tokens_as_guest_passes_are_rejected() {
    let (router, _, _, _, _) = router_with_connected_guest().await;
    let route = get(format!("/social/conversations/{}", Uuid::new_v4()));
    for token in ["not-a-pass".to_string(), access_token()] {
        let response = send(&router, guest_request(&route, &token)).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(body_text(response).await, "Invalid or expired guest pass");
    }
}
