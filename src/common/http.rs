//! HTTP plumbing every feature shares: allowed origins and CORS, request IDs and request spans, and
//! conditional-request matching.

use axum::{
    Router,
    extract::MatchedPath,
    http::{HeaderMap, HeaderName, HeaderValue, Method, Request, header},
};
use tower_http::{
    cors::{AllowOrigin, CorsLayer},
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, RequestId, SetRequestIdLayer},
    trace::TraceLayer,
};

/// Browser origins allowed when `CORS_ALLOWED_ORIGINS` is not set: the local Vite dev servers.
const DEFAULT_ALLOWED_ORIGINS: &str =
    "http://localhost:5173,http://127.0.0.1:5173,http://localhost:5174,http://127.0.0.1:5174";

pub const REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-request-id");

/// The origins from `CORS_ALLOWED_ORIGINS`, a comma-separated list, or the dev defaults. The REST CORS
/// policy and the WebSocket origin checks both read this list.
pub fn allowed_origins() -> Vec<HeaderValue> {
    let origins = std::env::var("CORS_ALLOWED_ORIGINS")
        .unwrap_or_else(|_| DEFAULT_ALLOWED_ORIGINS.to_string());
    parse_allowed_origins(&origins)
}

pub fn is_allowed_origin(origin: &str) -> bool {
    allowed_origins().iter().any(|allowed| allowed == origin)
}

pub(crate) fn cors_layer() -> CorsLayer {
    let origins = allowed_origins();
    assert!(
        !origins.is_empty(),
        "CORS_ALLOWED_ORIGINS must not be empty"
    );

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
        .expose_headers([REQUEST_ID_HEADER])
}

/// Gives every request an `x-request-id` (kept when the caller already sent one), returns it on every
/// response, and runs the request inside a span with the ID, the method, and the matched route, so
/// every log line written while handling the request carries them.
///
/// Apply it last, so it wraps CORS and the fallback and even preflight and 404 responses carry the ID.
pub(crate) fn with_request_tracing<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router
        .layer(PropagateRequestIdLayer::new(REQUEST_ID_HEADER))
        .layer(TraceLayer::new_for_http().make_span_with(request_span))
        .layer(SetRequestIdLayer::new(REQUEST_ID_HEADER, MakeRequestUuid))
}

fn request_span<B>(request: &Request<B>) -> tracing::Span {
    let request_id = request
        .extensions()
        .get::<RequestId>()
        .and_then(|id| id.header_value().to_str().ok())
        .unwrap_or_default();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str)
        .unwrap_or("<unmatched>");
    tracing::info_span!(
        "request",
        request_id = %request_id,
        method = %request.method(),
        route = %route,
    )
}

pub(crate) fn has_matching_if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| {
            let value = value.trim();
            value == "*"
                || value
                    .strip_prefix("W/")
                    .map(str::trim_start)
                    .unwrap_or(value)
                    == etag
        })
}

fn parse_allowed_origins(origins: &str) -> Vec<HeaderValue> {
    origins
        .split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(|origin| HeaderValue::from_str(origin).expect("invalid CORS_ALLOWED_ORIGINS value"))
        .collect()
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue, header};

    use super::{has_matching_if_none_match, parse_allowed_origins};

    #[test]
    fn parses_only_explicit_origins() {
        let origins = parse_allowed_origins("https://openmeets.eu, http://localhost:5174");

        assert_eq!(origins.len(), 2);
        assert_eq!(origins[0], "https://openmeets.eu");
        assert_eq!(origins[1], "http://localhost:5174");
    }

    #[test]
    fn matches_weak_wildcard_and_multiple_etags() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"old\", W/\"current\""),
        );
        assert!(has_matching_if_none_match(&headers, "\"current\""));

        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(has_matching_if_none_match(&headers, "\"current\""));
    }
}
