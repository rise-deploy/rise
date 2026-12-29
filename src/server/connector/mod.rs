//! The MCP connector (ADR-0007): Rise's own remote MCP endpoint at `/mcp`,
//! and the OAuth 2.1 authorization server MCP clients connect through.
//!
//! Everything here is mounted only when `mcp.enabled` is set.

pub mod auth;
pub mod confirm;
pub mod dispatch;
pub mod mcp;
pub mod oauth;

use crate::server::state::AppState;
use axum::routing::{delete, get, post};
use axum::Router;

/// Per-replica connector state: resolved clients and live grants.
pub struct ConnectorState {
    pub clients: oauth::client::ClientResolver,
    pub grants: auth::GrantCache,
    pub rate_limiter: crate::server::rate_limit::ConnectorRateLimiter,
}

impl ConnectorState {
    pub fn new(ssrf: crate::server::ssrf::SsrfConfig) -> Self {
        Self {
            clients: oauth::client::ClientResolver::new(ssrf),
            grants: auth::GrantCache::default(),
            rate_limiter: crate::server::rate_limit::ConnectorRateLimiter::new(),
        }
    }
}

/// The canonical URL of the MCP endpoint: the `resource` clients ask for and
/// the `aud` of every connector token.
pub fn resource_url(public_url: &str) -> String {
    format!("{}/mcp", public_url.trim_end_matches('/'))
}

/// Where the MCP endpoint's protected resource metadata is served (RFC 9728
/// §3.1: the well-known prefix inserted before the resource's path).
pub fn resource_metadata_url(public_url: &str) -> String {
    format!(
        "{}/.well-known/oauth-protected-resource/mcp",
        public_url.trim_end_matches('/')
    )
}

/// Root-level routes: discovery metadata and the OAuth endpoints. Clients
/// reach them without a Rise session.
pub fn root_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(oauth::metadata::protected_resource),
        )
        // Some clients look for the metadata without the resource's path.
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth::metadata::protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth::metadata::authorization_server),
        )
        .route("/oauth/authorize", get(oauth::authorize::authorize))
        .route("/oauth/token", post(oauth::token::token))
        .route("/oauth/revoke", post(oauth::token::revoke))
        .route("/oauth/register", post(oauth::register::register))
}

/// The MCP endpoint itself, behind connector authentication. Stateless: no
/// `Mcp-Session-Id`, a fresh handler per request.
pub fn mcp_routes(state: &AppState) -> Router<AppState> {
    use rmcp::transport::streamable_http_server::{
        session::never::NeverSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    };
    let dispatcher = dispatch::Dispatcher::new(state);
    let handler_state = state.clone();
    // Accept the public host only (DNS-rebinding protection), with and
    // without its port.
    let allowed_hosts: Vec<String> = url::Url::parse(&state.public_url)
        .ok()
        .and_then(|url| {
            let host = url.host_str()?.to_string();
            Some(match url.port() {
                Some(port) => vec![format!("{host}:{port}"), host],
                None => vec![host],
            })
        })
        .unwrap_or_default();
    let service = StreamableHttpService::new(
        move || Ok(mcp::RiseMcp::new(handler_state.clone(), dispatcher.clone())),
        std::sync::Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_allowed_hosts(allowed_hosts)
            .with_legacy_session_mode(false)
            .with_json_response(true),
    );
    Router::new()
        .route_service("/mcp", service)
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::connector_auth_middleware,
        ))
}

/// Routes under `/api/v1` for the signed-in user: the consent page's API and
/// the Connected apps list.
pub fn platform_routes() -> Router<AppState> {
    Router::new()
        .route("/connector/requests/{id}", get(oauth::consent::lookup))
        .route(
            "/connector/requests/{id}/approve",
            post(oauth::consent::approve),
        )
        .route("/connector/requests/{id}/deny", post(oauth::consent::deny))
        .route("/connector/grants", get(oauth::grants::list))
        .route("/connector/grants/{id}", delete(oauth::grants::revoke))
        .route("/connector/confirmations/{id}", get(confirm::lookup))
        .route(
            "/connector/confirmations/{id}/confirm",
            post(confirm::confirm),
        )
        .route("/connector/confirmations/{id}/deny", post(confirm::deny))
}

#[cfg(test)]
mod tests;
