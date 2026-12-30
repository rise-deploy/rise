//! In-process calls from MCP tools into the typed API (ADR-0007 §5).
//!
//! A tool never touches the database or a handler directly. It builds the
//! same HTTP request the CLI would send and runs it through the `/api/v1`
//! router, with the connector principal as a request extension. The request
//! therefore meets the same authentication, platform-access check, scope
//! guard and handler checks as one from the wire, and a tool can't reach
//! anything the typed API wouldn't serve the user.

use crate::server::connector::auth::ConnectorPrincipal;
use crate::server::state::AppState;
use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use serde::Serialize;
use serde_json::Value;
use tower::ServiceExt;

/// Largest typed-API response a tool reads, in bytes.
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// A typed-API refusal or failure, as the tool reports it to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
    pub suggestions: Vec<String>,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            suggestions: Vec::new(),
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    /// An internal failure: logged, and told to the client only as such.
    pub fn internal(e: anyhow::Error) -> Self {
        tracing::error!("Connector request failed: {e:?}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
    }
}

impl From<crate::server::error::ServerError> for ApiError {
    fn from(e: crate::server::error::ServerError) -> Self {
        Self::new(e.status, e.message)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)?;
        if !self.suggestions.is_empty() {
            write!(f, " Did you mean: {}?", self.suggestions.join(", "))?;
        }
        Ok(())
    }
}

/// Marks an in-process request that carries out an action the user confirmed
/// in the browser. Only [`Dispatcher::call_confirmed`] sets it; a request
/// from the wire can't carry it.
#[derive(Clone, Copy, Debug)]
pub struct UserConfirmed;

/// Runs typed-API requests in-process.
#[derive(Clone)]
pub struct Dispatcher {
    router: Router,
}

impl Dispatcher {
    pub fn new(state: &AppState) -> Self {
        Self {
            router: Router::new()
                .nest("/api/v1", crate::server::api_router(state))
                .with_state(state.clone()),
        }
    }

    /// `GET /api/v1{path}`.
    pub async fn get(&self, principal: &ConnectorPrincipal, path: &str) -> Result<Value, ApiError> {
        self.call(principal, Method::GET, path, None::<()>).await
    }

    /// Send `method` to `/api/v1{path}` with an optional JSON body, returning
    /// the JSON response (`null` for an empty one).
    pub async fn call(
        &self,
        principal: &ConnectorPrincipal,
        method: Method,
        path: &str,
        body: Option<impl Serialize>,
    ) -> Result<Value, ApiError> {
        self.send(principal, method, path, body, false).await
    }

    /// [`Self::call`] for an action the user confirmed in the browser: the
    /// scope guard then allows what a connector does only with that
    /// confirmation. Its ceiling still applies.
    pub async fn call_confirmed(
        &self,
        principal: &ConnectorPrincipal,
        method: Method,
        path: &str,
        body: Option<impl Serialize>,
    ) -> Result<Value, ApiError> {
        self.send(principal, method, path, body, true).await
    }

    async fn send(
        &self,
        principal: &ConnectorPrincipal,
        method: Method,
        path: &str,
        body: Option<impl Serialize>,
        user_confirmed: bool,
    ) -> Result<Value, ApiError> {
        let request = request(principal, method, path, body, user_confirmed)?;
        let response = self.oneshot(request).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
            .await
            .map_err(|e| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to read the response: {e}"),
                )
            })?;
        if status.is_success() {
            if bytes.is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_slice(&bytes).map_err(|e| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("The response was not JSON: {e}"),
                )
            });
        }
        Err(error_from(status, &bytes))
    }

    /// The path of `project`'s service account named by email or ID.
    pub async fn service_account_path(
        &self,
        principal: &ConnectorPrincipal,
        project: &str,
        service_account: &str,
    ) -> Result<String, ApiError> {
        let base = project_path(project, "/service-accounts")?;
        let listed = self.get(principal, &base).await?;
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

impl Dispatcher {
    async fn oneshot(&self, request: Request<Body>) -> axum::response::Response {
        match self.router.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        }
    }

    /// `GET /api/v1{path}` on a server-sent-events route that ends on its own
    /// (logs without `follow`): the `(event, data)` pairs it sent, up to the
    /// first `page_complete`/`backlog_complete`, within a time limit.
    pub async fn get_events(
        &self,
        principal: &ConnectorPrincipal,
        path: &str,
    ) -> Result<Vec<(String, Value)>, ApiError> {
        use futures::StreamExt;
        let mut request = request(principal, Method::GET, path, None::<()>, false)?;
        let accept = axum::http::HeaderValue::from_static("text/event-stream");
        request.headers_mut().insert(header::ACCEPT, accept);
        let response = self.oneshot(request).await;
        let status = response.status();
        if !status.is_success() {
            let bytes = axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
                .await
                .unwrap_or_default();
            return Err(error_from(status, &bytes));
        }
        let mut stream = response.into_body().into_data_stream();
        // Raw bytes: a chunk can end inside a multi-byte character, so only a
        // complete event block is decoded.
        let mut buffer: Vec<u8> = Vec::new();
        let mut events = Vec::new();
        let deadline = tokio::time::Instant::now() + EVENTS_TIMEOUT;
        loop {
            let chunk = match tokio::time::timeout_at(deadline, stream.next()).await {
                Ok(Some(Ok(chunk))) => chunk,
                Ok(Some(Err(e))) => {
                    return Err(ApiError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("The stream failed: {e}"),
                    ))
                }
                // Ended, or took too long: return what arrived.
                Ok(None) | Err(_) => break,
            };
            if buffer.len() + chunk.len() > MAX_RESPONSE_BYTES {
                break;
            }
            buffer.extend_from_slice(&chunk);
            while let Some(block) = next_block(&mut buffer) {
                if let Some(event) = parse_event(&block) {
                    let done = matches!(event.0.as_str(), "page_complete" | "backlog_complete");
                    events.push(event);
                    if done {
                        return Ok(events);
                    }
                }
            }
        }
        Ok(events)
    }
}

/// How long a tool waits for an event stream to finish.
const EVENTS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Take the first complete event block (up to a blank line) off `buffer`,
/// decoded. Blocks split across chunks decode whole.
fn next_block(buffer: &mut Vec<u8>) -> Option<String> {
    let end = buffer.windows(2).position(|w| w == b"\n\n")?;
    let block: Vec<u8> = buffer.drain(..end + 2).collect();
    Some(String::from_utf8_lossy(&block).into_owned())
}

/// One server-sent event block as `(event, data)`; keep-alive comments and
/// blocks without data are skipped.
fn parse_event(block: &str) -> Option<(String, Value)> {
    let mut event = "message".to_string();
    let mut data = Vec::new();
    for line in block.lines() {
        if let Some(value) = line.strip_prefix("event:") {
            event = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    if data.is_empty() {
        return None;
    }
    let data = data.join("\n");
    let value = serde_json::from_str(&data).unwrap_or(Value::String(data));
    Some((event, value))
}

/// The typed API's error body: `{"error": …, "suggestions": […]}` from a
/// handler, or plain text from a middleware.
fn error_from(status: StatusCode, bytes: &[u8]) -> ApiError {
    let parsed: Option<Value> = serde_json::from_slice(bytes).ok();
    let message = parsed
        .as_ref()
        .and_then(|body| body.get("error").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| {
            let text = String::from_utf8_lossy(bytes).trim().to_string();
            if text.is_empty() {
                status
                    .canonical_reason()
                    .unwrap_or("Request failed")
                    .to_string()
            } else {
                text
            }
        });
    let suggestions = parsed
        .as_ref()
        .and_then(|body| body.get("suggestions"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    ApiError {
        status,
        message,
        suggestions,
    }
}

/// A name as one path segment: letters, digits, `.`, `_` and `-` only, which
/// every name, key, deployment ID and domain the tools take fits. Anything
/// else is refused rather than encoded, so a name can never step into another
/// route.
pub fn segment(what: &str, value: &str) -> Result<String, ApiError> {
    let valid = !value.is_empty()
        && value != "."
        && value != ".."
        && value.len() <= 253
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if valid {
        Ok(value.to_string())
    } else {
        Err(ApiError::invalid(format!(
            "'{value}' is not a valid {what}"
        )))
    }
}

/// A request to `/api/v1{path}` as the connector, with an optional JSON body.
fn request(
    principal: &ConnectorPrincipal,
    method: Method,
    path: &str,
    body: Option<impl Serialize>,
    user_confirmed: bool,
) -> Result<Request<Body>, ApiError> {
    let mut builder = Request::builder()
        .method(method)
        .uri(format!("/api/v1{path}"));
    let body = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(
                serde_json::to_vec(&body)
                    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
            )
        }
        None => Body::empty(),
    };
    let mut request = builder
        .body(body)
        .map_err(|e| ApiError::invalid(format!("Invalid request: {e}")))?;
    request.extensions_mut().insert(principal.clone());
    if user_confirmed {
        request.extensions_mut().insert(UserConfirmed);
    }
    Ok(request)
}

/// `body` with `None` fields left out.
pub fn compact(pairs: &[(&str, Option<Value>)]) -> Value {
    Value::Object(
        pairs
            .iter()
            .filter_map(|(k, v)| v.clone().map(|v| (k.to_string(), v)))
            .collect(),
    )
}

/// `/projects/{project}{rest}`.
pub fn project_path(project: &str, rest: &str) -> Result<String, ApiError> {
    Ok(format!("/projects/{}{rest}", segment("project", project)?))
}

/// The path of variable `key`, plus `suffix`, project-wide or in `environment`.
pub fn env_var_path(
    project: &str,
    key: &str,
    suffix: &str,
    environment: Option<&str>,
) -> Result<String, ApiError> {
    let key = segment("key", key)?;
    let environment = query(&[("environment", environment)]);
    project_path(project, &format!("/env/{key}{suffix}{environment}"))
}

/// `?name=value&…` from the pairs that have a value, or nothing.
pub fn query(pairs: &[(&str, Option<&str>)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    let mut any = false;
    for (name, value) in pairs {
        if let Some(value) = value {
            serializer.append_pair(name, value);
            any = true;
        }
    }
    if any {
        format!("?{}", serializer.finish())
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_character_split_across_chunks_decodes_whole() {
        let event = "data: {\"line\": \"Grüße 🚀\"}\n\n".as_bytes();
        let split = event.len() - 6; // inside the emoji
        let mut buffer = event[..split].to_vec();
        assert_eq!(super::next_block(&mut buffer), None);
        buffer.extend_from_slice(&event[split..]);
        let block = super::next_block(&mut buffer).unwrap();
        let (_, data) = super::parse_event(&block).unwrap();
        assert_eq!(data["line"], "Grüße 🚀");
        assert!(buffer.is_empty());
    }

    use super::*;

    #[test]
    fn segments_refuse_anything_that_could_change_the_route() {
        assert_eq!(segment("project", "my-app").unwrap(), "my-app");
        assert_eq!(
            segment("domain", "app.example.com").unwrap(),
            "app.example.com"
        );
        assert_eq!(segment("key", "DATABASE_URL").unwrap(), "DATABASE_URL");
        for bad in ["", ".", "..", "a/b", "a?b", "a#b", "a%2Fb", "a b", "../x"] {
            assert!(segment("project", bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn queries_skip_absent_values_and_encode() {
        assert_eq!(query(&[("a", None)]), "");
        assert_eq!(
            query(&[
                ("environment", Some("prod")),
                ("x", None),
                ("q", Some("a b&c"))
            ]),
            "?environment=prod&q=a+b%26c"
        );
    }

    #[test]
    fn events_parse_and_skip_keep_alives() {
        assert_eq!(parse_event(":\n\n"), None);
        assert_eq!(
            parse_event("event: log\ndata: {\"line\":\"hi\"}\n\n"),
            Some(("log".to_string(), serde_json::json!({"line": "hi"})))
        );
        assert_eq!(
            parse_event("data: plain\n\n"),
            Some(("message".to_string(), Value::String("plain".into())))
        );
    }

    #[test]
    fn errors_read_handler_and_middleware_bodies() {
        let handler = error_from(
            StatusCode::NOT_FOUND,
            br#"{"error": "Project 'x' not found", "suggestions": ["y"]}"#,
        );
        assert_eq!(handler.message, "Project 'x' not found");
        assert_eq!(handler.suggestions, vec!["y".to_string()]);
        assert_eq!(
            handler.to_string(),
            "Project 'x' not found Did you mean: y?"
        );

        let middleware = error_from(StatusCode::UNAUTHORIZED, b"Invalid token");
        assert_eq!(middleware.message, "Invalid token");

        let empty = error_from(StatusCode::FORBIDDEN, b"");
        assert_eq!(empty.message, "Forbidden");
    }
}
