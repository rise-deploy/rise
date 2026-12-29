//! Bearer-token authentication for the Metacontroller webhook.
//!
//! A random token lives in a Kubernetes Secret, created by Rise or by the
//! operator. The chart's `CompositeController` references that Secret so
//! Metacontroller sends the token with every call. Unlike the pod-IP check, this does not depend on the
//! cluster network preserving the caller's source address.

use std::collections::BTreeMap;
use std::sync::RwLock;
use std::time::Duration;

use anyhow::{anyhow, bail, Context};
use axum::http::{header::AUTHORIZATION, HeaderMap};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::ByteString;
use kube::api::{ObjectMeta, PostParams};
use kube::Api;
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Data key holding the token. The chart's `secretRef.key` must match.
pub const TOKEN_KEY: &str = "token";

/// Shortest token accepted from a Secret Rise did not create.
const MIN_TOKEN_LEN: usize = 32;

const RETRY_INTERVAL: Duration = Duration::from_secs(5);
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

pub struct WebhookTokenAuth {
    secrets: Api<Secret>,
    namespace: String,
    name: String,
    /// Create the Secret when it is missing, rather than report an error.
    create_missing: bool,
    token: RwLock<Option<String>>,
}

impl WebhookTokenAuth {
    /// `secret_ref` is `<namespace>/<name>`.
    pub fn new(
        kube_client: kube::Client,
        secret_ref: &str,
        create_missing: bool,
    ) -> anyhow::Result<Self> {
        let (namespace, name) = parse_secret_ref(secret_ref)?;
        Ok(Self {
            secrets: Api::namespaced(kube_client, namespace),
            namespace: namespace.to_string(),
            name: name.to_string(),
            create_missing,
            token: RwLock::new(None),
        })
    }

    /// Whether the request carries the current token. `false` until the Secret
    /// has been read for the first time.
    pub fn accepts(&self, headers: &HeaderMap) -> bool {
        let token = self.token.read().expect("webhook token lock poisoned");
        token
            .as_deref()
            .is_some_and(|token| bearer_matches(headers, token))
    }

    /// Keep the cached token current until shutdown, and the Secret present if
    /// Rise is to create it.
    ///
    /// Metacontroller does not start the controller while the Secret is
    /// missing, and retries on its own once it appears.
    pub async fn run(&self, shutdown: CancellationToken) {
        loop {
            let delay = match self.sync().await {
                Ok(()) => REFRESH_INTERVAL,
                Err(e) => {
                    warn!(
                        namespace = %self.namespace,
                        secret = %self.name,
                        "Failed to sync the Metacontroller webhook token Secret: {:?}", e
                    );
                    RETRY_INTERVAL
                }
            };
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    async fn sync(&self) -> anyhow::Result<()> {
        let secret = match self.get().await? {
            Some(secret) => secret,
            None if self.create_missing => self.create().await?,
            None => bail!(
                "the Secret does not exist and Rise is configured not to create it; \
                 create it with a {TOKEN_KEY:?} key of at least {MIN_TOKEN_LEN} characters"
            ),
        };
        let token = read_token(&secret)?;
        *self.token.write().expect("webhook token lock poisoned") = Some(token);
        Ok(())
    }

    async fn get(&self) -> anyhow::Result<Option<Secret>> {
        self.secrets
            .get_opt(&self.name)
            .await
            .context("reading the Secret")
    }

    async fn create(&self) -> anyhow::Result<Secret> {
        // Reuse a token already held: Metacontroller reads the Secret only when
        // it starts the controller, so a new value would lock it out.
        let held = self
            .token
            .read()
            .expect("webhook token lock poisoned")
            .clone();
        let token = held.unwrap_or_else(generate_token);
        let secret = Secret {
            metadata: ObjectMeta {
                name: Some(self.name.clone()),
                labels: Some(BTreeMap::from([(
                    "app.kubernetes.io/managed-by".to_string(),
                    "rise".to_string(),
                )])),
                ..Default::default()
            },
            data: Some(BTreeMap::from([(
                TOKEN_KEY.to_string(),
                ByteString(token.into_bytes()),
            )])),
            type_: Some("Opaque".to_string()),
            ..Default::default()
        };
        match self.secrets.create(&PostParams::default(), &secret).await {
            Ok(created) => {
                info!(
                    namespace = %self.namespace,
                    secret = %self.name,
                    "Created the Metacontroller webhook token Secret"
                );
                Ok(created)
            }
            // Another replica created it first; its token wins.
            Err(kube::Error::Api(e)) if e.code == 409 => self
                .get()
                .await?
                .ok_or_else(|| anyhow!("the Secret was deleted while it was being created")),
            Err(e) => Err(e).context("creating the Secret"),
        }
    }
}

fn parse_secret_ref(secret_ref: &str) -> anyhow::Result<(&str, &str)> {
    match secret_ref.trim().split_once('/') {
        Some((namespace, name))
            if !namespace.is_empty() && !name.is_empty() && !name.contains('/') =>
        {
            Ok((namespace, name))
        }
        _ => bail!(
            "kubernetes.metacontroller_webhook_token_secret must be \"<namespace>/<name>\", \
             got {secret_ref:?}"
        ),
    }
}

fn generate_token() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

/// Read the token, trimmed the way Metacontroller trims it before sending.
fn read_token(secret: &Secret) -> anyhow::Result<String> {
    let bytes = secret
        .data
        .as_ref()
        .and_then(|data| data.get(TOKEN_KEY))
        .ok_or_else(|| anyhow!("the Secret has no {TOKEN_KEY:?} key"))?;
    let token = std::str::from_utf8(&bytes.0)
        .with_context(|| format!("the Secret's {TOKEN_KEY:?} key is not UTF-8"))?
        .trim();
    if token.len() < MIN_TOKEN_LEN {
        bail!("the Secret's {TOKEN_KEY:?} key is shorter than {MIN_TOKEN_LEN} characters");
    }
    Ok(token.to_string())
}

fn bearer_matches(headers: &HeaderMap, token: &str) -> bool {
    let Some(value) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some((scheme, presented)) = value.split_once(' ') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer")
        && presented.trim().as_bytes().ct_eq(token.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(key: &str, value: &str) -> Secret {
        Secret {
            data: Some(BTreeMap::from([(
                key.to_string(),
                ByteString(value.as_bytes().to_vec()),
            )])),
            ..Default::default()
        }
    }

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, value.parse().unwrap());
        headers
    }

    #[test]
    fn parses_secret_refs() {
        assert_eq!(
            parse_secret_ref("rise/rise-token").unwrap(),
            ("rise", "rise-token")
        );
        for bad in ["", "rise", "/name", "ns/", "a/b/c"] {
            assert!(parse_secret_ref(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn generated_tokens_are_unique_and_long_enough_to_read_back() {
        let token = generate_token();
        assert_ne!(token, generate_token());
        assert_eq!(read_token(&secret(TOKEN_KEY, &token)).unwrap(), token);
    }

    #[test]
    fn reads_a_token_with_a_trailing_newline() {
        let token = generate_token();
        let stored = secret(TOKEN_KEY, &format!("{token}\n"));
        assert_eq!(read_token(&stored).unwrap(), token);
    }

    #[test]
    fn rejects_missing_empty_and_short_tokens() {
        assert!(read_token(&Secret::default()).is_err());
        assert!(read_token(&secret("other", &generate_token())).is_err());
        assert!(read_token(&secret(TOKEN_KEY, "")).is_err());
        assert!(read_token(&secret(TOKEN_KEY, "short")).is_err());
    }

    #[test]
    fn matches_only_the_exact_bearer_token() {
        let token = generate_token();
        assert!(bearer_matches(&headers(&format!("Bearer {token}")), &token));
        assert!(bearer_matches(&headers(&format!("bearer {token}")), &token));
        assert!(!bearer_matches(&HeaderMap::new(), &token));
        assert!(!bearer_matches(&headers(&token), &token));
        assert!(!bearer_matches(&headers(&format!("Basic {token}")), &token));
        assert!(!bearer_matches(&headers("Bearer "), &token));
        assert!(!bearer_matches(
            &headers(&format!("Bearer {token}x")),
            &token
        ));
    }

    /// Just enough of the Secrets API to exercise [`WebhookTokenAuth::sync`].
    #[derive(Default)]
    struct FakeApi {
        stored: Option<serde_json::Value>,
        /// Stored by a competing replica when a create arrives.
        race: Option<serde_json::Value>,
    }
    type Shared = std::sync::Arc<std::sync::Mutex<FakeApi>>;

    fn status(code: u16, reason: &str) -> axum::response::Response {
        use axum::response::IntoResponse;
        let body = serde_json::json!({
            "kind": "Status", "apiVersion": "v1", "status": "Failure",
            "message": reason, "reason": reason, "code": code,
        });
        (
            axum::http::StatusCode::from_u16(code).unwrap(),
            axum::Json(body),
        )
            .into_response()
    }

    async fn auth_against(api: Shared) -> WebhookTokenAuth {
        auth_with(api, true).await
    }

    async fn auth_with(api: Shared, create_missing: bool) -> WebhookTokenAuth {
        use axum::extract::State;
        use axum::response::IntoResponse;
        use axum::routing::{get, post};
        use axum::Json;

        rustls::crypto::aws_lc_rs::default_provider()
            .install_default()
            .ok();
        let app = axum::Router::new()
            .route(
                "/api/v1/namespaces/rise/secrets/tok",
                get(|State(api): State<Shared>| async move {
                    match &api.lock().unwrap().stored {
                        Some(secret) => Json(secret.clone()).into_response(),
                        None => status(404, "NotFound"),
                    }
                }),
            )
            .route(
                "/api/v1/namespaces/rise/secrets",
                post(
                    |State(api): State<Shared>, Json(body): Json<serde_json::Value>| async move {
                        let mut api = api.lock().unwrap();
                        if let Some(theirs) = api.race.take() {
                            api.stored = Some(theirs);
                            return status(409, "AlreadyExists");
                        }
                        api.stored = Some(body.clone());
                        Json(body).into_response()
                    },
                ),
            )
            .with_state(api);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = kube::Client::try_from(kube::Config::new(url.parse().unwrap())).unwrap();
        WebhookTokenAuth::new(client, "rise/tok", create_missing).unwrap()
    }

    fn stored_token(api: &Shared) -> String {
        let stored = api.lock().unwrap().stored.clone().expect("a stored Secret");
        read_token(&serde_json::from_value(stored).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn creates_the_secret_and_restores_the_same_token_when_deleted() {
        let api = Shared::default();
        let auth = auth_against(api.clone()).await;
        assert!(!auth.accepts(&headers("Bearer ")), "no token before sync");

        auth.sync().await.unwrap();
        let token = stored_token(&api);
        assert!(auth.accepts(&headers(&format!("Bearer {token}"))));

        api.lock().unwrap().stored = None;
        auth.sync().await.unwrap();
        assert_eq!(stored_token(&api), token);
    }

    #[tokio::test]
    async fn adopts_the_token_of_a_replica_that_created_the_secret_first() {
        let theirs = generate_token();
        let api = Shared::default();
        api.lock().unwrap().race = Some(serde_json::to_value(secret(TOKEN_KEY, &theirs)).unwrap());
        let auth = auth_against(api.clone()).await;

        auth.sync().await.unwrap();
        assert!(auth.accepts(&headers(&format!("Bearer {theirs}"))));
        assert_eq!(stored_token(&api), theirs);
    }

    #[tokio::test]
    async fn waits_for_an_operator_managed_secret_instead_of_creating_it() {
        let api = Shared::default();
        let auth = auth_with(api.clone(), false).await;
        let error = auth.sync().await.unwrap_err().to_string();
        assert!(error.contains("does not exist"), "{error}");
        assert!(api.lock().unwrap().stored.is_none());

        let token = generate_token();
        api.lock().unwrap().stored = Some(serde_json::to_value(secret(TOKEN_KEY, &token)).unwrap());
        auth.sync().await.unwrap();
        assert!(auth.accepts(&headers(&format!("Bearer {token}"))));

        api.lock().unwrap().stored = None;
        assert!(auth.sync().await.is_err());
        assert!(api.lock().unwrap().stored.is_none());
        assert!(auth.accepts(&headers(&format!("Bearer {token}"))));
    }

    #[tokio::test]
    async fn picks_up_rotation_and_never_overwrites_an_unusable_secret() {
        let api = Shared::default();
        let auth = auth_against(api.clone()).await;
        auth.sync().await.unwrap();
        let old = stored_token(&api);

        let rotated = generate_token();
        api.lock().unwrap().stored =
            Some(serde_json::to_value(secret(TOKEN_KEY, &rotated)).unwrap());
        auth.sync().await.unwrap();
        assert!(auth.accepts(&headers(&format!("Bearer {rotated}"))));
        assert!(!auth.accepts(&headers(&format!("Bearer {old}"))));

        let unusable = serde_json::to_value(secret("password", "x")).unwrap();
        api.lock().unwrap().stored = Some(unusable.clone());
        assert!(auth.sync().await.is_err());
        assert_eq!(api.lock().unwrap().stored, Some(unusable));
        assert!(auth.accepts(&headers(&format!("Bearer {rotated}"))));
    }
}
