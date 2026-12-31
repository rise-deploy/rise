//! Tools that change things (ADR-0007 phase 2): projects, environments,
//! variables and generated secrets, service accounts, domains, and operating
//! existing deployments. Deploying new code is not among them.

use super::{deployment_path, DeploymentArgs, RiseMcp, Structured};
use crate::db::connector_grants;
use crate::server::auth::session_scope::compile_grant;
use crate::server::connector::auth::ConnectorPrincipal;
use crate::server::connector::dispatch::{
    compact, env_var_path, project_path, query, segment, ApiError,
};
use crate::server::env_vars::generate::SecretFormat;
use axum::http::{Method, StatusCode};
use rise_backend_auth::session_scope::{AccessRequest, Grant, Preset};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::schemars::{self, JsonSchema};
use rmcp::{tool, tool_router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateProjectArgs {
    /// Project name: lowercase letters, digits and dashes. It becomes the
    /// app's hostname under the install's domain.
    pub name: String,
    /// Owner: `team:<name>` (see `list_teams`). Defaults to the signed-in user.
    #[serde(default)]
    pub owner: Option<String>,
    /// Access class, e.g. `public`, `private` (install-specific). Default `public`.
    #[serde(default)]
    pub access_class: Option<String>,
    /// URL of the project's source repository.
    #[serde(default)]
    pub source_url: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateProjectArgs {
    /// Project name.
    pub project: String,
    /// New access class.
    #[serde(default)]
    pub access_class: Option<String>,
    /// New source repository URL; an empty string clears it.
    #[serde(default)]
    pub source_url: Option<String>,
}

/// The colors Rise shows environments in.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum EnvironmentColor {
    Green,
    Blue,
    Yellow,
    Red,
    Purple,
    Orange,
    Gray,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EnvironmentArgs {
    /// Project name.
    pub project: String,
    /// Environment name.
    pub environment: String,
    /// Whether this is a production environment.
    #[serde(default)]
    pub is_production: Option<bool>,
    /// Display color.
    #[serde(default)]
    pub color: Option<EnvironmentColor>,
    /// The deployment group whose deployments serve the environment's primary URL.
    #[serde(default)]
    pub primary_deployment_group: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetEnvVarArgs {
    /// Project name.
    pub project: String,
    /// Variable name, e.g. `DATABASE_URL`.
    pub key: String,
    /// Value. For a secret no one should see, use `generate_secret` instead.
    pub value: String,
    /// Store encrypted and masked in every listing.
    #[serde(default)]
    pub secret: bool,
    /// Set it only in this environment; project-wide when absent.
    #[serde(default)]
    pub environment: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EnvVarArgs {
    /// Project name.
    pub project: String,
    /// Variable name.
    pub key: String,
    /// The environment the variable is set in; project-wide when absent.
    #[serde(default)]
    pub environment: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GenerateSecretArgs {
    /// Project name.
    pub project: String,
    /// Variable name, e.g. `SESSION_SECRET`.
    pub key: String,
    /// Set it only in this environment; project-wide when absent.
    #[serde(default)]
    pub environment: Option<String>,
    /// What to generate. Default: 32 random bytes, base64url.
    #[serde(default)]
    pub format: Option<SecretFormat>,
    /// Replace an existing variable (rotates the secret for the next deployment).
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ServiceAccountArgs {
    /// Project name.
    pub project: String,
    /// The service account's email (or ID), as `list_service_accounts` shows.
    pub service_account: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DomainArgs {
    /// Project name.
    pub project: String,
    /// Domain, e.g. `app.example.com`.
    pub domain: String,
    /// The environment it serves (adding only); the production environment when absent.
    #[serde(default)]
    pub environment: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StopGroupArgs {
    /// Project name.
    pub project: String,
    /// Deployment group, e.g. `default` or `pr-123`.
    pub group: String,
}

#[tool_router(router = write_router, vis = "pub(super)")]
impl RiseMcp {
    #[tool(
        description = "Create a project, owned by the user or one of their teams. The \
                       connection gets the access the user approved for projects it creates. \
                       Returns the project and the `rise.toml` to commit to its repository.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn create_project(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<CreateProjectArgs>,
    ) -> Result<Structured, ApiError> {
        self.create_project_inner(&principal, args)
            .await
            .map(Structured)
    }

    #[tool(
        description = "Change a project's access class or source URL.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn update_project(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<UpdateProjectArgs>,
    ) -> Result<Structured, ApiError> {
        let base = project_path(&args.project, "")?;
        let source_url = args.source_url.map(|url| {
            if url.is_empty() {
                Value::Null
            } else {
                json!(url)
            }
        });
        let body = compact(&[
            ("access_class", args.access_class.map(Value::from)),
            ("source_url", source_url),
        ]);
        self.dispatcher
            .call(&principal, Method::PUT, &base, Some(body))
            .await
            .map(Structured)
    }

    #[tool(
        description = "Create an environment (e.g. staging) in a project.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn create_environment(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<EnvironmentArgs>,
    ) -> Result<Structured, ApiError> {
        let base = project_path(&args.project, "")?;
        let body = compact(&[
            ("name", Some(json!(args.environment))),
            ("is_production", args.is_production.map(Value::from)),
            ("color", args.color.map(|color| json!(color))),
            (
                "primary_deployment_group",
                args.primary_deployment_group.map(Value::from),
            ),
        ]);
        self.dispatcher
            .call(
                &principal,
                Method::POST,
                &format!("{base}/environments"),
                Some(body),
            )
            .await
            .map(Structured)
    }

    #[tool(
        description = "Change an environment's production flag, color or primary deployment group.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn update_environment(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<EnvironmentArgs>,
    ) -> Result<Structured, ApiError> {
        let base = project_path(&args.project, "")?;
        let environment = segment("environment", &args.environment)?;
        let body = compact(&[
            ("is_production", args.is_production.map(Value::from)),
            ("color", args.color.map(|color| json!(color))),
            (
                "primary_deployment_group",
                args.primary_deployment_group.map(Value::from),
            ),
        ]);
        self.dispatcher
            .call(
                &principal,
                Method::PATCH,
                &format!("{base}/environments/{environment}"),
                Some(body),
            )
            .await
            .map(Structured)
    }

    #[tool(
        description = "Set an environment variable, project-wide or in one environment. It \
                       applies to the next deployment. Values you pass are visible to you; for \
                       a secret value nobody should see, use `generate_secret`.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn set_env_var(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<SetEnvVarArgs>,
    ) -> Result<Structured, ApiError> {
        let path = env_var_path(&args.project, &args.key, "", args.environment.as_deref())?;
        self.dispatcher
            .call(
                &principal,
                Method::PUT,
                &path,
                Some(json!({"value": args.value, "is_secret": args.secret})),
            )
            .await
            .map(Structured)
    }

    #[tool(
        description = "Delete an environment variable. Running deployments keep theirs; the \
                       next deployment goes without it.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn delete_env_var(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<EnvVarArgs>,
    ) -> Result<Structured, ApiError> {
        let path = env_var_path(&args.project, &args.key, "", args.environment.as_deref())?;
        self.dispatcher
            .call(&principal, Method::DELETE, &path, None::<()>)
            .await
            .map(|_| json!({"deleted": args.key}))
            .map(Structured)
    }

    #[tool(
        description = "Generate a random secret (signing key, session secret, password, ...) \
                       and store it as a protected secret variable. Rise generates the value; \
                       it is never shown to you or anyone, only injected into deployments. \
                       Refuses an existing key unless `overwrite` is set.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn generate_secret(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<GenerateSecretArgs>,
    ) -> Result<Structured, ApiError> {
        let format = args.format.unwrap_or_default();
        let path = env_var_path(
            &args.project,
            &args.key,
            "/generate",
            args.environment.as_deref(),
        )?;
        self.dispatcher
            .call(
                &principal,
                Method::POST,
                &path,
                Some(json!({"format": format, "overwrite": args.overwrite})),
            )
            .await
            .map(Structured)
    }

    #[tool(
        description = "Delete a service account. CI pipelines using it can no longer deploy.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn delete_service_account(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<ServiceAccountArgs>,
    ) -> Result<Structured, ApiError> {
        let path = self
            .dispatcher
            .service_account_path(&principal, &args.project, &args.service_account)
            .await?;
        self.dispatcher
            .call(&principal, Method::DELETE, &path, None::<()>)
            .await
            .map(|_| json!({"deleted": args.service_account}))
            .map(Structured)
    }

    #[tool(
        description = "Add a custom domain to a project. Returns the DNS records to create; \
                       Rise verifies them and provisions TLS.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn add_domain(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<DomainArgs>,
    ) -> Result<Structured, ApiError> {
        let base = project_path(&args.project, "")?;
        self.dispatcher
            .call(
                &principal,
                Method::POST,
                &format!("{base}/domains"),
                Some(compact(&[
                    ("domain", Some(json!(args.domain))),
                    ("environment", args.environment.map(Value::from)),
                ])),
            )
            .await
            .map(Structured)
    }

    #[tool(
        description = "Remove a custom domain from a project. The app stops answering on it.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn remove_domain(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<DomainArgs>,
    ) -> Result<Structured, ApiError> {
        let path = project_path(
            &args.project,
            &format!("/domains/{}", segment("domain", &args.domain)?),
        )?;
        self.dispatcher
            .call(&principal, Method::DELETE, &path, None::<()>)
            .await
            .map(|_| json!({"removed": args.domain}))
            .map(Structured)
    }

    #[tool(
        description = "Stop a running deployment.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn stop_deployment(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<DeploymentArgs>,
    ) -> Result<Structured, ApiError> {
        let path = format!(
            "{}/stop",
            deployment_path(&args.project, &args.deployment_id)?
        );
        self.dispatcher
            .call(&principal, Method::POST, &path, None::<()>)
            .await
            .map(Structured)
    }

    #[tool(
        description = "Stop every deployment in a deployment group (e.g. a pull-request preview).",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn stop_deployment_group(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<StopGroupArgs>,
    ) -> Result<Structured, ApiError> {
        let group = query(&[("group", Some(args.group.as_str()))]);
        let path = project_path(&args.project, &format!("/deployments/stop{group}"))?;
        self.dispatcher
            .call(&principal, Method::POST, &path, None::<()>)
            .await
            .map(Structured)
    }

    #[tool(
        description = "Roll back: redeploy an earlier deployment's image in its environment and \
                       group, with the variables it ran with (not the project's current ones). \
                       Only a deployment that was healthy there can be restored.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn rollback_deployment(
        &self,
        principal: ConnectorPrincipal,
        Parameters(args): Parameters<DeploymentArgs>,
    ) -> Result<Structured, ApiError> {
        let source = self
            .dispatcher
            .get(
                &principal,
                &deployment_path(&args.project, &args.deployment_id)?,
            )
            .await?;
        // Restore into the source's own environment and group: anything
        // else would be a promotion, which needs `deploy`.
        self.dispatcher
            .call(
                &principal,
                Method::POST,
                "/deployments",
                Some(compact(&[
                    ("project", Some(json!(args.project))),
                    ("from_deployment", Some(json!(args.deployment_id))),
                    ("use_source_env_vars", Some(json!(true))),
                    ("environment", source.get("environment").cloned()),
                    ("group", source.get("deployment_group").cloned()),
                ])),
            )
            .await
            .map(Structured)
    }
}

impl RiseMcp {
    async fn create_project_inner(
        &self,
        principal: &ConnectorPrincipal,
        args: CreateProjectArgs,
    ) -> Result<Value, ApiError> {
        let live = &principal.0;
        let owner = match args.owner.as_deref() {
            None => json!({"user": live.user.id.to_string()}),
            Some(owner) => {
                let team = owner.strip_prefix("team:").ok_or_else(|| {
                    ApiError::invalid("A connector creates projects for the user or `team:<name>`")
                })?;
                let teams = self.dispatcher.get(principal, "/teams").await?;
                let id = teams
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|t| t.get("name").and_then(Value::as_str) == Some(team))
                    .and_then(|t| t.get("id").cloned())
                    .ok_or_else(|| {
                        ApiError::new(StatusCode::NOT_FOUND, format!("Team '{team}' not found"))
                    })?;
                json!({ "team": id })
            }
        };
        let body = compact(&[
            ("name", Some(json!(args.name))),
            (
                "access_class",
                Some(json!(args.access_class.as_deref().unwrap_or("public"))),
            ),
            ("owner", Some(owner)),
            ("source_url", args.source_url.map(Value::from)),
        ]);
        let created = self
            .dispatcher
            .call(principal, Method::POST, "/projects", Some(body))
            .await?;
        let name = created
            .pointer("/project/name")
            .and_then(Value::as_str)
            .unwrap_or(&args.name)
            .to_string();
        let grant_note = match self.grow_grant(principal, &name).await {
            Ok(()) => None,
            Err(error) => {
                tracing::warn!(
                    grant = %live.grant.id,
                    project = %name,
                    "Failed to add a created project to its connector grant: {error:?}"
                );
                Some(format!(
                    "The project was created, but this connection could not be given \
                     access to it ({}). Reconnect to manage it.",
                    error.message
                ))
            }
        };
        Ok(json!({
            "project": created.get("project"),
            "rise_toml": format!("version = 1\n\n[project]\nname = \"{name}\"\n"),
            "note": grant_note,
        }))
    }

    /// Add a project the connector created to its grant's ceiling, with the
    /// preset the user approved for such projects (ADR-0007 §4.1). A full
    /// grant already reaches it.
    async fn grow_grant(
        &self,
        principal: &ConnectorPrincipal,
        project: &str,
    ) -> Result<(), ApiError> {
        let live = &principal.0;
        if live.grant.authorization_details.is_none() {
            return Ok(());
        }
        let preset: Preset = live
            .grant
            .create_projects
            .as_deref()
            .and_then(Preset::from_name)
            .ok_or_else(|| ApiError::invalid("This connection may not create projects"))?;
        let request = AccessRequest::Restricted {
            grants: vec![Grant {
                project: project.to_string(),
                environment: None,
                preset: Some(preset),
                permissions: Vec::new(),
            }],
        };
        let added = compile_grant(&self.state, &live.user, &request)
            .await?
            .unwrap_or_default();
        connector_grants::extend_details(&self.state.db_pool, live.grant.id, &json!(added))
            .await
            .map_err(ApiError::internal)?;
        self.state.connector.grants.invalidate(live.grant.id).await;
        Ok(())
    }
}
