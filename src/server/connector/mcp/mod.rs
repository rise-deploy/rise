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
use crate::server::connector::dispatch::{project_path, query, segment, ApiError, Dispatcher};
use crate::server::connector::oauth::grants::{access_of, expires_at};
use crate::server::state::AppState;
use rise_backend_auth::session_scope::{Permission, Preset};
use rmcp::handler::server::common::{AsRequestContext, FromContextPart};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::IntoCallToolResult;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResponse, CallToolResult, ContentBlock, Implementation, ServerCapabilities,
    ServerConfig,
};
use rmcp::schemars::{self, JsonSchema};
use rmcp::{tool, tool_handler, tool_router, ErrorData, ServerHandler};
use serde::Deserialize;
use serde_json::{json, Value};

/// What a CLI login can ask for, so an agent picks it right the first time.
fn cli_access_guide() -> String {
    let permissions = Permission::ALL
        .map(|p| format!("`{}` ({})", p.name(), p.summary()))
        .join(", ");
    let presets = Preset::ALL
        .map(|preset| {
            let names: Vec<&str> = preset.permissions().iter().map(|p| p.name()).collect();
            format!("`{}` = {}", preset.name(), names.join(" + "))
        })
        .join("; ");
    format!(
        "Permissions: {permissions}. Presets: {presets}. `manage`, `admin`, `configure`, \
         `service-accounts` and `project-admin` are for whole projects only."
    )
}

/// What every client is told on connecting: what the connector is for, and
/// how to deploy, which it can't, with the CLI matching this server.
fn instructions(public_url: &str) -> String {
    let version = env!("CARGO_PKG_VERSION");
    format!(
        "Rise deploys apps packaged as container images. This connector manages Rise \
         projects for the signed-in user: projects, environments, environment variables \
         and secrets, service accounts, custom domains, and existing deployments \
         (inspect, read logs, stop, roll back). It cannot build or deploy new code: hand \
         that to the `rise` CLI (`rise deployment create <project>`, run where the \
         project's `rise.toml` is). If `rise` is not installed, install the version \
         matching this server with `curl -fsSL {public_url}/cli/install.sh | sh` (or \
         `mise use -g github:rise-deploy/rise@v{version}`), then sign it in with \
         `rise login --device --url {public_url} --scope <project>[/<environment>]=<access>` \
         and `approve_cli_login`. Each login interrupts the user and replaces the previous \
         one, so first work out everything the task needs, then log in once: `<access>` is a \
         preset, permissions, or both, comma-separated, e.g. `my-app=develop,secrets`, and \
         `--scope` repeats for more targets. {access} Ask for no more than the task needs. \
         Compare it with `cli_login_permissions` from `whoami`: for a login beyond those, \
         skip `approve_cli_login` and give the user the link `rise login` prints, where they \
         can approve any access. Refer to everything by name. A refusal saying the \
         connector's access does not cover something means the user did not grant it: \
         ask them for it with `request_access`, saying why, rather than retrying.",
        access = cli_access_guide(),
    )
}

/// The connector's MCP server for one request.
#[derive(Clone)]
pub struct RiseMcp {
    state: AppState,
    dispatcher: Dispatcher,
    tool_router: ToolRouter<Self>,
}

/// Tools take the connector principal `/mcp`'s authentication attached.
impl<C: AsRequestContext> FromContextPart<C> for ConnectorPrincipal {
    fn from_context_part(context: &mut C) -> Result<Self, ErrorData> {
        let parts = context.as_request_context().extensions.get::<Parts>();
        parts
            .and_then(|parts| parts.extensions.get::<ConnectorPrincipal>())
            .cloned()
            .ok_or_else(|| ErrorData::internal_error("The request is not authenticated", None))
    }
}

/// A tool's result as structured content; a list is wrapped, since structured
/// content is an object.
pub struct Structured(Value);

impl IntoCallToolResult for Structured {
    fn into_call_tool_result(self) -> Result<CallToolResponse, ErrorData> {
        let value = match self.0 {
            value @ Value::Object(_) => value,
            value => json!({ "items": value }),
        };
        Ok(CallToolResult::structured(value).into())
    }
}

/// A refusal from the typed API, as a tool error the model can read.
impl IntoCallToolResult for ApiError {
    fn into_call_tool_result(self) -> Result<CallToolResponse, ErrorData> {
        Ok(CallToolResult::error(vec![ContentBlock::text(self.to_string())]).into())
    }
}

type Parts = axum::http::request::Parts;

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
    async fn whoami(&self, principal: ConnectorPrincipal) -> Result<Structured, ApiError> {
        let me = self.dispatcher.get(&principal, "/users/me").await?;
        let grant = &principal.0.grant;
        let access = access_of(grant)?;
        // What a CLI it signs in may hold; `null` when that is everything.
        let cli_login_permissions = match grant.cli_login.as_deref() {
            Some("full") => None,
            limit => Some(
                limit
                    .and_then(Preset::from_name)
                    .map(Preset::permissions)
                    .unwrap_or_default(),
            ),
        };
        Ok(Structured(json!({
            "email": me.get("email"),
            "access": access,
            "may_create_projects": grant.create_projects.is_some()
                || grant.authorization_details.is_none(),
            "created_projects_preset": grant.create_projects,
            "may_approve_cli_logins": grant.cli_login.is_some(),
            "cli_login_limit": grant.cli_login,
            "cli_login_permissions": cli_login_permissions,
            "unattended": grant.unattended,
            "connection_expires_at": expires_at(grant, &self.state.mcp_settings),
        })))
    }

    #[tool(
        description = "List the projects this connection can see, with status, owner and URL.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_projects(&self, principal: ConnectorPrincipal) -> Result<Structured, ApiError> {
        self.dispatcher
            .get(&principal, "/projects")
            .await
            .map(Structured)
    }

    #[tool(
        description = "Show one project: status, owner, access class, URLs, active deployments.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_project(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<ProjectArgs>,
    ) -> Result<Structured, ApiError> {
        let path = project_path(&args.project, "");
        self.dispatcher
            .get(&principal, &path?)
            .await
            .map(Structured)
    }

    #[tool(
        description = "List the teams the user belongs to: the owners a new project can have. \
                       Only available when the connection may create projects.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_teams(&self, principal: ConnectorPrincipal) -> Result<Structured, ApiError> {
        let teams = self
            .dispatcher
            .get(&principal, "/teams")
            .await
            .map(|teams| {
                // Names are what a project's owner takes; membership lists stay out.
                let teams = teams.as_array().into_iter().flatten();
                let names = teams.filter_map(|team| team.get("name")?.as_str());
                Value::Array(
                    names
                        .map(|name| json!({ "name": name, "owner": format!("team:{name}") }))
                        .collect(),
                )
            });
        teams.map(Structured)
    }

    #[tool(
        description = "List a project's environments (production, staging, ...).",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_environments(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<ProjectArgs>,
    ) -> Result<Structured, ApiError> {
        let path = project_path(&args.project, "/environments");
        self.dispatcher
            .get(&principal, &path?)
            .await
            .map(Structured)
    }

    #[tool(
        description = "List a project's environment variables. Secret values are never shown.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_env_vars(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<EnvVarListArgs>,
    ) -> Result<Structured, ApiError> {
        let path = project_path(
            &args.project,
            &format!(
                "/env{}",
                query(&[("environment", args.environment.as_deref())])
            ),
        );
        self.dispatcher
            .get(&principal, &path?)
            .await
            .map(Structured)
    }

    #[tool(
        description = "List a project's service accounts (CI/CD identities federated into Rise).",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_service_accounts(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<ProjectArgs>,
    ) -> Result<Structured, ApiError> {
        let path = project_path(&args.project, "/service-accounts");
        self.dispatcher
            .get(&principal, &path?)
            .await
            .map(Structured)
    }

    #[tool(
        description = "List a project's custom domains and their verification status.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_domains(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<ProjectArgs>,
    ) -> Result<Structured, ApiError> {
        let path = project_path(&args.project, "/domains");
        self.dispatcher
            .get(&principal, &path?)
            .await
            .map(Structured)
    }

    #[tool(
        description = "List a project's deployments, newest first.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_deployments(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<DeploymentListArgs>,
    ) -> Result<Structured, ApiError> {
        let limit = args.limit.unwrap_or(20).clamp(1, 100).to_string();
        let filter = query(&[
            ("environment", args.environment.as_deref()),
            ("status", args.status.as_deref()),
            ("limit", Some(&limit)),
        ]);
        let path = project_path(&args.project, &format!("/deployments{filter}"));
        self.dispatcher
            .get(&principal, &path?)
            .await
            .map(Structured)
    }

    #[tool(
        description = "Show one deployment: status, image, environment, URLs, timestamps.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_deployment(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<DeploymentArgs>,
    ) -> Result<Structured, ApiError> {
        let path = deployment_path(&args.project, &args.deployment_id);
        self.dispatcher
            .get(&principal, &path?)
            .await
            .map(Structured)
    }

    #[tool(
        description = "Read a deployment's recent runtime logs.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_deployment_logs(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<LogArgs>,
    ) -> Result<Structured, ApiError> {
        let path = deployment_path(&args.project, &args.deployment_id)?;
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
        let events = self.dispatcher.get_events(&principal, &path).await?;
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
        Ok(Structured(json!({ "lines": lines })))
    }
}

fn deployment_path(project: &str, deployment_id: &str) -> Result<String, ApiError> {
    let deployment_id = segment("deployment ID", deployment_id)?;
    project_path(project, &format!("/deployments/{deployment_id}"))
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for RiseMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("rise", env!("CARGO_PKG_VERSION")).with_title("Rise"),
            )
            .with_instructions(instructions(&self.state.public_url))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn instructions_name_the_matching_cli_and_this_server() {
        let text = super::instructions("https://rise.example.com");
        let version = env!("CARGO_PKG_VERSION");
        assert!(text.contains(&format!("github:rise-deploy/rise@v{version}")));
        assert!(text.contains("--url https://rise.example.com"));
        assert!(text.contains("curl -fsSL https://rise.example.com/cli/install.sh | sh"));
        // What a login can ask for, `secrets` being in no preset but `admin`.
        assert!(text.contains("`develop` = view + logs + operate + deploy + env-vars;"));
        assert!(text.contains("`secrets` (read secret values, except protected ones)"));
    }
}
