//! The consent page's API (ADR-0007 §4): describe a pending authorization
//! request, then approve or deny it.
//!
//! Approving takes a fresh browser session, as device-login approval does.
//! The approval records what the grant will be and issues a single-use code;
//! the grant itself is created when the client redeems the code, so an
//! approval the client never completes leaves nothing behind.

use super::{hash_secret, random_secret, redirect_with};
use crate::db::connector_authorizations::{self, AuthorizationRequest};
use crate::db::connector_grants::ConnectorGrant;
use crate::server::auth::context::{AuthContext, SessionDetails};
use crate::server::auth::device::approving_session;
use crate::server::auth::session_scope::compile_grant;
use crate::server::connector::confirm::{check_unattended, Unattended};
use crate::server::error::{ServerError, ServerErrorExt};
use crate::server::state::AppState;
use axum::extract::{Path, State};
use axum::{Extension, Json};
use chrono::{DateTime, Utc};
use rise_backend_auth::session_scope::{AccessRequest, Permission, Preset};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// How long a client has to redeem its authorization code.
const CODE_TTL: chrono::Duration = chrono::Duration::seconds(60);

/// The grant an approval stands for, created when the code is redeemed.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ApprovedGrant {
    /// Canonical `user:<name>` subject.
    pub subject: String,
    pub rise_uid: Uuid,
    pub identity_uid: Uuid,
    /// The ceiling (ADR-0006 `authorization_details`); `None` is full access.
    pub authorization_details: Option<Vec<serde_json::Value>>,
    pub create_projects: Option<String>,
    pub cli_login: Option<CliLoginCeiling>,
    #[serde(default)]
    pub unattended: Vec<Unattended>,
}

/// The most a CLI login a connector approves may hold: everything, or a preset
/// on the grant's projects. Stored and sent as `full` or the preset's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum CliLoginCeiling {
    Full,
    Preset(Preset),
}

impl TryFrom<String> for CliLoginCeiling {
    type Error = String;

    fn try_from(name: String) -> Result<Self, String> {
        match name.as_str() {
            "full" => Ok(Self::Full),
            name => Preset::from_name(name).map(Self::Preset).ok_or_else(|| {
                format!("Unknown CLI login ceiling '{name}': use `full` or a preset name")
            }),
        }
    }
}

impl From<CliLoginCeiling> for String {
    fn from(ceiling: CliLoginCeiling) -> Self {
        ceiling.to_string()
    }
}

impl std::fmt::Display for CliLoginCeiling {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Full => "full",
            Self::Preset(preset) => preset.name(),
        })
    }
}

/// A client as the consent page and the Connected apps list show it.
#[derive(Debug, Serialize)]
pub struct ClientView {
    pub client_id: String,
    pub name: String,
    /// The host vouches for the client (a metadata document it serves). When
    /// false, the name is the client's own claim and `host` is where it
    /// redirects.
    pub verified: bool,
    pub host: String,
}

impl From<&ConnectorGrant> for ClientView {
    fn from(grant: &ConnectorGrant) -> Self {
        Self {
            client_id: grant.client_id.clone(),
            name: grant.client_name.clone(),
            verified: grant.client_verified,
            host: grant.client_host.clone(),
        }
    }
}

/// Whether the caller's session may approve for a connector: a recent browser
/// session of a user (see [`approving_session`]).
pub(crate) fn may_approve(auth: &AuthContext, details: Option<&SessionDetails>) -> bool {
    auth.user_principal().is_some() && approving_session(details).is_some()
}

#[derive(Debug, Serialize)]
pub struct ConsentRequestView {
    pub id: Uuid,
    pub client: ClientView,
    /// Where the browser returns after the decision.
    pub redirect_uri: String,
    /// What the client proposes; the page starts from it and the user
    /// decides. An empty restricted request when it proposes nothing.
    pub requested_access: AccessRequest,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// The caller's session may not approve: it is too old. Sign in again.
    pub reauth_required: bool,
    /// How long the grant lasts, for the page to say.
    pub grant_idle_expiry_days: u32,
    pub grant_absolute_expiry_days: u32,
}

/// What the user decided to grant.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsentDecision {
    pub access: AccessRequest,
    /// The preset the connector gets on projects it creates; absent, it may
    /// not create projects.
    #[serde(default)]
    pub create_projects: Option<Preset>,
    /// The most a CLI login the connector approves may hold: `full` or a
    /// preset on the grant's projects; absent, it may not approve CLI logins.
    #[serde(default)]
    pub cli_login: Option<CliLoginCeiling>,
    /// What the connector may do without a confirmation each time.
    #[serde(default)]
    pub unattended: Vec<Unattended>,
}

#[derive(Debug, Serialize)]
pub struct DecisionResponse {
    /// Where to send the browser: back to the client.
    pub redirect_url: String,
}

fn require_enabled(state: &AppState) -> Result<(), ServerError> {
    if state.mcp_settings.enabled {
        Ok(())
    } else {
        Err(ServerError::not_found("The MCP connector is not enabled"))
    }
}

async fn find_pending(state: &AppState, id: Uuid) -> Result<AuthorizationRequest, ServerError> {
    connector_authorizations::find_pending(&state.db_pool, id)
        .await
        .internal_err("Failed to look up the connection request")?
        .ok_or_else(|| ServerError::not_found("Unknown or expired connection request"))
}

/// `GET /api/v1/connector/requests/{id}`
pub async fn lookup(
    State(state): State<AppState>,
    auth: AuthContext,
    details: Option<Extension<SessionDetails>>,
    Path(id): Path<Uuid>,
) -> Result<Json<ConsentRequestView>, ServerError> {
    // The caller first: a credential that names no User is refused before
    // anything about the connector is revealed.
    auth.user()?;
    require_enabled(&state)?;
    let details = details.as_ref().map(|Extension(details)| details);
    let request = find_pending(&state, id).await?;
    let requested_access = match request.requested_access {
        None => AccessRequest::Restricted { grants: Vec::new() },
        Some(value) => serde_json::from_value(value)
            .internal_err("Connection request carries an unreadable access request")?,
    };
    Ok(Json(ConsentRequestView {
        id: request.id,
        client: ClientView {
            client_id: request.client_id,
            name: request.client_name,
            verified: request.client_verified,
            host: request.client_host,
        },
        redirect_uri: request.redirect_uri,
        requested_access,
        created_at: request.created_at,
        expires_at: request.expires_at,
        reauth_required: !may_approve(&auth, details),
        grant_idle_expiry_days: state.mcp_settings.grant_idle_expiry_days,
        grant_absolute_expiry_days: state.mcp_settings.grant_absolute_expiry_days,
    }))
}

/// Refuse what a connector may never hold (ADR-0007 §8): `deploy`, which
/// could run code that prints the secrets the connector is meant never to
/// see. Full access is the user's own call: the connector still has no tool
/// that deploys.
fn validate_decision(decision: &ConsentDecision) -> Result<(), ServerError> {
    let cant_deploy = || {
        ServerError::bad_request(
            "A connector can't hold `deploy`. Use a CLI login to deploy; the connector can \
             approve one if you allow it",
        )
    };
    if let AccessRequest::Restricted { grants } = &decision.access {
        if grants
            .iter()
            .any(|grant| grant.permission_set().contains(&Permission::Deploy))
        {
            return Err(cant_deploy());
        }
        if grants.is_empty() && decision.create_projects.is_none() {
            return Err(ServerError::bad_request(
                "Grant access to at least one project, or allow creating projects",
            ));
        }
    }
    if let Some(preset) = decision.create_projects {
        if preset.permissions().contains(&Permission::Deploy) {
            return Err(cant_deploy());
        }
    }
    check_unattended(&decision.unattended, decision.cli_login)
}

/// `POST /api/v1/connector/requests/{id}/approve`
pub async fn approve(
    State(state): State<AppState>,
    auth: AuthContext,
    details: Option<Extension<SessionDetails>>,
    Path(id): Path<Uuid>,
    Json(decision): Json<ConsentDecision>,
) -> Result<Json<DecisionResponse>, ServerError> {
    let user = auth.user()?;
    require_enabled(&state)?;
    let details = details.as_ref().map(|Extension(details)| details);
    let (Some(principal), Some(details)) = (auth.user_principal(), approving_session(details))
    else {
        return Err(ServerError::unauthorized(
            "Sign in again to approve this connection",
        ));
    };
    let request = find_pending(&state, id).await?;
    validate_decision(&decision)?;

    let authorization_details = match &decision.access {
        // Only projects the connector creates: an empty ceiling that grows.
        AccessRequest::Restricted { grants } if grants.is_empty() => Some(Vec::new()),
        access => compile_grant(&state, user, access).await?,
    };
    let approved = serde_json::to_value(ApprovedGrant {
        subject: principal.subject().to_string(),
        rise_uid: principal.uid,
        identity_uid: details.identity_uid,
        authorization_details,
        create_projects: decision.create_projects.map(|p| p.name().to_string()),
        cli_login: decision.cli_login,
        unattended: decision.unattended,
    })
    .internal_err("Failed to record the approval")?;

    let code = random_secret();
    let approved = connector_authorizations::approve(
        &state.db_pool,
        request.id,
        user.id,
        &approved,
        &hash_secret(&code),
        Utc::now() + CODE_TTL,
    )
    .await
    .internal_err("Failed to approve the connection")?;
    if !approved {
        return Err(ServerError::not_found(
            "Unknown or expired connection request",
        ));
    }
    tracing::info!(
        user = %user.email,
        client_id = %request.client_id,
        "Connector authorization approved"
    );
    Ok(Json(DecisionResponse {
        redirect_url: redirect_with(
            &request.redirect_uri,
            &[
                ("code", Some(&code)),
                ("state", request.state.as_deref()),
                ("iss", Some(&state.public_url)),
            ],
        ),
    }))
}

/// `POST /api/v1/connector/requests/{id}/deny`
pub async fn deny(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(id): Path<Uuid>,
) -> Result<Json<DecisionResponse>, ServerError> {
    let user = auth.user()?;
    require_enabled(&state)?;
    let request = find_pending(&state, id).await?;
    let denied = connector_authorizations::deny(&state.db_pool, request.id)
        .await
        .internal_err("Failed to deny the connection")?;
    if !denied {
        return Err(ServerError::not_found(
            "Unknown or expired connection request",
        ));
    }
    tracing::info!(
        user = %user.email,
        client_id = %request.client_id,
        "Connector authorization denied"
    );
    Ok(Json(DecisionResponse {
        redirect_url: redirect_with(
            &request.redirect_uri,
            &[
                ("error", Some("access_denied")),
                ("error_description", Some("The user denied the request")),
                ("state", request.state.as_deref()),
                ("iss", Some(&state.public_url)),
            ],
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(value: serde_json::Value) -> ConsentDecision {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_connector_may_not_deploy() {
        for access in [
            serde_json::json!({"kind": "restricted", "grants": [{"project": "app", "preset": "deploy"}]}),
            serde_json::json!({"kind": "restricted", "grants": [{"project": "app", "preset": "admin"}]}),
            serde_json::json!({"kind": "restricted", "grants": [{"project": "app", "permissions": ["deploy"]}]}),
        ] {
            assert!(validate_decision(&decision(serde_json::json!({"access": access}))).is_err());
        }
        assert!(validate_decision(&decision(serde_json::json!({
            "access": {"kind": "restricted", "grants": [{"project": "app", "preset": "manage"}]},
            "create_projects": "develop",
        })))
        .is_err());
    }

    #[test]
    fn manage_and_operate_are_allowed() {
        assert!(validate_decision(&decision(serde_json::json!({
            "access": {"kind": "restricted", "grants": [
                {"project": "app", "preset": "manage"},
                {"project": "app", "environment": "staging", "permissions": ["operate"]},
            ]},
            "create_projects": "manage",
            "cli_login": "deploy",
        })))
        .is_ok());
        assert!(
            validate_decision(&decision(serde_json::json!({"access": {"kind": "full"}}))).is_ok()
        );
    }

    #[test]
    fn an_empty_grant_needs_project_creation() {
        let empty = serde_json::json!({"kind": "restricted", "grants": []});
        assert!(validate_decision(&decision(serde_json::json!({"access": empty}))).is_err());
        assert!(validate_decision(&decision(
            serde_json::json!({"access": empty, "create_projects": "manage"})
        ))
        .is_ok());
    }

    #[test]
    fn cli_login_ceilings_are_presets_or_full() {
        let full = serde_json::json!({"kind": "full"});
        assert!(validate_decision(&decision(
            serde_json::json!({"access": full, "cli_login": "full"})
        ))
        .is_ok());
        let root = serde_json::json!({"access": full, "cli_login": "root"});
        assert!(serde_json::from_value::<ConsentDecision>(root).is_err());
    }
}
