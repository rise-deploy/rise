//! Tools whose action the user confirms in the browser (ADR-0007 phase 3).
//! Each returns a link for the user and a confirmation id the agent polls
//! with `get_confirmation_status`.

use super::{principal, respond, RiseMcp};
use crate::server::auth::device::DeviceFlow;
use crate::server::connector::auth::ConnectorPrincipal;
use crate::server::connector::confirm::{self, Action};
use crate::server::connector::dispatch::{segment, ApiError};
use axum::http::StatusCode;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::schemars::{self, JsonSchema};
use rmcp::{tool, tool_router, ErrorData};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

type Parts = axum::http::request::Parts;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteProjectArgs {
    /// Project name.
    pub project: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteEnvironmentArgs {
    /// Project name.
    pub project: String,
    /// Environment name.
    pub environment: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RequestSecretArgs {
    /// Project name.
    pub project: String,
    /// Variable name, e.g. `STRIPE_SECRET_KEY`.
    pub key: String,
    /// Set it only in this environment; project-wide when absent.
    #[serde(default)]
    pub environment: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CliLoginArgs {
    /// The code `rise login --device` printed, e.g. `BCDF-GHJK`.
    pub user_code: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ConfirmationArgs {
    /// The `confirmation_id` a tool returned.
    pub confirmation_id: String,
}

#[tool_router(router = confirm_router, vis = "pub(super)")]
impl RiseMcp {
    #[tool(
        description = "Delete a project, its deployments and its configuration, once the user \
                       confirms in the browser. Returns a link to give the user; then poll \
                       `get_confirmation_status`.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn delete_project(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<DeleteProjectArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let project = segment("project", &args.project)?;
            // Refuse a project the connector can't see before bothering the user.
            self.dispatcher
                .get(&principal, &format!("/projects/{project}"))
                .await?;
            self.ask(
                &principal,
                Action::DeleteProject {
                    project: args.project,
                },
            )
            .await
        }
        .await;
        respond(result)
    }

    #[tool(
        description = "Delete an environment of a project, stopping its deployments, once the \
                       user confirms in the browser. Returns a link to give the user; then poll \
                       `get_confirmation_status`.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn delete_environment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<DeleteEnvironmentArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let path = format!(
                "/projects/{}/environments/{}",
                segment("project", &args.project)?,
                segment("environment", &args.environment)?
            );
            self.dispatcher.get(&principal, &path).await?;
            self.ask(
                &principal,
                Action::DeleteEnvironment {
                    project: args.project,
                    environment: args.environment,
                },
            )
            .await
        }
        .await;
        respond(result)
    }

    #[tool(
        description = "Ask the user to enter a secret value you must not see (an API key, a \
                       database password, ...). They type it on a Rise page, which stores it as \
                       a secret variable. Returns a link to give the user; then poll \
                       `get_confirmation_status`. For a random secret, use `generate_secret`.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn request_secret(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<RequestSecretArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let project = segment("project", &args.project)?;
            segment("key", &args.key)?;
            self.dispatcher
                .get(&principal, &format!("/projects/{project}"))
                .await?;
            self.ask(
                &principal,
                Action::SecretInput {
                    project: args.project,
                    key: args.key,
                    environment: args.environment,
                },
            )
            .await
        }
        .await;
        respond(result)
    }

    #[tool(
        description = "Sign in a Rise CLI for the user, e.g. to deploy (which this connector \
                       can't). Have the user (or yourself, in their terminal) run `rise login \
                       --device`, optionally with `--scope <project>=<preset>`, and pass the \
                       code it prints. The user confirms in the browser; the CLI then holds at \
                       most what they allowed this connection to approve.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn approve_cli_login(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<CliLoginArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            if principal.0.grant.cli_login.is_none() {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "The user did not allow this connection to sign in CLIs. Ask them to \
                     confirm the code at /device in Rise instead, or reconnect allowing it",
                ));
            }
            let device = DeviceFlow::new(&self.state)
                .lookup(None, None, &args.user_code)
                .await
                .map_err(|e| ApiError::new(e.status, e.message))?;
            self.ask(
                &principal,
                Action::CliLogin {
                    user_code: device.user_code,
                },
            )
            .await
        }
        .await;
        respond(result)
    }

    #[tool(
        description = "Check a confirmation a tool asked for: `pending`, `confirmed` (done), \
                       `failed`, `denied` or `expired`.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_confirmation_status(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<ConfirmationArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let id: Uuid = args
                .confirmation_id
                .parse()
                .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "Invalid confirmation id"))?;
            let status = confirm::status(&self.state, principal.0.grant.id, id)
                .await
                .map_err(internal)?;
            Ok(serde_json::to_value(status).unwrap_or_default())
        }
        .await;
        respond(result)
    }
}

fn internal(e: anyhow::Error) -> ApiError {
    tracing::error!("Connector confirmation failed: {e:?}");
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

impl RiseMcp {
    /// Record `action` for confirmation and tell the agent how to proceed.
    async fn ask(&self, principal: &ConnectorPrincipal, action: Action) -> Result<Value, ApiError> {
        let id = confirm::create(&self.state, principal.0.grant.id, &action)
            .await
            .map_err(internal)?;
        let url = confirm::confirmation_url(&self.state.public_url, id);
        Ok(json!({
            "status": "pending",
            "confirmation_id": id,
            "confirmation_url": url,
            "next": format!(
                "Ask the user to open {url} in their browser and confirm (it expires in 15 \
                 minutes), then call get_confirmation_status."
            ),
        }))
    }
}
