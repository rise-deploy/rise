//! Tools that change things (ADR-0007 phase 2): projects, environments,
//! variables and generated secrets, service accounts, domains, and operating
//! existing deployments. Deploying new code is not among them.

use super::{deployment_path, principal, respond, RiseMcp};
use crate::db::connector_grants;
use crate::server::auth::session_scope::compile_grant;
use crate::server::connector::auth::ConnectorPrincipal;
use crate::server::connector::dispatch::{query, segment, ApiError};
use crate::server::env_vars::generate::SecretFormat;
use axum::http::{Method, StatusCode};
use rise_backend_auth::session_scope::{AccessRequest, Grant, Preset};
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::schemars::{self, JsonSchema};
use rmcp::{tool, tool_router, ErrorData};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

type Parts = axum::http::request::Parts;

/// How often a grant's ceiling update is retried when another update raced it.
const GRANT_UPDATE_ATTEMPTS: usize = 3;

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

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EnvironmentArgs {
    /// Project name.
    pub project: String,
    /// Environment name.
    pub environment: String,
    /// Whether this is a production environment.
    #[serde(default)]
    pub is_production: Option<bool>,
    /// Display color, e.g. `green`, `blue`, `amber`.
    #[serde(default)]
    pub color: Option<String>,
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
    pub format: Option<SecretFormatArg>,
    /// Replace an existing variable (rotates the secret for the next deployment).
    #[serde(default)]
    pub overwrite: bool,
}

/// A generated secret's format.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SecretFormatArg {
    /// Random bytes, encoded.
    Bytes {
        /// 16 to 128 bytes. Default 32.
        #[serde(default)]
        length: Option<usize>,
        /// `hex`, `base64` or `base64url` (default).
        #[serde(default)]
        encoding: Option<String>,
    },
    /// A random UUID.
    Uuid,
    /// A password.
    Password {
        /// 12 to 128 characters. Default 32.
        #[serde(default)]
        length: Option<usize>,
        /// `alphanumeric` (default) or `ascii-printable`.
        #[serde(default)]
        charset: Option<String>,
    },
}

impl SecretFormatArg {
    fn to_format(&self) -> Result<SecretFormat, ApiError> {
        let mut value = serde_json::to_value(match self {
            Self::Bytes { length, encoding } => {
                json!({"kind": "bytes", "length": length, "encoding": encoding})
            }
            Self::Uuid => json!({"kind": "uuid"}),
            Self::Password { length, charset } => {
                json!({"kind": "password", "length": length, "charset": charset})
            }
        })
        .unwrap_or_default();
        // Absent fields take the format's defaults.
        if let Some(object) = value.as_object_mut() {
            object.retain(|_, v| !v.is_null());
        }
        serde_json::from_value(value)
            .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("Invalid format: {e}")))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateServiceAccountArgs {
    /// Project name.
    pub project: String,
    /// OIDC issuer of the CI system's tokens, e.g.
    /// `https://token.actions.githubusercontent.com` or `https://gitlab.com`.
    pub issuer_url: String,
    /// Claims a token must carry, e.g. `{"repository": "org/repo"}`. Must
    /// include `aud` and at least one other claim.
    pub claims: HashMap<String, String>,
    /// Environments it may deploy to; all when absent.
    #[serde(default)]
    pub allowed_environments: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateServiceAccountArgs {
    /// Project name.
    pub project: String,
    /// The service account's email (or ID), as `list_service_accounts` shows.
    pub service_account: String,
    #[serde(default)]
    pub issuer_url: Option<String>,
    /// Replaces the required claims.
    #[serde(default)]
    pub claims: Option<HashMap<String, String>>,
    /// Replaces the allowed environments; an empty list allows all.
    #[serde(default)]
    pub allowed_environments: Option<Vec<String>>,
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
pub struct StopDeploymentArgs {
    /// Project name.
    pub project: String,
    /// Deployment ID, as listed by `list_deployments`.
    pub deployment_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StopGroupArgs {
    /// Project name.
    pub project: String,
    /// Deployment group, e.g. `default` or `pr-123`.
    pub group: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RollbackArgs {
    /// Project name.
    pub project: String,
    /// The earlier deployment to restore. It must have been healthy before,
    /// in the environment it is restored to.
    pub deployment_id: String,
}

fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, message)
}

/// `body` with `None` fields left out.
fn compact(pairs: &[(&str, Option<Value>)]) -> Value {
    Value::Object(
        pairs
            .iter()
            .filter_map(|(k, v)| v.clone().map(|v| (k.to_string(), v)))
            .collect::<Map<_, _>>(),
    )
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
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<CreateProjectArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        respond(self.create_project_inner(&principal, args).await)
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
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<UpdateProjectArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let project = segment("project", &args.project)?;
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
                .call(
                    &principal,
                    Method::PUT,
                    &format!("/projects/{project}"),
                    Some(body),
                )
                .await
        }
        .await;
        respond(result)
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
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<EnvironmentArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let project = segment("project", &args.project)?;
            let body = compact(&[
                ("name", Some(json!(args.environment))),
                ("is_production", args.is_production.map(Value::from)),
                ("color", args.color.map(Value::from)),
                (
                    "primary_deployment_group",
                    args.primary_deployment_group.map(Value::from),
                ),
            ]);
            self.dispatcher
                .call(
                    &principal,
                    Method::POST,
                    &format!("/projects/{project}/environments"),
                    Some(body),
                )
                .await
        }
        .await;
        respond(result)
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
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<EnvironmentArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let project = segment("project", &args.project)?;
            let environment = segment("environment", &args.environment)?;
            let body = compact(&[
                ("is_production", args.is_production.map(Value::from)),
                ("color", args.color.map(Value::from)),
                (
                    "primary_deployment_group",
                    args.primary_deployment_group.map(Value::from),
                ),
            ]);
            self.dispatcher
                .call(
                    &principal,
                    Method::PATCH,
                    &format!("/projects/{project}/environments/{environment}"),
                    Some(body),
                )
                .await
        }
        .await;
        respond(result)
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
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<SetEnvVarArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let path = format!(
                "/projects/{}/env/{}{}",
                segment("project", &args.project)?,
                segment("key", &args.key)?,
                query(&[("environment", args.environment.as_deref())])
            );
            self.dispatcher
                .call(
                    &principal,
                    Method::PUT,
                    &path,
                    Some(json!({"value": args.value, "is_secret": args.secret})),
                )
                .await
        }
        .await;
        respond(result)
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
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<EnvVarArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let path = format!(
                "/projects/{}/env/{}{}",
                segment("project", &args.project)?,
                segment("key", &args.key)?,
                query(&[("environment", args.environment.as_deref())])
            );
            self.dispatcher
                .call(&principal, Method::DELETE, &path, None::<()>)
                .await
                .map(|_| json!({"deleted": args.key}))
        }
        .await;
        respond(result)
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
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<GenerateSecretArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let format = match &args.format {
                Some(format) => format.to_format()?,
                None => SecretFormat::default(),
            };
            let path = format!(
                "/projects/{}/env/{}/generate{}",
                segment("project", &args.project)?,
                segment("key", &args.key)?,
                query(&[("environment", args.environment.as_deref())])
            );
            self.dispatcher
                .call(
                    &principal,
                    Method::POST,
                    &path,
                    Some(json!({"format": format, "overwrite": args.overwrite})),
                )
                .await
        }
        .await;
        respond(result)
    }

    #[tool(
        description = "Create a service account: lets a CI system (GitHub Actions, GitLab CI, \
                       ...) deploy the project with its own OIDC tokens, no stored secret.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn create_service_account(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<CreateServiceAccountArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let project = segment("project", &args.project)?;
            self.dispatcher
                .call(
                    &principal,
                    Method::POST,
                    &format!("/projects/{project}/service-accounts"),
                    Some(json!({
                        "issuer_url": args.issuer_url,
                        "claims": args.claims,
                        "allowed_environments": args.allowed_environments,
                    })),
                )
                .await
        }
        .await;
        respond(result)
    }

    #[tool(
        description = "Change a service account's issuer, required claims or allowed environments.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn update_service_account(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<UpdateServiceAccountArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let path = self
                .service_account_path(&principal, &args.project, &args.service_account)
                .await?;
            let allowed = args.allowed_environments.map(|environments| {
                if environments.is_empty() {
                    Value::Null
                } else {
                    json!(environments)
                }
            });
            let body = compact(&[
                ("issuer_url", args.issuer_url.map(Value::from)),
                ("claims", args.claims.map(|c| json!(c))),
                ("allowed_environments", allowed),
            ]);
            self.dispatcher
                .call(&principal, Method::PUT, &path, Some(body))
                .await
        }
        .await;
        respond(result)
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
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<ServiceAccountArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let path = self
                .service_account_path(&principal, &args.project, &args.service_account)
                .await?;
            self.dispatcher
                .call(&principal, Method::DELETE, &path, None::<()>)
                .await
                .map(|_| json!({"deleted": args.service_account}))
        }
        .await;
        respond(result)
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
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<DomainArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let project = segment("project", &args.project)?;
            self.dispatcher
                .call(
                    &principal,
                    Method::POST,
                    &format!("/projects/{project}/domains"),
                    Some(compact(&[
                        ("domain", Some(json!(args.domain))),
                        ("environment", args.environment.map(Value::from)),
                    ])),
                )
                .await
        }
        .await;
        respond(result)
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
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<DomainArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let path = format!(
                "/projects/{}/domains/{}",
                segment("project", &args.project)?,
                segment("domain", &args.domain)?
            );
            self.dispatcher
                .call(&principal, Method::DELETE, &path, None::<()>)
                .await
                .map(|_| json!({"removed": args.domain}))
        }
        .await;
        respond(result)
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
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<StopDeploymentArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let path = format!(
                "{}/stop",
                deployment_path(&args.project, &args.deployment_id)?
            );
            self.dispatcher
                .call(&principal, Method::POST, &path, None::<()>)
                .await
        }
        .await;
        respond(result)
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
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<StopGroupArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
            let path = format!(
                "/projects/{}/deployments/stop{}",
                segment("project", &args.project)?,
                query(&[("group", Some(args.group.as_str()))])
            );
            self.dispatcher
                .call(&principal, Method::POST, &path, None::<()>)
                .await
        }
        .await;
        respond(result)
    }

    #[tool(
        description = "Roll back: redeploy an earlier deployment's image in its environment and \
                       group, with the project's current variables. Only a deployment that was \
                       healthy there can be restored.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn rollback_deployment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<RollbackArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let principal = principal(&parts)?;
        let result = async {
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
                        ("environment", source.get("environment").cloned()),
                        ("group", source.get("deployment_group").cloned()),
                    ])),
                )
                .await
        }
        .await;
        respond(result)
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
                    bad_request("A connector creates projects for the user or `team:<name>`")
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
        let internal = |e: anyhow::Error| {
            tracing::error!("Connector grant update failed: {e:?}");
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        };
        let preset: Preset = live
            .grant
            .create_projects
            .as_deref()
            .and_then(|name| serde_json::from_value(json!(name)).ok())
            .ok_or_else(|| bad_request("This connection may not create projects"))?;
        let request = AccessRequest::Restricted {
            grants: vec![Grant {
                project: project.to_string(),
                environment: None,
                preset: Some(preset),
                permissions: Vec::new(),
            }],
        };
        let added = compile_grant(&self.state, &live.user, &request)
            .await
            .map_err(|e| ApiError::new(e.status, e.message))?
            .unwrap_or_default();
        for _ in 0..GRANT_UPDATE_ATTEMPTS {
            let grant = connector_grants::find(&self.state.db_pool, live.grant.id)
                .await
                .map_err(internal)?
                .ok_or_else(|| {
                    ApiError::new(StatusCode::UNAUTHORIZED, "The connection was revoked")
                })?;
            let Some(expected) = grant.authorization_details else {
                return Ok(());
            };
            let mut details = expected.as_array().cloned().unwrap_or_default();
            details.extend(added.iter().cloned());
            if connector_grants::replace_details_if_unchanged(
                &self.state.db_pool,
                grant.id,
                &expected,
                &Value::Array(details),
            )
            .await
            .map_err(internal)?
            {
                self.state.connector.grants.invalidate(grant.id).await;
                return Ok(());
            }
        }
        Err(ApiError::new(
            StatusCode::CONFLICT,
            "the connection's access changed concurrently",
        ))
    }

    /// The path of a service account named by email or ID.
    async fn service_account_path(
        &self,
        principal: &ConnectorPrincipal,
        project: &str,
        service_account: &str,
    ) -> Result<String, ApiError> {
        let project = segment("project", project)?;
        let base = format!("/projects/{project}/service-accounts");
        let listed = self.dispatcher.get(principal, &base).await?;
        let accounts = listed
            .get("service_accounts")
            .unwrap_or(&listed)
            .as_array()
            .cloned()
            .unwrap_or_default();
        let id = accounts
            .iter()
            .find(|sa| {
                sa.get("email").and_then(Value::as_str) == Some(service_account)
                    || sa.get("id").and_then(Value::as_str) == Some(service_account)
            })
            .and_then(|sa| sa.get("id").and_then(Value::as_str))
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::NOT_FOUND,
                    format!("Service account '{service_account}' not found in '{project}'"),
                )
            })?;
        Ok(format!("{base}/{}", segment("service account ID", id)?))
    }
}
