//! Connector actions the user confirms in the browser (ADR-0007 §7–§9).
//!
//! Some actions are too consequential, or need input the model must not
//! see, to run on the model's word: deleting a project or environment,
//! entering a secret value, trusting a CI identity to deploy (creating or
//! changing a service account), signing in a Rise CLI, and widening the
//! connector's own access. The tool records the
//! action and hands the agent a link; the user opens it in a browser signed
//! in to Rise as the grant's own user, sees what the action does, and
//! confirms or denies. Only then does Rise carry it out, through the typed
//! API as the connector, so the grant's ceiling still bounds it.
//!
//! The user may let a grant take some of these actions ([`Unattended`])
//! without asking each time (§7.1).

use std::collections::BTreeMap;

use crate::db::connector_confirmations::{self, Confirmation, ConfirmationStatus};
use crate::db::connector_grants::{self, ConnectorGrant};
use crate::server::auth::context::{AuthContext, SessionDetails};
use crate::server::auth::device::DeviceFlow;
use crate::server::auth::session_scope::compile_grant;
use crate::server::connector::auth::ConnectorPrincipal;
use crate::server::connector::dispatch::{
    compact, env_var_path, project_path, segment, Dispatcher,
};
use crate::server::connector::oauth::consent::{may_approve, CliLoginCeiling, ClientView};
use crate::server::connector::oauth::grants::access_of;
use crate::server::error::{ServerError, ServerErrorExt};
use crate::server::state::AppState;
use axum::extract::{Path, State};
use axum::http::{Method, StatusCode};
use axum::{Extension, Json};
use chrono::{DateTime, Utc};
use rise_backend_auth::session_scope::{AccessRequest, Grant, Permission};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

/// How long a confirmation link stays open.
const CONFIRMATION_TTL: chrono::Duration = chrono::Duration::minutes(15);

/// What a user may let a connector do without confirming each time. The other
/// actions always wait for them: entering a secret needs their input, a service
/// account outlives the connection, and a connector must not widen itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Unattended {
    /// Sign in a Rise CLI, and so deploy.
    CliLogin,
    /// Delete projects and environments.
    Delete,
}

impl Unattended {
    fn name(self) -> &'static str {
        match self {
            Self::CliLogin => "cli-login",
            Self::Delete => "delete",
        }
    }
}

/// The names a grant stores for `allowed`.
pub(crate) fn unattended_names(allowed: &[Unattended]) -> Vec<String> {
    allowed.iter().map(|u| u.name().to_string()).collect()
}

/// Whether CLI logins under `limit` may go unconfirmed. Not with full access,
/// nor where the CLI could create service accounts or delete the project: a
/// CLI session is no connector session, so nothing would ask for those.
fn may_sign_in_unattended(limit: CliLoginCeiling) -> bool {
    match limit {
        CliLoginCeiling::Full => false,
        CliLoginCeiling::Preset(preset) => {
            let permissions = preset.permissions();
            !permissions.contains(&Permission::ServiceAccounts)
                && !permissions.contains(&Permission::ProjectAdmin)
        }
    }
}

/// Refuse letting a connector sign in CLIs alone when it may not sign in any,
/// or with more than [`may_sign_in_unattended`] allows.
pub(crate) fn check_unattended(
    unattended: &[Unattended],
    cli_login: Option<CliLoginCeiling>,
) -> Result<(), ServerError> {
    if !unattended.contains(&Unattended::CliLogin) {
        return Ok(());
    }
    match cli_login {
        Some(limit) if may_sign_in_unattended(limit) => Ok(()),
        Some(limit) => Err(ServerError::bad_request(format!(
            "CLI sign-ins with a '{limit}' limit always need a confirmation: use `read`, \
             `deploy` or `develop` to sign in without asking"
        ))),
        None => Err(ServerError::bad_request(
            "Signing in CLIs without asking needs a CLI sign-in limit",
        )),
    }
}

/// What `grant` may do unattended once a `request_access` for `cli_login` and
/// `added` is confirmed. A limit too high for unattended sign-ins ends them for
/// good: lowering it later must not bring them back unannounced.
fn unattended_after(
    grant: &ConnectorGrant,
    cli_login: Option<&str>,
    added: &[Unattended],
) -> Vec<String> {
    let mut after = grant.unattended.clone();
    after.extend(unattended_names(added));
    after.sort();
    after.dedup();
    if cli_login.is_some_and(|limit| !limit_allows_unattended(limit)) {
        after.retain(|name| name != Unattended::CliLogin.name());
    }
    after
}

fn limit_allows_unattended(limit: &str) -> bool {
    CliLoginCeiling::try_from(limit.to_string()).is_ok_and(may_sign_in_unattended)
}

/// Whether the grant's user let it take `action` without confirming.
pub(crate) fn runs_unattended(grant: &ConnectorGrant, action: &Action) -> bool {
    let kind = match action {
        Action::CliLogin { .. }
            if grant
                .cli_login
                .as_deref()
                .is_some_and(limit_allows_unattended) =>
        {
            Unattended::CliLogin
        }
        Action::DeleteProject { .. } | Action::DeleteEnvironment { .. } => Unattended::Delete,
        _ => return false,
    };
    grant.unattended.iter().any(|name| name == kind.name())
}

/// Carry out an action [`runs_unattended`] allows.
pub(crate) async fn run_unattended(
    state: &AppState,
    principal: &ConnectorPrincipal,
    action: &Action,
) -> Result<String, String> {
    let live = &principal.0;
    let result = match action {
        Action::CliLogin { user_code } => async {
            let flow = DeviceFlow::new(state);
            let device = flow.lookup(None, None, user_code).await?;
            let access = cli_login_access(principal, device.requested_access)
                .map_err(ServerError::bad_request)?;
            let details = compile_grant(state, &live.user, &access).await?;
            flow.approve_unattended(live, user_code, details).await
        }
        .await
        .map(|()| "The CLI is signed in".to_string())
        .map_err(|e: ServerError| e.message),
        other => execute(state, principal, other, None).await,
    };
    tracing::info!(
        user = %live.user.email,
        grant = %live.grant.id,
        ?action,
        ok = result.is_ok(),
        "Connector action taken without confirmation"
    );
    result
}

/// An action awaiting the user's confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    /// Sign in the `rise login --device` showing `user_code`.
    CliLogin {
        user_code: String,
    },
    /// Set a secret variable to a value the user types on the confirmation
    /// page. The value goes from the browser to Rise, never to the agent.
    SecretInput {
        project: String,
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        environment: Option<String>,
    },
    DeleteProject {
        project: String,
    },
    DeleteEnvironment {
        project: String,
        environment: String,
    },
    /// Let tokens from `issuer_url` carrying `claims` deploy the project.
    CreateServiceAccount {
        project: String,
        issuer_url: String,
        claims: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_environments: Option<Vec<String>>,
    },
    /// Widen the connector's own grant: reach more projects, or sign in
    /// CLIs with more. `reason` is the agent's, shown as its claim.
    RequestAccess {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        grants: Vec<Grant>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cli_login: Option<String>,
        /// Actions to take without a confirmation from now on.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unattended: Vec<Unattended>,
        reason: String,
    },
    /// Change who a service account trusts; `None` keeps a field.
    UpdateServiceAccount {
        project: String,
        /// Email or ID.
        service_account: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        issuer_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claims: Option<BTreeMap<String, String>>,
        /// An empty list allows every environment.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_environments: Option<Vec<String>>,
    },
}

impl Action {
    /// One line for the user, shown by an MCP client that opens the
    /// confirmation page itself.
    pub fn summary(&self) -> String {
        match self {
            Action::CliLogin { user_code } => {
                format!("Confirm in Rise to sign in the Rise CLI showing the code {user_code}")
            }
            Action::SecretInput {
                project,
                key,
                environment,
            } => match environment {
                Some(environment) => {
                    format!("Enter the value of {key} for {project} ({environment}) in Rise")
                }
                None => format!("Enter the value of {key} for {project} in Rise"),
            },
            Action::DeleteProject { project } => {
                format!("Confirm in Rise to delete the project {project}")
            }
            Action::DeleteEnvironment {
                project,
                environment,
            } => format!("Confirm in Rise to delete the environment {environment} of {project}"),
            Action::CreateServiceAccount {
                project,
                issuer_url,
                ..
            } => format!(
                "Confirm in Rise to let CI tokens from {issuer_url} deploy the project {project}"
            ),
            Action::RequestAccess {
                grants,
                cli_login,
                unattended,
                ..
            } => {
                let mut asks: Vec<String> = grants
                    .iter()
                    .map(|grant| {
                        let what = grant
                            .permission_set()
                            .iter()
                            .map(|p| p.name())
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("{} ({what})", grant.target_label())
                    })
                    .collect();
                if let Some(limit) = cli_login {
                    asks.push(format!("CLI sign-ins up to {limit}"));
                }
                asks.extend(unattended.iter().map(|u| {
                    match u {
                        Unattended::CliLogin => "signing in the CLI without asking",
                        Unattended::Delete => "deleting without asking",
                    }
                    .to_string()
                }));
                format!(
                    "Confirm in Rise to give this app more access: {}",
                    asks.join("; ")
                )
            }
            Action::UpdateServiceAccount {
                project,
                service_account,
                ..
            } => format!(
                "Confirm in Rise to change who the service account {service_account} of {project} \
                 trusts"
            ),
        }
    }
}

/// The page where the user confirms `id`.
pub fn confirmation_url(public_url: &str, id: Uuid) -> String {
    format!("{}/connect/confirm/{id}", public_url.trim_end_matches('/'))
}

/// Record `action` for the grant's user to confirm; its id.
pub async fn create(state: &AppState, grant_id: Uuid, action: &Action) -> anyhow::Result<Uuid> {
    let payload = serde_json::to_value(action)?;
    connector_confirmations::create(
        &state.db_pool,
        grant_id,
        &payload,
        Utc::now() + CONFIRMATION_TTL,
    )
    .await
}

/// Where a confirmation stands, for the agent that asked for it.
#[derive(Debug, Serialize)]
pub struct StatusView {
    pub id: Uuid,
    pub status: ConfirmationStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

/// The status of confirmation `id` of grant `grant_id`.
pub async fn status(state: &AppState, grant_id: Uuid, id: Uuid) -> anyhow::Result<StatusView> {
    Ok(
        match connector_confirmations::find(&state.db_pool, id).await? {
            Some(c) if c.grant_id == grant_id => StatusView {
                id,
                status: c.status,
                outcome: c.outcome,
            },
            // Another grant's confirmation reads like a missing one.
            _ => StatusView {
                id,
                status: ConfirmationStatus::Expired,
                outcome: None,
            },
        },
    )
}

/// The action confirmation `id` asks for, if it is grant `grant_id`'s and
/// hasn't expired.
pub async fn action_for_grant(
    state: &AppState,
    grant_id: Uuid,
    id: Uuid,
) -> anyhow::Result<Option<Action>> {
    Ok(
        match connector_confirmations::find(&state.db_pool, id).await? {
            Some(c) if c.grant_id == grant_id => Some(serde_json::from_value(c.payload)?),
            _ => None,
        },
    )
}

/// Record that the user declined confirmation `id` in their MCP client.
/// False if it was no longer pending.
pub async fn decline(state: &AppState, id: Uuid) -> anyhow::Result<bool> {
    connector_confirmations::settle(&state.db_pool, id, ConfirmationStatus::Denied).await
}

/// The CLI login a connector would approve.
#[derive(Debug, Serialize)]
pub struct CliLoginView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<String>,
    pub requested_at: DateTime<Utc>,
    /// What the CLI session would hold, or what it asks for if it can't be approved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<AccessRequest>,
    /// Why it can't be approved as asked, if it can't.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ConfirmationView {
    pub id: Uuid,
    pub client: ClientView,
    pub action: Action,
    pub status: ConfirmationStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    pub expires_at: DateTime<Utc>,
    /// The session is too old to confirm: sign in again first.
    pub reauth_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli_login: Option<CliLoginView>,
    /// What the connector holds now, for a `request_access`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_access: Option<CurrentAccessView>,
}

/// A connector's access before a `request_access` widens it.
#[derive(Debug, Serialize)]
pub struct CurrentAccessView {
    pub access: AccessRequest,
    pub cli_login: Option<String>,
    pub unattended: Vec<String>,
    /// What it may do without asking once the user confirms, on everything it
    /// then reaches.
    pub unattended_after: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmRequest {
    /// The secret's value, for `secret_input`.
    #[serde(default)]
    pub value: Option<String>,
}

/// A confirmation of the caller's own grant, with the grant live.
async fn load(
    state: &AppState,
    user: &crate::db::User,
    id: Uuid,
) -> Result<(Confirmation, ConnectorPrincipal), ServerError> {
    if !state.mcp_settings.enabled {
        return Err(ServerError::not_found("The MCP connector is not enabled"));
    }
    let not_found = || ServerError::not_found("Unknown or expired confirmation");
    let confirmation = connector_confirmations::find(&state.db_pool, id)
        .await
        .internal_err("Failed to look up the confirmation")?
        .ok_or_else(not_found)?;
    let live = state
        .connector
        .grants
        .get(state, confirmation.grant_id)
        .await
        .internal_err("Failed to load the connected app")?
        .ok_or_else(not_found)?;
    // Only the user the connector acts for may confirm its actions.
    if live.grant.user_id != user.id {
        return Err(not_found());
    }
    Ok((confirmation, ConnectorPrincipal(live)))
}

fn action_of(confirmation: &Confirmation) -> Result<Action, ServerError> {
    serde_json::from_value(confirmation.payload.clone())
        .internal_err("A confirmation carries an unreadable action")
}

/// What a CLI login approved through `principal`'s grant may hold: the
/// device login's own request, within the grant's `cli_login` ceiling and,
/// for a restricted grant, its projects. Errors say why it can't be.
pub(crate) fn cli_login_access(
    principal: &ConnectorPrincipal,
    requested: AccessRequest,
) -> Result<AccessRequest, String> {
    let grant = &principal.0.grant;
    let ceiling = grant
        .cli_login
        .clone()
        .ok_or("This connection may not sign in CLIs")?;
    let ceiling = CliLoginCeiling::try_from(ceiling)?;
    let granted = access_of(grant).map_err(|e| e.message)?;
    let targets: Option<Vec<Grant>> = match granted {
        AccessRequest::Full => None,
        AccessRequest::Restricted { grants } => Some(grants),
    };
    let covers = |grant: &Grant| match &targets {
        None => true,
        Some(targets) => targets.iter().any(|t| {
            t.project == grant.project
                && (t.environment.is_none() || t.environment == grant.environment)
        }),
    };
    let preset = match ceiling {
        CliLoginCeiling::Full => None,
        CliLoginCeiling::Preset(preset) => Some(preset),
    };
    match requested {
        AccessRequest::Full => match (&targets, preset) {
            (None, None) => Ok(AccessRequest::Full),
            (Some(targets), Some(preset)) if !targets.is_empty() => Ok(AccessRequest::Restricted {
                grants: targets
                    .iter()
                    .map(|t| Grant {
                        project: t.project.clone(),
                        environment: t.environment.clone(),
                        preset: Some(preset),
                        permissions: Vec::new(),
                    })
                    .collect(),
            }),
            _ => Err(format!(
                "This connection may sign in CLIs with at most `{ceiling}` on specific projects: \
                 start the login with `rise login --device --scope <project>=<preset>`"
            )),
        },
        AccessRequest::Restricted { grants } => {
            for grant in &grants {
                if !covers(grant) {
                    return Err(format!(
                        "'{}' is outside what this connection may reach",
                        grant.project
                    ));
                }
                if let Some(preset) = preset {
                    let allowed = preset.permissions();
                    let beyond: Vec<&str> = grant
                        .permission_set()
                        .difference(&allowed)
                        .map(|p| p.name())
                        .collect();
                    if !beyond.is_empty() {
                        return Err(format!(
                            "It asks for {} on '{}', above this app's CLI limit ('{ceiling}')",
                            beyond.join(", "),
                            grant.target_label()
                        ));
                    }
                }
            }
            Ok(AccessRequest::Restricted { grants })
        }
    }
}

/// `GET /api/v1/connector/confirmations/{id}`
pub async fn lookup(
    State(state): State<AppState>,
    auth: AuthContext,
    details: Option<Extension<SessionDetails>>,
    Path(id): Path<Uuid>,
) -> Result<Json<ConfirmationView>, ServerError> {
    let user = auth.user()?;
    let details = details.as_ref().map(|Extension(d)| d);
    let (confirmation, principal) = load(&state, user, id).await?;
    let action = action_of(&confirmation)?;
    let cli_login = match &action {
        Action::CliLogin { user_code } => {
            let device = DeviceFlow::new(&state)
                .lookup(None, None, user_code)
                .await
                .ok();
            Some(match device {
                None => CliLoginView {
                    client_name: None,
                    client_ip: None,
                    requested_at: confirmation.created_at,
                    access: None,
                    problem: Some("This sign-in expired. Start it again".into()),
                },
                Some(device) => {
                    // What it would hold, or what it asks for when it can't be approved.
                    let (access, problem) =
                        match cli_login_access(&principal, device.requested_access.clone()) {
                            Ok(access) => (access, None),
                            Err(problem) => (device.requested_access, Some(problem)),
                        };
                    CliLoginView {
                        client_name: device.client_name,
                        client_ip: device.client_ip,
                        requested_at: device.created_at,
                        access: Some(access),
                        problem,
                    }
                }
            })
        }
        _ => None,
    };
    let grant = &principal.0.grant;
    let current_access = match &action {
        Action::RequestAccess {
            cli_login,
            unattended,
            ..
        } => Some(CurrentAccessView {
            unattended_after: unattended_after(grant, cli_login.as_deref(), unattended),
            access: access_of(grant)?,
            cli_login: grant.cli_login.clone(),
            unattended: grant.unattended.clone(),
        }),
        _ => None,
    };
    Ok(Json(ConfirmationView {
        id,
        client: ClientView::from(grant),
        action,
        status: confirmation.status,
        outcome: confirmation.outcome,
        expires_at: confirmation.expires_at,
        reauth_required: !may_approve(&auth, details),
        cli_login,
        current_access,
    }))
}

/// `POST /api/v1/connector/confirmations/{id}/confirm`
pub async fn confirm(
    State(state): State<AppState>,
    auth: AuthContext,
    details: Option<Extension<SessionDetails>>,
    Path(id): Path<Uuid>,
    body: Option<Json<ConfirmRequest>>,
) -> Result<Json<StatusView>, ServerError> {
    let user = auth.user()?;
    let details = details.as_ref().map(|Extension(d)| d);
    if !may_approve(&auth, details) {
        return Err(ServerError::unauthorized("Sign in again to confirm"));
    }
    let (confirmation, principal) = load(&state, user, id).await?;
    let action = action_of(&confirmation)?;
    let value = body.and_then(|Json(body)| body.value);
    match (&action, &value) {
        (Action::SecretInput { .. }, None) => {
            return Err(ServerError::bad_request("Enter the secret's value"));
        }
        (Action::SecretInput { .. }, Some(_)) => {}
        (_, Some(_)) => return Err(ServerError::bad_request("This action takes no value")),
        _ => {}
    }
    // A CLI login is checked before it is claimed, so a refusal leaves the
    // confirmation open for a corrected login.
    let cli_access = match &action {
        Action::CliLogin { user_code } => {
            let device = DeviceFlow::new(&state)
                .lookup(None, None, user_code)
                .await?;
            let access = cli_login_access(&principal, device.requested_access)
                .map_err(ServerError::bad_request)?;
            Some(compile_grant(&state, user, &access).await?)
        }
        _ => None,
    };
    // Claimed as `executing`: `confirmed` is recorded only once it is done.
    if !connector_confirmations::settle(&state.db_pool, id, ConfirmationStatus::Executing)
        .await
        .internal_err("Failed to record the confirmation")?
    {
        return Err(ServerError::new(
            StatusCode::CONFLICT,
            "This confirmation was already settled",
        ));
    }

    let result: Result<String, String> = match &action {
        Action::CliLogin { user_code } => DeviceFlow::new(&state)
            .approve_for_grant(
                user,
                auth.user_principal(),
                details,
                user_code,
                cli_access.flatten(),
                Some(principal.0.grant.id),
            )
            .await
            .map(|()| "The CLI is signed in".to_string())
            .map_err(|e| e.message),
        Action::RequestAccess {
            grants,
            cli_login,
            unattended,
            ..
        } => {
            let cli_login = cli_login.as_deref();
            widen(&state, user, &principal, grants, cli_login, unattended).await
        }
        other => execute(&state, &principal, other, value.as_deref()).await,
    };
    let (status, outcome) = match &result {
        Ok(message) => (ConfirmationStatus::Confirmed, message.as_str()),
        Err(message) => (ConfirmationStatus::Failed, message.as_str()),
    };
    connector_confirmations::record_outcome(&state.db_pool, id, status, outcome)
        .await
        .internal_err("Failed to record the outcome")?;
    tracing::info!(
        user = %user.email,
        grant = %principal.0.grant.id,
        kind = %confirmation.payload["kind"],
        ?status,
        "Connector action confirmed"
    );
    match result {
        Ok(_) => Ok(Json(StatusView {
            id,
            status,
            outcome: Some(outcome.into()),
        })),
        Err(message) => Err(ServerError::bad_request(message)),
    }
}

/// Check a `request_access` before it is recorded or carried out: it may
/// only ask for what a connector may hold, on projects `user` can reach.
pub(crate) async fn check_access_request(
    state: &AppState,
    user: &crate::db::User,
    principal: &ConnectorPrincipal,
    grants: &[Grant],
    cli_login: Option<&str>,
    unattended: &[Unattended],
) -> Result<(), ServerError> {
    if grants.is_empty() && cli_login.is_none() && unattended.is_empty() {
        return Err(ServerError::bad_request(
            "Ask for at least one project grant, a CLI sign-in limit or an unattended action",
        ));
    }
    if !grants.is_empty() {
        if principal.0.grant.authorization_details.is_none() {
            return Err(ServerError::bad_request(
                "This connection already reaches every project the user can",
            ));
        }
        for grant in grants {
            let set = grant.permission_set();
            if set.contains(&Permission::Deploy) || set.contains(&Permission::Secrets) {
                return Err(ServerError::bad_request(format!(
                    "A connector can't hold `deploy` or `secrets` (asked on '{}'). To deploy, \
                     ask for a CLI sign-in limit that deploys and sign in a CLI",
                    grant.target_label()
                )));
            }
        }
        compile_grant(
            state,
            user,
            &AccessRequest::Restricted {
                grants: grants.to_vec(),
            },
        )
        .await?;
    }
    let limit = cli_login
        .map(str::to_string)
        .or_else(|| principal.0.grant.cli_login.clone())
        .map(CliLoginCeiling::try_from)
        .transpose()
        .map_err(ServerError::bad_request)?;
    check_unattended(unattended, limit)
}

/// Widen the connector's grant with a confirmed `request_access`.
async fn widen(
    state: &AppState,
    user: &crate::db::User,
    principal: &ConnectorPrincipal,
    grants: &[Grant],
    cli_login: Option<&str>,
    unattended: &[Unattended],
) -> Result<String, String> {
    let id = principal.0.grant.id;
    check_access_request(state, user, principal, grants, cli_login, unattended)
        .await
        .map_err(|e| e.message)?;
    let failed = |e: anyhow::Error| {
        tracing::error!("Failed to widen connector grant {id}: {e:?}");
        "Couldn't update the app's access".to_string()
    };
    if !grants.is_empty() {
        let added = compile_grant(
            state,
            user,
            &AccessRequest::Restricted {
                grants: grants.to_vec(),
            },
        )
        .await
        .map_err(|e| e.message)?
        .unwrap_or_default();
        connector_grants::extend_details(&state.db_pool, id, &json!(added))
            .await
            .map_err(failed)?;
    }
    if let Some(limit) = cli_login {
        if !limit_allows_unattended(limit) {
            // First, so a failure in between never leaves the higher limit unattended.
            connector_grants::remove_unattended(&state.db_pool, id, Unattended::CliLogin.name())
                .await
                .map_err(failed)?;
        }
        connector_grants::set_cli_login(&state.db_pool, id, Some(limit))
            .await
            .map_err(failed)?;
    }
    if !unattended.is_empty() {
        connector_grants::add_unattended(&state.db_pool, id, &unattended_names(unattended))
            .await
            .map_err(failed)?;
    }
    state.connector.grants.invalidate(id).await;
    Ok("Access updated".to_string())
}

/// Carry out a confirmed action through the typed API, as the connector.
async fn execute(
    state: &AppState,
    principal: &ConnectorPrincipal,
    action: &Action,
    value: Option<&str>,
) -> Result<String, String> {
    let dispatcher = Dispatcher::new(state);
    let call = async {
        match action {
            Action::DeleteProject { project } => {
                let path = project_path(project, "")?;
                dispatcher
                    .call(principal, Method::DELETE, &path, None::<()>)
                    .await?;
                Ok(format!("Project '{project}' is being deleted"))
            }
            Action::DeleteEnvironment {
                project,
                environment,
            } => {
                let path = project_path(
                    project,
                    &format!("/environments/{}", segment("environment", environment)?),
                )?;
                dispatcher
                    .call(principal, Method::DELETE, &path, None::<()>)
                    .await?;
                Ok(format!(
                    "Environment '{environment}' of '{project}' is deleted"
                ))
            }
            Action::SecretInput {
                project,
                key,
                environment,
            } => {
                let path = env_var_path(project, key, "", environment.as_deref())?;
                dispatcher
                    .call(
                        principal,
                        Method::PUT,
                        &path,
                        Some(serde_json::json!({"value": value, "is_secret": true})),
                    )
                    .await?;
                Ok(format!("Secret '{key}' is set"))
            }
            Action::CreateServiceAccount {
                project,
                issuer_url,
                claims,
                allowed_environments,
            } => {
                let path = project_path(project, "/service-accounts")?;
                let created = dispatcher
                    .call_confirmed(
                        principal,
                        Method::POST,
                        &path,
                        Some(serde_json::json!({
                            "issuer_url": issuer_url,
                            "claims": claims,
                            "allowed_environments": allowed_environments,
                        })),
                    )
                    .await?;
                let email = created
                    .get("email")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("the new service account");
                Ok(format!("Created {email}"))
            }
            Action::UpdateServiceAccount {
                project,
                service_account,
                issuer_url,
                claims,
                allowed_environments,
            } => {
                let path = dispatcher
                    .service_account_path(principal, project, service_account)
                    .await?;
                let body = compact(&[
                    ("issuer_url", issuer_url.clone().map(Value::from)),
                    ("claims", claims.as_ref().map(|claims| json!(claims))),
                    // Absent stays unchanged; an empty list allows every environment.
                    (
                        "allowed_environments",
                        allowed_environments.as_ref().map(|envs| json!(envs)),
                    ),
                ]);
                dispatcher
                    .call_confirmed(principal, Method::PUT, &path, Some(body))
                    .await?;
                Ok(format!("Updated {service_account}"))
            }
            Action::CliLogin { .. } | Action::RequestAccess { .. } => {
                unreachable!("CLI logins and access requests are carried out by the caller")
            }
        }
    };
    call.await
        .map_err(|e: crate::server::connector::dispatch::ApiError| e.to_string())
}

/// `POST /api/v1/connector/confirmations/{id}/deny`
pub async fn deny(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(id): Path<Uuid>,
) -> Result<Json<StatusView>, ServerError> {
    let user = auth.user()?;
    load(&state, user, id).await?;
    if !connector_confirmations::settle(&state.db_pool, id, ConfirmationStatus::Denied)
        .await
        .internal_err("Failed to record the decision")?
    {
        return Err(ServerError::new(
            StatusCode::CONFLICT,
            "This confirmation was already settled",
        ));
    }
    Ok(Json(StatusView {
        id,
        status: ConfirmationStatus::Denied,
        outcome: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_round_trip_with_their_kind() {
        let action = Action::SecretInput {
            project: "shop".into(),
            key: "STRIPE_KEY".into(),
            environment: None,
        };
        let value = serde_json::to_value(&action).unwrap();
        assert_eq!(value["kind"], "secret_input");
        assert_eq!(serde_json::from_value::<Action>(value).unwrap(), action);
    }
}
