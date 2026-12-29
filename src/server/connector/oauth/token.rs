//! `POST /oauth/token` and `POST /oauth/revoke` (ADR-0007 §6).
//!
//! Redeeming an authorization code creates the grant and its first refresh
//! token. Each refresh rotates the token; presenting a rotated one means a
//! copy leaked, and ends the grant (OAuth 2.1 §4.3.1). Every issuance
//! re-resolves the approving User and identity, so deactivating either ends
//! the grant at its next refresh, and its access tokens within the grant
//! cache's lifetime.

use super::consent::ApprovedGrant;
use super::grants::is_expired;
use super::{hash_secret, no_store, pkce_matches, random_secret, OAuthError};
use crate::db::connector_authorizations;
use crate::db::connector_grants::{self, ConnectorGrant, NewConnectorGrant, RefreshOutcome};
use crate::server::auth::user_identity::SessionRejection;
use crate::server::client_ip::ClientIp;
use crate::server::connector::resource_url;
use crate::server::rate_limit::ConnectorEndpoint;
use crate::server::state::AppState;
use axum::extract::rejection::FormRejection;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Form, Json};
use chrono::Utc;
use rise_backend_auth::{ConnectorTokenSpec, RiseToken};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub struct TokenRequest {
    grant_type: Option<String>,
    code: Option<String>,
    redirect_uri: Option<String>,
    client_id: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
    resource: Option<String>,
}

#[derive(Debug, Serialize)]
struct TokenResponse {
    access_token: String,
    token_type: &'static str,
    expires_in: u64,
    refresh_token: String,
    scope: &'static str,
}

/// Count the request against the IP rate limit; the `Retry-After` seconds when
/// it is over.
async fn rate_limit(state: &AppState, client_ip: &ClientIp) -> Result<(), u64> {
    state
        .connector
        .rate_limiter
        .hit(ConnectorEndpoint::Token, &client_ip.rate_limit_key())
        .await
        .inspect_err(|_| tracing::warn!(ip = %client_ip, "Connector token endpoint rate limited"))
}

/// `POST /oauth/token`
pub async fn token(
    State(state): State<AppState>,
    client_ip: ClientIp,
    form: Result<Form<TokenRequest>, FormRejection>,
) -> Response {
    if !state.mcp_settings.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Err(retry_after) = rate_limit(&state, &client_ip).await {
        return OAuthError::rate_limited(retry_after);
    }
    let Form(request) = match form {
        Ok(form) => form,
        Err(e) => return OAuthError::invalid_request(e.body_text()).into_response(),
    };
    let resource = resource_url(&state.public_url);
    if let Some(requested) = &request.resource {
        if requested.trim_end_matches('/') != resource {
            return OAuthError::new(
                "invalid_target",
                format!("The resource parameter must be {resource}"),
            )
            .into_response();
        }
    }
    let result = match request.grant_type.as_deref() {
        Some("authorization_code") => redeem_code(&state, &request).await,
        Some("refresh_token") => refresh(&state, &request).await,
        Some(other) => Err(OAuthError::new(
            "unsupported_grant_type",
            format!("grant_type '{other}' is not supported"),
        )),
        None => Err(OAuthError::invalid_request("grant_type is required")),
    };
    result.unwrap_or_else(IntoResponse::into_response)
}

async fn redeem_code(state: &AppState, request: &TokenRequest) -> Result<Response, OAuthError> {
    let (Some(code), Some(client_id), Some(verifier)) = (
        request.code.as_deref(),
        request.client_id.as_deref(),
        request.code_verifier.as_deref(),
    ) else {
        return Err(OAuthError::invalid_request(
            "code, client_id and code_verifier are required",
        ));
    };
    // The code is spent whatever follows: a wrong verifier or client burns it.
    let authorization = connector_authorizations::consume_code(&state.db_pool, &hash_secret(code))
        .await
        .map_err(|e| {
            tracing::error!("Failed to redeem a connector authorization code: {e:?}");
            OAuthError::server_error()
        })?
        .ok_or_else(|| OAuthError::invalid_grant("Unknown, used or expired code"))?;
    if authorization.client_id != client_id {
        return Err(OAuthError::invalid_grant(
            "The code was issued to another client",
        ));
    }
    if request
        .redirect_uri
        .as_deref()
        .is_some_and(|uri| uri != authorization.redirect_uri)
    {
        return Err(OAuthError::invalid_grant("redirect_uri does not match"));
    }
    if !pkce_matches(verifier, &authorization.code_challenge) {
        return Err(OAuthError::invalid_grant("code_verifier does not match"));
    }
    let (Some(user_id), Some(approved)) =
        (authorization.approved_user_id, authorization.approved_grant)
    else {
        tracing::error!(id = %authorization.id, "Redeemed authorization code has no approval");
        return Err(OAuthError::server_error());
    };
    let approved: ApprovedGrant = serde_json::from_value(approved).map_err(|e| {
        tracing::error!(id = %authorization.id, "Unreadable connector approval: {e:?}");
        OAuthError::server_error()
    })?;
    check_live(
        state,
        &approved.subject,
        approved.rise_uid,
        approved.identity_uid,
    )
    .await?;

    let details = approved.authorization_details.map(serde_json::Value::from);
    let refresh_token = random_secret();
    let absolute_expires_at = Utc::now()
        + chrono::Duration::days(i64::from(state.mcp_settings.grant_absolute_expiry_days));
    let grant = connector_grants::create_with_refresh_token(
        &state.db_pool,
        &NewConnectorGrant {
            user_id,
            subject: &approved.subject,
            rise_uid: approved.rise_uid,
            identity_uid: approved.identity_uid,
            client_id: &authorization.client_id,
            client_name: &authorization.client_name,
            client_verified: authorization.client_verified,
            client_host: &authorization.client_host,
            authorization_details: details.as_ref(),
            create_projects: approved.create_projects.as_deref(),
            cli_login: approved.cli_login.as_deref(),
            absolute_expires_at,
        },
        &hash_secret(&refresh_token),
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to create a connector grant: {e:?}");
        OAuthError::server_error()
    })?;
    tracing::info!(
        grant = %grant.id,
        client_id = %grant.client_id,
        subject = %grant.subject,
        "Connector grant created"
    );
    issue(state, &grant, refresh_token)
}

async fn refresh(state: &AppState, request: &TokenRequest) -> Result<Response, OAuthError> {
    let Some(refresh_token) = request.refresh_token.as_deref() else {
        return Err(OAuthError::invalid_request("refresh_token is required"));
    };
    let successor = random_secret();
    let idle_cutoff = chrono::Utc::now()
        - chrono::Duration::days(i64::from(state.mcp_settings.grant_idle_expiry_days));
    let outcome = connector_grants::rotate_refresh_token(
        &state.db_pool,
        &hash_secret(refresh_token),
        &hash_secret(&successor),
        idle_cutoff,
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to rotate a connector refresh token: {e:?}");
        OAuthError::server_error()
    })?;
    let grant_id = match outcome {
        RefreshOutcome::Rotated(grant_id) => grant_id,
        RefreshOutcome::Reused(grant_id) => {
            tracing::warn!(grant = %grant_id, "Connector refresh token reused: revoking the grant");
            revoke_grant(state, grant_id).await;
            return Err(OAuthError::invalid_grant(
                "The refresh token was already used",
            ));
        }
        RefreshOutcome::Expired(grant_id) => {
            revoke_grant(state, grant_id).await;
            return Err(OAuthError::invalid_grant(
                "The grant has expired; connect again",
            ));
        }
        RefreshOutcome::Unknown => {
            return Err(OAuthError::invalid_grant(
                "Unknown or revoked refresh token",
            ));
        }
    };
    let grant = connector_grants::find(&state.db_pool, grant_id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to load a connector grant: {e:?}");
            OAuthError::server_error()
        })?
        .ok_or_else(|| OAuthError::invalid_grant("The grant was revoked"))?;
    if request
        .client_id
        .as_deref()
        .is_some_and(|client_id| client_id != grant.client_id)
    {
        // Another client holds this client's refresh token: it leaked.
        tracing::warn!(grant = %grant.id, "Connector refresh token presented by another client");
        revoke_grant(state, grant.id).await;
        return Err(OAuthError::invalid_grant(
            "The refresh token was issued to another client",
        ));
    }
    if is_expired(&grant, &state.mcp_settings) {
        revoke_grant(state, grant.id).await;
        return Err(OAuthError::invalid_grant(
            "The grant has expired; connect again",
        ));
    }
    if let Err(e) = check_live(state, &grant.subject, grant.rise_uid, grant.identity_uid).await {
        revoke_grant(state, grant.id).await;
        return Err(e);
    }
    issue(state, &grant, successor)
}

/// Refuse issuing for a User or identity that is no longer live.
async fn check_live(
    state: &AppState,
    subject: &str,
    rise_uid: uuid::Uuid,
    identity_uid: uuid::Uuid,
) -> Result<(), OAuthError> {
    match state
        .user_logins
        .resolve_session(subject, rise_uid, identity_uid)
        .await
    {
        Ok(_) => Ok(()),
        Err(SessionRejection::Store(e)) => {
            tracing::error!("Failed to re-resolve a connector grant's User: {e:?}");
            Err(OAuthError::server_error())
        }
        Err(rejection) => {
            tracing::warn!(subject, "Connector token refused: {rejection}");
            Err(OAuthError::invalid_grant("This account is disabled"))
        }
    }
}

fn issue(
    state: &AppState,
    grant: &ConnectorGrant,
    refresh_token: String,
) -> Result<Response, OAuthError> {
    let ttl = state.mcp_settings.access_token_ttl_seconds;
    let (access_token, _) = state
        .jwt_signer
        .sign_connector_jwt(ConnectorTokenSpec {
            subject: &grant.subject,
            rise_uid: grant.rise_uid,
            identity_uid: grant.identity_uid,
            grant: grant.id,
            client_id: &grant.client_id,
            audience: &resource_url(&state.public_url),
            ttl_secs: ttl,
        })
        .map_err(|e| {
            tracing::error!("Failed to sign a connector access token: {e:#}");
            OAuthError::server_error()
        })?;
    Ok(no_store(
        Json(TokenResponse {
            access_token,
            token_type: "Bearer",
            expires_in: ttl,
            refresh_token,
            scope: "rise",
        })
        .into_response(),
    ))
}

/// End a grant, logging rather than failing: the caller is already refusing.
async fn revoke_grant(state: &AppState, grant_id: uuid::Uuid) {
    if let Err(e) = connector_grants::delete(&state.db_pool, grant_id).await {
        tracing::error!(grant = %grant_id, "Failed to revoke a connector grant: {e:?}");
    }
    state.connector.grants.invalidate(grant_id).await;
}

#[derive(Debug, Deserialize)]
pub struct RevokeRequest {
    token: Option<String>,
}

/// `POST /oauth/revoke` (RFC 7009). Either of a grant's tokens ends the grant.
/// Answers 200 whether or not the token named anything (§2.2).
pub async fn revoke(
    State(state): State<AppState>,
    client_ip: ClientIp,
    form: Result<Form<RevokeRequest>, FormRejection>,
) -> Response {
    if !state.mcp_settings.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Err(retry_after) = rate_limit(&state, &client_ip).await {
        return OAuthError::rate_limited(retry_after);
    }
    let token = match form {
        Ok(Form(RevokeRequest { token: Some(token) })) => token,
        Ok(_) => return OAuthError::invalid_request("token is required").into_response(),
        Err(e) => return OAuthError::invalid_request(e.body_text()).into_response(),
    };
    let grant_id =
        match connector_grants::find_by_refresh_token(&state.db_pool, &hash_secret(&token)).await {
            Ok(Some(grant_id)) => Some(grant_id),
            Ok(None) => match state.jwt_signer.verify_rise_jwt(&token) {
                Ok(RiseToken::Connector(claims))
                    if claims.aud == resource_url(&state.public_url) =>
                {
                    Some(claims.rise_grant)
                }
                _ => None,
            },
            Err(e) => {
                tracing::error!("Failed to look up a refresh token to revoke: {e:?}");
                return OAuthError::server_error().into_response();
            }
        };
    if let Some(grant_id) = grant_id {
        revoke_grant(&state, grant_id).await;
        tracing::info!(grant = %grant_id, "Connector grant revoked by its client");
    }
    no_store(StatusCode::OK.into_response())
}
