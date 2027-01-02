//! The connector end to end over the real router: discovery, registration,
//! authorization, consent, tokens, tool calls, refresh rotation and reuse.

use crate::server::auth::browser_flow_tests::{fixture, rise_ui_session_headers};
use crate::server::settings::McpSettings;
use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::sync::Arc;
use tower::ServiceExt;

const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";

struct Harness {
    app: Router,
    session: HeaderMap,
}

impl Harness {
    async fn send(&self, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, headers, body)
    }

    async fn get(&self, uri: &str, headers: &HeaderMap) -> (StatusCode, HeaderMap, Value) {
        let mut request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        request.headers_mut().extend(headers.clone());
        self.send(request).await
    }

    async fn post_json(
        &self,
        uri: &str,
        headers: &HeaderMap,
        body: Value,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        request.headers_mut().extend(headers.clone());
        self.send(request).await
    }

    async fn post_form(&self, uri: &str, pairs: &[(&str, &str)]) -> (StatusCode, Value) {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs)
            .finish();
        let request = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        let (status, _, body) = self.send(request).await;
        (status, body)
    }

    /// A JSON-RPC `tools/call` at `/mcp`.
    async fn call_tool(&self, token: &str, name: &str, arguments: Value) -> (StatusCode, Value) {
        let params = json!({"name": name, "arguments": arguments});
        self.tools_call(token, "2025-06-18", name, params).await
    }

    /// A `tools/call` in protocol 2026-07-28 from a client declaring
    /// URL-mode elicitation; `extra` adds `requestState`/`inputResponses`.
    async fn call_tool_eliciting(
        &self,
        token: &str,
        name: &str,
        arguments: Value,
        extra: Value,
    ) -> (StatusCode, Value) {
        let mut params = json!({
            "name": name,
            "arguments": arguments,
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": {"name": "test-client", "version": "1.0"},
                "io.modelcontextprotocol/clientCapabilities": {"elicitation": {"url": {}}},
            },
        });
        if let Value::Object(extra) = extra {
            params.as_object_mut().unwrap().extend(extra);
        }
        self.tools_call(token, "2026-07-28", name, params).await
    }

    async fn tools_call(
        &self,
        token: &str,
        protocol: &str,
        name: &str,
        params: Value,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::HOST, "rise.example.com")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("mcp-protocol-version", protocol)
            .header("mcp-method", "tools/call")
            .header("mcp-name", name)
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params})
                    .to_string(),
            ))
            .unwrap();
        let (status, _, body) = self.send(request).await;
        (status, body)
    }
}

async fn harness(pool: PgPool) -> (Harness, crate::server::auth::browser_flow_tests::Fixture) {
    let mut fixture = fixture(pool).await;
    fixture.state.mcp_settings = Arc::new(McpSettings {
        enabled: true,
        ..McpSettings::default()
    });
    fixture.state.access_classes = Arc::new(
        [(
            "public".to_string(),
            serde_json::from_value(json!({
                "display_name": "Public",
                "description": "Anyone",
                "ingress_class": "nginx",
                "access_requirement": "None",
            }))
            .unwrap(),
        )]
        .into(),
    );
    fixture.state.encryption_provider = Some(Arc::new(
        crate::server::encryption::providers::local::LocalEncryptionProvider::new(
            "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=",
        )
        .unwrap(),
    ));
    let state = fixture.state.clone();
    let app = Router::new()
        .nest("/api/v1", crate::server::api_router(&state))
        .merge(super::root_routes())
        .merge(super::mcp_routes(&state))
        .with_state(state);
    let session = rise_ui_session_headers(&fixture).await;
    (Harness { app, session }, fixture)
}

fn query_value(url: &str, name: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()?
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// Register a native client, authorize, approve `decision` and redeem the
/// code: the token response.
async fn connect(harness: &Harness, decision: Value) -> Value {
    let (status, _, registration) = harness
        .post_json(
            "/oauth/register",
            &HeaderMap::new(),
            json!({"client_name": "Test agent", "redirect_uris": ["http://127.0.0.1:4000/cb"]}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{registration}");
    let client_id = registration["client_id"].as_str().unwrap().to_string();

    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(VERIFIER.as_bytes()));
    // A native client's loopback redirect may use another port.
    let redirect_uri = "http://127.0.0.1:5555/cb";
    let authorize = authorize_url(&client_id, redirect_uri, Some(&challenge));
    let (status, headers, _) = harness.get(&authorize, &HeaderMap::new()).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = headers[header::LOCATION].to_str().unwrap();
    let request_id = location
        .strip_prefix("/connect?request=")
        .unwrap_or_else(|| panic!("unexpected redirect {location}"));

    let (status, _, view) = harness
        .get(
            &format!("/api/v1/connector/requests/{request_id}"),
            &harness.session,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["client"]["verified"], json!(false));
    assert_eq!(view["client"]["name"], json!("Test agent"));
    assert_eq!(view["client"]["host"], json!("127.0.0.1"));
    assert_eq!(view["reauth_required"], json!(false));

    let (status, _, approved) = harness
        .post_json(
            &format!("/api/v1/connector/requests/{request_id}/approve"),
            &harness.session,
            decision,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let back = approved["redirect_url"].as_str().unwrap();
    assert!(back.starts_with(redirect_uri), "{back}");
    assert_eq!(query_value(back, "state").as_deref(), Some("xyz"));
    assert_eq!(
        query_value(back, "iss").as_deref(),
        Some("https://rise.example.com")
    );
    let code = query_value(back, "code").unwrap();

    let (status, tokens) = harness
        .post_form(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("client_id", &client_id),
                ("redirect_uri", redirect_uri),
                ("code_verifier", VERIFIER),
                ("resource", "https://rise.example.com/mcp"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tokens}");

    // The code is single-use.
    let (status, replay) = harness
        .post_form(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("client_id", &client_id),
                ("code_verifier", VERIFIER),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(replay["error"], json!("invalid_grant"));
    let mut tokens = tokens;
    // For refreshing, which the client identifies itself on.
    tokens["client_id"] = json!(client_id);
    tokens
}

#[sqlx::test]
async fn discovery_starts_from_mcps_challenge(pool: PgPool) {
    let (harness, _fixture) = harness(pool).await;
    let (status, headers, _) = harness.get("/mcp", &HeaderMap::new()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let challenge = headers[header::WWW_AUTHENTICATE].to_str().unwrap();
    assert!(challenge.contains(
        "resource_metadata=\"https://rise.example.com/.well-known/oauth-protected-resource/mcp\""
    ));

    let (_, _, resource) = harness
        .get(
            "/.well-known/oauth-protected-resource/mcp",
            &HeaderMap::new(),
        )
        .await;
    assert_eq!(resource["resource"], json!("https://rise.example.com/mcp"));
    assert_eq!(
        resource["authorization_servers"],
        json!(["https://rise.example.com"])
    );
    let (_, _, server) = harness
        .get("/.well-known/oauth-authorization-server", &HeaderMap::new())
        .await;
    assert_eq!(server["issuer"], json!("https://rise.example.com"));
    assert_eq!(server["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(server["client_id_metadata_document_supported"], json!(true));
    assert_eq!(
        server["registration_endpoint"],
        json!("https://rise.example.com/oauth/register")
    );
}

#[sqlx::test]
async fn a_connected_client_calls_tools_within_its_grant(pool: PgPool) {
    let (harness, _fixture) = harness(pool).await;
    let tokens = connect(
        &harness,
        json!({
            "access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "manage"}]},
            "create_projects": "manage",
        }),
    )
    .await;
    let access_token = tokens["access_token"].as_str().unwrap();
    assert_eq!(tokens["token_type"], json!("Bearer"));

    let (status, body) = harness
        .call_tool(access_token, "list_projects", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let result = &body["result"];
    assert_ne!(result["isError"], json!(true), "{body}");
    let projects = result["structuredContent"]["items"].as_array().unwrap();
    assert!(
        projects.iter().any(|p| p["name"] == json!("demo")),
        "{body}"
    );

    let (_, body) = harness.call_tool(access_token, "whoami", json!({})).await;
    let whoami = &body["result"]["structuredContent"];
    assert_eq!(whoami["email"], json!("member@example.com"), "{body}");
    assert_eq!(whoami["may_create_projects"], json!(true));

    // A name that would step out of the route is refused before dispatch.
    let (_, body) = harness
        .call_tool(access_token, "get_project", json!({"project": "../teams"}))
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");

    // The connector token is no API credential.
    let mut bearer = HeaderMap::new();
    bearer.insert(
        header::AUTHORIZATION,
        format!("Bearer {access_token}").parse().unwrap(),
    );
    let (status, _, _) = harness.get("/api/v1/projects", &bearer).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn a_restricted_connector_is_refused_outside_its_grant(pool: PgPool) {
    let (harness, _fixture) = harness(pool).await;
    let tokens = connect(
        &harness,
        json!({"access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "read"}]}}),
    )
    .await;
    let access_token = tokens["access_token"].as_str().unwrap();
    // No project creation granted: teams stay out of reach.
    let (_, body) = harness
        .call_tool(access_token, "list_teams", json!({}))
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");
    let message = tool_text(&body);
    assert!(message.contains("connector"), "{message}");
}

#[sqlx::test]
async fn refresh_rotates_and_reuse_ends_the_grant(pool: PgPool) {
    let (harness, _fixture) = harness(pool).await;
    let tokens = connect(&harness, json!({"access": {"kind": "full"}})).await;
    let first = tokens["refresh_token"].as_str().unwrap();
    let client_id = tokens["client_id"].as_str().unwrap();

    // The client must say who it is.
    let (status, anonymous) = harness
        .post_form(
            "/oauth/token",
            &[("grant_type", "refresh_token"), ("refresh_token", first)],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(anonymous["error"], json!("invalid_request"));

    let refresh = [
        ("grant_type", "refresh_token"),
        ("refresh_token", first),
        ("client_id", client_id),
    ];
    let (status, rotated) = harness.post_form("/oauth/token", &refresh).await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    let access_token = rotated["access_token"].as_str().unwrap();
    assert_ne!(rotated["refresh_token"].as_str().unwrap(), first);
    let (status, body) = harness
        .call_tool(access_token, "list_projects", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Presenting the rotated token again means it leaked: the grant ends.
    let (status, reused) = harness.post_form("/oauth/token", &refresh).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reused["error"], json!("invalid_grant"));
    let (status, _) = harness
        .call_tool(access_token, "list_projects", json!({}))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn authorize_requires_pkce_and_a_registered_redirect(pool: PgPool) {
    let (harness, _fixture) = harness(pool).await;
    let (status, _, registration) = harness
        .post_json(
            "/oauth/register",
            &HeaderMap::new(),
            json!({"redirect_uris": ["https://agent.example/cb"]}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let client_id = registration["client_id"].as_str().unwrap();
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(VERIFIER.as_bytes()));

    // Without PKCE the client is told so on its own redirect URI.
    let (_, headers, _) = harness
        .get(
            &authorize_url(client_id, "https://agent.example/cb", None),
            &HeaderMap::new(),
        )
        .await;
    let location = headers[header::LOCATION].to_str().unwrap();
    assert!(
        location.starts_with("https://agent.example/cb?error=invalid_request"),
        "{location}"
    );

    // An unregistered redirect is never followed.
    let (_, headers, _) = harness
        .get(
            &authorize_url(client_id, "https://evil.example/cb", Some(&challenge)),
            &HeaderMap::new(),
        )
        .await;
    let location = headers[header::LOCATION].to_str().unwrap();
    assert_eq!(location, "/connect?error=unregistered_redirect");
}

#[sqlx::test]
async fn a_connector_may_not_be_granted_deploy(pool: PgPool) {
    let (harness, _fixture) = harness(pool).await;
    let (status, _, registration) = harness
        .post_json(
            "/oauth/register",
            &HeaderMap::new(),
            json!({"redirect_uris": ["https://agent.example/cb"]}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let client_id = registration["client_id"].as_str().unwrap();
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(VERIFIER.as_bytes()));

    let (_, headers, _) = harness
        .get(
            &authorize_url(client_id, "https://agent.example/cb", Some(&challenge)),
            &HeaderMap::new(),
        )
        .await;
    let location = headers[header::LOCATION].to_str().unwrap();
    let request_id = location.strip_prefix("/connect?request=").unwrap();
    let (status, _, _) = harness
        .post_json(
            &format!("/api/v1/connector/requests/{request_id}/approve"),
            &harness.session,
            json!({"access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "deploy"}]}}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// `/oauth/authorize` for `client_id`, with PKCE when given a challenge.
fn authorize_url(client_id: &str, redirect_uri: &str, challenge: Option<&str>) -> String {
    let encode =
        |value: &str| url::form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>();
    let pkce = challenge
        .map(|challenge| format!("&code_challenge={challenge}&code_challenge_method=S256"))
        .unwrap_or_default();
    format!(
        "/oauth/authorize?response_type=code&client_id={client_id}&redirect_uri={}&state=xyz\
         {pkce}&resource={}",
        encode(redirect_uri),
        encode("https://rise.example.com/mcp"),
    )
}

fn tool_text(body: &Value) -> String {
    body["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[sqlx::test]
async fn a_connector_creates_and_configures_projects_it_may_manage(pool: PgPool) {
    let (harness, fixture) = harness(pool).await;
    // `demo` read-only; projects it creates get `manage`.
    let tokens = connect(
        &harness,
        json!({
            "access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "read"}]},
            "create_projects": "manage",
        }),
    )
    .await;
    let token = tokens["access_token"].as_str().unwrap();

    let (_, body) = harness
        .call_tool(token, "create_project", json!({"name": "agent-app"}))
        .await;
    let created = &body["result"]["structuredContent"];
    assert_ne!(body["result"]["isError"], json!(true), "{body}");
    assert_eq!(created["project"]["name"], json!("agent-app"), "{body}");
    assert!(created["note"].is_null(), "{body}");
    assert!(created["rise_toml"]
        .as_str()
        .unwrap()
        .contains("name = \"agent-app\""));

    // The grant grew: the new project is manageable at once.
    let (_, body) = harness
        .call_tool(
            token,
            "generate_secret",
            json!({"project": "agent-app", "key": "SESSION_SECRET"}),
        )
        .await;
    assert_ne!(body["result"]["isError"], json!(true), "{body}");
    let generated = &body["result"]["structuredContent"];
    assert_eq!(generated["is_secret"], json!(true), "{body}");
    assert_eq!(generated["is_protected"], json!(true), "{body}");
    assert_eq!(generated["replaced"], json!(false));
    // The stored value is encrypted, and no response carries it.
    let project = crate::db::projects::find_by_name(&fixture.state.db_pool, "agent-app")
        .await
        .unwrap()
        .unwrap();
    let stored = crate::db::env_vars::get_project_env_var(
        &fixture.state.db_pool,
        project.id,
        "SESSION_SECRET",
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(stored.is_secret && stored.is_protected);
    let plaintext = fixture
        .state
        .encryption_provider
        .as_ref()
        .unwrap()
        .decrypt(
            &stored.value,
            &crate::server::encryption::EncryptionContext::project_env(
                project.id,
                None,
                "SESSION_SECRET",
            ),
        )
        .await
        .unwrap();
    assert_eq!(plaintext.len(), 43);
    assert!(!body.to_string().contains(&plaintext));

    // A second generation is refused unless it overwrites.
    let (_, body) = harness
        .call_tool(
            token,
            "generate_secret",
            json!({"project": "agent-app", "key": "SESSION_SECRET"}),
        )
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");
    assert!(tool_text(&body).contains("overwrite"), "{body}");

    let (_, body) = harness
        .call_tool(
            token,
            "set_env_var",
            json!({"project": "agent-app", "key": "LOG_LEVEL", "value": "debug"}),
        )
        .await;
    assert_ne!(body["result"]["isError"], json!(true), "{body}");
    let (_, body) = harness
        .call_tool(token, "list_env_vars", json!({"project": "agent-app"}))
        .await;
    let listed = body["result"]["structuredContent"].to_string();
    assert!(
        listed.contains("LOG_LEVEL") && listed.contains("SESSION_SECRET"),
        "{body}"
    );
    assert!(!listed.contains(&plaintext));

    // `demo` stays read-only: no variables, no rollback.
    let (_, body) = harness
        .call_tool(
            token,
            "set_env_var",
            json!({"project": "demo", "key": "X", "value": "y"}),
        )
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");
    let (_, body) = harness
        .call_tool(
            token,
            "rollback_deployment",
            json!({"project": "demo", "deployment_id": "20261027-100000"}),
        )
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");
}

/// The confirmation id and link a confirming tool returned.
fn pending_confirmation(body: &Value) -> (String, String) {
    let content = &body["result"]["structuredContent"];
    assert_eq!(content["status"], json!("pending"), "{body}");
    let url = content["confirmation_url"].as_str().unwrap();
    let id = content["confirmation_id"].as_str().unwrap().to_string();
    assert_eq!(
        url,
        format!("https://rise.example.com/connect/confirm/{id}")
    );
    (id, url.to_string())
}

#[sqlx::test]
async fn a_connector_asks_for_access_it_lacks(pool: PgPool) {
    let (harness, _fixture) = harness(pool).await;
    let tokens = connect(
        &harness,
        json!({"access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "read"}]}}),
    )
    .await;
    let token = tokens["access_token"].as_str().unwrap();
    let set_var = json!({"project": "demo", "key": "GREETING", "value": "hello"});
    let (_, body) = harness
        .call_tool(token, "set_env_var", set_var.clone())
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");
    assert!(body.to_string().contains("request_access"), "{body}");

    // What no connector may hold is refused before the user is asked.
    let (_, body) = harness
        .call_tool(
            token,
            "request_access",
            json!({
                "grants": [{"project": "demo", "preset": "develop"}],
                "reason": "to deploy",
            }),
        )
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");

    let (_, body) = harness
        .call_tool(
            token,
            "request_access",
            json!({
                "grants": [{"project": "demo", "permissions": ["env-vars"]}],
                "cli_login": "develop",
                "reason": "Set GREETING and deploy the app you asked for",
            }),
        )
        .await;
    let (id, _) = pending_confirmation(&body);
    let (status, _, view) = harness
        .get(
            &format!("/api/v1/connector/confirmations/{id}"),
            &harness.session,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["action"]["kind"], json!("request_access"));
    assert_eq!(
        view["action"]["reason"],
        json!("Set GREETING and deploy the app you asked for")
    );
    assert_eq!(view["current_access"]["cli_login"], json!(null), "{view}");

    // Nothing widens before the user confirms.
    let (_, body) = harness
        .call_tool(token, "set_env_var", set_var.clone())
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");

    let (status, _, confirmed) = harness
        .post_json(
            &format!("/api/v1/connector/confirmations/{id}/confirm"),
            &harness.session,
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    let (_, body) = harness.call_tool(token, "set_env_var", set_var).await;
    assert_ne!(body["result"]["isError"], json!(true), "{body}");
    let (_, body) = harness.call_tool(token, "whoami", json!({})).await;
    assert_eq!(
        body["result"]["structuredContent"]["cli_login_limit"],
        json!("develop"),
        "{body}"
    );
    assert_eq!(
        body["result"]["structuredContent"]["cli_login_permissions"],
        json!(["view", "logs", "operate", "deploy", "env-vars"]),
        "{body}"
    );
}

#[sqlx::test]
async fn environment_colors_are_an_enum(pool: PgPool) {
    let (harness, _fixture) = harness(pool).await;
    let tokens = connect(
        &harness,
        json!({"access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "manage"}]}}),
    )
    .await;
    let token = tokens["access_token"].as_str().unwrap();
    let (_, body) = harness
        .call_tool(
            token,
            "create_environment",
            json!({"project": "demo", "environment": "staging", "color": "amber"}),
        )
        .await;
    assert!(body.to_string().contains("amber"), "{body}");
    let (_, body) = harness
        .call_tool(
            token,
            "create_environment",
            json!({"project": "demo", "environment": "staging", "color": "yellow"}),
        )
        .await;
    assert_eq!(
        body["result"]["structuredContent"]["color"],
        json!("yellow"),
        "{body}"
    );
}

#[sqlx::test]
async fn secrets_the_model_must_not_see_are_entered_in_the_browser(pool: PgPool) {
    let (harness, fixture) = harness(pool).await;
    let tokens = connect(
        &harness,
        json!({"access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "manage"}]}}),
    )
    .await;
    let token = tokens["access_token"].as_str().unwrap();
    let (_, body) = harness
        .call_tool(
            token,
            "request_secret",
            json!({"project": "demo", "key": "STRIPE_KEY"}),
        )
        .await;
    let (id, _) = pending_confirmation(&body);

    let (_, body) = harness
        .call_tool(
            token,
            "get_confirmation_status",
            json!({"confirmation_id": id}),
        )
        .await;
    assert_eq!(
        body["result"]["structuredContent"]["status"],
        json!("pending")
    );

    // Without a value, nothing happens.
    let (status, _, _) = harness
        .post_json(
            &format!("/api/v1/connector/confirmations/{id}/confirm"),
            &harness.session,
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, view) = harness
        .get(
            &format!("/api/v1/connector/confirmations/{id}"),
            &harness.session,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["action"]["kind"], json!("secret_input"));
    assert_eq!(view["reauth_required"], json!(false));
    let (status, _, confirmed) = harness
        .post_json(
            &format!("/api/v1/connector/confirmations/{id}/confirm"),
            &harness.session,
            json!({"value": "sk_live_typed_by_the_user"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");

    let (_, body) = harness
        .call_tool(
            token,
            "get_confirmation_status",
            json!({"confirmation_id": id}),
        )
        .await;
    assert_eq!(
        body["result"]["structuredContent"]["status"],
        json!("confirmed"),
        "{body}"
    );
    assert!(!body.to_string().contains("sk_live"));
    let project = crate::db::projects::find_by_name(&fixture.state.db_pool, "demo")
        .await
        .unwrap()
        .unwrap();
    let stored = crate::db::env_vars::get_project_env_var(
        &fixture.state.db_pool,
        project.id,
        "STRIPE_KEY",
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(stored.is_secret);
    assert!(!stored.value.contains("sk_live"));

    // Settled once only.
    let (status, _, _) = harness
        .post_json(
            &format!("/api/v1/connector/confirmations/{id}/deny"),
            &harness.session,
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[sqlx::test]
async fn deletes_wait_for_the_user(pool: PgPool) {
    let (harness, fixture) = harness(pool).await;
    let tokens = connect(
        &harness,
        json!({"access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "manage"}]}}),
    )
    .await;
    let token = tokens["access_token"].as_str().unwrap();
    let (_, body) = harness
        .call_tool(token, "delete_project", json!({"project": "demo"}))
        .await;
    let (id, _) = pending_confirmation(&body);
    let (status, _, _) = harness
        .post_json(
            &format!("/api/v1/connector/confirmations/{id}/deny"),
            &harness.session,
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = harness
        .call_tool(
            token,
            "get_confirmation_status",
            json!({"confirmation_id": id}),
        )
        .await;
    assert_eq!(
        body["result"]["structuredContent"]["status"],
        json!("denied")
    );
    assert!(
        crate::db::projects::find_by_name(&fixture.state.db_pool, "demo")
            .await
            .unwrap()
            .is_some()
    );
}

#[sqlx::test]
async fn a_connector_signs_in_a_cli_within_its_ceiling(pool: PgPool) {
    let (harness, fixture) = harness(pool).await;
    // Without the CLI-login capability, the tool refuses.
    let tokens = connect(
        &harness,
        json!({"access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "manage"}]}}),
    )
    .await;
    let flow = crate::server::auth::device::DeviceFlow::new(&fixture.state);
    let started = flow.start(Some("laptop"), None, None).await.unwrap();
    let (_, body) = harness
        .call_tool(
            tokens["access_token"].as_str().unwrap(),
            "approve_cli_login",
            json!({"user_code": started.user_code}),
        )
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");

    let tokens = connect(
        &harness,
        json!({
            "access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "manage"}]},
            "cli_login": "deploy",
        }),
    )
    .await;
    let token = tokens["access_token"].as_str().unwrap();
    let (_, body) = harness
        .call_tool(
            token,
            "approve_cli_login",
            json!({"user_code": started.user_code}),
        )
        .await;
    let (id, _) = pending_confirmation(&body);

    // A login asking for more than the ceiling is refused before the user
    // is asked, saying what it asks beyond it.
    let scoped: rise_backend_auth::session_scope::AccessRequest = serde_json::from_value(
        json!({"kind": "restricted", "grants": [{"project": "demo", "preset": "develop"}]}),
    )
    .unwrap();
    let too_much = flow
        .start(Some("laptop"), None, Some(&scoped))
        .await
        .unwrap();
    let (_, body) = harness
        .call_tool(
            token,
            "approve_cli_login",
            json!({"user_code": too_much.user_code}),
        )
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");
    assert!(
        body.to_string()
            .contains("It asks for env-vars on 'demo', above this app's CLI limit ('deploy')"),
        "{body}"
    );
    // The user can still approve that same code themselves.
    let link = format!(
        "https://rise.example.com/device?user_code={}",
        too_much.user_code
    );
    assert!(body.to_string().contains(&link), "{body}");

    // The CLI asked for everything; it gets `deploy` on the grant's projects.
    let (_, _, view) = harness
        .get(
            &format!("/api/v1/connector/confirmations/{id}"),
            &harness.session,
        )
        .await;
    assert_eq!(
        view["cli_login"]["access"],
        json!({"kind": "restricted", "grants": [{"project": "demo", "preset": "deploy"}]}),
        "{view}"
    );
    assert_eq!(view["cli_login"]["client_name"], json!("laptop"));
    let (status, _, confirmed) = harness
        .post_json(
            &format!("/api/v1/connector/confirmations/{id}/confirm"),
            &harness.session,
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    let exchanged = flow.exchange(&started.device_code).await;
    let cli_token = exchanged.token.expect("the CLI is signed in");

    // The CLI session works, within `deploy` on `demo`...
    let mut cli = HeaderMap::new();
    cli.insert(
        header::AUTHORIZATION,
        format!("Bearer {cli_token}").parse().unwrap(),
    );
    let (status, _, _) = harness.get("/api/v1/projects/demo", &cli).await;
    assert_eq!(status, StatusCode::OK);

    // ...but not once the operator turns the connector off...
    let mut off = fixture.state.clone();
    off.mcp_settings = Arc::new(McpSettings::default());
    let mut request = Request::builder()
        .uri("/api/v1/projects/demo")
        .body(Body::empty())
        .unwrap();
    request.headers_mut().extend(cli.clone());
    let response = Router::new()
        .nest("/api/v1", crate::server::api_router(&off))
        .with_state(off)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // ...and not once the user disconnects the connector that approved it.
    let grant_id = crate::db::connector_grants::list_for_user(
        &fixture.state.db_pool,
        crate::db::users::find_by_email(&fixture.state.db_pool, "member@example.com")
            .await
            .unwrap()
            .unwrap()
            .id,
    )
    .await
    .unwrap()
    .into_iter()
    .find(|g| g.cli_login.is_some())
    .unwrap()
    .id;
    let mut request = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/api/v1/connector/grants/{grant_id}"))
        .body(Body::empty())
        .unwrap();
    request.headers_mut().extend(harness.session.clone());
    let (status, _, _) = harness.send(request).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = harness.get("/api/v1/projects/demo", &cli).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// The confirmation id and page of an `input_required` URL elicitation.
fn url_elicitation(body: &Value) -> (String, String) {
    let result = &body["result"];
    assert_eq!(result["resultType"], json!("input_required"), "{body}");
    let request = &result["inputRequests"]["confirm"];
    assert_eq!(request["method"], json!("elicitation/create"), "{body}");
    assert_eq!(request["params"]["mode"], json!("url"), "{body}");
    let id = result["requestState"].as_str().unwrap().to_string();
    assert_eq!(
        request["params"]["url"],
        json!(format!("https://rise.example.com/connect/confirm/{id}"))
    );
    (
        id,
        request["params"]["message"].as_str().unwrap().to_string(),
    )
}

fn retry_with(id: &str, action: &str) -> Value {
    json!({"requestState": id, "inputResponses": {"confirm": {"action": action}}})
}

#[sqlx::test]
async fn clients_with_url_elicitation_open_the_confirmation_themselves(pool: PgPool) {
    let (harness, fixture) = harness(pool).await;
    let tokens = connect(
        &harness,
        json!({"access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "manage"}]}}),
    )
    .await;
    let token = tokens["access_token"].as_str().unwrap();
    let args = json!({"project": "demo"});
    let (status, body) = harness
        .call_tool_eliciting(token, "delete_project", args.clone(), json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (id, message) = url_elicitation(&body);
    assert!(message.contains("demo"), "{message}");

    // The user confirms on the page the client opened; the retry finishes.
    let (status, _, confirmed) = harness
        .post_json(
            &format!("/api/v1/connector/confirmations/{id}/confirm"),
            &harness.session,
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    let (_, body) = harness
        .call_tool_eliciting(token, "delete_project", args, retry_with(&id, "accept"))
        .await;
    assert_eq!(
        body["result"]["structuredContent"]["status"],
        json!("confirmed"),
        "{body}"
    );
    // `confirmed` is recorded only once the delete went through.
    let project = crate::db::projects::find_by_name(&fixture.state.db_pool, "demo")
        .await
        .unwrap();
    assert!(
        project.is_none_or(|p| p.status != crate::db::models::ProjectStatus::Running),
        "the project is being deleted"
    );
}

#[sqlx::test]
async fn declining_in_the_client_denies_the_confirmation(pool: PgPool) {
    let (harness, fixture) = harness(pool).await;
    let tokens = connect(
        &harness,
        json!({"access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "manage"}]}}),
    )
    .await;
    let token = tokens["access_token"].as_str().unwrap();
    let args = json!({"project": "demo", "key": "STRIPE_KEY"});
    let (_, body) = harness
        .call_tool_eliciting(token, "request_secret", args.clone(), json!({}))
        .await;
    let (id, _) = url_elicitation(&body);

    // A state echoed into a different call is refused.
    let (_, body) = harness
        .call_tool_eliciting(
            token,
            "request_secret",
            json!({"project": "demo", "key": "OTHER"}),
            retry_with(&id, "accept"),
        )
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");
    let (_, body) = harness
        .call_tool_eliciting(
            token,
            "delete_project",
            json!({"project": "demo"}),
            retry_with(&id, "accept"),
        )
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");

    let (_, body) = harness
        .call_tool_eliciting(token, "request_secret", args, retry_with(&id, "decline"))
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");
    assert!(tool_text(&body).contains("declined"), "{body}");
    let (status, _, view) = harness
        .get(
            &format!("/api/v1/connector/confirmations/{id}"),
            &harness.session,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["status"], json!("denied"));

    // Another grant's client can't resume it.
    let other = connect(
        &harness,
        json!({"access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "manage"}]}}),
    )
    .await;
    let (_, body) = harness
        .call_tool_eliciting(
            other["access_token"].as_str().unwrap(),
            "request_secret",
            json!({"project": "demo", "key": "STRIPE_KEY"}),
            retry_with(&id, "accept"),
        )
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");
    assert!(tool_text(&body).contains("expired"), "{body}");
    let project = crate::db::projects::find_by_name(&fixture.state.db_pool, "demo")
        .await
        .unwrap()
        .unwrap();
    assert!(crate::db::env_vars::get_project_env_var(
        &fixture.state.db_pool,
        project.id,
        "STRIPE_KEY",
        None
    )
    .await
    .unwrap()
    .is_none());
}

#[sqlx::test]
async fn an_idle_grant_is_not_revived_by_a_refresh(pool: PgPool) {
    let (harness, fixture) = harness(pool).await;
    let tokens = connect(&harness, json!({"access": {"kind": "full"}})).await;
    let refresh_token = tokens["refresh_token"].as_str().unwrap();
    let idle_days = fixture.state.mcp_settings.grant_idle_expiry_days;
    sqlx::query("UPDATE connector_grants SET last_used_at = NOW() - make_interval(days => $1)")
        .bind(idle_days as i32 + 1)
        .execute(&fixture.state.db_pool)
        .await
        .unwrap();

    let (status, body) = harness
        .post_form(
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("client_id", tokens["client_id"].as_str().unwrap()),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], json!("invalid_grant"));
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM connector_grants")
        .fetch_one(&fixture.state.db_pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "the expired grant is revoked");
}

#[sqlx::test]
async fn registered_clients_with_a_grant_outlive_the_cleanup(pool: PgPool) {
    let (harness, fixture) = harness(pool).await;
    connect(&harness, json!({"access": {"kind": "full"}})).await;
    let pool = &fixture.state.db_pool;
    let later = chrono::Utc::now() + chrono::Duration::days(1);
    // It authorized only once, but its grant is live: kept.
    assert_eq!(
        crate::db::oauth_clients::delete_unused_since(pool, later)
            .await
            .unwrap(),
        0
    );
    sqlx::query("DELETE FROM connector_grants")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        crate::db::oauth_clients::delete_unused_since(pool, later)
            .await
            .unwrap(),
        1
    );
}

#[sqlx::test]
async fn service_accounts_change_only_once_the_user_confirms(pool: PgPool) {
    let (harness, _fixture) = harness(pool).await;
    let tokens = connect(
        &harness,
        json!({"access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "manage"}]}}),
    )
    .await;
    let token = tokens["access_token"].as_str().unwrap();
    let (_, body) = harness
        .call_tool(
            token,
            "create_service_account",
            json!({
                "project": "demo",
                "issuer_url": "https://token.actions.githubusercontent.com",
                "claims": {"aud": "https://rise.example.com", "repository": "acme/app"},
            }),
        )
        .await;
    let (id, _) = pending_confirmation(&body);
    let (status, _, view) = harness
        .get(
            &format!("/api/v1/connector/confirmations/{id}"),
            &harness.session,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["action"]["kind"], json!("create_service_account"));
    assert_eq!(view["action"]["claims"]["repository"], json!("acme/app"));

    // Confirmed, the request passes the connector's scope and reaches the
    // handler, whose issuer check (no network here) decides.
    let (status, _, decided) = harness
        .post_json(
            &format!("/api/v1/connector/confirmations/{id}/confirm"),
            &harness.session,
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    let (_, body) = harness
        .call_tool(
            token,
            "get_confirmation_status",
            json!({"confirmation_id": id}),
        )
        .await;
    let outcome = body["result"]["structuredContent"]["outcome"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!outcome.contains("does not cover"), "{body}");
    assert!(!outcome.contains("confirms it in the browser"), "{body}");
}

#[sqlx::test]
async fn an_unattended_connector_signs_in_a_cli_and_deletes_alone(pool: PgPool) {
    let (harness, fixture) = harness(pool).await;
    let tokens = connect(
        &harness,
        json!({
            "access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "manage"}]},
            "cli_login": "deploy",
            "unattended": ["cli-login", "delete"],
        }),
    )
    .await;
    let token = tokens["access_token"].as_str().unwrap();
    let flow = crate::server::auth::device::DeviceFlow::new(&fixture.state);

    // The limit still applies.
    let scoped: rise_backend_auth::session_scope::AccessRequest = serde_json::from_value(
        json!({"kind": "restricted", "grants": [{"project": "demo", "preset": "develop"}]}),
    )
    .unwrap();
    let too_much = flow.start(None, None, Some(&scoped)).await.unwrap();
    let (_, body) = harness
        .call_tool(
            token,
            "approve_cli_login",
            json!({"user_code": too_much.user_code}),
        )
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");
    assert!(flow.exchange(&too_much.device_code).await.token.is_none());

    let started = flow.start(Some("laptop"), None, None).await.unwrap();
    let (_, body) = harness
        .call_tool(
            token,
            "approve_cli_login",
            json!({"user_code": started.user_code}),
        )
        .await;
    assert_eq!(
        body["result"]["structuredContent"]["status"],
        json!("confirmed"),
        "{body}"
    );
    let cli_token = flow.exchange(&started.device_code).await.token.unwrap();
    let mut cli = HeaderMap::new();
    cli.insert(
        header::AUTHORIZATION,
        format!("Bearer {cli_token}").parse().unwrap(),
    );
    let (status, _, _) = harness.get("/api/v1/projects/demo", &cli).await;
    assert_eq!(status, StatusCode::OK);
    // `deploy`, not more.
    let (status, _, _) = harness
        .send(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/projects/demo")
                .header(header::AUTHORIZATION, format!("Bearer {cli_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // What can't run unattended still asks.
    let (_, body) = harness
        .call_tool(
            token,
            "request_secret",
            json!({"project": "demo", "key": "STRIPE_KEY"}),
        )
        .await;
    pending_confirmation(&body);

    let (_, body) = harness
        .call_tool(token, "delete_project", json!({"project": "demo"}))
        .await;
    assert_eq!(
        body["result"]["structuredContent"]["status"],
        json!("confirmed"),
        "{body}"
    );
}

/// Ask for access and confirm it as the user; the page's view before that.
async fn request_and_confirm(harness: &Harness, token: &str, ask: Value) -> Value {
    let (_, body) = harness.call_tool(token, "request_access", ask).await;
    let (id, _) = pending_confirmation(&body);
    let uri = format!("/api/v1/connector/confirmations/{id}");
    let (_, _, view) = harness.get(&uri, &harness.session).await;
    let (status, _, confirmed) = harness
        .post_json(&format!("{uri}/confirm"), &harness.session, json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    view
}

#[sqlx::test]
async fn unattended_sign_ins_end_with_a_limit_too_high_for_them(pool: PgPool) {
    let (harness, fixture) = harness(pool).await;
    let tokens = connect(
        &harness,
        json!({"access": {"kind": "restricted", "grants": [{"project": "demo", "preset": "manage"}]}}),
    )
    .await;
    let token = tokens["access_token"].as_str().unwrap();
    // Without a limit, or with one that could create service accounts.
    for limit in [json!(null), json!("manage"), json!("admin"), json!("full")] {
        let (_, body) = harness
            .call_tool(
                token,
                "request_access",
                json!({"cli_login": limit, "unattended": ["cli-login"], "reason": "to deploy"}),
            )
            .await;
        assert_eq!(body["result"]["isError"], json!(true), "{body}");
    }

    let flow = crate::server::auth::device::DeviceFlow::new(&fixture.state);
    let sign_in = || async {
        let started = flow.start(None, None, None).await.unwrap();
        let (_, body) = harness
            .call_tool(
                token,
                "approve_cli_login",
                json!({"user_code": started.user_code}),
            )
            .await;
        body["result"]["structuredContent"]["status"].clone()
    };

    request_and_confirm(
        &harness,
        token,
        json!({"cli_login": "deploy", "unattended": ["cli-login"], "reason": "to deploy"}),
    )
    .await;
    assert_eq!(sign_in().await, json!("confirmed"));

    // Raised within reach, it stays, and the page says so.
    let view = request_and_confirm(
        &harness,
        token,
        json!({"cli_login": "develop", "reason": "to set variables"}),
    )
    .await;
    assert_eq!(
        view["current_access"]["unattended_after"],
        json!(["cli-login"]),
        "{view}"
    );
    assert_eq!(sign_in().await, json!("confirmed"));

    // Raised beyond, it ends, and lowering the limit does not revive it.
    for limit in ["admin", "deploy"] {
        let view = request_and_confirm(
            &harness,
            token,
            json!({"cli_login": limit, "reason": "to deploy"}),
        )
        .await;
        assert_eq!(
            view["current_access"]["unattended_after"],
            json!([]),
            "{view}"
        );
        assert_eq!(sign_in().await, json!("pending"), "{limit}");
    }
}

#[sqlx::test]
async fn an_unscoped_login_is_told_to_name_a_scope(pool: PgPool) {
    let (harness, fixture) = harness(pool).await;
    let tokens = connect(
        &harness,
        json!({"access": {"kind": "full"}, "cli_login": "develop"}),
    )
    .await;
    let started = crate::server::auth::device::DeviceFlow::new(&fixture.state)
        .start(None, None, None)
        .await
        .unwrap();
    let (_, body) = harness
        .call_tool(
            tokens["access_token"].as_str().unwrap(),
            "approve_cli_login",
            json!({"user_code": started.user_code}),
        )
        .await;
    assert_eq!(body["result"]["isError"], json!(true), "{body}");
    assert!(body.to_string().contains("--scope"), "{body}");
    assert!(!body.to_string().contains("/device?user_code"), "{body}");
}
