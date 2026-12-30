pub mod auth;
#[cfg(feature = "backend")]
pub mod authz;
#[cfg(feature = "backend")]
pub mod bootstrap;
pub mod client_ip;
pub mod connector;
pub mod custom_domains;
pub mod deployment;
#[cfg(feature = "backend")]
pub mod ecr;
pub mod encryption;
pub mod env_vars;
pub mod environments;
pub mod error;
pub mod extensions;
pub mod frontend;
pub mod middleware;
pub mod oci;
#[cfg(feature = "backend")]
pub mod organizations;
pub mod platform;
#[cfg(feature = "backend")]
pub mod policy_seed;
pub mod project;
pub mod quickstart;
pub mod rate_limit;
pub mod registry;
#[cfg(feature = "backend")]
pub mod resources;
pub mod service_accounts;
pub mod settings;
pub mod ssrf;
pub mod state;
pub mod team;
pub mod workload_tokens;

#[cfg(test)]
mod platform_route_guard_tests;

use anyhow::Result;
use axum::{extract::Request, middleware as axum_middleware, response::Response, Router};
use state::{AppState, ControllerState};
use std::sync::Arc;
use tower::ServiceBuilder;
use tower_http::{classify::ServerErrorsFailureClass, trace::TraceLayer};
use tracing::{info, Span};

/// Every route that sits behind authentication and platform access.
///
/// Authentication is two-phase for service accounts: `auth_middleware` admits a
/// JWKS-valid external token without knowing which project it is for, so each
/// handler here must resolve the caller itself (`AuthContext::user` or
/// `AuthContext::resolve_for_project`) before it acts. The
/// `platform_route_guard_tests` module drives an unresolvable external token
/// through every route this function registers; add a route here and it fails
/// until the new route is covered there.
pub(crate) fn platform_route_tree() -> Router<AppState> {
    Router::new()
        .merge(auth::routes::platform_routes())
        .merge(custom_domains::routes())
        .merge(project::routes::routes())
        .merge(team::routes::team_routes())
        .merge(registry::routes::routes())
        .merge(deployment::routes::deployment_routes())
        .merge(service_accounts::routes::routes())
        .merge(env_vars::routes::routes())
        .merge(environments::routes::routes())
        .merge(extensions::routes::routes())
        .merge(encryption::routes::routes())
        .merge(quickstart::routes::routes())
        .merge(connector::platform_routes())
}

/// The platform routes with every layer they run behind (`auth_middleware`,
/// then `platform_access_middleware`, then the scoped-session guard).
pub(crate) fn platform_routes(state: &AppState) -> Router<AppState> {
    layered_platform_routes(state, |routes| {
        // Apply auth middleware (runs first)
        routes.route_layer(axum_middleware::from_fn_with_state(
            state.clone(),
            auth::middleware::auth_middleware,
        ))
    })
}

/// [`platform_routes`] with the outermost (authentication) layer supplied by
/// the caller, so a test can stand in for `auth_middleware` and keep every
/// other layer.
pub(crate) fn layered_platform_routes(
    state: &AppState,
    authenticate: impl FnOnce(Router<AppState>) -> Router<AppState>,
) -> Router<AppState> {
    let routes = platform_route_tree()
        // Scoped sessions (ADR-0006) are checked last, before the handler
        .route_layer(axum_middleware::from_fn_with_state(
            state.clone(),
            auth::session_scope::scope_guard,
        ))
        // Apply platform access middleware (runs second, after auth)
        .route_layer(axum_middleware::from_fn_with_state(
            state.clone(),
            auth::middleware::platform_access_middleware,
        ));
    authenticate(routes)
}

fn http_request_span(request: &Request) -> Span {
    tracing::debug_span!(
        "request",
        method = %request.method(),
        path = %request.uri().path(),
        version = ?request.version()
    )
}

/// Build the standard trace layer used for request logging on both the main
/// server and the internal webhook listener.
macro_rules! trace_layer {
    () => {
        TraceLayer::new_for_http()
            .make_span_with(http_request_span)
            .on_request(|request: &Request, _span: &Span| {
                let request_id = request
                    .extensions()
                    .get::<self::middleware::RequestId>()
                    .map(|rid| rid.0);
                let path = request.uri().path();
                tracing::info!(
                    method = %request.method(),
                    path = %path,
                    request_id = ?request_id,
                    "request started"
                );
            })
            .on_response(
                |response: &Response, latency: std::time::Duration, _span: &Span| {
                    let status = response.status();
                    let latency_ms = latency.as_millis();
                    let request_id = response
                        .headers()
                        .get("x-request-id")
                        .and_then(|h| h.to_str().ok());

                    if status.is_server_error() {
                        tracing::error!(
                            status = %status,
                            latency_ms = %latency_ms,
                            request_id = ?request_id,
                            "request completed with server error"
                        );
                    } else if status.is_client_error() {
                        tracing::warn!(
                            status = %status,
                            latency_ms = %latency_ms,
                            request_id = ?request_id,
                            "request completed with client error"
                        );
                    } else {
                        tracing::info!(
                            status = %status,
                            latency_ms = %latency_ms,
                            request_id = ?request_id,
                            "request completed successfully"
                        );
                    }
                },
            )
            .on_failure(
                |failure: ServerErrorsFailureClass,
                 latency: std::time::Duration,
                 _span: &Span| {
                    let latency_ms = latency.as_millis();
                    tracing::error!(
                        classification = ?failure,
                        latency_ms = %latency_ms,
                        "request failed unexpectedly"
                    );
                },
            )
    };
}

/// Everything served under `/api/v1`. The live server nests it there; the MCP
/// connector's dispatcher serves the same tree in-process (ADR-0007 §5), so a
/// tool call meets exactly the authentication, platform-access and scope
/// checks an HTTP request does.
pub(crate) fn api_router(state: &AppState) -> Router<AppState> {
    // Public routes (no authentication)
    #[allow(unused_mut)]
    let mut public_routes = Router::new()
        .route("/health", axum::routing::get(health_check))
        .route("/version", axum::routing::get(version_info))
        .route(
            "/schema/rise-toml/v1",
            axum::routing::get(rise_toml_schema_v1_redirect),
        )
        // Platform capabilities are non-sensitive and must be reachable by
        // project service accounts (which have no project context here), so the
        // route is public.
        .merge(platform::routes::routes())
        .merge(auth::routes::public_routes())
        // RFC 8693 token exchange — the source token is the credential, so the
        // endpoint is public.
        .merge(auth::exchange::routes::routes())
        .merge(workload_tokens::routes::routes())
        // The Rise UI's OAuth extension test; the handlers authenticate the
        // session cookie themselves.
        .merge(extensions::providers::oauth::routes::test_flow_routes());

    // The generic resource API carries its own authentication and
    // platform-access layers: they are the platform-wide ones, except that a
    // workload token exchange at a `/token` subresource reaches its handler
    // without a Rise credential (ADR-0001 §7).
    #[cfg(feature = "backend")]
    {
        public_routes = public_routes.merge(resources::routes::routes(state.clone()));
    }

    // Auth-only routes (require authentication but NOT platform access)
    let auth_only_routes = Router::new()
        .route("/logs/capabilities", axum::routing::get(logs_capabilities))
        .merge(auth::routes::auth_only_routes())
        // Scoped sessions (ADR-0006) are checked after authentication.
        .route_layer(axum_middleware::from_fn_with_state(
            state.clone(),
            auth::session_scope::scope_guard,
        ))
        // Apply auth middleware only
        .route_layer(axum_middleware::from_fn_with_state(
            state.clone(),
            auth::middleware::auth_middleware,
        ));

    // Platform routes (require authentication AND platform access)
    let platform_routes = platform_routes(state);

    public_routes.merge(auth_only_routes).merge(platform_routes)
}

/// Run the HTTP server process with all enabled controllers
pub async fn run_server(settings: settings::Settings) -> Result<()> {
    let state = AppState::new(&settings).await?;

    // Construct ControllerState from AppState components for sharing with controllers
    let controller_state = ControllerState {
        db_pool: state.db_pool.clone(),
        encryption_provider: state.encryption_provider.clone(),
        deployment_retention: settings.deployment_retention.clone(),
        mcp_settings: state.mcp_settings.clone(),
    };

    // Reconcile RiseProject CRDs as a background task — see
    // `backfill_rise_projects` for the full set of scenarios. The task is
    // non-blocking so the HTTP server starts immediately; projects are upserted
    // at a steady rate to avoid flooding the Kubernetes API and Metacontroller.
    #[cfg(feature = "backend")]
    if let Some(ref kube_client) = state.kube_client {
        use settings::DeploymentControllerSettings;
        let interval_ms = match &settings.deployment_controller {
            Some(DeploymentControllerSettings::Kubernetes {
                crd_upsert_interval_ms,
                ..
            }) => *crd_upsert_interval_ms,
            _ => 1000,
        };
        let kube_client = kube_client.clone();
        let deployment_store = state.deployment_store.clone();
        let controller_class = state.deployment_controller_class_name.clone();
        tokio::spawn(async move {
            if let Err(e) = deployment::crd::backfill_rise_projects(
                &kube_client,
                deployment_store.as_ref(),
                controller_class.as_deref(),
                std::time::Duration::from_millis(interval_ms),
            )
            .await
            {
                tracing::warn!("Failed to backfill RiseProject CRDs: {:?}", e);
            }
        });
    }

    // Spawn enabled controllers as background tasks
    let mut controller_handles = vec![];

    // Cooperative shutdown signal for all background controllers and extension
    // loops. Created in `AppState::new` (extensions start there) and shared here.
    let shutdown = state.shutdown.clone();

    // Cancel the shared token the moment a SIGINT/SIGTERM arrives, so the HTTP
    // drain and the controllers'/extensions' lease release proceed concurrently
    // — rather than the controllers holding their leases for the whole HTTP
    // drain and only stopping once `axum::serve` returns.
    {
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            shutdown_signal().await;
            info!("Shutdown signal received; stopping background tasks");
            shutdown.cancel();
        });
    }

    // Start project controller (always enabled)
    info!("Starting project controller");
    let controller_state_clone = controller_state.clone();
    let shutdown_clone = shutdown.clone();
    let handle = tokio::spawn(async move {
        if let Err(e) =
            project::ProjectController::run(Arc::new(controller_state_clone), shutdown_clone).await
        {
            tracing::error!("Project controller error: {:#}", e);
        }
    });
    controller_handles.push(handle);

    // Start ECR controller if ECR registry is configured (requires aws feature)
    #[cfg(feature = "backend")]
    if let Some(settings::RegistrySettings::Ecr { .. }) = &settings.registry {
        info!("Starting ECR controller");
        let settings_clone = settings.clone();
        let controller_state_clone = controller_state.clone();
        let shutdown_clone = shutdown.clone();
        let handle = tokio::spawn(async move {
            if let Err(e) =
                run_ecr_controller_loop(controller_state_clone, settings_clone, shutdown_clone)
                    .await
            {
                tracing::error!("ECR controller error: {:#}", e);
            }
        });
        controller_handles.push(handle);
    }

    // Start the resource GC worker. Always on under the backend feature: the
    // worker drains tombstoned rows produced by cascading deletes; without it,
    // tombstoned subtrees never collect. A small wrapper task awaits the
    // shutdown signal and releases the leader lease so a peer replica can
    // acquire immediately rather than waiting for the lease TTL to decay.
    #[cfg(feature = "backend")]
    {
        info!("Starting resource GC controller");
        let store = state.resource_store.clone();
        let pool = state.db_pool.clone();
        let gc_settings = settings.resource_gc.clone().unwrap_or_default();
        let shutdown_clone = shutdown.clone();
        let handle = tokio::spawn(async move {
            if let Err(e) =
                resources::gc::ResourceGcController::run(pool, store, gc_settings, shutdown_clone)
                    .await
            {
                tracing::error!("Resource GC controller error: {:#}", e);
            }
        });
        controller_handles.push(handle);
    }

    // Start the workload-identity refresh controller (Kubernetes only). It
    // periodically resyncs RiseProjects so the sync webhook re-mints pre-minted
    // identity tokens before they expire — Metacontroller won't resync a steady
    // project on its own, so without this a long-lived pod's identity file token
    // would never refresh. (Docker re-mints via its own reconcile loop.)
    #[cfg(feature = "backend")]
    if let Some(kube_client) = state.kube_client.clone() {
        info!("Starting workload-identity refresh controller");
        let db_pool = state.db_pool.clone();
        let ttl = state.identity_token_ttl_seconds;
        let shutdown_clone = shutdown.clone();
        let handle = tokio::spawn(async move {
            let controller = deployment::identity_refresh::IdentityRefreshController::new(
                kube_client,
                db_pool,
                ttl,
            );
            if let Err(e) = controller.run(shutdown_clone).await {
                tracing::error!("Identity refresh controller error: {:#}", e);
            }
        });
        controller_handles.push(handle);
    }

    // Start Entra active sync if configured
    if let Some(settings::ActiveSyncSource::Entra) = &settings.auth.active_sync_source {
        info!("Starting Entra ID active sync");
        let pool = state.db_pool.clone();
        let auth_settings = settings.auth.clone();
        let default_organization_uid = state.default_organization_uid;
        let shutdown_clone = shutdown.clone();
        let handle = tokio::spawn(async move {
            auth::entra_sync::run_entra_sync_loop(
                pool,
                auth_settings,
                default_organization_uid,
                shutdown_clone,
            )
            .await;
        });
        controller_handles.push(handle);
    }

    let api_routes = api_router(&state);

    let mut app = Router::new()
        .nest("/api/v1", api_routes)
        // Well-known routes at root level (per OIDC spec)
        .merge(auth::routes::well_known_routes())
        // Root-level auth routes for custom domain support via Ingress routing
        .merge(auth::routes::rise_auth_routes())
        // OAuth extension relay at root level (before frontend fallback)
        .merge(extensions::providers::oauth::routes::relay_routes(&state));
    // The MCP connector's discovery documents and OAuth endpoints (ADR-0007).
    if state.mcp_settings.enabled {
        info!(
            "MCP connector enabled at {}",
            connector::resource_url(&state.public_url)
        );
        app = app
            .merge(connector::root_routes())
            .merge(connector::mcp_routes(&state));
    }
    let app = app
        .merge(frontend::routes::docs_routes())
        .merge(frontend::routes::frontend_routes())
        .with_state(state.clone())
        .layer(
            ServiceBuilder::new()
                // TraceLayer is added first so it wraps inner; request_id_middleware
                // is added last so it runs outermost (inserts RequestId before TraceLayer reads it)
                .layer(trace_layer!())
                .layer(axum_middleware::from_fn(
                    self::middleware::request_id_middleware,
                )),
        )
        // Every page this listener serves — UI, sign-in, device approval, and
        // the `/.rise/auth/*` pages on app hosts — refuses to be framed.
        .layer(axum_middleware::from_fn(
            self::middleware::frame_protection_middleware,
        ))
        // Resolves the client address once per request from the TCP peer and
        // `server.trusted_proxies`; handlers read it as `ClientIp`.
        .layer(axum_middleware::from_fn_with_state(
            Arc::new(settings.server.trusted_proxies.clone()),
            client_ip::client_ip_middleware,
        ));

    let addr = format!("{}:{}", settings.server.host, settings.server.port);
    info!("HTTP server listening on http://{}", addr);
    let listener = tokio::net::TcpListener::bind(&addr).await?;

    // Docker and ECS expose the Traefik HTTP-provider snapshot on a separate
    // network-only listener. The shipped Compose/Terraform networking admits
    // Traefik to this port and never publishes it at the edge.
    #[cfg(feature = "backend")]
    let traefik_config_handle = if matches!(
        &settings.deployment_controller,
        Some(settings::DeploymentControllerSettings::Docker { .. })
            | Some(settings::DeploymentControllerSettings::Ecs { .. })
    ) {
        if state
            .traefik_http_provider
            .as_ref()
            .is_some_and(|provider| provider.config_secret.is_none())
            && !settings.server.allow_insecure_development_keys
        {
            tracing::warn!(
                "deployment_controller.traefik_config_secret is not set: the Traefik \
                 configuration endpoint serves every deployment's routing topology \
                 without authentication. Set it (and the matching Traefik provider \
                 header) unless port 3001 is reachable only by Traefik."
            );
        }
        let config_app = Router::new()
            .route(
                "/internal/traefik/config",
                axum::routing::get(traefik_dynamic_config),
            )
            .with_state(state.clone())
            .layer(trace_layer!())
            .layer(axum_middleware::from_fn(
                self::middleware::request_id_middleware,
            ));
        let config_addr = format!("{}:{}", settings.server.host, 3001);
        info!("Traefik configuration listener on http://{}", config_addr);
        let config_listener = tokio::net::TcpListener::bind(&config_addr).await?;
        let config_shutdown = shutdown.clone();
        Some(tokio::spawn(async move {
            axum::serve(config_listener, config_app)
                .with_graceful_shutdown(async move { config_shutdown.cancelled().await })
                .await
        }))
    } else {
        None
    };

    // Spawn internal webhook listener for Metacontroller (separate port, authenticated by token or pod IP)
    #[cfg(feature = "backend")]
    let webhook_handle = if let (Some(port), Some(webhook_ctx)) =
        (state.metacontroller_webhook_port, state.webhook_ctx.clone())
    {
        if let Some(token_auth) = webhook_ctx.token_auth.clone() {
            let token_shutdown = shutdown.clone();
            tokio::spawn(async move { token_auth.run(token_shutdown).await });
        }

        let webhook_app = Router::new()
            .nest("/api/v1", deployment::routes::metacontroller_routes())
            .with_state(webhook_ctx)
            .layer(trace_layer!())
            .layer(axum_middleware::from_fn(
                self::middleware::request_id_middleware,
            )); // request_id_middleware outermost → inserts ID before TraceLayer reads it

        let webhook_addr = format!("{}:{}", settings.server.host, port);
        info!("Metacontroller webhook listener on http://{}", webhook_addr);
        let webhook_listener = tokio::net::TcpListener::bind(&webhook_addr).await?;

        let webhook_shutdown = shutdown.clone();
        Some(tokio::spawn(async move {
            axum::serve(
                webhook_listener,
                webhook_app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async move { webhook_shutdown.cancelled().await })
            .await
        }))
    } else {
        None
    };

    // Graceful shutdown driven off the shared token (cancelled by the signal
    // watcher above), so the HTTP drain and lease release run concurrently.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown({
        let shutdown = shutdown.clone();
        async move { shutdown.cancelled().await }
    })
    .await?;

    #[cfg(feature = "backend")]
    if let Some(handle) = webhook_handle {
        let _ = handle.await;
    }

    #[cfg(feature = "backend")]
    if let Some(handle) = traefik_config_handle {
        let _ = handle.await;
    }

    info!("HTTP server shutdown complete");

    // Wait for all controller tasks AND the extension reconciliation tasks to
    // complete. Each observes the cancelled token, breaks its loop, and releases
    // its leader lease before its handle resolves — so a peer replica can take
    // over promptly instead of waiting out the lease TTL.
    controller_handles.extend(std::mem::take(
        &mut *state.extension_handles.lock().unwrap(),
    ));
    for handle in controller_handles {
        let _ = handle.await;
    }

    Ok(())
}

/// Run the ECR controller loop (for embedding in server process)
///
/// Manages ECR repository lifecycle:
/// - Creates repositories for new projects
/// - Cleans up repositories when projects are deleted
#[cfg(feature = "backend")]
async fn run_ecr_controller_loop(
    controller_state: ControllerState,
    settings: settings::Settings,
    shutdown: tokio_util::sync::CancellationToken,
) -> Result<()> {
    use crate::server::registry::models::EcrConfig;
    use crate::server::settings::RegistrySettings;

    // Extract ECR config from registry settings
    let ecr_config = match &settings.registry {
        Some(RegistrySettings::Ecr {
            region,
            account_id,
            repo_prefix,
            push_role_arn,
            auto_remove,
            access_key_id,
            secret_access_key,
            registry_host,
        }) => EcrConfig {
            region: region.clone(),
            account_id: account_id.clone(),
            repo_prefix: repo_prefix.clone(),
            push_role_arn: push_role_arn.clone(),
            auto_remove: *auto_remove,
            access_key_id: access_key_id.clone(),
            secret_access_key: secret_access_key.clone(),
            registry_host: registry_host.clone(),
        },
        _ => {
            anyhow::bail!("ECR controller requires ECR registry configuration");
        }
    };
    let manager = Arc::new(ecr::EcrRepoManager::new(ecr_config).await?);

    info!("ECR controller started");
    ecr::EcrController::run(Arc::new(controller_state), manager, shutdown).await
}

async fn health_check() -> &'static str {
    "OK"
}

async fn version_info() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "repository": env!("CARGO_PKG_REPOSITORY"),
    }))
}

/// Whether a request may read the Traefik HTTP-provider snapshot.
///
/// With no secret configured every request is admitted. Otherwise the request
/// must carry `Authorization: Bearer <secret>`; the comparison is constant-time
/// in the token's contents.
#[cfg(feature = "backend")]
fn traefik_config_request_authorized(
    expected_secret: Option<&str>,
    headers: &axum::http::HeaderMap,
) -> bool {
    use subtle::ConstantTimeEq;

    let Some(expected) = expected_secret else {
        return true;
    };
    let Some(value) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some((scheme, presented)) = value.split_once(' ') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer")
        && bool::from(presented.as_bytes().ct_eq(expected.as_bytes()))
}

#[cfg(feature = "backend")]
async fn traefik_dynamic_config(
    axum::extract::State(state): axum::extract::State<state::AppState>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<rise_backend_traefik::dynamic::DynamicConfig>, axum::http::StatusCode> {
    let expected_secret = state
        .traefik_http_provider
        .as_ref()
        .and_then(|provider| provider.config_secret.as_deref());
    if !traefik_config_request_authorized(expected_secret, &headers) {
        return Err(axum::http::StatusCode::UNAUTHORIZED);
    }
    build_traefik_dynamic_config(&state)
        .await
        .map(axum::Json)
        .map_err(|error| {
            tracing::error!("Failed to build Traefik configuration snapshot: {error:#}");
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        })
}

#[cfg(feature = "backend")]
async fn build_traefik_dynamic_config(
    state: &state::AppState,
) -> anyhow::Result<rise_backend_traefik::dynamic::DynamicConfig> {
    use anyhow::Context;
    use rise_backend_core::DeploymentUrlBuilder;

    let provider = state
        .traefik_http_provider
        .as_ref()
        .context("Traefik HTTP provider is not configured")?;
    let production_template = state
        .production_ingress_url_template
        .clone()
        .context("production ingress URL template is not configured")?;
    let url_builder = DeploymentUrlBuilder {
        production_ingress_url_template: production_template,
        staging_ingress_url_template: state.staging_ingress_url_template.clone(),
        environment_ingress_url_template: state.environment_ingress_url_template.clone(),
        ingress_port: state.ingress_port,
        ingress_schema: state.ingress_schema.clone(),
        registry_provider: state.registry_provider.clone(),
        control_plane_hosts: state.control_plane_hosts.to_vec(),
    };
    let access_requirements = state
        .access_classes
        .iter()
        .map(|(name, class)| (name.clone(), class.access_requirement.clone()))
        .collect();
    let render_config = rise_backend_traefik::TraefikRenderConfig {
        label_namespace: &provider.label_namespace,
        controller_class: &provider.controller_class,
        traefik_entrypoint: &provider.entrypoint,
        catalog_entrypoint: "rise-catalog",
        traefik_certresolver: provider.certresolver.as_deref(),
        network: None,
        auth_backend_url: &provider.auth_backend_url,
        access_classes: &access_requirements,
    };

    // A fixed number of queries per poll, however many projects exist: every
    // active deployment install-wide, then the projects that have one and
    // their environments, custom domains and (when a controller class filters
    // them) Organization linkage, each in one batch.
    let mut deployments_by_project: std::collections::HashMap<
        uuid::Uuid,
        Vec<rise_backend_core::models::Deployment>,
    > = std::collections::HashMap::new();
    for deployment in crate::db::deployments::list_all_active(&state.db_pool).await? {
        deployments_by_project
            .entry(deployment.project_id)
            .or_default()
            .push(deployment);
    }
    if deployments_by_project.is_empty() {
        return Ok(rise_backend_traefik::dynamic::render_dynamic_route_targets(
            Vec::new(),
            &render_config,
            provider.native_provider,
        ));
    }
    let project_ids: Vec<uuid::Uuid> = deployments_by_project.keys().copied().collect();
    let mut projects = crate::db::projects::find_by_ids(&state.db_pool, &project_ids).await?;

    if !provider.controller_class.is_empty() {
        let org_uids = crate::db::organization_links::organization_uids_for_projects(
            &state.db_pool,
            &project_ids,
        )
        .await?;
        let mut classes: std::collections::HashMap<uuid::Uuid, Option<String>> =
            std::collections::HashMap::new();
        let mut owned = Vec::with_capacity(projects.len());
        for project in projects {
            let org_uid = org_uids
                .get(&project.id)
                .copied()
                .flatten()
                .with_context(|| {
                    format!("project '{}' has no Organization linkage", project.name)
                })?;
            let class = match classes.get(&org_uid) {
                Some(class) => class.clone(),
                None => {
                    let class = organization_controller_class(state, org_uid).await?;
                    classes.insert(org_uid, class.clone());
                    class
                }
            };
            if class.as_deref() == Some(provider.controller_class.as_str()) {
                owned.push(project);
            }
        }
        projects = owned;
    }

    let owned_ids: Vec<uuid::Uuid> = projects.iter().map(|project| project.id).collect();
    let mut environments =
        crate::db::environments::list_for_projects(&state.db_pool, &owned_ids).await?;
    let mut custom_domains =
        crate::db::custom_domains::get_custom_domains_batch(&state.db_pool, &owned_ids).await?;

    // Oldest project first (`find_by_ids` returns newest first), so
    // `withhold_shared_hosts` lets an existing project keep a host a newer one
    // also renders.
    let mut targets = Vec::new();
    for project in projects.iter().rev() {
        let deployments = deployments_by_project
            .remove(&project.id)
            .unwrap_or_default();
        let environments = environments.remove(&project.id).unwrap_or_default();
        let custom_domains = custom_domains.remove(&project.id).unwrap_or_default();
        // Any error — store or undecodable data — fails the whole snapshot, so
        // Traefik keeps serving its last good config instead of dropping a
        // live router.
        targets.extend(rise_backend_traefik::dynamic::project_route_targets(
            project,
            &deployments,
            &environments,
            &custom_domains,
            &url_builder,
        )?);
    }

    Ok(rise_backend_traefik::dynamic::render_dynamic_route_targets(
        rise_backend_traefik::dynamic::withhold_shared_hosts(targets),
        &render_config,
        provider.native_provider,
    ))
}

/// The deployment controller class of the Organization `org_uid`.
#[cfg(feature = "backend")]
async fn organization_controller_class(
    state: &state::AppState,
    org_uid: uuid::Uuid,
) -> anyhow::Result<Option<String>> {
    use anyhow::Context;

    let org = state
        .resource_store
        .get(org_uid)
        .await
        .map_err(|error| anyhow::anyhow!("failed to load Organization {org_uid}: {error}"))?
        .with_context(|| format!("Organization {org_uid} is missing"))?;
    let org_spec: rise_resource_api::OrganizationSpec = serde_json::from_value(org.spec)
        .with_context(|| format!("Organization {org_uid} has malformed spec"))?;
    Ok(org_spec.deployment_controller_class)
}

/// Static facts about the configured runtime log backend. Surfaced to the
/// frontend so the level filter dropdown and chart palette can be driven
/// dynamically instead of hardcoded to info/warn/error.
async fn logs_capabilities(
    axum::extract::State(state): axum::extract::State<state::AppState>,
) -> axum::Json<deployment::logs::LogsCapabilities> {
    let backend = state.runtime_log_backend.as_ref();
    axum::Json(deployment::logs::LogsCapabilities {
        backend: backend.backend_kind(),
        levels: backend.levels(),
        supports_volume: backend.supports_volume(),
        max_tail: backend.max_tail(),
    })
}

async fn rise_toml_schema_v1_redirect() -> impl axum::response::IntoResponse {
    axum::response::Redirect::permanent("/docs/schemas/rise-toml-v1.schema.json")
}

/// Wait for a shutdown signal (SIGTERM or SIGINT)
async fn shutdown_signal() {
    use tokio::signal;

    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            info!("Received SIGINT (Ctrl+C), shutting down gracefully");
        },
        _ = terminate => {
            info!("Received SIGTERM, shutting down gracefully");
        },
    }
}

#[cfg(test)]
mod trace_tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;
    use tracing_subscriber::fmt::format::FmtSpan;

    #[derive(Clone)]
    struct CapturedLog(Arc<Mutex<Vec<u8>>>);

    impl Write for CapturedLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn http_spans_never_record_oauth_query_credentials() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let writer = CapturedLog(captured.clone());
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_span_events(FmtSpan::NEW)
            .with_writer(move || writer.clone())
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            for uri in [
                "/api/v1/auth/callback?code=code-secret&state=state-secret",
                "/.rise/auth/complete?token=token-secret",
            ] {
                let request = Request::builder()
                    .uri(uri)
                    .body(axum::body::Body::empty())
                    .unwrap();
                let _span = http_request_span(&request);
            }
        });

        let log = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert!(log.contains("/api/v1/auth/callback"), "{log}");
        assert!(log.contains("/.rise/auth/complete"), "{log}");
        for forbidden in ["code-secret", "state-secret", "token-secret", "uri="] {
            assert!(!log.contains(forbidden), "{log}");
        }
    }
}

#[cfg(all(test, feature = "backend"))]
mod traefik_config_auth_tests {
    use super::traefik_config_request_authorized;
    use axum::http::{header::AUTHORIZATION, HeaderMap, HeaderValue};

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn with_authorization(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn unset_secret_admits_every_request() {
        assert!(traefik_config_request_authorized(None, &HeaderMap::new()));
        assert!(traefik_config_request_authorized(
            None,
            &with_authorization("Bearer anything")
        ));
    }

    #[test]
    fn configured_secret_rejects_a_missing_header() {
        assert!(!traefik_config_request_authorized(
            Some(SECRET),
            &HeaderMap::new()
        ));
    }

    #[test]
    fn configured_secret_rejects_wrong_credentials() {
        for value in [
            "Bearer wrong".to_string(),
            "Bearer ".to_string(),
            format!("Bearer {SECRET}x"),
            format!("Bearer {}", &SECRET[..SECRET.len() - 1]),
            format!("Basic {SECRET}"),
            SECRET.to_string(),
        ] {
            assert!(
                !traefik_config_request_authorized(Some(SECRET), &with_authorization(&value)),
                "{value:?} must be rejected"
            );
        }
    }

    #[test]
    fn configured_secret_admits_the_matching_bearer_token() {
        assert!(traefik_config_request_authorized(
            Some(SECRET),
            &with_authorization(&format!("Bearer {SECRET}"))
        ));
        assert!(traefik_config_request_authorized(
            Some(SECRET),
            &with_authorization(&format!("bearer {SECRET}"))
        ));
    }
}
