//! OAuth authorization on the Streamable HTTP transport.
//!
//! Codex's HTTP adapter attaches the authorizing client's token to every POST, GET and DELETE
//! and returns structured challenges, so a rejected token is refreshed and retried once and a
//! host can classify authentication failures. These tests cover that contract on the native
//! transport, the host hooks around each request, and explicit-credential precedence.

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, header::AUTHORIZATION},
    response::{IntoResponse, Response},
    routing::any,
};
use futures::future::BoxFuture;
use oauth2::{AccessToken, RefreshToken, basic::BasicTokenType};
use ra_mcp::{
    client::{
        McpClient, McpClientOptions,
        http::{McpHttpAuthFailure, McpHttpOAuthConnection, McpHttpOAuthHooks, McpHttpParams},
    },
    rmcp::transport::auth::{
        AuthError, AuthorizationManager, AuthorizationMetadata, CredentialStore,
        InMemoryCredentialStore, OAuthHttpClient, OAuthHttpClientFuture, OAuthHttpRequest,
        OAuthTokenResponse, StoredCredentials, VendorExtraTokenFields,
    },
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const CHALLENGE: &str = r#"Bearer realm="challenge-secret", error="invalid_token""#;

#[derive(Clone, Debug)]
struct Seen {
    method: Method,
    rpc: Option<String>,
    authorization: Option<String>,
}

#[derive(Default)]
struct Fixture {
    /// The only bearer value the server accepts, or `None` to accept any request.
    accepted: Mutex<Option<String>>,
    /// Status and challenge returned for every POST, overriding the protocol response.
    rejection: Mutex<Option<(StatusCode, &'static str)>>,
    initialize_error: Mutex<bool>,
    seen: Mutex<Vec<Seen>>,
}

impl Fixture {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

struct Server {
    url: String,
    state: Arc<Fixture>,
}

async fn server() -> Server {
    let state = Arc::new(Fixture::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/mcp", any(handle))
        .with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server { url, state }
}

async fn handle(
    State(state): State<Arc<Fixture>>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let authorization = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    state.seen.lock().unwrap().push(Seen {
        method: method.clone(),
        rpc: body["method"].as_str().map(str::to_owned),
        authorization: authorization.clone(),
    });
    if let Some((status, challenge)) = *state.rejection.lock().unwrap() {
        if challenge.is_empty() {
            return (status, "rejected-secret").into_response();
        }
        return (status, [("www-authenticate", challenge)], "rejected-secret").into_response();
    }
    let accepted = state.accepted.lock().unwrap().clone();
    if let Some(accepted) = accepted
        && authorization.as_deref() != Some(accepted.as_str())
    {
        return (
            StatusCode::UNAUTHORIZED,
            [("www-authenticate", CHALLENGE)],
            "rejected-secret",
        )
            .into_response();
    }
    match method {
        Method::GET => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
        Method::DELETE => return StatusCode::OK.into_response(),
        _ => {}
    }
    let operation = body["method"].as_str().unwrap_or_default();
    if operation.starts_with("notifications/") {
        return StatusCode::ACCEPTED.into_response();
    }
    let payload = match operation {
        "initialize" if *state.initialize_error.lock().unwrap() => {
            json!({"jsonrpc":"2.0","id":body["id"],"error":{"code":-32603,"message":"boom"}})
        }
        "initialize" => json!({"jsonrpc":"2.0","id":body["id"],"result":{
            "protocolVersion":"2025-11-25","capabilities":{"tools":{}},
            "serverInfo":{"name":"fixture","version":"1"}}}),
        "tools/list" => json!({"jsonrpc":"2.0","id":body["id"],"result":{"tools":[]}}),
        _ => json!({"jsonrpc":"2.0","id":body["id"],"result":{}}),
    };
    let mut response = axum::Json(payload).into_response();
    if operation == "initialize" {
        response
            .headers_mut()
            .insert("mcp-session-id", "session-1".parse().unwrap());
    }
    response
}

/// Answers every token request with the next access token and counts the requests.
struct TokenEndpoint {
    access_token: &'static str,
    requests: Arc<AtomicUsize>,
}

impl OAuthHttpClient for TokenEndpoint {
    fn execute(&self, _: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let body = json!({
            "access_token": self.access_token,
            "token_type": "Bearer",
            "expires_in": 3600,
        });
        Box::pin(async move {
            Ok(oauth2::http::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(serde_json::to_vec(&body).unwrap())
                .unwrap())
        })
    }
}

async fn manager(
    url: &str,
    access_token: &str,
    refreshed_to: &'static str,
    token_requests: Arc<AtomicUsize>,
) -> AuthorizationManager {
    let mut manager = AuthorizationManager::new_with_oauth_http_client(
        url,
        Arc::new(TokenEndpoint {
            access_token: refreshed_to,
            requests: token_requests,
        }),
    )
    .await
    .unwrap();
    let mut metadata = AuthorizationMetadata::default();
    metadata.authorization_endpoint = "https://auth.example.test/authorize".into();
    metadata.token_endpoint = "https://auth.example.test/token".into();
    manager.set_metadata(metadata);
    manager.configure_client_id("client").unwrap();
    let mut response = OAuthTokenResponse::new(
        AccessToken::new(access_token.to_owned()),
        BasicTokenType::Bearer,
        VendorExtraTokenFields::default(),
    );
    response.set_refresh_token(Some(RefreshToken::new("refresh-secret".to_owned())));
    let store = InMemoryCredentialStore::new();
    store
        .save(StoredCredentials::new(
            "client".into(),
            Some(response),
            Vec::new(),
            None,
        ))
        .await
        .unwrap();
    manager.set_credential_store(store);
    manager
}

#[derive(Default)]
struct CountingHooks {
    prepared: AtomicUsize,
    persisted: AtomicUsize,
    failure: Mutex<Option<fn() -> AuthError>>,
}

impl McpHttpOAuthHooks for CountingHooks {
    fn prepare(&self) -> BoxFuture<'_, Result<(), AuthError>> {
        self.prepared.fetch_add(1, Ordering::SeqCst);
        let failure = *self.failure.lock().unwrap();
        Box::pin(async move { failure.map_or(Ok(()), |failure| Err(failure())) })
    }

    fn persist(&self) -> BoxFuture<'_, Result<(), AuthError>> {
        self.persisted.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}

fn with_manager(
    params: McpHttpParams,
    manager: AuthorizationManager,
    hooks: Option<Arc<CountingHooks>>,
) -> McpHttpParams {
    let connection = Arc::new(Mutex::new(Some(manager)));
    params.with_oauth(move |_| {
        let manager = connection.lock().unwrap().take();
        let hooks = hooks.clone();
        async move {
            Ok(manager.map(|manager| {
                let connection = McpHttpOAuthConnection::new(manager);
                match hooks {
                    Some(hooks) => connection.with_hooks(move |_| hooks),
                    None => connection,
                }
            }))
        }
    })
}

fn failure(error: &ra_core::error::Error) -> Option<McpHttpAuthFailure> {
    McpHttpAuthFailure::find(error)
}

async fn wait_for(state: &Fixture, method: Method) -> Vec<Seen> {
    for _ in 0..100 {
        let seen = state.seen();
        if seen.iter().any(|seen| seen.method == method) {
            return seen;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("server never saw a {method} request: {:?}", state.seen());
}

#[tokio::test]
async fn oauth_token_is_sent_on_post_get_and_delete() {
    let server = server().await;
    *server.state.accepted.lock().unwrap() = Some("Bearer access-1".into());
    let params = with_manager(
        McpHttpParams::new(&server.url),
        manager(&server.url, "access-1", "unused", Arc::default()).await,
        None,
    );

    let client = McpClient::connect_http("docs", params, McpClientOptions::default())
        .await
        .unwrap();
    client.list_tools().await.unwrap();
    wait_for(&server.state, Method::GET).await;
    client.cleanup().await.unwrap();
    let seen = wait_for(&server.state, Method::DELETE).await;

    for method in [Method::POST, Method::GET, Method::DELETE] {
        let requests = seen
            .iter()
            .filter(|seen| seen.method == method)
            .collect::<Vec<_>>();
        assert!(!requests.is_empty(), "no {method} request: {seen:?}");
        assert!(
            requests
                .iter()
                .all(|seen| seen.authorization.as_deref() == Some("Bearer access-1")),
            "{method} requests without the OAuth token: {requests:?}"
        );
    }
}

#[tokio::test]
async fn challenge_refreshes_once_and_retries_with_the_new_token() {
    let server = server().await;
    *server.state.accepted.lock().unwrap() = Some("Bearer fresh-token".into());
    let token_requests = Arc::new(AtomicUsize::new(0));
    let hooks = Arc::new(CountingHooks::default());
    let params = with_manager(
        McpHttpParams::new(&server.url),
        manager(
            &server.url,
            "stale-token",
            "fresh-token",
            token_requests.clone(),
        )
        .await,
        Some(hooks.clone()),
    );

    let client = McpClient::connect_http("docs", params, McpClientOptions::default())
        .await
        .unwrap();
    client.list_tools().await.unwrap();

    assert_eq!(token_requests.load(Ordering::SeqCst), 1);
    let posts = server
        .state
        .seen()
        .into_iter()
        .filter(|seen| seen.method == Method::POST)
        .map(|seen| (seen.rpc.unwrap_or_default(), seen.authorization))
        .collect::<Vec<_>>();
    assert_eq!(
        posts[..2],
        [
            ("initialize".into(), Some("Bearer stale-token".into())),
            ("initialize".into(), Some("Bearer fresh-token".into())),
        ]
    );
    assert!(
        posts[2..]
            .iter()
            .all(|(_, authorization)| authorization.as_deref() == Some("Bearer fresh-token")),
        "{posts:?}"
    );
    client.cleanup().await.unwrap();
    let prepared = hooks.prepared.load(Ordering::SeqCst);
    assert!(prepared >= 3, "{prepared}");
    // The challenge and cleanup also persist before sending their HTTP requests.
    assert!(hooks.persisted.load(Ordering::SeqCst) > prepared);
}

#[tokio::test]
async fn unauthenticated_challenges_are_classified_without_challenge_text() {
    let server = server().await;
    for (status, challenge, expected) in [
        (
            StatusCode::UNAUTHORIZED,
            CHALLENGE,
            McpHttpAuthFailure::AuthenticationRequired,
        ),
        (
            StatusCode::FORBIDDEN,
            r#"Bearer error="insufficient_scope", scope="files:read", realm="challenge-secret""#,
            McpHttpAuthFailure::InsufficientScope,
        ),
    ] {
        *server.state.rejection.lock().unwrap() = Some((status, challenge));
        let error = McpClient::connect_http(
            "docs",
            McpHttpParams::new(&server.url),
            McpClientOptions::default(),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(failure(&error), Some(expected), "{error}");
        let rendered = format!("{error} {error:?}");
        assert!(!rendered.contains("challenge-secret"), "{rendered}");
        assert!(!rendered.contains("rejected-secret"), "{rendered}");
    }

    // As in the source, only a challenge marks a 401 as an authentication failure.
    *server.state.rejection.lock().unwrap() = Some((StatusCode::UNAUTHORIZED, ""));
    let error = McpClient::connect_http(
        "docs",
        McpHttpParams::new(&server.url),
        McpClientOptions::default(),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(failure(&error), None, "{error}");
}

#[tokio::test]
async fn host_preparation_failures_keep_their_category() {
    let server = server().await;
    for (error, expected) in [
        (
            (|| AuthError::AuthorizationRequired) as fn() -> AuthError,
            McpHttpAuthFailure::AuthenticationRequired,
        ),
        (
            || AuthError::TokenRefreshFailed("provider-secret".into()),
            McpHttpAuthFailure::AuthorizationFailed,
        ),
    ] {
        let hooks = Arc::new(CountingHooks::default());
        *hooks.failure.lock().unwrap() = Some(error);
        let params = with_manager(
            McpHttpParams::new(&server.url),
            manager(&server.url, "access-1", "unused", Arc::default()).await,
            Some(hooks),
        );
        let error = McpClient::connect_http("docs", params, McpClientOptions::default())
            .await
            .err()
            .unwrap();
        assert_eq!(failure(&error), Some(expected));
        assert!(!format!("{error} {error:?}").contains("provider-secret"));
    }
    assert!(server.state.seen().is_empty(), "{:?}", server.state.seen());
}

#[tokio::test]
async fn explicit_authorization_takes_precedence_over_oauth() {
    let server = server().await;
    let invoked = Arc::new(AtomicUsize::new(0));
    let oauth = |params: McpHttpParams| {
        let invoked = invoked.clone();
        params.with_oauth(move |_| {
            invoked.fetch_add(1, Ordering::SeqCst);
            async {
                Ok(Some(McpHttpOAuthConnection::with_access_token(
                    "oauth-token",
                )))
            }
        })
    };
    let variable = format!("RA_MCP_OAUTH_PRECEDENCE_{}", std::process::id());
    // SAFETY: the variable name is unique to this test process and this test.
    unsafe { std::env::set_var(&variable, "env-token") };
    for (params, expected) in [
        (
            McpHttpParams::new(&server.url).with_headers(BTreeMap::from([(
                "Authorization".into(),
                "Bearer static-token".into(),
            )])),
            "Bearer static-token",
        ),
        (
            McpHttpParams::new(&server.url).with_bearer_token_env_var(&variable),
            "Bearer env-token",
        ),
        (
            McpHttpParams::new(&server.url).with_auth(|request| async move {
                Ok(request.header("authorization", "Bearer hook-token"))
            }),
            "Bearer hook-token",
        ),
    ] {
        server.state.seen.lock().unwrap().clear();
        let client = McpClient::connect_http("docs", oauth(params), McpClientOptions::default())
            .await
            .unwrap();
        client.cleanup().await.unwrap();
        let seen = server.state.seen();
        assert!(
            seen.iter()
                .filter(|seen| seen.method == Method::POST)
                .all(|seen| seen.authorization.as_deref() == Some(expected)),
            "{seen:?}"
        );
    }
    assert_eq!(invoked.load(Ordering::SeqCst), 0);

    let client = McpClient::connect_http(
        "docs",
        oauth(McpHttpParams::new(&server.url)),
        McpClientOptions::default(),
    )
    .await
    .unwrap();
    client.cleanup().await.unwrap();
    assert_eq!(invoked.load(Ordering::SeqCst), 1);
    assert!(
        server
            .state
            .seen()
            .iter()
            .any(|seen| seen.authorization.as_deref() == Some("Bearer oauth-token"))
    );
}

#[tokio::test]
async fn exchange_requests_carry_the_oauth_token_and_failed_initialize_cleanup_uses_it() {
    let server = server().await;
    *server.state.accepted.lock().unwrap() = Some("Bearer access-1".into());
    *server.state.initialize_error.lock().unwrap() = true;
    let exchanged = Arc::new(AtomicUsize::new(0));
    let counter = exchanged.clone();
    let http = ra_mcp::client::http::reqwest::Client::new();
    let params = with_manager(
        McpHttpParams::new(&server.url).with_http_exchange(move |request| {
            counter.fetch_add(1, Ordering::SeqCst);
            let http = http.clone();
            async move { http.execute(request).await.map_err(std::io::Error::other) }
        }),
        manager(&server.url, "access-1", "unused", Arc::default()).await,
        None,
    );

    let error = McpClient::connect_http("docs", params, McpClientOptions::default())
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("boom"), "{error}");
    let seen = wait_for(&server.state, Method::DELETE).await;
    assert!(exchanged.load(Ordering::SeqCst) >= 2);
    assert!(
        seen.iter()
            .all(|seen| seen.authorization.as_deref() == Some("Bearer access-1")),
        "{seen:?}"
    );
}

#[test]
fn stored_oauth_requires_the_exact_configured_endpoint() {
    use ra_config::{AuthKeyringBackendKind, McpServerConfig, OAuthCredentialsStoreMode};
    use ra_http::{HttpClientFactory, OutboundProxyPolicy};
    use ra_mcp::oauth::{McpOAuthRefreshMode, OAuthConnectionPolicy, StreamableHttpRedirectMode};

    let home = tempfile::tempdir().unwrap();
    let policy = OAuthConnectionPolicy::new(
        home.path().into(),
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
        McpOAuthRefreshMode::Legacy,
    );
    let config: McpServerConfig = serde_json::from_value(json!({
        "url":"https://example.org/mcp?key=config-secret"
    }))
    .unwrap();
    let http = Arc::new(ra_executor::RouteAwareHttpClient::new(
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    ));
    for url in [
        "https://other.example.org/mcp?key=config-secret",
        "https://example.org/other?key=config-secret",
        "https://example.org/mcp?key=transport-secret",
    ] {
        let Err(error) = policy.attach(
            McpHttpParams::new(url),
            &config,
            "docs",
            http.clone(),
            StreamableHttpRedirectMode::Legacy,
        ) else {
            panic!("accepted a different OAuth endpoint");
        };
        assert!(error.to_string().contains("endpoint"));
        assert!(!error.to_string().contains("secret"));
    }
}
