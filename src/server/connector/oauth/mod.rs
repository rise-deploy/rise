//! Rise as the OAuth 2.1 authorization server of its own `/mcp` endpoint
//! (ADR-0007 §2–§6).
//!
//! The flow: a client finds `/.well-known/oauth-protected-resource/mcp` from
//! `/mcp`'s 401, then the authorization server metadata, identifies itself
//! (metadata document or registration), and sends the browser to
//! `/oauth/authorize`. That validates the request and hands the browser to the
//! consent page at `/connect`, which signs the user in if needed and approves
//! or denies over `/api/v1/connector/requests/{id}`. The client redeems the
//! code at `/oauth/token`, which creates the grant.

pub mod authorize;
pub mod client;
pub mod consent;
pub mod grants;
pub mod metadata;
pub mod register;
pub mod token;

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use serde::Serialize;
use sha2::{Digest, Sha256};
use url::Url;

/// The key the IP rate limiter counts all connector OAuth requests under, in
/// place of a project name (which can't contain a colon).
pub(crate) const RATE_LIMIT_KEY: &str = "mcp:oauth";

/// A fresh opaque secret: 256 random bits, base64url.
pub(crate) fn random_secret() -> String {
    crate::server::auth::device::generate_device_code()
}

/// What the database keeps of a secret a client presents.
pub(crate) fn hash_secret(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
}

/// A PKCE `code_verifier` or `code_challenge`: 43–128 unreserved characters
/// (RFC 7636 §4.1–4.2).
pub(crate) fn is_pkce_value(value: &str) -> bool {
    (43..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

/// Whether `verifier` is the `S256` preimage of `challenge`.
pub(crate) fn pkce_matches(verifier: &str, challenge: &str) -> bool {
    use subtle::ConstantTimeEq;
    if !is_pkce_value(verifier) {
        return false;
    }
    let computed = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));
    computed.as_bytes().ct_eq(challenge.as_bytes()).into()
}

/// `redirect_uri` with `params` appended to its query.
pub(crate) fn redirect_with(redirect_uri: &str, params: &[(&str, Option<&str>)]) -> String {
    match Url::parse(redirect_uri) {
        Ok(mut url) => {
            {
                let mut query = url.query_pairs_mut();
                for (name, value) in params {
                    if let Some(value) = value {
                        query.append_pair(name, value);
                    }
                }
            }
            url.to_string()
        }
        // Validated before any redirect is built; never reached.
        Err(_) => redirect_uri.to_string(),
    }
}

/// An OAuth error response from the token, revocation or registration
/// endpoint (RFC 6749 §5.2, RFC 7591 §3.2.2).
#[derive(Debug)]
pub struct OAuthError {
    status: StatusCode,
    error: &'static str,
    description: String,
}

#[derive(Serialize)]
struct OAuthErrorBody<'a> {
    error: &'a str,
    error_description: &'a str,
}

impl OAuthError {
    pub fn new(error: &'static str, description: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            error,
            description: description.into(),
        }
    }

    pub fn invalid_request(description: impl Into<String>) -> Self {
        Self::new("invalid_request", description)
    }

    pub fn invalid_grant(description: impl Into<String>) -> Self {
        Self::new("invalid_grant", description)
    }

    pub fn server_error() -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            ..Self::new("server_error", "Internal error, try again")
        }
    }

    pub fn rate_limited(retry_after: u64) -> Response {
        let mut response = Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            ..Self::new("slow_down", "Too many requests")
        }
        .into_response();
        if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
    }
}

impl IntoResponse for OAuthError {
    fn into_response(self) -> Response {
        no_store(
            (
                self.status,
                Json(OAuthErrorBody {
                    error: self.error,
                    error_description: &self.description,
                }),
            )
                .into_response(),
        )
    }
}

/// Mark a response carrying tokens, or an error about them, as uncacheable
/// (RFC 6749 §5.1).
pub(crate) fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_the_rfc_example() {
        // RFC 7636 Appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert!(pkce_matches(verifier, challenge));
        assert!(!pkce_matches(
            verifier,
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cN"
        ));
        // `plain` is not accepted: the verifier is not its own challenge.
        assert!(!pkce_matches(verifier, verifier));
        // A short verifier is refused outright.
        assert!(!pkce_matches("short", challenge));
    }

    #[test]
    fn redirects_keep_their_query_and_skip_absent_values() {
        let url = redirect_with(
            "http://localhost:3000/cb?client=1",
            &[
                ("code", Some("abc")),
                ("state", None),
                ("iss", Some("https://rise.test")),
            ],
        );
        assert_eq!(
            url,
            "http://localhost:3000/cb?client=1&code=abc&iss=https%3A%2F%2Frise.test"
        );
    }
}
