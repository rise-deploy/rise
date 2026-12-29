//! The MCP server at `/mcp` (ADR-0007 §1, §9).
//!
//! Stateless Streamable HTTP: each request gets a fresh handler and carries
//! its own credential. Every tool resolves to typed-API calls through the
//! [`Dispatcher`], as the connector principal `/mcp`'s authentication
//! attached, so a tool can do exactly what the grant and the user's own
//! access allow, and nothing else. Tools take names, never UUIDs.

mod confirm;
mod write;

use crate::server::connector::auth::ConnectorPrincipal;
use crate::server::connector::dispatch::{query, segment, ApiError, Dispatcher};
use crate::server::connector::oauth::grants::{access_of, expires_at};
use crate::server::state::AppState;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::schemars::{self, JsonSchema};
use rmcp::{tool, tool_handler, tool_router, ErrorData, ServerHandler};
use serde::Deserialize;
use serde_json::{json, Value};

const INSTRUCTIONS: &str = "\
Rise deploys apps packaged as container images. This connector manages Rise \
projects for the signed-in user: projects, environments, environment variables \
and secrets, service accounts, custom domains, and existing deployments (inspect, \
read logs, stop, roll back). It cannot build or deploy new code: hand that to \
the `rise` CLI (`rise deployment create <project>`). Refer to everything by \
name. A refusal saying the connector's access does not cover something means \
the user did not grant it; tell them, rather than retrying.";

/// The connector's MCP server for one request.
#[derive(Clone)]
pub struct RiseMcp {
    state: AppState,
    dispatcher: Dispatcher,
    tool_router: ToolRouter<Self>,
}

/// The connector principal of the request a tool serves.
fn principal(parts: &axum::http::request::Parts) -> Result<ConnectorPrincipal, ErrorData> {
    parts
        .extensions
        .get::<ConnectorPrincipal>()
        .cloned()
        .ok_or_else(|| ErrorData::internal_error("The request is not authenticated", None))
}

/// A tool result: structured content when the call succeeded, a tool error
/// the model can read when the typed API refused it.
fn respond(result: Result<Value, ApiError>) -> Result<CallToolResult, ErrorData> {
    Ok(match result {
        // Structured content is an object: a list is wrapped.
        Ok(value @ Value::Object(_)) => CallToolResult::structured(value),
        Ok(value) => CallToolResult::structured(json!({ "items": value })),
        Err(error) => CallToolResult::error(vec![ContentBlock::text(error.to_string())]),
    })
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProjectArgs {
    /// Project name.
    pub project: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EnvVarListArgs {
    /// Project name.
    pub project: String,
    /// Environment name. Lists that environment's variables together with the
    /// project-wide ones; without it, only project-wide variables.
    #[serde(default)]
    pub environment: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeploymentListArgs {
    /// Project name.
    pub project: String,
    /// Only deployments in this environment.
    #[serde(default)]
    pub environment: Option<String>,
    /// Comma-separated statuses, e.g. `Failed,Unhealthy`.
    #[serde(default)]
    pub status: Option<String>,
    /// Most deployments to return (newest first). Default 20.
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeploymentArgs {
    /// Project name.
    pub project: String,
    /// Deployment ID, as listed by `list_deployments`.
    pub deployment_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LogArgs {
    /// Project name.
    pub project: String,
    /// Deployment ID, as listed by `list_deployments`.
    pub deployment_id: String,
    /// Lines from the end. Default 200, at most 2000.
    #[serde(default)]
    pub tail: Option<u32>,
    /// Only lines from the last this many seconds.
    #[serde(default)]
    pub since_seconds: Option<u64>,
    /// Case-insensitive substring every returned line contains.
    #[serde(default)]
    pub search: Option<String>,
}

#[tool_router]
impl RiseMcp {
    pub fn new(state: AppState, dispatcher: Dispatcher) -> Self {
        Self {
            state,
            dispatcher,
            tool_router: Self::tool_router() + Self::write_router() + Self::confirm_router(),
        }
    }

    #[tool(
        description = "Who the connector acts for, and what this connection was granted.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn whoami(
        &self,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let me = match self.dispatcher.get(&principal, "/users/me").await {
            Ok(me) => me,
            Err(error) => return respond(Err(error)),
        };
        let grant = &principal.0.grant;
        let access = access_of(grant).map_err(|e| ErrorData::internal_error(e.message, None))?;
        respond(Ok(json!({
            "email": me.get("email"),
            "access": access,
            "may_create_projects": grant.create_projects.is_some()
                || grant.authorization_details.is_none(),
            "created_projects_preset": grant.create_projects,
            "may_approve_cli_logins": grant.cli_login.is_some(),
            "connection_expires_at": expires_at(grant, &self.state.mcp_settings),
        })))
    }

    #[tool(
        description = "List the projects this connection can see, with status, owner and URL.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_projects(
        &self,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        respond(self.dispatcher.get(&principal, "/projects").await)
    }

    #[tool(
        description = "Show one project: status, owner, access class, URLs, active deployments.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_project(
        &self,
        Extension(parts): Extension<axum::http::request::Parts>,
        Parameters(args): Parameters<ProjectArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        respond(self.get_project_inner(&principal, &args.project).await)
    }

    #[tool(
        description = "List the teams the user belongs to: the owners a new project can have. \
                       Only available when the connection may create projects.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_teams(
        &self,
        Extension(parts): Extension<axum::http::request::Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let teams = self
            .dispatcher
            .get(&principal, "/teams")
            .await
            .map(|teams| {
                // Names are what a project's owner takes; membership lists stay out.
                Value::Array(
                    teams
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|team| {
                            json!({ "name": team.get("name"), "owner": format!(
                        "team:{}",
                        team.get("name").and_then(Value::as_str).unwrap_or_default()
                    ) })
                        })
                        .collect(),
                )
            });
        respond(teams)
    }

    #[tool(
        description = "List a project's environments (production, staging, ...).",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_environments(
        &self,
        Extension(parts): Extension<axum::http::request::Parts>,
        Parameters(args): Parameters<ProjectArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = match segment("project", &args.project) {
            Ok(project) => {
                self.dispatcher
                    .get(&principal, &format!("/projects/{project}/environments"))
                    .await
            }
            Err(error) => Err(error),
        };
        respond(result)
    }

    #[tool(
        description = "List a project's environment variables. Secret values are never shown.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_env_vars(
        &self,
        Extension(parts): Extension<axum::http::request::Parts>,
        Parameters(args): Parameters<EnvVarListArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = match segment("project", &args.project) {
            Ok(project) => {
                let path = format!(
                    "/projects/{project}/env{}",
                    query(&[("environment", args.environment.as_deref())])
                );
                self.dispatcher.get(&principal, &path).await
            }
            Err(error) => Err(error),
        };
        respond(result)
    }

    #[tool(
        description = "List a project's service accounts (CI/CD identities federated into Rise).",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_service_accounts(
        &self,
        Extension(parts): Extension<axum::http::request::Parts>,
        Parameters(args): Parameters<ProjectArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = match segment("project", &args.project) {
            Ok(project) => {
                self.dispatcher
                    .get(&principal, &format!("/projects/{project}/service-accounts"))
                    .await
            }
            Err(error) => Err(error),
        };
        respond(result)
    }

    #[tool(
        description = "List a project's custom domains and their verification status.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_domains(
        &self,
        Extension(parts): Extension<axum::http::request::Parts>,
        Parameters(args): Parameters<ProjectArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = match segment("project", &args.project) {
            Ok(project) => {
                self.dispatcher
                    .get(&principal, &format!("/projects/{project}/domains"))
                    .await
            }
            Err(error) => Err(error),
        };
        respond(result)
    }

    #[tool(
        description = "List a project's deployments, newest first.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_deployments(
        &self,
        Extension(parts): Extension<axum::http::request::Parts>,
        Parameters(args): Parameters<DeploymentListArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let limit = args.limit.unwrap_or(20).clamp(1, 100).to_string();
        let result = match segment("project", &args.project) {
            Ok(project) => {
                let path = format!(
                    "/projects/{project}/deployments{}",
                    query(&[
                        ("environment", args.environment.as_deref()),
                        ("status", args.status.as_deref()),
                        ("limit", Some(&limit)),
                    ])
                );
                self.dispatcher.get(&principal, &path).await
            }
            Err(error) => Err(error),
        };
        respond(result)
    }

    #[tool(
        description = "Show one deployment: status, image, environment, URLs, timestamps.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_deployment(
        &self,
        Extension(parts): Extension<axum::http::request::Parts>,
        Parameters(args): Parameters<DeploymentArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = match deployment_path(&args.project, &args.deployment_id) {
            Ok(path) => self.dispatcher.get(&principal, &path).await,
            Err(error) => Err(error),
        };
        respond(result)
    }

    #[tool(
        description = "Read a deployment's recent runtime logs.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_deployment_logs(
        &self,
        Extension(parts): Extension<axum::http::request::Parts>,
        Parameters(args): Parameters<LogArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let path = match deployment_path(&args.project, &args.deployment_id) {
            Ok(path) => path,
            Err(error) => return respond(Err(error)),
        };
        let tail = args.tail.unwrap_or(200).clamp(1, 2000).to_string();
        let since = args.since_seconds.map(|s| s.to_string());
        let path = format!(
            "{path}/logs{}",
            query(&[
                ("tail", Some(&tail)),
                ("since", since.as_deref()),
                ("search", args.search.as_deref()),
                ("timestamps", Some("true")),
            ])
        );
        let events = match self.dispatcher.get_events(&principal, &path).await {
            Ok(events) => events,
            Err(error) => return respond(Err(error)),
        };
        let lines: Vec<Value> = events
            .into_iter()
            .filter(|(event, _)| event == "log")
            .map(|(_, data)| {
                json!({
                    "line": data.get("line"),
                    "level": data.get("level"),
                    "container": data.get("container"),
                })
            })
            .collect();
        respond(Ok(json!({ "lines": lines })))
    }
}

impl RiseMcp {
    async fn get_project_inner(
        &self,
        principal: &ConnectorPrincipal,
        project: &str,
    ) -> Result<Value, ApiError> {
        let project = segment("project", project)?;
        self.dispatcher
            .get(principal, &format!("/projects/{project}"))
            .await
    }
}

fn deployment_path(project: &str, deployment_id: &str) -> Result<String, ApiError> {
    Ok(format!(
        "/projects/{}/deployments/{}",
        segment("project", project)?,
        segment("deployment ID", deployment_id)?
    ))
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for RiseMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("rise", env!("CARGO_PKG_VERSION")).with_title("Rise"),
            )
            .with_instructions(INSTRUCTIONS)
    }
}
