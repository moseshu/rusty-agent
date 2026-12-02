// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Stored MCP OAuth credentials at runtime: startup, refresh, persistence and failure reasons.
//!
//! Ported from the source's `streamable_http_oauth_startup` and `streamable_http_oauth_tool_call`
//! integration tests and its connection-manager failure-reason tests. The source drives a test
//! server binary through its RMCP client; here the product registry connects through
//! `PluginServices::bind_mcp_runtime`, with credentials in the File store of a private home.

#[path = "mcp_oauth_support/mod.rs"]
mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::Method;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::any;
use axum::routing::get;
use axum::routing::post;
use oauth2::TokenResponse;
use pretty_assertions::assert_eq;
use ra_coding::mcp::CodingMcpRuntime;
use ra_coding::mcp::oauth::StoredOAuthTokens;
use ra_coding::mcp::oauth::save_oauth_tokens;
use ra_coding::mcp::oauth::stored_oauth_credentials;
use ra_coding::mcp::oauth::test_api::{OAuthStoreKind, acquire_store_lock_for_write};
use ra_coding::plugins::PluginConfigManager;
use ra_coding::plugins::PluginServices;
use ra_coding::skills::HostSkillsService;
use ra_config::AuthKeyringBackendKind;
use ra_config::ConfigLoadOptions;
use ra_config::LoaderOverrides;
use ra_config::NoopThreadConfigLoader;
use ra_config::OAuthCredentialsStoreMode;
use ra_http::HttpClientFactory;
use ra_http::OutboundProxyPolicy;
use ra_mcp::tool::McpDiscoveryOptions;
use ra_paths::AbsolutePathBuf;
use ra_protocol::server::McpRuntimeControl;
use ra_protocol::server::protocol::McpAuthStatus;
use ra_protocol::server::protocol::McpServerConnectionStatus as Status;
use ra_protocol::server::protocol::McpServerStartupFailureReason;
use ra_protocol::server::protocol::McpServerStatus;
use serde_json::Value;
use serde_json::json;
use support::TempHome;
use support::sample_tokens;

const SERVER: &str = "docs";
const PROVIDER_ERROR_MARKER: &str = "synthetic-provider-credential";

#[derive(Clone, Copy)]
enum Refresh {
    Issue(&'static str),
    Reject,
    Fail,
}

struct Fixture {
    accepted: Mutex<String>,
    refresh: Mutex<Refresh>,
    token_requests: AtomicUsize,
    refresh_tokens: Mutex<Vec<String>>,
    seen: Mutex<Vec<(Method, Option<String>, Option<String>)>>,
    token_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    gateway_root: Option<std::path::PathBuf>,
}

struct OAuthServer {
    base: String,
    state: Arc<Fixture>,
}

impl OAuthServer {
    async fn start(accepted: &str, refresh: Refresh) -> Self {
        Self::start_with_gateway(accepted, refresh, None).await
    }

    async fn start_with_gateway(
        accepted: &str,
        refresh: Refresh,
        gateway_root: Option<std::path::PathBuf>,
    ) -> Self {
        let state = Arc::new(Fixture {
            accepted: Mutex::new(accepted.to_owned()),
            refresh: Mutex::new(refresh),
            token_requests: AtomicUsize::new(0),
            refresh_tokens: Mutex::default(),
            seen: Mutex::default(),
            token_gate: Mutex::default(),
            gateway_root,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/mcp", any(mcp))
            .route("/.well-known/oauth-authorization-server/mcp", get(metadata))
            .route("/oauth/token", post(token))
            .with_state((state.clone(), base.clone()));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { base, state }
    }

    fn url(&self) -> String {
        format!("{}/mcp", self.base)
    }

    fn accept(&self, token: &str) {
        *self.state.accepted.lock().unwrap() = token.to_owned();
    }

    fn mcp_authorizations(&self) -> Vec<(Method, Option<String>, Option<String>)> {
        self.state.seen.lock().unwrap().clone()
    }
}

type AppState = (Arc<Fixture>, String);

async fn metadata(State((state, base)): State<AppState>, headers: HeaderMap) -> Response {
    if state.gateway_root.is_some() && headers.get("x-mcp-gateway").is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    axum::Json(json!({
        "issuer": format!("{base}/mcp"),
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "scopes_supported": ["scope-a", "scope-b"],
    }))
    .into_response()
}

async fn token(State((state, _)): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    state.token_requests.fetch_add(1, Ordering::SeqCst);
    if let Some(root) = &state.gateway_root
        && headers
            .get("x-mcp-gateway")
            .is_none_or(|header| header != "rotated")
    {
        std::fs::write(root.join("gateway-rotated"), []).unwrap();
        return StatusCode::FORBIDDEN.into_response();
    }
    let gate = state.token_gate.lock().unwrap().clone();
    if let Some(gate) = gate {
        gate.notified().await;
    }
    let form = String::from_utf8_lossy(&body).into_owned();
    if let Some(refresh_token) = form
        .split('&')
        .find_map(|pair| pair.strip_prefix("refresh_token="))
    {
        state
            .refresh_tokens
            .lock()
            .unwrap()
            .push(refresh_token.to_owned());
    }
    let refresh = *state.refresh.lock().unwrap();
    match refresh {
        Refresh::Issue(access_token) => axum::Json(json!({
            "access_token": access_token,
            "token_type": "Bearer",
            "expires_in": 3600,
        }))
        .into_response(),
        Refresh::Reject => (
            StatusCode::BAD_REQUEST,
            axum::Json(
                json!({"error": "invalid_grant", "error_description": PROVIDER_ERROR_MARKER}),
            ),
        )
            .into_response(),
        Refresh::Fail => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn mcp(
    State((state, base)): State<AppState>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    // RMCP's OAuth discovery probes the resource without credentials; only protocol requests
    // are recorded.
    let protocol = method != Method::GET
        || headers
            .get("accept")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|accept| accept.contains("text/event-stream"));
    if protocol {
        state.seen.lock().unwrap().push((
            method.clone(),
            body["method"].as_str().map(str::to_owned),
            authorization.clone(),
        ));
    }
    if state.gateway_root.is_some() && headers.get("x-mcp-gateway").is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let accepted = format!("Bearer {}", state.accepted.lock().unwrap());
    if authorization.as_deref() != Some(accepted.as_str()) {
        let challenge = format!(
            r#"Bearer error="invalid_token", resource_metadata="{base}/.well-known/oauth-protected-resource/mcp""#
        );
        return (StatusCode::UNAUTHORIZED, [("www-authenticate", challenge)]).into_response();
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
    let result = match operation {
        "initialize" => json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}},
            "serverInfo":{"name":"oauth-fixture","version":"1"}}),
        "tools/list" => json!({"tools":[{"name":"echo","inputSchema":{"type":"object"},
            "annotations":{"readOnlyHint":true}}]}),
        _ => json!({}),
    };
    let mut response =
        axum::Json(json!({"jsonrpc":"2.0","id":body["id"],"result":result})).into_response();
    if operation == "initialize" {
        response
            .headers_mut()
            .insert("mcp-session-id", "session-1".parse().unwrap());
    }
    response
}

fn absolute(path: &Path) -> AbsolutePathBuf {
    AbsolutePathBuf::from_absolute_path(path).unwrap()
}

fn services(home: &Path) -> Arc<PluginServices> {
    let manager = PluginConfigManager::new(
        ra_executor::LOCAL_FS.clone(),
        absolute(home),
        absolute(home),
        ConfigLoadOptions::from(LoaderOverrides::without_managed_config_for_tests()),
        Arc::new(NoopThreadConfigLoader),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    );
    PluginServices::new(
        manager,
        Arc::new(HostSkillsService::new(absolute(home), false)),
    )
}

fn write_config(home: &Path, url: &str, coordinated: bool) {
    let features = if coordinated {
        "[features]\nmcp_oauth_refresh_coordination = true\n"
    } else {
        ""
    };
    std::fs::write(
        home.join("config.toml"),
        format!(
            "mcp_oauth_credentials_store = \"file\"\n{features}\n[mcp_servers.{SERVER}]\nurl = {url:?}\nstartup_timeout_sec = 10\n"
        ),
    )
    .unwrap();
}

fn tokens(url: &str, access_token: &str, expires_at: Option<u64>) -> StoredOAuthTokens {
    let mut tokens = sample_tokens();
    tokens.server_name = SERVER.to_owned();
    tokens.url = url.to_owned();
    tokens.issuer = Some(url.to_owned());
    tokens.token_response.0 = oauth2::StandardTokenResponse::new(
        oauth2::AccessToken::new(access_token.to_owned()),
        oauth2::basic::BasicTokenType::Bearer,
        Default::default(),
    );
    tokens
        .token_response
        .0
        .set_refresh_token(Some(oauth2::RefreshToken::new("refresh-token".to_owned())));
    tokens.expires_at = expires_at;
    tokens
}

fn now_millis() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

async fn save(home: &Path, tokens: &StoredOAuthTokens) {
    save_oauth_tokens(
        home,
        SERVER,
        tokens,
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
    )
    .await
    .unwrap();
}

fn stored(home: &Path, url: &str) -> Option<StoredOAuthTokens> {
    stored_oauth_credentials(
        home,
        SERVER,
        url,
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
    )
    .unwrap()
}

struct Running {
    runtime: Arc<CodingMcpRuntime>,
    _services: Arc<PluginServices>,
    _binding: ra_coding::plugins::ConsumerBinding,
}

async fn start(home: &Path) -> Running {
    let services = services(home);
    let runtime = CodingMcpRuntime::new(Vec::new(), McpDiscoveryOptions::new()).unwrap();
    runtime.start_background();
    let binding = services.bind_mcp_runtime(&runtime, absolute(home));
    let outcome = binding.wait_for(services.generation()).await.unwrap();
    assert_eq!(outcome.error(), None);
    Running {
        runtime,
        _services: services,
        _binding: binding,
    }
}

async fn settled(runtime: &CodingMcpRuntime) -> McpServerStatus {
    for _ in 0..1000 {
        let status = runtime
            .get_mcp_status()
            .into_iter()
            .find(|status| status.name() == SERVER)
            .unwrap();
        if !matches!(
            status.runtime_status(),
            Some(Status::NotStarted | Status::Starting)
        ) {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{SERVER} never settled: {:?}", runtime.get_mcp_status());
}

async fn inventory(runtime: &CodingMcpRuntime) -> Value {
    serde_json::to_value(McpRuntimeControl::inventory(runtime, SERVER, false).await).unwrap()
}

#[tokio::test]
async fn stored_credentials_authorize_every_request() {
    let home = TempHome::new();
    let server = OAuthServer::start("access-token", Refresh::Issue("unused")).await;
    write_config(home.path(), &server.url(), false);
    save(
        home.path(),
        &tokens(
            &server.url(),
            "access-token",
            Some(now_millis() + 3_600_000),
        ),
    )
    .await;

    let running = start(home.path()).await;
    let status = settled(&running.runtime).await;
    assert_eq!(
        status.runtime_status(),
        Some(Status::Connected),
        "{status:?}"
    );
    let listed = inventory(&running.runtime).await;
    assert!(listed["tools"]["echo"].is_object(), "{listed}");
    assert_eq!(listed["authStatus"], "oAuth");
    running.runtime.shutdown().await.unwrap();

    let seen = server.mcp_authorizations();
    assert!(seen.iter().any(|(method, ..)| method == Method::DELETE));
    assert!(
        seen.iter()
            .all(|(.., authorization)| authorization.as_deref() == Some("Bearer access-token")),
        "{seen:?}"
    );
    assert_eq!(server.state.token_requests.load(Ordering::SeqCst), 0);
}

async fn assert_expired_token_refresh(coordinated: bool) {
    let home = TempHome::new();
    let server = OAuthServer::start("fresh-token", Refresh::Issue("fresh-token")).await;
    write_config(home.path(), &server.url(), coordinated);
    let initial = tokens(&server.url(), "expired-token", Some(0));
    save(home.path(), &initial).await;

    let running = start(home.path()).await;
    let status = settled(&running.runtime).await;
    assert_eq!(
        status.runtime_status(),
        Some(Status::Connected),
        "{status:?}"
    );
    running.runtime.shutdown().await.unwrap();

    assert_eq!(server.state.token_requests.load(Ordering::SeqCst), 1);
    assert_eq!(
        *server.state.refresh_tokens.lock().unwrap(),
        ["refresh-token"]
    );
    let seen = server.mcp_authorizations();
    assert!(
        seen.iter()
            .all(|(.., authorization)| authorization.as_deref() == Some("Bearer fresh-token")),
        "the expired token must be refreshed before initialize: {seen:?}"
    );
    let persisted = stored(home.path(), &server.url()).unwrap();
    assert_eq!(
        persisted.token_response.0.access_token().secret(),
        "fresh-token"
    );
    // The provider omitted the refresh token and scopes; both carry forward.
    assert_eq!(
        persisted
            .token_response
            .0
            .refresh_token()
            .map(oauth2::RefreshToken::secret)
            .map(String::as_str),
        Some("refresh-token")
    );
    assert_eq!(persisted.issuer, initial.issuer);
    assert_eq!(persisted.client_id, initial.client_id);
    assert!(persisted.expires_at.unwrap() > now_millis());
}

#[tokio::test]
async fn refreshes_expired_persisted_token_before_initialize() {
    assert_expired_token_refresh(false).await;
}

#[tokio::test]
async fn coordinated_refresh_persists_expired_token_before_initialize() {
    assert_expired_token_refresh(true).await;
}

async fn assert_challenge_refresh(coordinated: bool) {
    let home = TempHome::new();
    let server = OAuthServer::start("access-token", Refresh::Issue("rotated-token")).await;
    write_config(home.path(), &server.url(), coordinated);
    save(
        home.path(),
        &tokens(
            &server.url(),
            "access-token",
            Some(now_millis() + 3_600_000),
        ),
    )
    .await;

    let running = start(home.path()).await;
    assert_eq!(
        settled(&running.runtime).await.runtime_status(),
        Some(Status::Connected)
    );
    // The server revokes the token; the next request is challenged and retried once.
    server.accept("rotated-token");
    let listed = McpRuntimeControl::inventory(running.runtime.as_ref(), SERVER, false).await;
    let listed = serde_json::to_value(listed).unwrap();
    assert!(listed["tools"]["echo"].is_object(), "{listed}");
    assert_eq!(server.state.token_requests.load(Ordering::SeqCst), 1);
    let persisted = stored(home.path(), &server.url()).unwrap();
    assert_eq!(
        persisted.token_response.0.access_token().secret(),
        "rotated-token"
    );
    running.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn challenge_after_startup_refreshes_retries_and_persists() {
    assert_challenge_refresh(false).await;
}

#[tokio::test]
async fn coordinated_challenge_refresh_persists_through_the_pinned_store() {
    assert_challenge_refresh(true).await;
}

#[tokio::test]
async fn rejected_refresh_requires_reauthentication() {
    let home = TempHome::new();
    let server = OAuthServer::start("never-issued", Refresh::Reject).await;
    write_config(home.path(), &server.url(), false);
    save(
        home.path(),
        &tokens(&server.url(), "expired-token", Some(0)),
    )
    .await;

    let running = start(home.path()).await;
    let status = settled(&running.runtime).await;
    assert_eq!(
        status.runtime_status(),
        Some(Status::AuthenticationRequired),
        "{status:?}"
    );
    assert_eq!(
        status.startup_failure_reason(),
        Some(McpServerStartupFailureReason::ReauthenticationRequired)
    );
    assert_eq!(
        status.startup_error(),
        Some(
            "The docs MCP server requires OAuth reauthentication. Use your client's MCP OAuth sign-in flow."
        )
    );
    // Stored credentials the server rejected no longer count as signed in.
    assert_eq!(
        inventory(&running.runtime).await["authStatus"],
        "notLoggedIn"
    );
    running.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_credentials_report_that_login_is_required() {
    let home = TempHome::new();
    let server = OAuthServer::start("never-issued", Refresh::Reject).await;
    write_config(home.path(), &server.url(), false);

    let running = start(home.path()).await;
    let status = settled(&running.runtime).await;
    assert_eq!(
        status.runtime_status(),
        Some(Status::AuthenticationRequired),
        "{status:?}"
    );
    assert_eq!(status.startup_failure_reason(), None);
    assert_eq!(
        status.startup_error(),
        Some("The docs MCP server is not logged in. Use your client's MCP OAuth sign-in flow.")
    );
    assert_eq!(
        inventory(&running.runtime).await["authStatus"],
        serde_json::to_value(McpAuthStatus::NotLoggedIn).unwrap()
    );
    // Without stored credentials, requests go out unauthenticated and nothing is refreshed.
    assert!(
        server
            .mcp_authorizations()
            .iter()
            .all(|(.., authorization)| authorization.is_none())
    );
    assert_eq!(server.state.token_requests.load(Ordering::SeqCst), 0);
    running.runtime.shutdown().await.unwrap();
}

/// The source's recovery after a login in another process: a server that failed authentication
/// starts again with the newly stored credentials before the next model call resolves its tools,
/// while unchanged credentials are not retried at every call.
#[tokio::test]
async fn credentials_stored_by_another_process_recover_before_the_next_model_call() {
    let home = TempHome::new();
    let server = OAuthServer::start("other-process-token", Refresh::Reject).await;
    write_config(home.path(), &server.url(), false);
    let running = start(home.path()).await;
    assert_eq!(
        settled(&running.runtime).await.runtime_status(),
        Some(Status::AuthenticationRequired)
    );
    let initializations = || {
        server
            .mcp_authorizations()
            .iter()
            .filter(|(_, rpc, _)| rpc.as_deref() == Some("initialize"))
            .count()
    };
    let tool_names = || async {
        let agent = ra_core::agent::AgentSpec::builder()
            .id(ra_core::agent::AgentId::new("probe"))
            .name("probe")
            .build()
            .unwrap();
        let run = ra_core::context::RunContext::new(ra_core::state::RunId::new("probe"), &agent);
        ra_core::tool::ToolResolver::get_tools(running.runtime.as_ref(), &run, &Default::default())
            .await
            .unwrap()
            .iter()
            .map(|tool| tool.schema().name().to_owned())
            .collect::<Vec<_>>()
    };

    assert!(!tool_names().await.iter().any(|name| name.ends_with("echo")));
    assert_eq!(initializations(), 1, "nothing changed in the store");

    save(
        home.path(),
        &tokens(
            &server.url(),
            "other-process-token",
            Some(now_millis() + 3_600_000),
        ),
    )
    .await;
    let names = tool_names().await;
    assert!(names.iter().any(|name| name.ends_with("echo")), "{names:?}");
    assert_eq!(
        settled(&running.runtime).await.runtime_status(),
        Some(Status::Connected)
    );
    assert_eq!(initializations(), 2);
    assert!(
        server
            .mcp_authorizations()
            .iter()
            .any(|(_, rpc, authorization)| {
                rpc.as_deref() == Some("initialize")
                    && authorization.as_deref() == Some("Bearer other-process-token")
            })
    );

    // The recovered connection is kept at later calls.
    tool_names().await;
    assert_eq!(initializations(), 2);
    running.runtime.shutdown().await.unwrap();
}

/// A failed connection pinned the file store; another process then logs in through the keyring
/// and removes the file entry. Recovery detects the keyring credentials by store policy and
/// re-pins that store, so the reconnect reads what was detected instead of the stale file, as
/// the source's rebuilt registration does.
#[test]
fn recovery_reconnects_with_the_store_holding_the_new_credentials() {
    use ra_coding::mcp::oauth::test_api;
    use ra_keyring_store::tests::MockKeyringStore;

    let home = TempHome::new();
    let url = "https://mcp.example.test/mcp";
    let keyring = MockKeyringStore::default();
    let credentials = test_api::ConnectionCredentials::new(
        home.path(),
        SERVER,
        url,
        OAuthCredentialsStoreMode::Auto,
        AuthKeyringBackendKind::Direct,
    );
    let rejected = tokens(url, "rejected-token", Some(now_millis() + 3_600_000));
    test_api::save_oauth_tokens_to_file(home.path(), &rejected).unwrap();
    let access_token = |tokens: Option<StoredOAuthTokens>| {
        tokens.map(|tokens| tokens.token_response.0.access_token().secret().clone())
    };
    assert_eq!(
        access_token(credentials.attempt(&keyring).unwrap()).as_deref(),
        Some("rejected-token")
    );
    assert!(!credentials.recover(&keyring), "nothing changed yet");

    let login = tokens(url, "keyring-token", Some(now_millis() + 3_600_000));
    test_api::save_oauth_tokens_with_keyring(
        home.path(),
        &keyring,
        AuthKeyringBackendKind::Direct,
        SERVER,
        &login,
    )
    .unwrap();
    let key = test_api::compute_store_key(SERVER, url).unwrap();
    assert!(test_api::delete_oauth_tokens_from_file(home.path(), &key).unwrap());
    // Without recovery the pinned file store has nothing to offer.
    assert_eq!(credentials.attempt(&keyring).unwrap(), None);

    assert!(credentials.recover(&keyring));
    assert_eq!(
        access_token(credentials.attempt(&keyring).unwrap()).as_deref(),
        Some("keyring-token")
    );
    assert!(
        !credentials.recover(&keyring),
        "the reconnect read the new credentials"
    );
}

/// As the source's snapshot `reload` does, a connection that chose the keyring rereads only the
/// keyring: a stale file entry is not mistaken for a new login when the keyring is emptied or
/// becomes unavailable.
#[test]
fn recovery_keeps_a_keyring_connection_on_the_keyring() {
    use keyring::Error as KeyringError;
    use ra_coding::mcp::oauth::test_api;
    use ra_keyring_store::tests::MockKeyringStore;

    let url = "https://mcp.example.test/mcp";
    let key = test_api::compute_store_key(SERVER, url).unwrap();
    for unavailable in [false, true] {
        let home = TempHome::new();
        let keyring = MockKeyringStore::default();
        let credentials = test_api::ConnectionCredentials::new(
            home.path(),
            SERVER,
            url,
            OAuthCredentialsStoreMode::Auto,
            AuthKeyringBackendKind::Direct,
        );
        let rejected = tokens(url, "rejected-token", Some(now_millis() + 3_600_000));
        test_api::save_oauth_tokens_with_keyring(
            home.path(),
            &keyring,
            AuthKeyringBackendKind::Direct,
            SERVER,
            &rejected,
        )
        .unwrap();
        assert!(credentials.attempt(&keyring).unwrap().is_some());

        if unavailable {
            keyring.set_error(&key, KeyringError::Invalid("error".into(), "load".into()));
        } else {
            test_api::delete_oauth_tokens_from_keyring_and_file(
                home.path(),
                &keyring,
                OAuthCredentialsStoreMode::Keyring,
                AuthKeyringBackendKind::Direct,
                SERVER,
                url,
            )
            .unwrap();
        }
        let stale = tokens(url, "stale-file-token", Some(now_millis() + 3_600_000));
        test_api::save_oauth_tokens_to_file(home.path(), &stale).unwrap();
        assert!(
            credentials.detect(&keyring).is_none(),
            "unavailable keyring: {unavailable}"
        );
    }
}

/// Detection only reads the store. A recovery found for one failed attempt is not applied once
/// a later attempt has run, so it cannot redirect that attempt's successor.
#[test]
fn recovery_is_applied_only_to_the_attempt_it_was_found_for() {
    use ra_coding::mcp::oauth::test_api;
    use ra_keyring_store::tests::MockKeyringStore;

    let home = TempHome::new();
    let url = "https://mcp.example.test/mcp";
    let keyring = MockKeyringStore::default();
    let credentials = test_api::ConnectionCredentials::new(
        home.path(),
        SERVER,
        url,
        OAuthCredentialsStoreMode::Auto,
        AuthKeyringBackendKind::Direct,
    );
    let rejected = tokens(url, "rejected-token", Some(now_millis() + 3_600_000));
    test_api::save_oauth_tokens_to_file(home.path(), &rejected).unwrap();
    credentials.attempt(&keyring).unwrap();
    let login = tokens(url, "keyring-token", Some(now_millis() + 3_600_000));
    test_api::save_oauth_tokens_with_keyring(
        home.path(),
        &keyring,
        AuthKeyringBackendKind::Direct,
        SERVER,
        &login,
    )
    .unwrap();

    let recovery = credentials.detect(&keyring).expect("the keyring changed");
    // Detecting changed nothing: the pinned file is still read.
    let access_token = |tokens: Option<StoredOAuthTokens>| {
        tokens.map(|tokens| tokens.token_response.0.access_token().secret().clone())
    };
    assert_eq!(
        access_token(credentials.attempt(&keyring).unwrap()).as_deref(),
        Some("rejected-token")
    );
    // That attempt superseded the one the recovery was found for.
    assert!(!credentials.apply(&recovery));
    assert_eq!(
        access_token(credentials.attempt(&keyring).unwrap()).as_deref(),
        Some("rejected-token")
    );
}

#[tokio::test]
async fn transient_refresh_failure_before_expiry_is_retryable() {
    let home = TempHome::new();
    let server = OAuthServer::start("access-token", Refresh::Fail).await;
    write_config(home.path(), &server.url(), false);
    // Inside the refresh window but not yet expired: a provider failure must not ask for login.
    let initial = tokens(&server.url(), "access-token", Some(now_millis() + 10_000));
    save(home.path(), &initial).await;

    let running = start(home.path()).await;
    let status = settled(&running.runtime).await;
    assert_eq!(status.runtime_status(), Some(Status::Failed), "{status:?}");
    assert_eq!(status.startup_failure_reason(), None);
    assert!(
        !status.startup_error().unwrap().contains("not logged in"),
        "{status:?}"
    );
    assert_eq!(server.state.token_requests.load(Ordering::SeqCst), 1);
    // The durable credentials stay for a later retry.
    assert_eq!(stored(home.path(), &server.url()), Some(initial));
    running.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn new_login_replaces_the_connection_but_its_own_refresh_does_not() {
    let home = TempHome::new();
    let server = OAuthServer::start("fresh-token", Refresh::Issue("fresh-token")).await;
    write_config(home.path(), &server.url(), false);
    save(
        home.path(),
        &tokens(&server.url(), "expired-token", Some(0)),
    )
    .await;
    let services = services(home.path());
    let runtime = CodingMcpRuntime::new(Vec::new(), McpDiscoveryOptions::new()).unwrap();
    runtime.start_background();
    let binding = services.bind_mcp_runtime(&runtime, absolute(home.path()));
    binding.wait_for(services.generation()).await.unwrap();
    assert_eq!(
        settled(&runtime).await.runtime_status(),
        Some(Status::Connected)
    );
    let initializations = || {
        server
            .mcp_authorizations()
            .iter()
            .filter(|(_, rpc, _)| rpc.as_deref() == Some("initialize"))
            .count()
    };
    assert_eq!(initializations(), 1);

    // The connection's own refresh rewrote the store; a refreshed plan keeps that connection.
    services.invalidate();
    binding.wait_for(services.generation()).await.unwrap();
    assert_eq!(
        settled(&runtime).await.runtime_status(),
        Some(Status::Connected)
    );
    assert_eq!(initializations(), 1);

    // A login elsewhere stores different credentials; the next reload reconnects with them.
    server.accept("login-token");
    save(
        home.path(),
        &tokens(&server.url(), "login-token", Some(now_millis() + 3_600_000)),
    )
    .await;
    services.invalidate();
    binding.wait_for(services.generation()).await.unwrap();
    for _ in 0..500 {
        if initializations() == 2
            && settled(&runtime).await.runtime_status() == Some(Status::Connected)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(initializations(), 2);
    assert_eq!(
        settled(&runtime).await.runtime_status(),
        Some(Status::Connected)
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn provider_refresh_errors_are_redacted_from_logs() {
    use std::io::{self, Write};

    struct LogCapture(Arc<Mutex<Vec<u8>>>);

    impl Write for LogCapture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let logs = Arc::new(Mutex::new(Vec::new()));
    let writer = Arc::clone(&logs);
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || LogCapture(Arc::clone(&writer)))
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);

    for coordinated in [false, true] {
        for expires_at in [0, now_millis() + 3_600_000] {
            let home = TempHome::new();
            let server = OAuthServer::start("never-issued", Refresh::Reject).await;
            write_config(home.path(), &server.url(), coordinated);
            save(
                home.path(),
                &tokens(&server.url(), "stale", Some(expires_at)),
            )
            .await;
            let running = start(home.path()).await;
            assert_eq!(
                settled(&running.runtime).await.runtime_status(),
                Some(Status::AuthenticationRequired)
            );
            assert_eq!(server.state.token_requests.load(Ordering::SeqCst), 1);
            running.runtime.shutdown().await.unwrap();
        }
    }

    let logs = logs.lock().unwrap();
    assert!(!String::from_utf8_lossy(&logs).contains(PROVIDER_ERROR_MARKER));
}

#[tokio::test]
async fn replacing_oauth_credentials_preserves_runtime_disable() {
    let home = TempHome::new();
    let server = OAuthServer::start("original", Refresh::Issue("unused")).await;
    write_config(home.path(), &server.url(), false);
    let expires_at = Some(now_millis() + 3_600_000);
    save(home.path(), &tokens(&server.url(), "original", expires_at)).await;
    let running = start(home.path()).await;
    assert_eq!(
        settled(&running.runtime).await.runtime_status(),
        Some(Status::Connected)
    );
    running
        .runtime
        .toggle_mcp_server(SERVER, false)
        .await
        .unwrap();
    assert_eq!(
        settled(&running.runtime).await.runtime_status(),
        Some(Status::Disabled)
    );

    server.accept("replacement");
    save(
        home.path(),
        &tokens(&server.url(), "replacement", expires_at),
    )
    .await;
    running._services.invalidate();
    running
        ._binding
        .wait_for(running._services.generation())
        .await
        .unwrap();
    assert_eq!(
        settled(&running.runtime).await.runtime_status(),
        Some(Status::Disabled)
    );

    running
        .runtime
        .toggle_mcp_server(SERVER, true)
        .await
        .unwrap();
    assert_eq!(
        settled(&running.runtime).await.runtime_status(),
        Some(Status::Connected)
    );
    running.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_challenge_refresh_persists_despite_cancelled_startup() {
    let home = TempHome::new();
    let server = OAuthServer::start("rotated-token", Refresh::Issue("rotated-token")).await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *server.state.token_gate.lock().unwrap() = Some(Arc::clone(&gate));
    write_config(home.path(), &server.url(), false);
    save(
        home.path(),
        &tokens(&server.url(), "rejected", Some(now_millis() + 3_600_000)),
    )
    .await;
    let running = start(home.path()).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.state.token_requests.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    running
        .runtime
        .toggle_mcp_server(SERVER, false)
        .await
        .unwrap();
    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if stored(home.path(), &server.url()).is_some_and(|tokens| {
                tokens.token_response.0.access_token().secret() == "rotated-token"
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        settled(&running.runtime).await.runtime_status(),
        Some(Status::Disabled)
    );
    running.runtime.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn oauth_discovery_and_token_retry_share_the_gateway_helper() {
    use std::io::Write;

    let home = TempHome::new();
    let server = OAuthServer::start_with_gateway(
        "fresh-token",
        Refresh::Issue("fresh-token"),
        Some(home.path().to_path_buf()),
    )
    .await;
    write_config(home.path(), &server.url(), false);
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(home.path().join("config.toml"))
        .unwrap();
    let helper = r#"if test -f gateway-rotated; then printf '%s' '{"x-mcp-gateway":"rotated"}'; else printf '%s' '{"x-mcp-gateway":"initial"}'; fi"#;
    writeln!(config, "http_headers_helper = '''{helper}'''").unwrap();
    save(
        home.path(),
        &tokens(&server.url(), "expired-token", Some(0)),
    )
    .await;

    let running = start(home.path()).await;
    assert_eq!(
        settled(&running.runtime).await.runtime_status(),
        Some(Status::Connected)
    );
    assert_eq!(server.state.token_requests.load(Ordering::SeqCst), 2);
    running.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn contended_store_does_not_replace_a_healthy_oauth_connection() {
    let home = TempHome::new();
    let server = OAuthServer::start("original", Refresh::Issue("unused")).await;
    write_config(home.path(), &server.url(), false);
    save(
        home.path(),
        &tokens(&server.url(), "original", Some(now_millis() + 3_600_000)),
    )
    .await;
    let running = start(home.path()).await;
    assert_eq!(
        settled(&running.runtime).await.runtime_status(),
        Some(Status::Connected)
    );

    let lock = acquire_store_lock_for_write(home.path(), OAuthStoreKind::File).unwrap();
    running._services.invalidate();
    running
        ._binding
        .wait_for(running._services.generation())
        .await
        .unwrap();
    assert_eq!(
        running.runtime.get_mcp_status()[0].runtime_status(),
        Some(Status::Connected)
    );
    drop(lock);
    assert_eq!(
        server
            .mcp_authorizations()
            .into_iter()
            .filter(|(_, method, _)| method.as_deref() == Some("initialize"))
            .count(),
        1
    );
    running.runtime.shutdown().await.unwrap();
}
