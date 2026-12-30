use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Extension spec - user-provided OAuth configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthExtensionSpec {
    /// Display name (e.g., "Snowflake Production", "Google OAuth")
    pub provider_name: String,
    /// Description of this OAuth configuration
    #[serde(default)]
    pub description: String,
    /// OAuth client ID (for upstream provider)
    pub client_id: String,
    /// Context-bound upstream client credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret_encrypted: Option<String>,
    /// OIDC issuer URL (required) - used for endpoint discovery via .well-known/openid-configuration
    /// For OIDC-compliant providers (Google, Snowflake, Dex), endpoints are fetched automatically
    /// For non-OIDC providers (GitHub), set authorization_endpoint and token_endpoint manually
    pub issuer_url: String,
    /// OAuth provider authorization URL (optional override)
    /// If not provided, fetched from issuer_url's OIDC discovery document
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_endpoint: Option<String>,
    /// OAuth provider token URL (optional override)
    /// If not provided, fetched from issuer_url's OIDC discovery document
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,
    /// How Rise authenticates to the upstream token endpoint
    #[serde(default, skip_serializing_if = "TokenEndpointAuthMethod::is_default")]
    pub token_endpoint_auth_method: TokenEndpointAuthMethod,
    /// OAuth scopes to request. Empty for providers without scopes (e.g. Notion),
    /// in which case the authorization request carries no `scope` parameter.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Whether the app authenticates to Rise's token endpoint with the Rise
    /// client secret (`confidential`) or holds no secret and must use PKCE
    /// (`public`).
    #[serde(default, skip_serializing_if = "ClientType::is_default")]
    pub client_type: ClientType,
    /// How refresh tokens are handed to the app. `None` means `sealed` for
    /// confidential clients and `rotating` for public clients, which always
    /// rotate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token_mode: Option<RefreshTokenMode>,
}

/// How an app authenticates to Rise's token endpoint for this extension.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientType {
    /// The app holds the Rise client secret and sends it on every token request.
    #[default]
    Confidential,
    /// The app holds no secret (a browser or native app); PKCE is required.
    Public,
}

impl ClientType {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Form of the refresh tokens Rise hands to the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefreshTokenMode {
    /// A sealed handle around the provider's refresh token, reusable until
    /// the provider revokes it.
    Sealed,
    /// A single-use handle; every refresh returns its successor.
    Rotating,
}

impl OAuthExtensionSpec {
    /// The explicitly configured authorization endpoint; an empty value counts
    /// as unset.
    pub fn explicit_authorization_endpoint(&self) -> Option<&str> {
        non_empty(&self.authorization_endpoint)
    }

    /// The explicitly configured token endpoint; an empty value counts as unset.
    pub fn explicit_token_endpoint(&self) -> Option<&str> {
        non_empty(&self.token_endpoint)
    }

    /// The scope tokens of `scopes`: an entry holding several space-separated
    /// scopes counts as each of them.
    pub fn scope_tokens(&self) -> impl Iterator<Item = &str> {
        self.scopes
            .iter()
            .flat_map(|entry| entry.split_ascii_whitespace())
    }

    /// The refresh-token mode in effect: public clients always rotate.
    pub fn effective_refresh_token_mode(&self) -> RefreshTokenMode {
        match self.client_type {
            ClientType::Public => RefreshTokenMode::Rotating,
            ClientType::Confidential => self.refresh_token_mode.unwrap_or(RefreshTokenMode::Sealed),
        }
    }
}

/// Client authentication at the upstream token endpoint (RFC 6749 §2.3.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenEndpointAuthMethod {
    /// `client_id` and `client_secret` in the form body.
    #[default]
    ClientSecretPost,
    /// `Authorization: Basic` header built from the form-urlencoded
    /// `client_id` and `client_secret`; neither appears in the body.
    ClientSecretBasic,
}

impl TokenEndpointAuthMethod {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Extension status - system-computed metadata
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OAuthExtensionStatus {
    /// Computed redirect URI: {RISE_PUBLIC_URL}/oidc/{project}/{extension}/callback
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
    /// When the extension was configured
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_at: Option<DateTime<Utc>>,
    /// Whether OAuth flow has been successfully tested
    #[serde(default)]
    pub auth_verified: bool,
    /// Configuration or validation errors
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Rise client ID (for apps to authenticate to Rise's /token endpoint)
    /// Format: {project}-{extension}
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rise_client_id: Option<String>,
    /// Rise client secret (plaintext, not highly sensitive)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rise_client_secret: Option<String>,
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|value| !value.trim().is_empty())
}
