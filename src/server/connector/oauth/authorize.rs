//! `GET /oauth/authorize`: validate an authorization request and hand the
//! browser to the consent page.
//!
//! Until the client and its redirect URI are verified, an error is shown on
//! Rise's own page: redirecting to an unverified URI would make Rise an open
//! redirector. Afterwards errors go back to the client (RFC 6749 §4.1.2.1),
//! carrying `iss` (RFC 9207) like every authorization response.

use super::client::ClientError;
use super::{is_pkce_value, redirect_with};
use crate::db::connector_authorizations::{self, NewAuthorizationRequest};
use crate::server::client_ip::ClientIp;
use crate::server::connector::resource_url;
use crate::server::state::AppState;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Utc;
use rise_backend_auth::session_scope::AccessRequest;
use serde::Deserialize;

/// How long the user has to approve a request.
const REQUEST_TTL: chrono::Duration = chrono::Duration::minutes(10);
/// Longest `state` Rise stores and echoes.
const MAX_STATE_LEN: usize = 1024;

#[derive(Debug, Deserialize)]
pub struct AuthorizeQuery {
    response_type: Option<String>,
    client_id: Option<String>,
    redirect_uri: Option<String>,
    state: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    resource: Option<String>,
    /// Access the client proposes, as an ADR-0006 access request (JSON). The
    /// user decides on the consent page.
    rise_access: Option<String>,
}

/// Why `/oauth/authorize` couldn't redirect back to the client. The consent
/// page shows a fixed message per code, so a crafted link can't make Rise's
/// own page display text of its choosing.
#[derive(Debug, Clone, Copy)]
enum AuthorizeFailure {
    MissingClient,
    ClientLookupFailed,
    UnknownClient,
    ClientDocument,
    ClientNotAllowed,
    UnregisteredRedirect,
    MissingRedirect,
}

impl AuthorizeFailure {
    fn code(self) -> &'static str {
        match self {
            Self::MissingClient => "missing_client",
            Self::ClientLookupFailed => "client_lookup_failed",
            Self::UnknownClient => "unknown_client",
            Self::ClientDocument => "client_document",
            Self::ClientNotAllowed => "client_not_allowed",
            Self::UnregisteredRedirect => "unregistered_redirect",
            Self::MissingRedirect => "missing_redirect",
        }
    }
}

/// Show `failure` on the consent page: the request can't be trusted with a
/// redirect back to the client.
fn show_error(failure: AuthorizeFailure) -> Response {
    Redirect::to(&format!("/connect?error={}", failure.code())).into_response()
}

pub async fn authorize(
    State(state): State<AppState>,
    client_ip: ClientIp,
    Query(query): Query<AuthorizeQuery>,
) -> Response {
    if !state.mcp_settings.enabled {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    if let Err(retry_after) = state
        .connector
        .rate_limiter
        .hit(
            crate::server::rate_limit::ConnectorEndpoint::Authorize,
            &client_ip.rate_limit_key(),
        )
        .await
    {
        tracing::warn!(ip = %client_ip, "Connector authorize endpoint rate limited");
        return crate::server::rate_limit::rate_limit_response(retry_after);
    }

    let Some(client_id) = query.client_id.as_deref() else {
        return show_error(AuthorizeFailure::MissingClient);
    };
    let client = match state
        .connector
        .clients
        .resolve(&state.db_pool, &state.mcp_settings, client_id)
        .await
    {
        Ok(client) => client,
        Err(ClientError::Store(e)) => {
            tracing::error!("Failed to look up an OAuth client: {e:?}");
            return show_error(AuthorizeFailure::ClientLookupFailed);
        }
        Err(e) => {
            tracing::info!(client_id, "Connector authorization refused: {e}");
            return show_error(match e {
                ClientError::Unknown => AuthorizeFailure::UnknownClient,
                ClientError::Document(_) => AuthorizeFailure::ClientDocument,
                ClientError::NotAllowed => AuthorizeFailure::ClientNotAllowed,
                ClientError::Store(_) => AuthorizeFailure::ClientLookupFailed,
            });
        }
    };
    let redirect_uri = match query.redirect_uri {
        Some(uri) if client.accepts_redirect(&uri) => uri,
        Some(_) => return show_error(AuthorizeFailure::UnregisteredRedirect),
        None if client.redirect_uris.len() == 1 => client.redirect_uris[0].clone(),
        None => return show_error(AuthorizeFailure::MissingRedirect),
    };

    // From here on the client is told what went wrong.
    let fail = |error: &str, description: &str| {
        Redirect::to(&redirect_with(
            &redirect_uri,
            &[
                ("error", Some(error)),
                ("error_description", Some(description)),
                ("state", query.state.as_deref()),
                ("iss", Some(&state.public_url)),
            ],
        ))
        .into_response()
    };
    if query.response_type.as_deref() != Some("code") {
        return fail(
            "unsupported_response_type",
            "Only the authorization code flow is supported",
        );
    }
    if query.code_challenge_method.as_deref() != Some("S256") {
        return fail(
            "invalid_request",
            "PKCE with code_challenge_method S256 is required",
        );
    }
    let Some(code_challenge) = query.code_challenge.as_deref().filter(|c| is_pkce_value(c)) else {
        return fail("invalid_request", "A valid code_challenge is required");
    };
    let resource = resource_url(&state.public_url);
    if query.resource.as_deref().map(|r| r.trim_end_matches('/')) != Some(resource.as_str()) {
        return fail(
            "invalid_target",
            &format!("The resource parameter must be {resource}"),
        );
    }
    if query
        .state
        .as_ref()
        .is_some_and(|s| s.len() > MAX_STATE_LEN)
    {
        return fail("invalid_request", "state is too long");
    }
    let requested_access = match query.rise_access.as_deref() {
        None => None,
        Some(raw) => match serde_json::from_str::<AccessRequest>(raw) {
            Ok(access) => Some(serde_json::to_value(access).expect("serializable")),
            Err(e) => {
                return fail("invalid_request", &format!("rise_access is not valid: {e}"));
            }
        },
    };

    let id = match connector_authorizations::create(
        &state.db_pool,
        &NewAuthorizationRequest {
            client_id: &client.client_id,
            client_name: &client.display_name(&redirect_uri),
            client_verified: client.verified_host.is_some(),
            client_host: &client.host_for(&redirect_uri),
            redirect_uri: &redirect_uri,
            state: query.state.as_deref(),
            code_challenge,
            requested_access: requested_access.as_ref(),
            expires_at: Utc::now() + REQUEST_TTL,
        },
    )
    .await
    {
        Ok(id) => id,
        Err(e) => {
            tracing::error!("Failed to store a connector authorization request: {e:?}");
            return fail("server_error", "Internal error, try again");
        }
    };
    Redirect::to(&format!("/connect?request={id}")).into_response()
}
