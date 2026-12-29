//! Authentication at `/mcp` (ADR-0007 §6).
//!
//! Only a connector access token is accepted here, and a connector token is
//! accepted nowhere else. The token names its grant; the grant, not the
//! token, carries the ceiling, so each request loads it (cached per replica
//! for a few seconds) and refuses a revoked or expired grant, or one whose
//! User or identity is no longer live.

use crate::db::{self, connector_grants::ConnectorGrant};
use crate::server::auth::user_identity::{SessionRejection, UserPrincipal};
use crate::server::connector::oauth::grants::is_expired;
use crate::server::connector::{resource_metadata_url, resource_url};
use crate::server::state::AppState;
use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use moka::future::Cache;
use rise_backend_auth::RiseToken;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// How long a replica trusts a grant it loaded: the most a revocation waits
/// to take effect on another replica.
const GRANT_CACHE_TTL: Duration = Duration::from_secs(5);

/// A grant that is live right now, with the User it acts for.
#[derive(Debug)]
pub struct LiveGrant {
    pub grant: ConnectorGrant,
    pub principal: UserPrincipal,
    pub user: db::User,
}

/// The connector principal of an `/mcp` request.
#[derive(Debug, Clone)]
pub struct ConnectorPrincipal(pub Arc<LiveGrant>);

/// Live grants by id; `None` caches a grant that is gone or no longer live.
pub struct GrantCache {
    grants: Cache<Uuid, Option<Arc<LiveGrant>>>,
}

impl Default for GrantCache {
    fn default() -> Self {
        Self {
            grants: Cache::builder()
                .max_capacity(10_000)
                .time_to_live(GRANT_CACHE_TTL)
                .build(),
        }
    }
}

impl GrantCache {
    /// Forget a grant at once, so this replica refuses it on the next request.
    pub async fn invalidate(&self, grant_id: Uuid) {
        self.grants.invalidate(&grant_id).await;
    }

    /// The live grant `grant_id`, if any.
    pub async fn get(
        &self,
        state: &AppState,
        grant_id: Uuid,
    ) -> Result<Option<Arc<LiveGrant>>, anyhow::Error> {
        if let Some(cached) = self.grants.get(&grant_id).await {
            return Ok(cached);
        }
        let live = load_live_grant(state, grant_id).await?.map(Arc::new);
        self.grants.insert(grant_id, live.clone()).await;
        Ok(live)
    }
}

async fn load_live_grant(
    state: &AppState,
    grant_id: Uuid,
) -> Result<Option<LiveGrant>, anyhow::Error> {
    let Some(grant) = db::connector_grants::find(&state.db_pool, grant_id).await? else {
        return Ok(None);
    };
    if is_expired(&grant, &state.mcp_settings) {
        return Ok(None);
    }
    let principal = match state
        .user_logins
        .resolve_session(&grant.subject, grant.rise_uid, grant.identity_uid)
        .await
    {
        Ok(principal) => principal,
        Err(SessionRejection::Store(e)) => return Err(anyhow::anyhow!("{e:?}")),
        Err(rejection) => {
            tracing::warn!(grant = %grant.id, "Connector grant no longer live: {rejection}");
            return Ok(None);
        }
    };
    let Some(user) = db::users::find_by_id(&state.db_pool, grant.user_id).await? else {
        return Ok(None);
    };
    Ok(Some(LiveGrant {
        grant,
        principal,
        user,
    }))
}

/// A 401 pointing the client at the authorization server (RFC 9728 §5.1).
fn unauthorized(state: &AppState, invalid_token: bool) -> Response {
    let mut challenge = format!(
        "Bearer resource_metadata=\"{}\"",
        resource_metadata_url(&state.public_url)
    );
    if invalid_token {
        challenge.push_str(", error=\"invalid_token\"");
    }
    let mut response = (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    if let Ok(value) = HeaderValue::from_str(&challenge) {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
    response
}

/// Authenticate an `/mcp` request and attach its [`ConnectorPrincipal`].
pub async fn connector_auth_middleware(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let Some(token) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .strip_prefix("Bearer ")
                .or_else(|| value.strip_prefix("bearer "))
        })
        .map(str::trim)
    else {
        return unauthorized(&state, false);
    };
    let claims = match state.jwt_signer.verify_rise_jwt(token) {
        Ok(RiseToken::Connector(claims)) if claims.aud == resource_url(&state.public_url) => claims,
        Ok(_) => {
            tracing::debug!("Refused a non-connector token at /mcp");
            return unauthorized(&state, true);
        }
        Err(e) => {
            tracing::debug!("Refused an invalid token at /mcp: {e:#}");
            return unauthorized(&state, true);
        }
    };
    let live = match state.connector.grants.get(&state, claims.rise_grant).await {
        Ok(Some(live)) => live,
        Ok(None) => return unauthorized(&state, true),
        Err(e) => {
            tracing::error!(grant = %claims.rise_grant, "Failed to load a connector grant: {e:?}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response();
        }
    };
    // The token must be the grant's own: same User, identity and client.
    if live.grant.rise_uid != claims.rise_uid
        || live.grant.identity_uid != claims.rise_identity_uid
        || live.grant.client_id != claims.client_id
        || live.grant.subject != claims.sub
    {
        tracing::warn!(grant = %claims.rise_grant, "Connector token does not match its grant");
        return unauthorized(&state, true);
    }
    req.extensions_mut().insert(ConnectorPrincipal(live));
    next.run(req).await
}
