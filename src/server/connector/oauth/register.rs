//! `POST /oauth/register`: Dynamic Client Registration (RFC 7591), for
//! clients that don't identify themselves with a metadata document
//! (ADR-0007 §3). Only public clients are registered, and the consent page
//! always shows a registered client as unverified.

use super::client::{registration_allowed, ClientMetadata};
use super::{random_secret, OAuthError};
use crate::db::oauth_clients;
use crate::server::client_ip::ClientIp;
use crate::server::state::AppState;
use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use serde_json::json;

pub async fn register(
    State(state): State<AppState>,
    client_ip: ClientIp,
    body: Result<Json<ClientMetadata>, JsonRejection>,
) -> Response {
    if !state.mcp_settings.enabled || !state.mcp_settings.dynamic_client_registration {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Err(retry_after) = state
        .connector
        .rate_limiter
        .hit(
            crate::server::rate_limit::ConnectorEndpoint::Register,
            &client_ip.rate_limit_key(),
        )
        .await
    {
        tracing::warn!(ip = %client_ip, "Connector client registration rate limited");
        return OAuthError::rate_limited(retry_after);
    }
    let metadata = match body {
        Ok(Json(metadata)) => metadata,
        Err(e) => return OAuthError::new("invalid_client_metadata", e.body_text()).into_response(),
    };
    let registration = match metadata.validate() {
        Ok(registration) => registration,
        Err(message) => {
            return OAuthError::new(
                if message.contains("redirect") {
                    "invalid_redirect_uri"
                } else {
                    "invalid_client_metadata"
                },
                message,
            )
            .into_response()
        }
    };
    let allowed = registration_allowed(&state.mcp_settings, &registration.redirect_uris);
    if !allowed {
        return OAuthError::new(
            "invalid_redirect_uri",
            "This client is not allowed to connect to Rise",
        )
        .into_response();
    }

    let client_id = format!("rise-dcr-{}", random_secret());
    if let Err(e) = oauth_clients::create(
        &state.db_pool,
        &client_id,
        registration.client_name.as_deref(),
        &registration.redirect_uris,
        registration.application_type(),
    )
    .await
    {
        tracing::error!("Failed to register an OAuth client: {e:?}");
        return OAuthError::server_error().into_response();
    }
    tracing::info!(
        client_id = %client_id,
        client_name = ?registration.client_name,
        "Registered an OAuth client"
    );
    (
        StatusCode::CREATED,
        Json(json!({
            "client_id": client_id,
            "client_id_issued_at": Utc::now().timestamp(),
            "client_name": registration.client_name,
            "redirect_uris": registration.redirect_uris,
            "application_type": registration.application_type(),
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        })),
    )
        .into_response()
}
