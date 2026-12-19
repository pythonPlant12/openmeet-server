//! Google sign-in. Checks the ID token that Google Identity Services gives the browser, and reads the
//! profile it carries. OpenMeet asks Google for identity only, so it stores no Google tokens: after the
//! check, the user gets ordinary OpenMeet access and refresh tokens.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use reqwest::{header, redirect};
use serde::Deserialize;
use tokio::sync::RwLock;
use uuid::Uuid;

use super::services::normalize_nickname;

const GOOGLE_KEYS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
const GOOGLE_ISSUERS: [&str; 2] = ["accounts.google.com", "https://accounts.google.com"];
/// How long Google's signing keys are kept when the response has no usable `Cache-Control: max-age`.
const DEFAULT_KEYS_TTL: Duration = Duration::from_secs(60 * 60);
/// A token signed with an unknown key refetches the keys at most this often, so forged tokens cannot
/// make the server hammer Google.
const MIN_KEYS_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// The same limit as an uploaded avatar.
const MAX_PICTURE_BYTES: usize = 5 * 1024 * 1024;
/// Google serves profile pictures at 96px by default; the account page shows them larger.
const PICTURE_SIZE_SUFFIX: &str = "=s512-c";
const MAX_NAME_CHARS: usize = 255;
const MAX_NICKNAME_BASE_CHARS: usize = 40;

/// The claims OpenMeet reads from a Google ID token.
#[derive(Debug, Deserialize)]
struct GoogleClaims {
    sub: String,
    email: Option<String>,
    #[serde(default)]
    email_verified: bool,
    name: Option<String>,
    given_name: Option<String>,
    family_name: Option<String>,
    picture: Option<String>,
}

/// The Google account behind a valid ID token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GoogleProfile {
    /// Google's stable account ID. The email can change; this cannot.
    pub(crate) subject: String,
    /// Lowercased. Google has verified it.
    pub(crate) email: String,
    /// The given name and family name.
    pub(crate) name: String,
    pub(crate) picture: Option<String>,
}

#[derive(Debug)]
pub(crate) enum GoogleSignInError {
    /// The token is malformed, expired, for another app, or not signed by Google.
    InvalidToken,
    /// The token is valid, but Google has not verified the account's email.
    UnverifiedEmail,
    /// Google's signing keys could not be fetched.
    KeysUnavailable(anyhow::Error),
}

struct CachedKeys {
    keys: JwkSet,
    fetched_at: Instant,
    expires_at: Instant,
}

/// Checks Google ID tokens for one OAuth client ID. Cheap to clone; clones share the key cache.
#[derive(Clone)]
pub struct GoogleVerifier {
    client_id: Arc<str>,
    http: reqwest::Client,
    keys: Arc<RwLock<Option<CachedKeys>>>,
}

impl GoogleVerifier {
    pub fn new(client_id: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            // Neither the key endpoint nor the picture CDN needs a redirect, and following one would
            // let a picture URL lead the server elsewhere.
            .redirect(redirect::Policy::none())
            .build()
            .expect("reqwest client with static settings must build");
        Self {
            client_id: client_id.into().into(),
            http,
            keys: Arc::new(RwLock::new(None)),
        }
    }

    /// Google sign-in is on only when `GOOGLE_CLIENT_ID` is set.
    pub fn from_env() -> Option<Self> {
        std::env::var("GOOGLE_CLIENT_ID")
            .ok()
            .map(|client_id| client_id.trim().to_string())
            .filter(|client_id| !client_id.is_empty())
            .map(Self::new)
    }

    /// Checks the token's signature, issuer, audience, and expiry, and returns the account's profile.
    pub(crate) async fn verify(
        &self,
        credential: &str,
    ) -> Result<GoogleProfile, GoogleSignInError> {
        let header = decode_header(credential).map_err(|_| GoogleSignInError::InvalidToken)?;
        if header.alg != Algorithm::RS256 {
            return Err(GoogleSignInError::InvalidToken);
        }
        let key_id = header.kid.ok_or(GoogleSignInError::InvalidToken)?;
        let key = self.decoding_key(&key_id).await?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[&*self.client_id]);
        validation.set_issuer(&GOOGLE_ISSUERS);
        validation.set_required_spec_claims(&["exp", "iat", "iss", "aud", "sub"]);
        let claims = decode::<GoogleClaims>(credential, &key, &validation)
            .map_err(|_| GoogleSignInError::InvalidToken)?
            .claims;

        profile_from_claims(claims)
    }

    /// Downloads a Google profile picture. Returns `None` for a URL outside Google's picture CDN or on
    /// any failure, because a missing picture must not block sign-in.
    pub(crate) async fn download_picture(&self, url: &str) -> Option<(Option<String>, Vec<u8>)> {
        let url = picture_url(url)?;
        let response = match self.http.get(url).send().await {
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                tracing::warn!(status = %response.status(), "Google profile picture request failed");
                return None;
            }
            Err(error) => {
                tracing::warn!(%error, "Google profile picture request failed");
                return None;
            }
        };
        if response
            .content_length()
            .is_some_and(|length| length > MAX_PICTURE_BYTES as u64)
        {
            return None;
        }
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = response.bytes().await.ok()?;
        (bytes.len() <= MAX_PICTURE_BYTES).then(|| (content_type, bytes.to_vec()))
    }

    async fn decoding_key(&self, key_id: &str) -> Result<DecodingKey, GoogleSignInError> {
        {
            let cache = self.keys.read().await;
            if let Some(cached) = cache.as_ref() {
                let fresh = cached.expires_at > Instant::now();
                match cached.keys.find(key_id) {
                    Some(jwk) if fresh => {
                        return DecodingKey::from_jwk(jwk)
                            .map_err(|_| GoogleSignInError::InvalidToken);
                    }
                    // Google rotates keys; an unknown key ID can mean a new key, so refetch, but not
                    // more than once a minute.
                    None if fresh && cached.fetched_at.elapsed() < MIN_KEYS_REFRESH_INTERVAL => {
                        return Err(GoogleSignInError::InvalidToken);
                    }
                    _ => {}
                }
            }
        }

        let mut cache = self.keys.write().await;
        let keys = self
            .fetch_keys()
            .await
            .map_err(GoogleSignInError::KeysUnavailable)?;
        let key = keys
            .keys
            .find(key_id)
            .map(DecodingKey::from_jwk)
            .transpose()
            .map_err(|_| GoogleSignInError::InvalidToken)?;
        *cache = Some(keys);
        key.ok_or(GoogleSignInError::InvalidToken)
    }

    async fn fetch_keys(&self) -> anyhow::Result<CachedKeys> {
        let response = self
            .http
            .get(GOOGLE_KEYS_URL)
            .send()
            .await?
            .error_for_status()?;
        let ttl = response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .and_then(max_age)
            .unwrap_or(DEFAULT_KEYS_TTL);
        let keys: JwkSet = serde_json::from_slice(&response.bytes().await?)?;
        let now = Instant::now();
        Ok(CachedKeys {
            keys,
            fetched_at: now,
            expires_at: now + ttl,
        })
    }

    #[cfg(test)]
    async fn with_keys(client_id: &str, keys: JwkSet) -> Self {
        let verifier = Self::new(client_id);
        let now = Instant::now();
        *verifier.keys.write().await = Some(CachedKeys {
            keys,
            fetched_at: now,
            expires_at: now + DEFAULT_KEYS_TTL,
        });
        verifier
    }
}

fn profile_from_claims(claims: GoogleClaims) -> Result<GoogleProfile, GoogleSignInError> {
    let email = claims
        .email
        .map(|email| email.trim().to_lowercase())
        .filter(|email| !email.is_empty())
        .ok_or(GoogleSignInError::UnverifiedEmail)?;
    if !claims.email_verified {
        return Err(GoogleSignInError::UnverifiedEmail);
    }

    let full_name = [claims.given_name, claims.family_name]
        .into_iter()
        .flatten()
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let name = [Some(full_name), claims.name]
        .into_iter()
        .flatten()
        .map(|name| name.trim().to_string())
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| email.split('@').next().unwrap_or_default().to_string());

    Ok(GoogleProfile {
        subject: claims.sub,
        email,
        name: name.chars().take(MAX_NAME_CHARS).collect(),
        picture: claims.picture,
    })
}

/// The seconds in a `Cache-Control: max-age=...` directive.
fn max_age(cache_control: &str) -> Option<Duration> {
    cache_control
        .split(',')
        .filter_map(|directive| directive.trim().strip_prefix("max-age="))
        .find_map(|seconds| seconds.parse().ok())
        .map(Duration::from_secs)
}

/// The picture URL at a larger size, or `None` unless it is https on Google's picture CDN.
fn picture_url(url: &str) -> Option<reqwest::Url> {
    let mut url = reqwest::Url::parse(url).ok()?;
    let host = url.host_str()?;
    if url.scheme() != "https" || !host.ends_with(".googleusercontent.com") {
        return None;
    }
    // Picture paths end with a size option such as `=s96-c`.
    if let Some((path, _)) = url.path().rsplit_once('=') {
        let resized = format!("{path}{PICTURE_SIZE_SUFFIX}");
        url.set_path(&resized);
    }
    Some(url)
}

/// The nickname to try for a new Google account on `attempt` (0, 1, ...). The first try comes from the
/// email's local part; later tries add a random number, because nicknames are unique.
pub(crate) fn nickname_candidate(email: &str, attempt: u32) -> String {
    let mut base = String::new();
    for character in email
        .split('@')
        .next()
        .unwrap_or_default()
        .to_lowercase()
        .chars()
    {
        let character = match character {
            'a'..='z' | '0'..='9' => character,
            _ => '_',
        };
        if !(character == '_' && (base.is_empty() || base.ends_with('_'))) {
            base.push(character);
        }
    }
    let mut base = base
        .trim_end_matches('_')
        .chars()
        .take(MAX_NICKNAME_BASE_CHARS)
        .collect::<String>();
    if base.len() < 3 {
        base = format!("user_{base}").trim_end_matches('_').to_string();
    }

    let nickname = if attempt == 0 {
        base
    } else {
        format!("{base}_{:04}", Uuid::new_v4().as_u128() % 10_000)
    };
    normalize_nickname(&nickname).unwrap_or_else(|| format!("user_{}", Uuid::new_v4().simple()))
}

#[cfg(test)]
mod tests {
    use jsonwebtoken::{EncodingKey, Header, encode};
    use serde_json::json;

    use super::*;

    const CLIENT_ID: &str = "openmeet-test.apps.googleusercontent.com";
    const KEY_ID: &str = "test-key";

    // A 2048-bit RSA key made for these tests only. `TEST_JWK` is its public half.
    const TEST_PRIVATE_KEY: &str = include_str!("../../tests/fixtures/google_test_key.pem");
    const TEST_JWK: &str = include_str!("../../tests/fixtures/google_test_jwks.json");

    fn claims(overrides: serde_json::Value) -> serde_json::Value {
        let now = chrono::Utc::now().timestamp();
        let mut claims = json!({
            "iss": "https://accounts.google.com",
            "aud": CLIENT_ID,
            "sub": "1234567890",
            "email": "Ada.Lovelace@Example.com",
            "email_verified": true,
            "given_name": "Ada",
            "family_name": "Lovelace",
            "name": "Ada Lovelace",
            "picture": "https://lh3.googleusercontent.com/a/abc=s96-c",
            "iat": now,
            "exp": now + 600,
        });
        for (key, value) in overrides.as_object().unwrap() {
            claims[key] = value.clone();
        }
        claims
    }

    fn sign(claims: &serde_json::Value, key_id: &str) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(key_id.to_string());
        let key = EncodingKey::from_rsa_pem(TEST_PRIVATE_KEY.as_bytes()).unwrap();
        encode(&header, claims, &key).unwrap()
    }

    async fn verifier() -> GoogleVerifier {
        GoogleVerifier::with_keys(CLIENT_ID, serde_json::from_str(TEST_JWK).unwrap()).await
    }

    #[tokio::test]
    async fn a_valid_token_yields_the_profile() {
        let profile = verifier()
            .await
            .verify(&sign(&claims(json!({})), KEY_ID))
            .await
            .unwrap();

        assert_eq!(
            profile,
            GoogleProfile {
                subject: "1234567890".into(),
                email: "ada.lovelace@example.com".into(),
                name: "Ada Lovelace".into(),
                picture: Some("https://lh3.googleusercontent.com/a/abc=s96-c".into()),
            }
        );
    }

    #[tokio::test]
    async fn tokens_for_another_app_issuer_or_time_are_rejected() {
        let verifier = verifier().await;
        let now = chrono::Utc::now().timestamp();
        for overrides in [
            json!({ "aud": "another-app.apps.googleusercontent.com" }),
            json!({ "iss": "https://evil.example.com" }),
            json!({ "exp": now - 3_600, "iat": now - 7_200 }),
        ] {
            let result = verifier
                .verify(&sign(&claims(overrides.clone()), KEY_ID))
                .await;

            assert!(
                matches!(result, Err(GoogleSignInError::InvalidToken)),
                "{overrides}"
            );
        }
    }

    #[tokio::test]
    async fn tampered_and_unsigned_tokens_are_rejected() {
        let verifier = verifier().await;
        let token = sign(&claims(json!({})), KEY_ID);
        let (signed, _signature) = token.rsplit_once('.').unwrap();
        let other_signature = sign(&claims(json!({ "sub": "999" })), KEY_ID);
        let other_signature = other_signature.rsplit_once('.').unwrap().1;

        for token in [
            format!("{signed}.{other_signature}"),
            format!("{signed}."),
            "not-a-token".to_string(),
        ] {
            assert!(matches!(
                verifier.verify(&token).await,
                Err(GoogleSignInError::InvalidToken)
            ));
        }
    }

    #[tokio::test]
    async fn an_unknown_key_id_is_rejected_without_refetching_fresh_keys() {
        let result = verifier()
            .await
            .verify(&sign(&claims(json!({})), "unknown-key"))
            .await;

        assert!(matches!(result, Err(GoogleSignInError::InvalidToken)));
    }

    #[tokio::test]
    async fn an_unverified_or_missing_email_is_refused() {
        let verifier = verifier().await;
        for overrides in [json!({ "email_verified": false }), json!({ "email": null })] {
            let result = verifier.verify(&sign(&claims(overrides), KEY_ID)).await;

            assert!(matches!(result, Err(GoogleSignInError::UnverifiedEmail)));
        }
    }

    #[test]
    fn the_name_falls_back_from_given_and_family_names_to_name_to_email() {
        let profile = |given: Option<&str>, family: Option<&str>, name: Option<&str>| {
            profile_from_claims(GoogleClaims {
                sub: "1".into(),
                email: Some("ada@example.com".into()),
                email_verified: true,
                name: name.map(Into::into),
                given_name: given.map(Into::into),
                family_name: family.map(Into::into),
                picture: None,
            })
            .unwrap()
            .name
        };

        assert_eq!(profile(Some("Ada"), Some("Lovelace"), None), "Ada Lovelace");
        assert_eq!(profile(Some("Ada"), None, Some("Countess")), "Ada");
        assert_eq!(profile(None, None, Some(" Ada L ")), "Ada L");
        assert_eq!(profile(None, None, None), "ada");
    }

    #[test]
    fn picture_urls_are_limited_to_google_and_resized() {
        assert_eq!(
            picture_url("https://lh3.googleusercontent.com/a/abc=s96-c")
                .unwrap()
                .as_str(),
            "https://lh3.googleusercontent.com/a/abc=s512-c"
        );
        assert!(picture_url("http://lh3.googleusercontent.com/a/abc").is_none());
        assert!(picture_url("https://googleusercontent.com.evil.example/a").is_none());
        assert!(picture_url("https://169.254.169.254/latest").is_none());
    }

    #[test]
    fn reads_max_age_from_cache_control() {
        assert_eq!(
            max_age("public, max-age=21600, must-revalidate, no-transform"),
            Some(Duration::from_secs(21_600))
        );
        assert_eq!(max_age("no-cache"), None);
    }

    #[test]
    fn nickname_candidates_are_valid_nicknames() {
        assert_eq!(
            nickname_candidate("ada.lovelace@example.com", 0),
            "ada_lovelace"
        );
        assert_eq!(nickname_candidate("Ada+Work@example.com", 0), "ada_work");
        assert_eq!(nickname_candidate("a@example.com", 0), "user_a");
        assert_eq!(nickname_candidate("__@example.com", 0), "user");

        let retry = nickname_candidate("ada.lovelace@example.com", 1);
        assert!(retry.starts_with("ada_lovelace_"), "{retry}");
        assert!(normalize_nickname(&retry).is_some(), "{retry}");
        assert!(normalize_nickname(&nickname_candidate(&"x".repeat(80), 3)).is_some());
    }
}
