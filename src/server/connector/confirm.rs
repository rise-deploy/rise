//! Connector actions the user confirms in the browser (ADR-0007 §7–§9).
//!
//! Some actions are too consequential, or need input the model must not
//! see, to run on the model's word: deleting a project or environment,
//! entering a secret value, trusting a CI identity to deploy (creating or
//! changing a service account), and signing in a Rise CLI. The tool records the
//! action and hands the agent a link; the user opens it in a browser signed
//! in to Rise as the grant's own user, sees what the action does, and
//! confirms or denies. Only then does Rise carry it out, through the typed
//! API as the connector, so the grant's ceiling still bounds it.

use std::collections::BTreeMap;

use crate::db::connector_confirmations::{self, Confirmation};
use crate::server::auth::context::{AuthContext, SessionDetails};
use crate::server::auth::device::{approving_session, DeviceFlow};
use crate::server::auth::session_scope::compile_grant;
use crate::server::connector::auth::ConnectorPrincipal;
use crate::server::connector::dispatch::{query, segment, Dispatcher};
use crate::server::connector::oauth::consent::ClientView;
use crate::server::connector::oauth::grants::access_of;
use crate::server::error::{ServerError, ServerErrorExt};
use crate::server::state::AppState;
use axum::extract::{Path, State};
use axum::http::{Method, StatusCode};
use axum::{Extension, Json};
use chrono::{DateTime, Utc};
use rise_backend_auth::session_scope::{AccessRequest, Grant, Preset};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// How long a confirmation link stays open.
const CONFIRMATION_TTL: chrono::Duration = chrono::Duration::minutes(15);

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
    fn kind(&self) -> &'static str {
        match self {
            Action::CliLogin { .. } => "cli_login",
            Action::SecretInput { .. } => "secret_input",
            Action::DeleteProject { .. } => "delete_project",
            Action::DeleteEnvironment { .. } => "delete_environment",
            Action::CreateServiceAccount { .. } => "create_service_account",
            Action::UpdateServiceAccount { .. } => "update_service_account",
        }
    }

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
        action.kind(),
        &payload,
        Utc::now() + CONFIRMATION_TTL,
    )
    .await
}

/// Where a confirmation stands, for the agent that asked for it.
#[derive(Debug, Serialize)]
pub struct ConfirmationStatus {
    pub id: Uuid,
    /// `pending`, `executing` (confirmed, being carried out), `confirmed`
    /// (done), `failed`, `denied` or `expired`.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

/// The status of confirmation `id` of grant `grant_id`.
pub async fn status(
    state: &AppState,
    grant_id: Uuid,
    id: Uuid,
) -> anyhow::Result<ConfirmationStatus> {
    Ok(
        match connector_confirmations::find(&state.db_pool, id).await? {
            Some(c) if c.grant_id == grant_id => ConfirmationStatus {
                id,
                status: c.status,
                outcome: c.outcome,
            },
            // Another grant's confirmation reads like a missing one.
            _ => ConfirmationStatus {
                id,
                status: "expired".into(),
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
    connector_confirmations::settle(&state.db_pool, id, "denied").await
}

/// The CLI login a connector would approve.
#[derive(Debug, Serialize)]
pub struct CliLoginView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<String>,
    pub requested_at: DateTime<Utc>,
    /// What the CLI session would hold.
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
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    pub expires_at: DateTime<Utc>,
    /// The session is too old to confirm: sign in again first.
    pub reauth_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli_login: Option<CliLoginView>,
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
fn cli_login_access(
    principal: &ConnectorPrincipal,
    requested: AccessRequest,
) -> Result<AccessRequest, String> {
    let grant = &principal.0.grant;
    let ceiling = grant
        .cli_login
        .as_deref()
        .ok_or("This connection may not sign in CLIs")?;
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
        "full" => None,
        name => Some(Preset::from_name(name).ok_or("The connection's CLI ceiling is unreadable")?),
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
                    if !grant.permission_set().is_subset(&preset.permissions()) {
                        return Err(format!(
                            "The login asks for more than `{ceiling}` on '{}'",
                            grant.project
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
                    problem: Some("The CLI login is no longer waiting: start it again".into()),
                },
                Some(device) => {
                    let access = cli_login_access(&principal, device.requested_access);
                    CliLoginView {
                        client_name: device.client_name,
                        client_ip: device.client_ip,
                        requested_at: device.created_at,
                        problem: access.as_ref().err().cloned(),
                        access: access.ok(),
                    }
                }
            })
        }
        _ => None,
    };
    let grant = &principal.0.grant;
    Ok(Json(ConfirmationView {
        id,
        client: ClientView {
            client_id: grant.client_id.clone(),
            name: grant.client_name.clone(),
            verified: grant.client_verified,
            host: grant.client_host.clone(),
        },
        action,
        status: confirmation.status,
        outcome: confirmation.outcome,
        expires_at: confirmation.expires_at,
        reauth_required: auth.user_principal().is_none() || approving_session(details).is_none(),
        cli_login,
    }))
}

/// `POST /api/v1/connector/confirmations/{id}/confirm`
pub async fn confirm(
    State(state): State<AppState>,
    auth: AuthContext,
    details: Option<Extension<SessionDetails>>,
    Path(id): Path<Uuid>,
    body: Option<Json<ConfirmRequest>>,
) -> Result<Json<ConfirmationStatus>, ServerError> {
    let user = auth.user()?;
    let details = details.as_ref().map(|Extension(d)| d);
    if auth.user_principal().is_none() || approving_session(details).is_none() {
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
    if !connector_confirmations::settle(&state.db_pool, id, "executing")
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
        other => execute(&state, &principal, other, value.as_deref()).await,
    };
    let (status, outcome) = match &result {
        Ok(message) => ("confirmed", message.as_str()),
        Err(message) => ("failed", message.as_str()),
    };
    connector_confirmations::record_outcome(&state.db_pool, id, status, outcome)
        .await
        .internal_err("Failed to record the outcome")?;
    tracing::info!(
        user = %user.email,
        grant = %principal.0.grant.id,
        kind = action.kind(),
        status,
        "Connector action confirmed"
    );
    match result {
        Ok(_) => Ok(Json(ConfirmationStatus {
            id,
            status: status.into(),
            outcome: Some(outcome.into()),
        })),
        Err(message) => Err(ServerError::bad_request(message)),
    }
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
                let path = format!("/projects/{}", segment("project", project)?);
                dispatcher
                    .call(principal, Method::DELETE, &path, None::<()>)
                    .await?;
                Ok(format!("Project '{project}' is being deleted"))
            }
            Action::DeleteEnvironment {
                project,
                environment,
            } => {
                let path = format!(
                    "/projects/{}/environments/{}",
                    segment("project", project)?,
                    segment("environment", environment)?
                );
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
                let path = format!(
                    "/projects/{}/env/{}{}",
                    segment("project", project)?,
                    segment("key", key)?,
                    query(&[("environment", environment.as_deref())])
                );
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
                let path = format!(
                    "/projects/{}/service-accounts",
                    segment("project", project)?
                );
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
                let mut body = serde_json::Map::new();
                if let Some(issuer_url) = issuer_url {
                    body.insert("issuer_url".into(), issuer_url.clone().into());
                }
                if let Some(claims) = claims {
                    body.insert("claims".into(), serde_json::json!(claims));
                }
                if let Some(environments) = allowed_environments {
                    body.insert(
                        "allowed_environments".into(),
                        serde_json::json!(environments),
                    );
                }
                dispatcher
                    .call_confirmed(principal, Method::PUT, &path, Some(body))
                    .await?;
                Ok(format!("Updated {service_account}"))
            }
            Action::CliLogin { .. } => unreachable!("CLI logins are approved by the caller"),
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
) -> Result<Json<ConfirmationStatus>, ServerError> {
    let user = auth.user()?;
    load(&state, user, id).await?;
    if !connector_confirmations::settle(&state.db_pool, id, "denied")
        .await
        .internal_err("Failed to record the decision")?
    {
        return Err(ServerError::new(
            StatusCode::CONFLICT,
            "This confirmation was already settled",
        ));
    }
    Ok(Json(ConfirmationStatus {
        id,
        status: "denied".into(),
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
        assert_eq!(action.kind(), "secret_input");
        assert_eq!(serde_json::from_value::<Action>(value).unwrap(), action);
    }
}
