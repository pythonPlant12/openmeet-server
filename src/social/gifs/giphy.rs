//! The Giphy client: configuration from env, one shared HTTP client, a global request limit, and
//! size-limited reads of Giphy's responses.

use std::{sync::OnceLock, time::Duration};

use axum::http::StatusCode;
use reqwest::redirect;
use serde::Deserialize;
use tokio::sync::{Semaphore, SemaphorePermit};

use super::serializers::Gif;
use crate::common::{ApiError, ApiResult};

const FETCH_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_ID_LENGTH: usize = 64;
const MAX_SEARCH_BYTES: usize = 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;
const MAX_CONCURRENT_GIPHY_REQUESTS: usize = 8;

/// The operator's Giphy settings. Every value is required and has no default in code.
#[derive(Debug, PartialEq)]
pub(super) struct GiphyConfig {
    search_url: String,
    media_url: String,
    api_key: String,
}

impl GiphyConfig {
    /// Reads `GIPHY_SEARCH_URL`, `GIPHY_MEDIA_URL`, and `GIPHY_API_KEY` on every request, so `None`
    /// means GIF search is off.
    pub(super) fn from_env() -> Option<Self> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let value = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        Some(Self {
            search_url: value("GIPHY_SEARCH_URL")?,
            media_url: value("GIPHY_MEDIA_URL")?,
            api_key: value("GIPHY_API_KEY")?,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ImageSize {
    /// The picker's small rendition.
    Preview,
    Full,
}

impl ImageSize {
    fn file(self) -> &'static str {
        match self {
            Self::Preview => "200w.webp",
            Self::Full => "giphy.webp",
        }
    }
}

/// Searches Giphy for `search`, which the caller has trimmed and checked to be non-empty.
pub(super) async fn search(config: &GiphyConfig, search: &str, limit: u8) -> ApiResult<Vec<Gif>> {
    let limit = limit.to_string();
    let _permit = acquire_giphy_permit()?;
    let response = http_client()
        .get(&config.search_url)
        .query(&[
            ("api_key", config.api_key.as_str()),
            ("q", search),
            ("limit", limit.as_str()),
            ("rating", "g"),
        ])
        .send()
        .await
        .map_err(|error| {
            log_request_failure("search", &error);
            bad_gateway()
        })?;
    if !response.status().is_success() {
        tracing::warn!("[gifs] search returned {}", response.status());
        return Err(upstream_status_error(
            response.status(),
            "GIF search is unavailable",
        ));
    }
    let body = read_limited(response, MAX_SEARCH_BYTES)
        .await
        .ok_or_else(bad_gateway)?;
    parse_search(&body).ok_or_else(bad_gateway)
}

/// Fetches one GIF image. The caller has checked `id` with [`is_gif_id`].
pub(super) async fn fetch_image(
    config: &GiphyConfig,
    id: &str,
    size: ImageSize,
) -> ApiResult<Vec<u8>> {
    let _permit = acquire_giphy_permit()?;
    let response = http_client()
        .get(image_url(config, id, size))
        .send()
        .await
        .map_err(|error| {
            log_request_failure("image", &error);
            bad_gateway()
        })?;
    if !response.status().is_success() {
        tracing::warn!("[gifs] image returned {}", response.status());
        return Err(upstream_status_error(response.status(), "GIF not found"));
    }
    read_limited(response, MAX_IMAGE_BYTES)
        .await
        .ok_or_else(bad_gateway)
}

fn image_url(config: &GiphyConfig, id: &str, size: ImageSize) -> String {
    format!(
        "{}/{id}/{}",
        config.media_url.trim_end_matches('/'),
        size.file()
    )
}

/// Giphy IDs are short alphanumeric strings. Anything else is rejected before a URL is built from it.
pub(super) fn is_gif_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LENGTH
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn bad_gateway() -> ApiError {
    ApiError::new(StatusCode::BAD_GATEWAY, "GIF search is unavailable")
}

fn service_unavailable() -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "GIF search is unavailable")
}

fn upstream_status_error(status: StatusCode, message: &str) -> ApiError {
    let status = match status {
        StatusCode::NOT_FOUND => StatusCode::NOT_FOUND,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        _ => StatusCode::BAD_GATEWAY,
    };
    ApiError::new(status, message)
}

fn acquire_giphy_permit() -> ApiResult<SemaphorePermit<'static>> {
    giphy_semaphore()
        .try_acquire()
        .map_err(|_| service_unavailable())
}

fn giphy_semaphore() -> &'static Semaphore {
    static SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();
    SEMAPHORE.get_or_init(|| Semaphore::new(MAX_CONCURRENT_GIPHY_REQUESTS))
}

fn log_request_failure(operation: &str, error: &reqwest::Error) {
    // reqwest's Display includes the request URL, which has Giphy credentials on search requests.
    tracing::warn!(
        "[gifs] {operation} request failed (timeout={}, connect={})",
        error.is_timeout(),
        error.is_connect(),
    );
}

#[derive(Debug, Deserialize)]
struct GiphySearch {
    data: Vec<GiphyGif>,
}

#[derive(Debug, Deserialize)]
struct GiphyGif {
    id: String,
    #[serde(default)]
    title: String,
    images: GiphyImages,
}

#[derive(Debug, Deserialize)]
struct GiphyImages {
    fixed_width: GiphyRendition,
}

/// Giphy sends dimensions as strings.
#[derive(Debug, Deserialize)]
struct GiphyRendition {
    width: String,
    height: String,
}

fn parse_search(body: &[u8]) -> Option<Vec<Gif>> {
    let search: GiphySearch = serde_json::from_slice(body).ok()?;
    Some(
        search
            .data
            .into_iter()
            .filter(|gif| is_gif_id(&gif.id))
            .filter_map(|gif| {
                Some(Gif {
                    width: gif.images.fixed_width.width.parse().ok()?,
                    height: gif.images.fixed_width.height.parse().ok()?,
                    title: gif.title.trim().to_string(),
                    id: gif.id,
                })
            })
            .collect(),
    )
}

async fn read_limited(mut response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > limit {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

/// A redirect is followed only over https and only to the media domain: the host of `GIPHY_MEDIA_URL`
/// without its first label (`media.giphy.com` gives `giphy.com`), or the host itself and its subdomains.
/// Giphy's CDN moves between sibling hosts such as `media0.giphy.com`. An IP address must match exactly.
fn redirect_allowed(target: &reqwest::Url, media_url: &str) -> bool {
    let Ok(media) = reqwest::Url::parse(media_url) else {
        return false;
    };
    let (Some(media_host), Some(target_host)) = (media.host(), target.host()) else {
        return false;
    };
    if target.scheme() != "https" {
        return false;
    }
    let (url::Host::Domain(media_host), url::Host::Domain(target_host)) = (media_host, target_host)
    else {
        return media.host() == target.host();
    };
    // Strip one label only when at least two remain, so `giphy.com` is never widened to `com`.
    let domain = match media_host.split_once('.') {
        Some((_, parent)) if parent.contains('.') => parent,
        _ => media_host,
    };
    target_host == domain || target_host.ends_with(&format!(".{domain}"))
}

fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            // The CDN may redirect between hosts of the configured media domain; nothing else is followed.
            .redirect(redirect::Policy::custom(|attempt| {
                let in_media_domain = GiphyConfig::from_env()
                    .is_some_and(|config| redirect_allowed(attempt.url(), &config.media_url));
                if attempt.previous().len() >= MAX_REDIRECTS {
                    attempt.error("too many redirects")
                } else if in_media_domain {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .connect_timeout(FETCH_TIMEOUT)
            .timeout(FETCH_TIMEOUT)
            .user_agent("OpenMeetGifSearch/1.0 (+https://openmeets.eu)")
            .build()
            .expect("GIF HTTP client configuration is valid")
    })
}

#[cfg(test)]
mod tests {
    use axum::response::IntoResponse;

    use super::*;

    fn lookup<'a>(values: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    const FULL_ENV: [(&str, &str); 3] = [
        ("GIPHY_SEARCH_URL", "https://api.giphy.com/v1/gifs/search"),
        ("GIPHY_MEDIA_URL", "https://media.giphy.com/media/"),
        ("GIPHY_API_KEY", " secret "),
    ];

    #[test]
    fn reads_both_urls_and_the_key_from_env() {
        assert_eq!(
            GiphyConfig::from_lookup(lookup(&FULL_ENV)),
            Some(GiphyConfig {
                search_url: "https://api.giphy.com/v1/gifs/search".to_string(),
                media_url: "https://media.giphy.com/media/".to_string(),
                api_key: "secret".to_string(),
            })
        );
    }

    #[test]
    fn a_missing_or_blank_url_or_key_turns_gif_search_off() {
        for name in ["GIPHY_SEARCH_URL", "GIPHY_MEDIA_URL", "GIPHY_API_KEY"] {
            let missing: Vec<_> = FULL_ENV
                .into_iter()
                .filter(|(key, _)| *key != name)
                .collect();
            assert_eq!(
                GiphyConfig::from_lookup(lookup(&missing)),
                None,
                "{name} missing"
            );

            let blank: Vec<_> = FULL_ENV
                .into_iter()
                .map(|(key, value)| (key, if key == name { "  " } else { value }))
                .collect();
            assert_eq!(
                GiphyConfig::from_lookup(lookup(&blank)),
                None,
                "{name} blank"
            );
        }
    }

    #[test]
    fn builds_image_urls_from_the_configured_media_url() {
        let config = GiphyConfig::from_lookup(lookup(&FULL_ENV)).unwrap();
        assert_eq!(
            image_url(&config, "abc123", ImageSize::Preview),
            "https://media.giphy.com/media/abc123/200w.webp"
        );
        assert_eq!(
            image_url(&config, "abc123", ImageSize::Full),
            "https://media.giphy.com/media/abc123/giphy.webp"
        );
    }

    #[test]
    fn follows_redirects_only_within_the_media_domain() {
        let allowed = |target: &str, media_url: &str| {
            redirect_allowed(&reqwest::Url::parse(target).unwrap(), media_url)
        };
        let giphy = "https://media.giphy.com/media";
        assert!(allowed(
            "https://media0.giphy.com/media/abc/200w.webp",
            giphy
        ));
        assert!(allowed("https://giphy.com/x", giphy));
        assert!(!allowed("http://media1.giphy.com/x", giphy));
        assert!(!allowed("https://giphy.com.evil.example/x", giphy));
        assert!(!allowed("https://evil.example/x", giphy));

        let operator = "https://cdn.gifs.example.org/media";
        assert!(allowed("https://img.gifs.example.org/x", operator));
        assert!(!allowed("https://media.giphy.com/x", operator));
        assert!(!allowed("https://example.org/x", operator));

        let address = "https://10.0.0.5/media";
        assert!(allowed("https://10.0.0.5/x", address));
        assert!(!allowed("https://10.0.0.6/x", address));
        assert!(!allowed("https://media.giphy.com/x", "not a url"));
    }

    #[test]
    fn accepts_only_alphanumeric_gif_ids() {
        assert!(is_gif_id("xT9IgG50Fb7Mi0prBC"));
        assert!(!is_gif_id(""));
        assert!(!is_gif_id("../secret"));
        assert!(!is_gif_id("abc/def"));
        assert!(!is_gif_id("abc?x=1"));
        assert!(!is_gif_id(&"a".repeat(MAX_ID_LENGTH + 1)));
    }

    #[test]
    fn parses_search_results_and_skips_unusable_entries() {
        let body = br#"{
            "data": [
                { "id": "abc123", "title": " Happy Cat ", "images": { "fixed_width": { "width": "200", "height": "150" } } },
                { "id": "bad/id", "title": "x", "images": { "fixed_width": { "width": "200", "height": "150" } } },
                { "id": "nosize", "title": "x", "images": { "fixed_width": { "width": "", "height": "150" } } }
            ],
            "pagination": { "count": 3 }
        }"#;
        assert_eq!(
            parse_search(body),
            Some(vec![Gif {
                id: "abc123".to_string(),
                title: "Happy Cat".to_string(),
                width: 200,
                height: 150,
            }])
        );
    }

    #[test]
    fn rejects_malformed_search_responses() {
        assert_eq!(parse_search(b"not json"), None);
        assert_eq!(parse_search(br#"{ "meta": {} }"#), None);
    }

    #[test]
    fn maps_upstream_statuses_without_hiding_not_found_or_rate_limits() {
        let status = |upstream| {
            upstream_status_error(upstream, "test")
                .into_response()
                .status()
        };
        assert_eq!(status(StatusCode::NOT_FOUND), StatusCode::NOT_FOUND);
        assert_eq!(
            status(StatusCode::TOO_MANY_REQUESTS),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            status(StatusCode::SERVICE_UNAVAILABLE),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            status(StatusCode::INTERNAL_SERVER_ERROR),
            StatusCode::BAD_GATEWAY
        );
    }

    #[test]
    fn limits_global_giphy_work() {
        let permits: Vec<_> = (0..MAX_CONCURRENT_GIPHY_REQUESTS)
            .map(|_| giphy_semaphore().try_acquire().unwrap())
            .collect();

        assert!(giphy_semaphore().try_acquire().is_err());
        drop(permits);
    }
}
