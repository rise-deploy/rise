//! The signed-in user's connector grants: the Connected apps list and
//! revocation (ADR-0007 §4).

use super::consent::ClientView;
use crate::db::connector_grants::{self, ConnectorGrant};
use crate::server::auth::context::AuthContext;
use crate::server::error::{ServerError, ServerErrorExt};
use crate::server::settings::McpSettings;
use crate::server::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Utc};
use rise_backend_auth::session_scope::{AccessRequest, SessionCeiling};
use serde::Serialize;
use uuid::Uuid;

/// When `grant` ends if its client stops refreshing: the earlier of its
/// absolute expiry and its idle expiry.
pub fn expires_at(grant: &ConnectorGrant, settings: &McpSettings) -> DateTime<Utc> {
    let idle = grant.last_used_at + settings.grant_idle_expiry();
    idle.min(grant.absolute_expires_at)
}

/// Whether `grant` has ended.
pub fn is_expired(grant: &ConnectorGrant, settings: &McpSettings) -> bool {
    expires_at(grant, settings) <= Utc::now()
}

/// A grant's ceiling; `None` is full access.
pub fn ceiling_of(grant: &ConnectorGrant) -> anyhow::Result<Option<SessionCeiling>> {
    let Some(details) = &grant.authorization_details else {
        return Ok(None);
    };
    let details: Vec<serde_json::Value> = serde_json::from_value(details.clone())?;
    if details.is_empty() {
        return Ok(Some(SessionCeiling::nothing()));
    }
    Ok(Some(
        SessionCeiling::parse(&details).map_err(|e| anyhow::anyhow!("{e}"))?,
    ))
}

/// A grant's ceiling as the access request it stands for.
pub fn access_of(grant: &ConnectorGrant) -> Result<AccessRequest, ServerError> {
    let ceiling =
        ceiling_of(grant).internal_err("A connector grant carries an unreadable ceiling")?;
    Ok(ceiling.map_or(AccessRequest::Full, |ceiling| ceiling.to_access()))
}

#[derive(Debug, Serialize)]
pub struct GrantView {
    pub id: Uuid,
    pub client: ClientView,
    pub access: AccessRequest,
    pub create_projects: Option<String>,
    pub cli_login: Option<String>,
    /// What it may do without a confirmation each time.
    pub unattended: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// `GET /api/v1/connector/grants`
pub async fn list(
    State(state): State<AppState>,
    auth: AuthContext,
) -> Result<Json<Vec<GrantView>>, ServerError> {
    let user = auth.user()?;
    let grants = connector_grants::list_for_user(&state.db_pool, user.id)
        .await
        .internal_err("Failed to list connected apps")?;
    grants
        .into_iter()
        .filter(|grant| !is_expired(grant, &state.mcp_settings))
        .map(|grant| {
            Ok(GrantView {
                id: grant.id,
                access: access_of(&grant)?,
                expires_at: expires_at(&grant, &state.mcp_settings),
                client: ClientView::from(&grant),
                create_projects: grant.create_projects,
                cli_login: grant.cli_login,
                unattended: grant.unattended,
                created_at: grant.created_at,
                last_used_at: grant.last_used_at,
            })
        })
        .collect::<Result<_, _>>()
        .map(Json)
}

/// `DELETE /api/v1/connector/grants/{id}`
pub async fn revoke(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ServerError> {
    let user = auth.user()?;
    let deleted = connector_grants::delete_for_user(&state.db_pool, id, user.id)
        .await
        .internal_err("Failed to revoke the connected app")?;
    if !deleted {
        return Err(ServerError::not_found("Unknown connected app"));
    }
    state.connector.grants.invalidate(id).await;
    tracing::info!(user = %user.email, grant = %id, "Connector grant revoked");
    Ok(StatusCode::NO_CONTENT)
}
