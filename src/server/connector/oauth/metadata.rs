//! Discovery documents: protected resource metadata (RFC 9728) for `/mcp`,
//! and authorization server metadata (RFC 8414) for Rise.

use crate::server::connector::resource_url;
use crate::server::state::AppState;
use axum::extract::State;
use axum::Json;
use serde_json::{json, Value};

/// `GET /.well-known/oauth-protected-resource/mcp`
pub async fn protected_resource(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "resource": resource_url(&state.public_url),
        "authorization_servers": [state.public_url],
        "bearer_methods_supported": ["header"],
        "resource_name": "Rise",
        "resource_documentation": format!(
            "{}/docs/guides/mcp-connector/",
            state.public_url.trim_end_matches('/')
        ),
    }))
}

/// `GET /.well-known/oauth-authorization-server`
pub async fn authorization_server(State(state): State<AppState>) -> Json<Value> {
    let base = state.public_url.trim_end_matches('/');
    let mut metadata = json!({
        "issuer": state.public_url,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "revocation_endpoint": format!("{base}/oauth/revoke"),
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "revocation_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": ["rise"],
        "client_id_metadata_document_supported": true,
        "authorization_response_iss_parameter_supported": true,
    });
    if state.mcp_settings.dynamic_client_registration {
        metadata["registration_endpoint"] = json!(format!("{base}/oauth/register"));
    }
    Json(metadata)
}
