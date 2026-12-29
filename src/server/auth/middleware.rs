use axum::{
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{engine::general_purpose, Engine as _};
use jsonwebtoken::decode_header;
use serde::Deserialize;

use crate::db::{service_accounts, users, User};
use crate::server::auth::context::{SessionDetails, VerifiedExternalToken};
use crate::server::auth::cookie_helpers;
use crate::server::auth::identity::{resolve_identity, ResourcePrincipal};
use crate::server::auth::session_scope::{ConnectorScope, SessionScope};
use crate::server::auth::user_identity::TokenStanding;
use crate::server::connector::auth::ConnectorPrincipal;
use crate::server::error::ServerError;
use crate::server::state::AppState;
use rise_backend_auth::session_scope::SessionCeiling;
use rise_backend_auth::{is_rise_issued_jwt, AccessClaims, PrincipalClaims, RiseToken};

/// Extract Bearer token from Authorization header
pub(crate) fn extract_bearer_token(headers: &HeaderMap) -> Option<String> {
    let auth_header = headers.get("Authorization")?.to_str().ok()?;

    if !auth_header.starts_with("Bearer ") {
        return None;
    }

    Some(auth_header[7..].to_string())
}

/// Extract Rise JWT from cookie
fn extract_rise_jwt_from_cookie(headers: &HeaderMap) -> Option<String> {
    cookie_helpers::extract_rise_jwt_cookie(headers)
}

/// Attach what the typed API needs for a connector request: the grant's User
/// and identity, a connector [`SessionDetails`], and the grant as the
/// [`SessionScope`]. The grant was checked live when `/mcp` authenticated.
fn establish_connector_session(
    state: &AppState,
    connector: &ConnectorPrincipal,
    req: &mut Request,
) -> Result<(), (StatusCode, String)> {
    let live = &connector.0;
    let user_confirmed = req
        .extensions()
        .get::<crate::server::connector::dispatch::UserConfirmed>()
        .is_some();
    let invalid = |e: &dyn std::fmt::Display| {
        tracing::error!(grant = %live.grant.id, "Connector grant carries an unreadable ceiling: {e}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Connector grant is unreadable".to_string(),
        )
    };
    let ceiling = match &live.grant.authorization_details {
        None => None,
        Some(details) => {
            let details: Vec<serde_json::Value> =
                serde_json::from_value(details.clone()).map_err(|e| invalid(&e))?;
            Some(if details.is_empty() {
                SessionCeiling::nothing()
            } else {
                SessionCeiling::parse(&details).map_err(|e| invalid(&e))?
            })
        }
    };
    let extensions = req.extensions_mut();
    extensions.insert(live.principal.clone());
    extensions.insert(SessionDetails {
        identity_uid: live.grant.identity_uid,
        name: None,
        issued_at: live.grant.created_at.timestamp().max(0) as u64,
        client: Some(rise_backend_auth::SessionClient::Connector),
    });
    extensions.insert(SessionScope::connector(
        ceiling,
        &state.default_organization_name,
        ConnectorScope {
            create_projects: live.grant.create_projects.is_some(),
            user_confirmed,
        },
    ));
    extensions.insert(live.user.clone());
    Ok(())
}

/// Minimal JWT claims structure just to peek at the issuer (unvalidated), to
/// route between the Rise-issued and external verification paths.
#[derive(Debug, Deserialize)]
struct MinimalClaims {
    iss: String,
}

/// Authentication middleware that validates JWT and injects User or VerifiedExternalToken
/// into request extensions.
///
/// For Rise-issued JWTs: validates with `RiseTokenSigner` and injects `User`.
/// For external JWTs: validates signature + expiry via JWKS (phase 1) and injects
/// `VerifiedExternalToken`. Claim validation against project-scoped service accounts
/// happens in phase 2 (inside handlers via `AuthContext::resolve_for_project`).
pub async fn auth_middleware(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut req: Request,
    next: Next,
) -> Result<Response, (StatusCode, String)> {
    tracing::debug!(
        "Auth middleware: validating request to {}",
        req.uri().path()
    );

    // A request the MCP connector dispatches in-process (ADR-0007 §5). The
    // principal is a request extension, which nothing on the wire can set:
    // only `/mcp`'s own authentication and the dispatcher put it there.
    if let Some(connector) = req.extensions().get::<ConnectorPrincipal>().cloned() {
        establish_connector_session(&state, &connector, &mut req)?;
        return Ok(next.run(req).await);
    }

    // Try to extract token from cookie first (new primary method)
    let token = if let Some(cookie_token) = extract_rise_jwt_from_cookie(&headers) {
        tracing::debug!(
            "Auth middleware: found Rise JWT in cookie (length={})",
            cookie_token.len()
        );
        cookie_token
    } else if let Some(bearer_token) = extract_bearer_token(&headers) {
        tracing::debug!(
            "Auth middleware: found Bearer token in Authorization header (length={})",
            bearer_token.len()
        );
        bearer_token
    } else {
        tracing::warn!("Auth middleware: no authentication token found");
        return Err((
            StatusCode::UNAUTHORIZED,
            "Missing authentication token (cookie or Authorization header)".to_string(),
        ));
    };

    // Peek at the issuer to determine authentication method
    let issuer = {
        // Decode header to check if JWT is well-formed
        decode_header(&token).map_err(|e| {
            tracing::warn!("Failed to decode JWT header: {:#}", e);
            (
                StatusCode::UNAUTHORIZED,
                format!("Invalid token format: {}", e),
            )
        })?;

        // Decode payload without validation to peek at issuer
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 3 {
            return Err((StatusCode::UNAUTHORIZED, "Invalid JWT format".to_string()));
        }

        let payload = parts[1];
        let decoded = general_purpose::URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|e| {
                tracing::warn!("Failed to decode JWT payload: {:#}", e);
                (
                    StatusCode::UNAUTHORIZED,
                    "Invalid token encoding".to_string(),
                )
            })?;

        let claims: MinimalClaims = serde_json::from_slice(&decoded).map_err(|e| {
            tracing::warn!("Failed to parse JWT claims: {:#}", e);
            (StatusCode::UNAUTHORIZED, "Invalid token claims".to_string())
        })?;

        claims.iss
    };

    tracing::debug!(
        "Auth middleware: token issuer='{}', configured issuer='{}', rise public_url='{}'",
        issuer,
        state.auth_settings.issuer,
        state.public_url
    );

    if is_rise_issued_jwt(&issuer, &state.public_url) {
        // Rise-issued JWT — classify centrally (HS256 session / HS256 access /
        // RS256 ingress) and accept only the kinds valid on the API path.
        tracing::debug!("Auth middleware: authenticating with Rise-issued JWT");

        let rise_token = state.jwt_signer.verify_rise_jwt(&token).map_err(|e| {
            tracing::warn!("Auth middleware: Rise JWT validation failed: {:#}", e);
            (StatusCode::UNAUTHORIZED, format!("Invalid token: {}", e))
        })?;

        match rise_token {
            RiseToken::Session(claims) => {
                // User session token — `aud` must be the Rise public URL (the
                // verifier skips `aud`, so enforce it here as the API path does).
                if claims.aud != state.public_url {
                    tracing::warn!("Auth middleware: session token audience mismatch");
                    return Err((StatusCode::UNAUTHORIZED, "Invalid token".to_string()));
                }

                // Every session is re-checked on every request (ADR-0001 §7).
                // One naming a `User` resource re-resolves its User and
                // minting identity: an inactive, deleted, or recreated User
                // ends all of its sessions, and an inactive or deleted identity
                // the sessions it minted. A legacy session carries the IdP's
                // `sub` instead and is checked through that identity's
                // mapping; it keeps the typed APIs until it expires, and the
                // resource API refuses it. A store failure is a server error,
                // never a logout.
                let uids = claims.rise_uid.zip(claims.rise_identity_uid);
                match state.user_logins.check_token(&claims.sub, uids).await {
                    Ok(TokenStanding::Active(principal)) => {
                        if let (Some(principal), Some((_, identity_uid))) = (principal, uids) {
                            req.extensions_mut().insert(principal);
                            req.extensions_mut().insert(SessionDetails {
                                identity_uid,
                                name: claims.name.clone(),
                                issued_at: claims.iat,
                                client: claims.rise_client,
                            });
                        }
                    }
                    Ok(TokenStanding::Rejected(rejection)) => {
                        tracing::warn!(
                            sub = %claims.sub,
                            rise_uid = ?claims.rise_uid,
                            "Auth middleware: session rejected: {rejection}"
                        );
                        return Err((StatusCode::UNAUTHORIZED, "Invalid token".to_string()));
                    }
                    Err(error) => {
                        tracing::error!(
                            sub = %claims.sub,
                            "Auth middleware: failed to re-resolve the session's User: {error:?}"
                        );
                        return Err((
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Database error".to_string(),
                        ));
                    }
                }

                // A CLI session an MCP connector approved lasts only while its
                // grant is live (ADR-0007 §7): revoking the connector ends it.
                if let Some(grant_id) = claims.rise_grant {
                    match state.connector.grants.get(&state, grant_id).await {
                        Ok(Some(live)) if Some(live.principal.uid) == claims.rise_uid => {}
                        Ok(_) => {
                            tracing::warn!(
                                sub = %claims.sub,
                                grant = %grant_id,
                                "Auth middleware: session's connector grant is gone"
                            );
                            return Err((StatusCode::UNAUTHORIZED, "Invalid token".to_string()));
                        }
                        Err(error) => {
                            tracing::error!(
                                grant = %grant_id,
                                "Auth middleware: failed to load the session's connector grant: {error:?}"
                            );
                            return Err((
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "Database error".to_string(),
                            ));
                        }
                    }
                }

                // A scoped session (ADR-0006) carries its ceiling; one that
                // doesn't parse is an invalid credential, never full access.
                if let Some(details) = &claims.authorization_details {
                    let ceiling = SessionCeiling::parse(details).map_err(|e| {
                        tracing::warn!(
                            sub = %claims.sub,
                            "Auth middleware: session ceiling rejected: {e}"
                        );
                        (StatusCode::UNAUTHORIZED, "Invalid token".to_string())
                    })?;
                    req.extensions_mut()
                        .insert(SessionScope::new(ceiling, &state.default_organization_name));
                }

                let email = &claims.email;
                tracing::debug!("Rise session JWT validated for user");

                // CRITICAL: user creation and default-Organization membership must
                // happen in a single transaction so bootstrap's validation pass
                // never sees a user row without a membership.
                let user = users::find_or_create_with_default_organization(
                    &state.db_pool,
                    email,
                    state.default_organization_uid,
                )
                .await
                .map_err(|e| {
                    tracing::error!("Failed to find/create user: {:#}", e);
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Database error".to_string(),
                    )
                })?;

                tracing::debug!("User authenticated: {} ({})", user.email, user.id);
                req.extensions_mut().insert(user);
            }
            RiseToken::Access(claims) => {
                // Exchanged access token — `aud` must be the Rise public URL.
                if claims.aud != state.public_url {
                    tracing::warn!("Auth middleware: access token audience mismatch");
                    return Err((StatusCode::UNAUTHORIZED, "Invalid token".to_string()));
                }
                match access_principal_is_live(&state.db_pool, &claims).await {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(
                            sub = %claims.sub,
                            jti = %claims.jti,
                            "Auth middleware: access token's service account no longer exists"
                        );
                        return Err((StatusCode::UNAUTHORIZED, "Invalid token".to_string()));
                    }
                    Err(error) => {
                        tracing::error!(
                            sub = %claims.sub,
                            "Auth middleware: failed to check the access token's principal: {error:?}"
                        );
                        return Err((
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Database error".to_string(),
                        ));
                    }
                }
                tracing::debug!(
                    "Auth middleware: Rise access token accepted (principal={:?})",
                    claims.principal
                );
                req.extensions_mut().insert(claims);
            }
            RiseToken::Identity(claims) => {
                // Identity token — `aud` must be the Rise public URL, and the
                // `(sub, rise_uid)` pair must still name one live resource
                // (ADR-0001 §7). Every rejection is the same 401: which check
                // failed is a fact about a resource the caller may not read.
                let principal =
                    resolve_identity(state.resource_store.as_ref(), &claims, &state.public_url)
                        .await
                        .map_err(|rejection| {
                            tracing::warn!(
                                sub = %claims.sub,
                                rise_uid = %claims.rise_uid,
                                jti = %claims.jti,
                                "Auth middleware: identity token rejected: {rejection}"
                            );
                            (StatusCode::UNAUTHORIZED, "Invalid token".to_string())
                        })?;
                tracing::debug!(
                    subject = %principal.subject,
                    "Auth middleware: Rise identity token accepted"
                );
                req.extensions_mut().insert(principal);
            }
            RiseToken::Ingress(_) => {
                // RS256 ingress tokens are for deployed-app ingress auth only.
                tracing::warn!("Auth middleware: ingress token rejected on the API path");
                return Err((StatusCode::UNAUTHORIZED, "Invalid token".to_string()));
            }
            RiseToken::Connector(_) => {
                // Connector tokens are accepted only at the MCP endpoint
                // (ADR-0007 §6): a leaked one is not an API credential.
                tracing::warn!("Auth middleware: connector token rejected on the API path");
                return Err((StatusCode::UNAUTHORIZED, "Invalid token".to_string()));
            }
        }
    } else if !state.auth_settings.allow_raw_external_tokens {
        // Raw external tokens are disabled — callers must pre-exchange at
        // `POST /api/v1/auth/token` for a Rise access token.
        tracing::warn!(
            "Auth middleware: raw external token from issuer '{}' rejected (allow_raw_external_tokens=false)",
            issuer
        );
        return Err((
            StatusCode::UNAUTHORIZED,
            "Raw external tokens are not accepted; exchange your token at /api/v1/auth/token"
                .to_string(),
        ));
    } else {
        // External issuer — legacy path: JWKS validation only, resolved per
        // project later. The deprecation signal is emitted *after* validation
        // succeeds (see below) so the metric counts only accepted raw tokens
        // and is keyed on validated claims.
        tracing::debug!(
            "Auth middleware: external JWT from issuer '{}', performing JWKS validation",
            issuer
        );

        // Lightweight guard: skip JWKS fetch unless a live controller trust
        // policy or a known SA uses this issuer. The controller check is a
        // single indexed query; the SA check is only run when it doesn't
        // already answer yes.
        let is_controller_issuer =
            crate::server::auth::controller::controller_issuer_exists(&state.db_pool, &issuer)
                .await
                .map_err(|e| {
                    tracing::error!("Failed to check controller issuer existence: {:#}", e);
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Database error".to_string(),
                    )
                })?;
        if !is_controller_issuer {
            let sa_issuer_exists = service_accounts::issuer_exists(&state.db_pool, &issuer)
                .await
                .map_err(|e| {
                    tracing::error!("Failed to check issuer existence: {:#}", e);
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Database error".to_string(),
                    )
                })?;
            if !sa_issuer_exists {
                tracing::warn!(
                    "No service accounts or controller identities configured for issuer: {}",
                    issuer
                );
                return Err((
                    StatusCode::UNAUTHORIZED,
                    "No service accounts or controller identities configured for this issuer"
                        .to_string(),
                ));
            }
        }

        // Validate signature + expiry via JWKS (no custom claim validation)
        let claims = rise_backend_auth::verify_external_jwt(&token, &issuer, &*state.jwt_validator)
            .await
            .map_err(|e| {
                tracing::warn!(
                    "Auth middleware: external JWT JWKS validation failed for issuer '{}': {:#}",
                    issuer,
                    e
                );
                (StatusCode::UNAUTHORIZED, format!("Invalid token: {}", e))
            })?
            .claims()
            .clone();

        tracing::debug!(
            "Auth middleware: external JWT JWKS-validated for issuer '{}'",
            issuer
        );

        // Now that the raw token is accepted, emit one metric-shaped
        // deprecation event per request so operators can aggregate it in their
        // log pipeline (count, group by issuer/sub) to see which workload
        // identities still need to migrate to the token-exchange flow. Read
        // from the *validated* claims; only the `sub`/`aud` identifier claims
        // are logged, not the full payload.
        let sub = claims
            .get("sub")
            .and_then(|v| v.as_str())
            .unwrap_or("<none>");
        // `aud` may be a string or an array; render a bare string for the
        // common single-audience case and compact JSON otherwise, so the field
        // stays parseable.
        let aud = claims
            .get("aud")
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_else(|| "<none>".to_string());
        tracing::warn!(
            target: "rise::deprecation",
            metric = "raw_external_token",
            issuer = %issuer,
            sub = %sub,
            aud = %aud,
            "deprecated: accepting raw external token (not pre-exchanged); migrate to \
             POST /api/v1/auth/token. auth.allow_raw_external_tokens defaults to false \
             starting in 0.25.0"
        );

        // Store the verified token for route-specific controller extraction or
        // project-scoped service-account claim validation.
        req.extensions_mut().insert(VerifiedExternalToken {
            issuer: issuer.clone(),
            claims,
        });
    }

    Ok(next.run(req).await)
}

/// Whether the principal an exchanged access token names still stands as the
/// token describes it.
///
/// A service-account token is checked against its account on every request
/// (one primary-key read): deleting the account, or changing its environment
/// restriction, ends the tokens minted for it at once rather than at expiry.
/// Controller principals are re-resolved where they are used (ADR-0001 §7).
async fn access_principal_is_live(
    pool: &sqlx::PgPool,
    claims: &AccessClaims,
) -> anyhow::Result<bool> {
    match &claims.principal {
        PrincipalClaims::ServiceAccount {
            service_account_id,
            synthetic_user_id,
            project_id,
            allowed_environment_ids,
            ..
        } => {
            let Some(sa) = service_accounts::get_by_id(pool, *service_account_id).await? else {
                return Ok(false);
            };
            let environment_set = |ids: Option<&[uuid::Uuid]>| {
                ids.map(|ids| {
                    ids.iter()
                        .copied()
                        .collect::<std::collections::BTreeSet<_>>()
                })
            };
            Ok(sa.deleted_at.is_none()
                && sa.project_id == *project_id
                && sa.user_id == *synthetic_user_id
                && environment_set(sa.allowed_environment_ids.as_deref())
                    == environment_set(allowed_environment_ids.as_deref()))
        }
        PrincipalClaims::Controller { .. } | PrincipalClaims::User { .. } => Ok(true),
    }
}

/// Optional authentication middleware - allows unauthenticated requests but injects User if token is present
#[allow(dead_code)]
pub async fn optional_auth_middleware(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut req: Request,
    next: Next,
) -> Response {
    // Try to extract token from cookie first, then Authorization header
    let token = extract_rise_jwt_from_cookie(&headers).or_else(|| extract_bearer_token(&headers));

    if let Some(token) = token {
        // Peek at issuer
        if decode_header(&token).is_ok() {
            let parts: Vec<&str> = token.split('.').collect();
            if parts.len() == 3 {
                if let Ok(decoded) = general_purpose::URL_SAFE_NO_PAD.decode(parts[1]) {
                    if let Ok(claims) = serde_json::from_slice::<MinimalClaims>(&decoded) {
                        // Only accept Rise-issued JWTs for optional auth
                        if is_rise_issued_jwt(&claims.iss, &state.public_url) {
                            // Try to validate Rise user JWT (HS256 + correct audience)
                            if let Ok(rise_claims) =
                                state.jwt_signer.verify_user_jwt(&token, &state.public_url)
                            {
                                // A token whose User or identity no longer
                                // resolves is no authentication at all; nor,
                                // for this best-effort layer, is one the store
                                // could not check.
                                let uids = rise_claims.rise_uid.zip(rise_claims.rise_identity_uid);
                                match state.user_logins.check_token(&rise_claims.sub, uids).await {
                                    Ok(TokenStanding::Active(principal)) => {
                                        if let Some(principal) = principal {
                                            req.extensions_mut().insert(principal);
                                        }
                                    }
                                    Ok(TokenStanding::Rejected(_)) => return next.run(req).await,
                                    Err(error) => {
                                        tracing::error!(
                                            "Optional auth: failed to re-resolve the session's User: {error:?}"
                                        );
                                        return next.run(req).await;
                                    }
                                }
                                let email = &rise_claims.email;
                                // Mirror the strict auth path: never create a user
                                // row without the matching default-Org membership.
                                if let Ok(user) = users::find_or_create_with_default_organization(
                                    &state.db_pool,
                                    email,
                                    state.default_organization_uid,
                                )
                                .await
                                {
                                    req.extensions_mut().insert(user);
                                }
                            }
                        }
                        // Note: Service account tokens are not supported in optional auth
                    }
                }
            }
        }
    }

    // Continue regardless of authentication status
    next.run(req).await
}

/// `error_code` of the 403 a user without platform access receives.
pub const PLATFORM_ACCESS_DENIED: &str = "platform_access_denied";

/// Whether `user` passes the platform-access gate.
///
/// Shared by [`platform_access_middleware`] and the session-cookie routes that
/// authenticate outside the API middleware stack.
pub async fn user_has_platform_access(state: &AppState, user: &User) -> bool {
    use crate::server::auth::platform_access::{ConfigBasedAccessChecker, PlatformAccessChecker};

    // Resolve the user's IdP groups. Only needed when some group list is
    // configured, so an install that grants access by email alone never pays
    // for the query.
    let needs_groups = !state
        .auth_settings
        .platform_access
        .allowed_idp_groups
        .is_empty()
        || !state.admin_idp_groups.is_empty()
        || !state.operator_idp_groups.is_empty();
    let groups = if needs_groups {
        crate::server::auth::roles::resolve_idp_groups(&state.db_pool, user.id).await
    } else {
        Vec::new()
    };

    let checker = ConfigBasedAccessChecker {
        config: &state.auth_settings.platform_access,
        admin_users: &state.admin_users,
        admin_idp_groups: &state.admin_idp_groups,
        operator_users: &state.operator_users,
        operator_idp_groups: &state.operator_idp_groups,
    };
    checker.has_platform_access(user, &groups)
}

/// Platform access middleware - blocks non-platform users from API endpoints
///
/// Applied AFTER auth_middleware (which validates JWT and injects User or VerifiedExternalToken).
/// Only applies to protected API routes - does NOT apply to ingress auth endpoint.
pub async fn platform_access_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, (StatusCode, String)> {
    // Service accounts (legacy external tokens) bypass platform access checks.
    // Their access is validated per-project in phase 2.
    if req.extensions().get::<VerifiedExternalToken>().is_some() {
        tracing::debug!("Skipping platform access check for external token (service account)");
        return Ok(next.run(req).await);
    }

    // Exchanged access tokens: service-account and controller principals carry
    // their own authorization (project binding / controller identity), so they
    // bypass the email/group allowlist exactly as a legacy external token does.
    // A (reserved) user access token is gated like any other user.
    if let Some(claims) = req.extensions().get::<AccessClaims>() {
        match &claims.principal {
            PrincipalClaims::ServiceAccount { .. } | PrincipalClaims::Controller { .. } => {
                tracing::debug!("Skipping platform access check for access token (SA/controller)");
                return Ok(next.run(req).await);
            }
            PrincipalClaims::User { .. } => {
                // Reserved — not minted in Phase 1. Fall through to user gating
                // would require a `User` extension, which an access token does
                // not provide, so reject explicitly rather than 500.
                tracing::warn!("User access token presented; not supported in this phase");
                return Err((
                    StatusCode::UNAUTHORIZED,
                    "User access tokens are not supported".to_string(),
                ));
            }
        }
    }

    // Resource principals carry no platform-access notion: what they reach is
    // exactly what stored policy grants them (ADR-0001 §4), and the generic
    // resource API is the only surface that accepts them.
    if req.extensions().get::<ResourcePrincipal>().is_some() {
        tracing::debug!("Skipping platform access check for identity token (resource principal)");
        return Ok(next.run(req).await);
    }

    // Extract user from extensions (injected by auth_middleware for Rise JWTs)
    let user = req.extensions().get::<User>().ok_or_else(|| {
        tracing::error!("platform_access_middleware called without user in extensions");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Authentication error".to_string(),
        )
    })?;

    if !user_has_platform_access(&state, user).await {
        tracing::warn!(
            user_id = %user.id,
            user_email = %user.email,
            path = %req.uri().path(),
            "Platform access denied for non-platform user"
        );
        // A JSON body with a stable code, so clients can tell "no platform
        // access at all" apart from an ordinary permission error on one
        // resource (both are 403).
        return Ok(ServerError::forbidden(
            "You do not have access to Rise platform features. \
             Your account is configured for application access only. \
             Please contact your administrator if you need platform access.",
        )
        .with_error_code(PLATFORM_ACCESS_DENIED)
        .expected()
        .into_response());
    }

    Ok(next.run(req).await)
}

/// Whether a request may reach its handler without a credential.
///
/// Exactly one shape qualifies: a `POST` to a path ending in `/token` that
/// carries neither a bearer nor a session cookie. That is a workload token
/// exchange, whose credential is the external assertion in the body (ADR-0001
/// §7): the `/token` subresource authenticates it against the target's trust
/// policies itself. The predicate is purely syntactic — it does not know
/// whether the path really is a registered token route — so a request it lets
/// through that turns out to be anything else is refused by the handler, which
/// requires a principal for every other operation.
pub fn is_unauthenticated_token_exchange(req: &Request) -> bool {
    req.method() == Method::POST
        && req.uri().path().trim_end_matches('/').ends_with("/token")
        && extract_bearer_token(req.headers()).is_none()
        && extract_rise_jwt_from_cookie(req.headers()).is_none()
}

/// [`auth_middleware`] for the generic resource API: identical, except that an
/// unauthenticated workload token exchange passes through to its handler.
pub async fn resource_auth_middleware(
    state: State<AppState>,
    headers: HeaderMap,
    req: Request,
    next: Next,
) -> Result<Response, (StatusCode, String)> {
    if is_unauthenticated_token_exchange(&req) {
        return Ok(next.run(req).await);
    }
    auth_middleware(state, headers, req, next).await
}

/// [`platform_access_middleware`] for the generic resource API, with the same
/// pass-through as [`resource_auth_middleware`].
pub async fn resource_platform_access_middleware(
    state: State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, (StatusCode, String)> {
    if is_unauthenticated_token_exchange(&req) {
        return Ok(next.run(req).await);
    }
    platform_access_middleware(state, req, next).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn request(method: Method, path: &str, authorization: Option<&str>) -> Request {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(value) = authorization {
            builder = builder.header("Authorization", value);
        }
        builder.body(axum::body::Body::empty()).unwrap()
    }

    #[test]
    fn unauthenticated_token_exchange_is_a_credential_less_post_to_token() {
        let path = "/resources/rise.dev/v1alpha1/serviceaccounts/acme/ci/token";
        assert!(is_unauthenticated_token_exchange(&request(
            Method::POST,
            path,
            None
        )));
        assert!(is_unauthenticated_token_exchange(&request(
            Method::POST,
            &format!("{path}/"),
            None
        )));
        // A credential means the ordinary middleware decides.
        assert!(!is_unauthenticated_token_exchange(&request(
            Method::POST,
            path,
            Some("Bearer x")
        )));
        let mut with_cookie = request(Method::POST, path, None);
        with_cookie
            .headers_mut()
            .insert("Cookie", HeaderValue::from_static("rise_jwt=abc"));
        assert!(!is_unauthenticated_token_exchange(&with_cookie));
        // Other methods and other paths never pass through.
        assert!(!is_unauthenticated_token_exchange(&request(
            Method::GET,
            path,
            None
        )));
        assert!(!is_unauthenticated_token_exchange(&request(
            Method::PUT,
            path,
            None
        )));
        assert!(!is_unauthenticated_token_exchange(&request(
            Method::POST,
            "/resources/rise.dev/v1alpha1/serviceaccounts/acme/ci/status",
            None
        )));
        assert!(!is_unauthenticated_token_exchange(&request(
            Method::POST,
            "/resources/rise.dev/v1alpha1/serviceaccounts/acme",
            None
        )));
    }

    #[sqlx::test]
    async fn access_token_for_a_deleted_service_account_is_not_live(
        pool: sqlx::PgPool,
    ) -> anyhow::Result<()> {
        use crate::db::{models::ProjectStatus, projects};
        use std::collections::HashMap;

        let owner = users::create(&pool, "owner@example.com").await?;
        let project = projects::create(
            &pool,
            "sa-project",
            ProjectStatus::Stopped,
            "public".to_string(),
            Some(owner.id),
            None,
            None,
        )
        .await?;
        let sa =
            service_accounts::create(&pool, project.id, "https://ci.example.com", &HashMap::new())
                .await?;
        let claims = AccessClaims {
            iss: "https://rise.example.com".into(),
            aud: "https://rise.example.com".into(),
            sub: format!("rise:sa:{}", sa.id),
            iat: 0,
            exp: u64::MAX,
            jti: "jti".into(),
            principal: PrincipalClaims::ServiceAccount {
                service_account_id: sa.id,
                synthetic_user_id: sa.user_id,
                project_id: project.id,
                project_name: project.name.clone(),
                allowed_environment_ids: None,
                scopes: vec![],
            },
        };

        assert!(access_principal_is_live(&pool, &claims).await?);

        // A token naming another binding than the account's is not its token.
        let mut other_project = claims.clone();
        if let PrincipalClaims::ServiceAccount { project_id, .. } = &mut other_project.principal {
            *project_id = uuid::Uuid::new_v4();
        }
        assert!(!access_principal_is_live(&pool, &other_project).await?);

        // Restricting the account's environments ends tokens minted without
        // that restriction.
        let environment = uuid::Uuid::new_v4();
        service_accounts::update(&pool, sa.id, None, None, Some(Some(&[environment]))).await?;
        assert!(!access_principal_is_live(&pool, &claims).await?);
        let mut restricted = claims.clone();
        if let PrincipalClaims::ServiceAccount {
            allowed_environment_ids,
            ..
        } = &mut restricted.principal
        {
            *allowed_environment_ids = Some(vec![environment]);
        }
        assert!(access_principal_is_live(&pool, &restricted).await?);

        service_accounts::soft_delete(&pool, sa.id).await?;
        assert!(!access_principal_is_live(&pool, &restricted).await?);
        Ok(())
    }

    #[test]
    fn test_extract_bearer_token_valid() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "Authorization",
            HeaderValue::from_static("Bearer my-token-here"),
        );

        let token = extract_bearer_token(&headers);
        assert_eq!(token, Some("my-token-here".to_string()));
    }

    #[test]
    fn test_extract_bearer_token_missing_header() {
        let headers = HeaderMap::new();
        let result = extract_bearer_token(&headers);
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_bearer_token_invalid_format() {
        let mut headers = HeaderMap::new();
        headers.insert("Authorization", HeaderValue::from_static("Basic user:pass"));

        let result = extract_bearer_token(&headers);
        assert_eq!(result, None);
    }
}
