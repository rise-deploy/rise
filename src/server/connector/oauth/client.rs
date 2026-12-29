//! Who an OAuth client is (ADR-0007 §3).
//!
//! A client identifies itself either with a Client ID Metadata Document (its
//! `client_id` is an HTTPS URL Rise fetches) or with a `client_id` Rise handed
//! out at Dynamic Client Registration. Only the first is verified: the
//! document is served from the host the consent page names. A registered
//! client's name is its own claim, so the consent page shows it as
//! unverified, next to the host it redirects to.

use crate::db::oauth_clients;
use crate::server::settings::McpSettings;
use crate::server::ssrf::{self, SsrfConfig};
use moka::future::Cache;
use moka::Expiry;
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use url::Url;

/// Longest a client may name itself, in characters.
const MAX_CLIENT_NAME_CHARS: usize = 100;
/// Most redirect URIs one client may register.
const MAX_REDIRECT_URIS: usize = 10;
/// Largest metadata document Rise reads, in bytes.
const MAX_DOCUMENT_BYTES: usize = 64 * 1024;
/// Bounds on how long a fetched metadata document is trusted.
const MIN_DOCUMENT_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_DOCUMENT_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_DOCUMENT_TTL: Duration = Duration::from_secs(60 * 60);

/// A resolved client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientIdentity {
    pub client_id: String,
    /// What the client calls itself.
    pub name: Option<String>,
    /// The host that vouches for the client: the metadata document's.
    /// `None` for a registered client.
    pub verified_host: Option<String>,
    pub redirect_uris: Vec<String>,
    /// A native app (RFC 8252): a loopback redirect may use any port.
    pub native: bool,
}

impl ClientIdentity {
    /// The host the consent page names for a request redirecting to
    /// `redirect_uri`: the verified host, or else the redirect's.
    pub fn host_for(&self, redirect_uri: &str) -> String {
        self.verified_host.clone().unwrap_or_else(|| {
            Url::parse(redirect_uri)
                .ok()
                .and_then(|url| url.host_str().map(str::to_string))
                .unwrap_or_else(|| redirect_uri.to_string())
        })
    }

    /// The name the consent page shows: the client's own, or its host.
    pub fn display_name(&self, redirect_uri: &str) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| self.host_for(redirect_uri))
    }

    /// Whether `requested` is one of the client's redirect URIs. URIs match
    /// exactly, except that a native client's loopback redirect may use any
    /// port (RFC 8252 §7.3).
    pub fn accepts_redirect(&self, requested: &str) -> bool {
        self.redirect_uris.iter().any(|registered| {
            registered == requested || (self.native && loopback_matches(registered, requested))
        })
    }
}

/// Why a client could not be resolved. Shown to the user on an error page,
/// never sent to a redirect URI.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("Unknown client")]
    Unknown,
    #[error("The client's metadata document could not be used: {0}")]
    Document(String),
    #[error("This client is not allowed to connect to Rise")]
    NotAllowed,
    #[error("Failed to look up the client")]
    Store(#[source] anyhow::Error),
}

/// A fetched document, trusted for `ttl`.
struct CachedDocument {
    client: ClientIdentity,
    ttl: Duration,
}

struct DocumentExpiry;

impl Expiry<String, Arc<CachedDocument>> for DocumentExpiry {
    fn expire_after_create(
        &self,
        _key: &String,
        value: &Arc<CachedDocument>,
        _created_at: Instant,
    ) -> Option<Duration> {
        Some(value.ttl)
    }
}

/// Resolves `client_id`s, caching fetched metadata documents.
pub struct ClientResolver {
    http: reqwest::Client,
    ssrf: SsrfConfig,
    documents: Cache<String, Arc<CachedDocument>>,
}

impl ClientResolver {
    pub fn new(ssrf: SsrfConfig) -> Self {
        Self {
            // Never follow a redirect: the document must be served at the
            // `client_id` URL itself, or its host vouches for nothing.
            http: ssrf::token_client(&ssrf),
            ssrf,
            documents: Cache::builder()
                .max_capacity(1_000)
                .expire_after(DocumentExpiry)
                .build(),
        }
    }

    /// Resolve `client_id` and check it against the operator's allow-list.
    pub async fn resolve(
        &self,
        pool: &sqlx::PgPool,
        settings: &McpSettings,
        client_id: &str,
    ) -> Result<ClientIdentity, ClientError> {
        let client = if is_metadata_document_id(client_id) {
            self.fetch_document(client_id).await?
        } else {
            let client = oauth_clients::find_and_touch(pool, client_id)
                .await
                .map_err(ClientError::Store)?
                .ok_or(ClientError::Unknown)?;
            ClientIdentity {
                client_id: client.client_id,
                name: client.client_name,
                verified_host: None,
                native: client.application_type == "native",
                redirect_uris: client.redirect_uris,
            }
        };
        let allowed = match &client.verified_host {
            Some(host) => host_allowed(settings, host),
            None => registration_allowed(settings, &client.redirect_uris),
        };
        if !allowed {
            return Err(ClientError::NotAllowed);
        }
        Ok(client)
    }

    async fn fetch_document(&self, client_id: &str) -> Result<ClientIdentity, ClientError> {
        if let Some(cached) = self.documents.get(client_id).await {
            return Ok(cached.client.clone());
        }
        let document_error = |message: String| ClientError::Document(message);
        // HTTPS unless the operator relaxed `server.ssrf` for development.
        ssrf::validate_url(client_id, &self.ssrf)
            .await
            .map_err(|e| document_error(e.to_string()))?;
        let mut response = self
            .http
            .get(client_id)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|e| document_error(format!("fetching it failed: {e}")))?;
        if !response.status().is_success() {
            return Err(document_error(format!(
                "fetching it returned {}",
                response.status()
            )));
        }
        let ttl = document_ttl(response.headers());
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| document_error(format!("reading it failed: {e}")))?
        {
            if body.len() + chunk.len() > MAX_DOCUMENT_BYTES {
                return Err(document_error("it is too large".into()));
            }
            body.extend_from_slice(&chunk);
        }
        let metadata: ClientMetadata = serde_json::from_slice(&body)
            .map_err(|e| document_error(format!("it is not a client metadata document: {e}")))?;
        if metadata.client_id.as_deref() != Some(client_id) {
            return Err(document_error(
                "its client_id is not the URL it was fetched from".into(),
            ));
        }
        let registration = metadata.validate().map_err(document_error)?;
        let client = ClientIdentity {
            client_id: client_id.to_string(),
            name: registration.client_name,
            verified_host: Url::parse(client_id)
                .ok()
                .and_then(|url| url.host_str().map(str::to_string)),
            redirect_uris: registration.redirect_uris,
            native: registration.native,
        };
        self.documents
            .insert(
                client_id.to_string(),
                Arc::new(CachedDocument {
                    client: client.clone(),
                    ttl,
                }),
            )
            .await;
        Ok(client)
    }
}

/// A `client_id` naming a metadata document: an HTTPS URL with a path
/// (Client ID Metadata Document draft §3). Plain HTTP is recognized too so the
/// SSRF policy, not this check, decides whether it may be fetched.
fn is_metadata_document_id(client_id: &str) -> bool {
    Url::parse(client_id).is_ok_and(|url| {
        matches!(url.scheme(), "https" | "http")
            && url.host_str().is_some()
            && url.path() != "/"
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

/// How long a document is trusted: its `Cache-Control: max-age`, within
/// bounds, or a default. `no-store`/`no-cache` get the minimum: a document
/// fetched on every authorization would make Rise a request amplifier.
fn document_ttl(headers: &reqwest::header::HeaderMap) -> Duration {
    let Some(cache_control) = headers
        .get(reqwest::header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
    else {
        return DEFAULT_DOCUMENT_TTL;
    };
    let mut ttl = DEFAULT_DOCUMENT_TTL;
    for directive in cache_control.split(',').map(str::trim) {
        let directive = directive.to_ascii_lowercase();
        if directive == "no-store" || directive == "no-cache" {
            return MIN_DOCUMENT_TTL;
        }
        if let Some(seconds) = directive
            .strip_prefix("max-age=")
            .and_then(|value| value.parse::<u64>().ok())
        {
            ttl = Duration::from_secs(seconds);
        }
    }
    ttl.clamp(MIN_DOCUMENT_TTL, MAX_DOCUMENT_TTL)
}

/// Whether the operator allows a registered client redirecting to
/// `redirect_uris`: every one of their hosts must be allowed.
pub(crate) fn registration_allowed(settings: &McpSettings, redirect_uris: &[String]) -> bool {
    redirect_uris.iter().all(|uri| {
        Url::parse(uri)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .is_some_and(|host| host_allowed(settings, &host))
    })
}

/// Whether the operator allows clients from `host` (`mcp.allowed_clients`,
/// empty allowing any).
fn host_allowed(settings: &McpSettings, host: &str) -> bool {
    settings.allowed_clients.is_empty()
        || settings
            .allowed_clients
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(host))
}

/// Client metadata (RFC 7591 §2), as a metadata document or a registration
/// request carries it. Fields Rise doesn't use are ignored.
#[derive(Debug, Default, Deserialize)]
pub struct ClientMetadata {
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_name: Option<String>,
    #[serde(default)]
    pub redirect_uris: Vec<String>,
    #[serde(default)]
    pub token_endpoint_auth_method: Option<String>,
    #[serde(default)]
    pub grant_types: Option<Vec<String>>,
    #[serde(default)]
    pub response_types: Option<Vec<String>>,
    #[serde(default)]
    pub application_type: Option<String>,
}

/// Client metadata Rise accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidRegistration {
    pub client_name: Option<String>,
    pub redirect_uris: Vec<String>,
    pub native: bool,
}

impl ValidRegistration {
    pub fn application_type(&self) -> &'static str {
        if self.native {
            "native"
        } else {
            "web"
        }
    }
}

impl ClientMetadata {
    /// Check the metadata, returning what Rise keeps of it, or why it can't be
    /// used.
    pub fn validate(self) -> Result<ValidRegistration, String> {
        match self.token_endpoint_auth_method.as_deref() {
            None | Some("none") => {}
            Some(other) => {
                return Err(format!(
                    "token_endpoint_auth_method '{other}' is not supported; Rise only serves \
                     public clients ('none')"
                ))
            }
        }
        if let Some(grant_types) = &self.grant_types {
            if !grant_types.iter().any(|g| g == "authorization_code")
                || grant_types
                    .iter()
                    .any(|g| g != "authorization_code" && g != "refresh_token")
            {
                return Err(
                    "grant_types may only be 'authorization_code' and 'refresh_token'".into(),
                );
            }
        }
        if let Some(response_types) = &self.response_types {
            if response_types.iter().any(|r| r != "code") {
                return Err("response_types may only be 'code'".into());
            }
        }
        if self.redirect_uris.is_empty() {
            return Err("redirect_uris is required".into());
        }
        if self.redirect_uris.len() > MAX_REDIRECT_URIS {
            return Err(format!(
                "at most {MAX_REDIRECT_URIS} redirect_uris are allowed"
            ));
        }
        let parsed = self
            .redirect_uris
            .iter()
            .map(|uri| {
                parse_redirect_uri(uri).ok_or_else(|| format!("redirect URI '{uri}' is not valid"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let native = match self.application_type.as_deref() {
            Some("native") => true,
            Some("web") => false,
            Some(other) => return Err(format!("application_type '{other}' is not supported")),
            // A client that only redirects to itself is a native app.
            None => parsed.iter().all(|kind| *kind != RedirectKind::Https),
        };
        if !native && parsed.contains(&RedirectKind::CustomScheme) {
            return Err("only a native client may use a custom URI scheme".into());
        }
        let client_name = match self.client_name.map(|name| name.trim().to_string()) {
            None => None,
            Some(name) if name.is_empty() => None,
            Some(name) if name.chars().count() > MAX_CLIENT_NAME_CHARS => {
                return Err(format!(
                    "client_name may be at most {MAX_CLIENT_NAME_CHARS} characters"
                ))
            }
            Some(name) if name.chars().any(is_unsafe_in_name) => {
                return Err(
                    "client_name may not contain control or bidirectional characters".into(),
                )
            }
            Some(name) => Some(name),
        };
        Ok(ValidRegistration {
            client_name,
            redirect_uris: self.redirect_uris,
            native,
        })
    }
}

/// Characters that could make a name on the consent page read as something
/// else: control characters and bidirectional overrides.
fn is_unsafe_in_name(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedirectKind {
    Https,
    Loopback,
    CustomScheme,
}

/// Schemes no redirect may use: they run code or read local files.
const FORBIDDEN_SCHEMES: &[&str] = &[
    "javascript",
    "data",
    "file",
    "vbscript",
    "about",
    "blob",
    "filesystem",
    "ftp",
    "ws",
    "wss",
];

/// Classify a redirect URI, or `None` if no client may use it: HTTPS, plain
/// HTTP on a loopback address, or a native app's own scheme. No fragment and
/// no credentials, ever.
fn parse_redirect_uri(uri: &str) -> Option<RedirectKind> {
    let url = Url::parse(uri).ok()?;
    if url.fragment().is_some() || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    match url.scheme() {
        "https" => url.host_str().map(|_| RedirectKind::Https),
        "http" => is_loopback(&url).then_some(RedirectKind::Loopback),
        scheme if FORBIDDEN_SCHEMES.contains(&scheme) => None,
        _ => Some(RedirectKind::CustomScheme),
    }
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Whether `requested` is the loopback redirect `registered` on another port.
fn loopback_matches(registered: &str, requested: &str) -> bool {
    let (Ok(registered), Ok(requested)) = (Url::parse(registered), Url::parse(requested)) else {
        return false;
    };
    registered.scheme() == "http"
        && requested.scheme() == "http"
        && is_loopback(&registered)
        && registered.host() == requested.host()
        && registered.path() == requested.path()
        && registered.query() == requested.query()
        && requested.fragment().is_none()
        && requested.username().is_empty()
        && requested.password().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(redirect_uris: &[&str]) -> ClientMetadata {
        ClientMetadata {
            redirect_uris: redirect_uris.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn client(native: bool, redirect_uris: &[&str]) -> ClientIdentity {
        ClientIdentity {
            client_id: "c".into(),
            name: None,
            verified_host: None,
            redirect_uris: redirect_uris.iter().map(|s| s.to_string()).collect(),
            native,
        }
    }

    #[test]
    fn redirects_match_exactly() {
        let web = client(false, &["https://claude.ai/api/mcp/auth_callback"]);
        assert!(web.accepts_redirect("https://claude.ai/api/mcp/auth_callback"));
        assert!(!web.accepts_redirect("https://claude.ai/api/mcp/auth_callback/"));
        assert!(!web.accepts_redirect("https://claude.ai/api/mcp/auth_callback?x=1"));
        assert!(!web.accepts_redirect("https://evil.example/api/mcp/auth_callback"));
    }

    #[test]
    fn native_loopback_redirects_may_change_port_only() {
        let native = client(true, &["http://localhost:4545/callback"]);
        assert!(native.accepts_redirect("http://localhost:61234/callback"));
        assert!(native.accepts_redirect("http://localhost/callback"));
        assert!(!native.accepts_redirect("http://localhost:61234/other"));
        assert!(!native.accepts_redirect("http://127.0.0.1:61234/callback"));
        assert!(!native.accepts_redirect("http://localhost.evil.example:61234/callback"));
        assert!(!native.accepts_redirect("https://localhost:61234/callback"));

        // A web client gets no port leeway.
        let web = client(false, &["http://localhost:4545/callback"]);
        assert!(!web.accepts_redirect("http://localhost:61234/callback"));
    }

    #[test]
    fn loopback_only_clients_are_native() {
        let registration = metadata(&["http://127.0.0.1:3000/cb"]).validate().unwrap();
        assert!(registration.native);
        let registration = metadata(&["https://app.example/cb"]).validate().unwrap();
        assert!(!registration.native);
        let registration = metadata(&["cursor://anysphere.cursor/oauth"])
            .validate()
            .unwrap();
        assert!(registration.native);
    }

    #[test]
    fn unusable_redirects_are_refused() {
        for uri in [
            "http://app.example/cb",
            "https://app.example/cb#fragment",
            "https://user:pass@app.example/cb",
            "javascript:alert(1)",
            "data:text/html,hi",
            "file:///etc/passwd",
            "not a url",
        ] {
            assert!(metadata(&[uri]).validate().is_err(), "{uri} was accepted");
        }
        assert!(metadata(&[]).validate().is_err());
    }

    #[test]
    fn a_web_client_may_not_use_a_custom_scheme() {
        let mut web = metadata(&["https://app.example/cb", "myapp://cb"]);
        web.application_type = Some("web".into());
        assert!(web.validate().is_err());
    }

    #[test]
    fn only_public_clients_are_accepted() {
        let mut confidential = metadata(&["https://app.example/cb"]);
        confidential.token_endpoint_auth_method = Some("client_secret_basic".into());
        assert!(confidential.validate().is_err());

        let mut implicit = metadata(&["https://app.example/cb"]);
        implicit.grant_types = Some(vec!["implicit".into()]);
        assert!(implicit.validate().is_err());
    }

    #[test]
    fn names_are_trimmed_and_bounded() {
        let mut named = metadata(&["https://app.example/cb"]);
        named.client_name = Some("  Claude  ".into());
        assert_eq!(
            named.validate().unwrap().client_name.as_deref(),
            Some("Claude")
        );

        let mut long = metadata(&["https://app.example/cb"]);
        long.client_name = Some("x".repeat(MAX_CLIENT_NAME_CHARS + 1));
        assert!(long.validate().is_err());

        let mut bidi = metadata(&["https://app.example/cb"]);
        bidi.client_name = Some("Claude \u{202e}moc.evil".into());
        assert!(bidi.validate().is_err());
        let mut newline = metadata(&["https://app.example/cb"]);
        newline.client_name = Some("Claude\nverified".into());
        assert!(newline.validate().is_err());
    }

    #[test]
    fn metadata_document_ids_are_urls_with_a_path() {
        assert!(is_metadata_document_id(
            "https://claude.ai/oauth/client.json"
        ));
        assert!(!is_metadata_document_id("https://claude.ai/"));
        assert!(!is_metadata_document_id("https://claude.ai"));
        assert!(!is_metadata_document_id("abc123"));
        assert!(!is_metadata_document_id("https://claude.ai/c.json#x"));
    }

    #[test]
    fn document_lifetimes_follow_cache_control_within_bounds() {
        use reqwest::header::{HeaderMap, HeaderValue, CACHE_CONTROL};
        let ttl = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(CACHE_CONTROL, HeaderValue::from_str(value).unwrap());
            document_ttl(&headers)
        };
        assert_eq!(document_ttl(&HeaderMap::new()), DEFAULT_DOCUMENT_TTL);
        assert_eq!(ttl("public, max-age=7200"), Duration::from_secs(7200));
        assert_eq!(ttl("max-age=1"), MIN_DOCUMENT_TTL);
        assert_eq!(ttl("max-age=99999999"), MAX_DOCUMENT_TTL);
        assert_eq!(ttl("no-store"), MIN_DOCUMENT_TTL);
    }

    #[test]
    fn allow_list_matches_hosts() {
        let mut settings = McpSettings::default();
        assert!(host_allowed(&settings, "anything.example"));
        settings.allowed_clients = vec!["claude.ai".into()];
        assert!(host_allowed(&settings, "Claude.AI"));
        assert!(!host_allowed(&settings, "evil.example"));
    }
}
