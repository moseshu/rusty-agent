// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Stored MCP OAuth credentials for a server that belongs to a remote executor.
//!
//! The source builds the OAuth transport over the environment's HTTP client, so discovery,
//! refresh and protocol requests travel through the executor, and the stored credential is named
//! for that environment. A local server's credential under the bare name is never used.

#[path = "mcp_oauth_support/mod.rs"]
mod support;

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use futures::SinkExt;
use futures::StreamExt;
use oauth2::RefreshToken;
use pretty_assertions::assert_eq;
use ra_coding::mcp::CodingMcpRuntime;
use ra_coding::mcp::oauth::StoredOAuthTokens;
use ra_coding::mcp::oauth::save_oauth_tokens;
use ra_coding::mcp::product_mcp_servers_with_executor_and_oauth_for_test;
use ra_config::AuthKeyringBackendKind;
use ra_config::OAuthCredentialsStoreMode;
use ra_executor::protocol::HTTP_REQUEST_BODY_DELTA_METHOD;
use ra_executor::protocol::HTTP_REQUEST_METHOD;
use ra_executor::protocol::HttpHeader;
use ra_executor::protocol::HttpRequestBodyDeltaNotification;
use ra_executor::protocol::HttpRequestParams;
use ra_executor::protocol::HttpRequestResponse;
use ra_executor::protocol::JSONRPCMessage;
use ra_executor::protocol::JSONRPCNotification;
use ra_executor::protocol::JSONRPCResponse;
use ra_mcp::McpServerRegistration;
use ra_mcp::ResolvedMcpCatalog;
use ra_mcp::tool::McpDiscoveryOptions;
use ra_protocol::server::protocol::McpServerConnectionStatus as Status;
use serde_json::Value;
use serde_json::json;
use support::TempHome;
use support::sample_tokens;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const URL: &str = "http://executor-only.invalid/mcp";
const ACCEPTED: &str = "Bearer executor-token";

type Requests = Arc<Mutex<Vec<(String, String, Option<String>)>>>;

fn response(
    path: &str,
    method: &str,
    authorization: Option<&str>,
    message: &Value,
) -> (u16, Vec<(&'static str, String)>, Vec<u8>) {
    let json = |body: Value| serde_json::to_vec(&body).unwrap();
    match (method, path) {
        ("GET", "/.well-known/oauth-authorization-server/mcp") => (
            200,
            vec![("content-type", "application/json".into())],
            json(json!({
                "issuer": URL,
                "authorization_endpoint": "http://executor-only.invalid/oauth/authorize",
                "token_endpoint": "http://executor-only.invalid/oauth/token",
            })),
        ),
        (_, "/mcp") if authorization != Some(ACCEPTED) => (
            401,
            vec![("www-authenticate", r#"Bearer error="invalid_token""#.into())],
            Vec::new(),
        ),
        ("GET", "/mcp") => (405, Vec::new(), Vec::new()),
        ("DELETE", "/mcp") => (200, Vec::new(), Vec::new()),
        ("POST", "/mcp") => {
            let initialize = message["method"] == "initialize";
            let result = match message["method"].as_str() {
                Some("initialize") => json!({
                    "protocolVersion":"2025-11-25","capabilities":{"tools":{}},
                    "serverInfo":{"name":"executor-oauth","version":"1"}
                }),
                Some("tools/list") => json!({"tools":[]}),
                Some(method) if method.starts_with("notifications/") => {
                    return (202, Vec::new(), Vec::new());
                }
                _ => json!({}),
            };
            let mut headers = vec![("content-type", "application/json".into())];
            if initialize {
                headers.push(("mcp-session-id", "session-1".into()));
            }
            (
                200,
                headers,
                json(json!({"jsonrpc":"2.0","id":message["id"],"result":result})),
            )
        }
        _ => (404, Vec::new(), Vec::new()),
    }
}

async fn serve_executor(socket: tokio::net::TcpStream, requests: Requests) {
    let mut websocket = tokio_tungstenite::accept_async(socket).await.unwrap();
    while let Some(Ok(WsMessage::Text(text))) = websocket.next().await {
        let JSONRPCMessage::Request(request) = serde_json::from_str(&text).unwrap() else {
            continue;
        };
        if request.method == "initialize" {
            let result = json!({"sessionId":"executor-oauth","environmentInfo":{
                "shell":{"name":"bash","path":"/bin/bash"},
                "capabilities":{"httpHeaderEnvVars":true}
            }});
            websocket
                .send(WsMessage::Text(
                    serde_json::to_string(&JSONRPCResponse {
                        id: request.id,
                        result,
                    })
                    .unwrap()
                    .into(),
                ))
                .await
                .unwrap();
            continue;
        }
        assert_eq!(request.method, HTTP_REQUEST_METHOD);
        let params: HttpRequestParams = serde_json::from_value(request.params.unwrap()).unwrap();
        let path = params
            .url
            .strip_prefix("http://executor-only.invalid")
            .unwrap()
            .to_owned();
        let authorization = params
            .headers
            .iter()
            .find(|header| header.name.eq_ignore_ascii_case("authorization"))
            .map(|header| header.value.clone());
        requests
            .lock()
            .unwrap()
            .push((params.method.clone(), path.clone(), authorization.clone()));
        let message = params.body.as_ref().map_or(Value::Null, |body| {
            serde_json::from_slice(body.as_ref()).unwrap_or(Value::Null)
        });
        let (status, headers, body) =
            response(&path, &params.method, authorization.as_deref(), &message);
        let headers = headers
            .into_iter()
            .map(|(name, value)| HttpHeader {
                name: name.into(),
                value,
                value_env_var: None,
            })
            .collect();
        let streamed = params.stream_response;
        let result = HttpRequestResponse {
            status,
            headers,
            body: if streamed {
                Vec::new().into()
            } else {
                body.clone().into()
            },
        };
        websocket
            .send(WsMessage::Text(
                serde_json::to_string(&JSONRPCResponse {
                    id: request.id,
                    result: serde_json::to_value(result).unwrap(),
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
        if streamed {
            let delta = HttpRequestBodyDeltaNotification {
                request_id: params.request_id,
                seq: 1,
                delta: body.into(),
                done: true,
                error: None,
            };
            websocket
                .send(WsMessage::Text(
                    serde_json::to_string(&JSONRPCNotification {
                        method: HTTP_REQUEST_BODY_DELTA_METHOD.into(),
                        params: Some(serde_json::to_value(delta).unwrap()),
                    })
                    .unwrap()
                    .into(),
                ))
                .await
                .unwrap();
        }
    }
}

fn executor_config() -> ra_config::McpServerConfig {
    let mut config: ra_config::McpServerConfig =
        serde_json::from_value(json!({"url": URL, "startup_timeout_sec": 5})).unwrap();
    config.environment_id = "remote".to_owned();
    config
}

fn tokens(name: &str, access_token: &str) -> StoredOAuthTokens {
    let mut tokens = sample_tokens();
    tokens.server_name = name.to_owned();
    tokens.url = URL.to_owned();
    tokens.issuer = Some(URL.to_owned());
    tokens.token_response.0 = oauth2::StandardTokenResponse::new(
        oauth2::AccessToken::new(access_token.to_owned()),
        oauth2::basic::BasicTokenType::Bearer,
        Default::default(),
    );
    tokens
        .token_response
        .0
        .set_refresh_token(Some(RefreshToken::new("refresh-token".to_owned())));
    let in_an_hour = std::time::SystemTime::now() + Duration::from_secs(3600);
    tokens.expires_at = Some(
        u64::try_from(
            in_an_hour
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap(),
    );
    tokens
}

async fn save(home: &std::path::Path, name: &str, access_token: &str) {
    save_oauth_tokens(
        home,
        name,
        &tokens(name, access_token),
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
    )
    .await
    .unwrap();
}

async fn executor() -> (ra_executor::EnvironmentManager, Requests) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let requests = Requests::default();
    let served = requests.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve_executor(socket, served.clone()));
        }
    });
    let manager = ra_executor::EnvironmentManager::create_for_tests(Some(url), None).await;
    (manager, requests)
}

fn registrations(
    home: &std::path::Path,
    manager: &ra_executor::EnvironmentManager,
) -> Vec<ra_coding::mcp::McpServerConfig> {
    let mut catalog = ResolvedMcpCatalog::builder();
    catalog.register(McpServerRegistration::from_executor_config(
        "docs".into(),
        executor_config(),
    ));
    let plan = product_mcp_servers_with_executor_and_oauth_for_test(
        &catalog.build(),
        home,
        manager,
        home,
        OAuthCredentialsStoreMode::File,
    );
    assert!(plan.unavailable.is_empty(), "{:?}", plan.unavailable);
    plan.servers
}

async fn connect(home: &std::path::Path) -> (Arc<CodingMcpRuntime>, Requests) {
    let (manager, requests) = executor().await;
    let runtime =
        CodingMcpRuntime::new(registrations(home, &manager), McpDiscoveryOptions::new()).unwrap();
    runtime.connect_all().await.unwrap();
    (runtime, requests)
}

fn protocol_requests(requests: &Requests) -> Vec<(String, Option<String>)> {
    requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, path, _)| path == "/mcp" && method != "GET")
        .map(|(method, _, authorization)| (method.clone(), authorization.clone()))
        .collect()
}

#[tokio::test]
async fn executor_server_uses_its_environment_credential_through_the_executor() {
    let home = TempHome::new();
    let credential_name = executor_config().oauth_credential_name("docs").into_owned();
    assert!(
        credential_name.starts_with("executor:"),
        "{credential_name}"
    );
    save(home.path(), &credential_name, "executor-token").await;
    // A local server with the same name and URL keeps a separate credential.
    save(home.path(), "docs", "local-token").await;

    let (runtime, requests) = connect(home.path()).await;
    let status = runtime.get_mcp_status().remove(0);
    assert_eq!(
        status.runtime_status(),
        Some(Status::Connected),
        "{status:?}"
    );
    runtime.shutdown().await.unwrap();

    let protocol = protocol_requests(&requests);
    assert!(
        protocol.iter().any(|(method, _)| method == "DELETE"),
        "{protocol:?}"
    );
    assert!(
        protocol
            .iter()
            .all(|(_, authorization)| authorization.as_deref() == Some(ACCEPTED)),
        "{protocol:?}"
    );
    // OAuth metadata discovery also went through the executor.
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .any(|(_, path, _)| path.starts_with("/.well-known/"))
    );
}

#[tokio::test]
async fn executor_server_never_uses_a_local_servers_credential() {
    let home = TempHome::new();
    save(home.path(), "docs", "executor-token").await;

    let (runtime, requests) = connect(home.path()).await;
    let status = runtime.get_mcp_status().remove(0);
    assert_eq!(
        status.runtime_status(),
        Some(Status::AuthenticationRequired),
        "{status:?}"
    );
    runtime.shutdown().await.unwrap();
    assert!(
        protocol_requests(&requests)
            .iter()
            .all(|(_, authorization)| authorization.is_none()),
        "{:?}",
        requests.lock().unwrap()
    );
}

/// A scripted executor counting its connections.
async fn spawn_executor() -> (String, Requests, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let requests = Requests::default();
    let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let served = requests.clone();
    let accepted = Arc::clone(&connections);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            accepted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::spawn(serve_executor(socket, served.clone()));
        }
    });
    (url, requests, connections)
}

fn write_environments(home: &std::path::Path, executor_url: &str) {
    std::fs::write(
        home.join("environments.toml"),
        format!(
            "default = 'local'\ninclude_local = true\n[[environments]]\nid = 'remote'\nurl = '{executor_url}'\n"
        ),
    )
    .unwrap();
}

/// Codex resolves a login without a thread from the global configuration and reaches an
/// executor-routed server through its process-wide environment manager. The plugin services'
/// global login uses the manager they share with their threads: discovery travels through the
/// executor, a second login reuses the same connection, and a later edit of `environments.toml`
/// does not move the route away from the one loaded threads use.
#[tokio::test]
async fn global_login_reaches_an_executor_server_through_its_environment() {
    use ra_protocol::server::PluginManagement as _;
    use ra_protocol::server::protocol::McpServerOauthLoginParams;

    let (executor_url, requests, connections) = spawn_executor().await;
    let (other_url, other_requests, other_connections) = spawn_executor().await;
    let home = TempHome::new();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "mcp_oauth_credentials_store = \"file\"\n\
             [mcp_servers.docs]\n\
             url = {URL:?}\n\
             environment_id = \"remote\"\n\
             [mcp_servers.docs.oauth]\n\
             client_id = \"executor-client\"\n"
        ),
    )
    .unwrap();
    write_environments(home.path(), &executor_url);
    let absolute =
        |path: &std::path::Path| ra_paths::AbsolutePathBuf::from_absolute_path(path).unwrap();
    let services = ra_coding::plugins::PluginServices::new(
        ra_coding::plugins::PluginConfigManager::new(
            ra_executor::LOCAL_FS.clone(),
            absolute(home.path()),
            absolute(home.path()),
            ra_config::ConfigLoadOptions::from(
                ra_config::LoaderOverrides::without_managed_config_for_tests(),
            ),
            Arc::new(ra_config::NoopThreadConfigLoader),
            ra_http::HttpClientFactory::new(ra_http::OutboundProxyPolicy::ReqwestDefault),
        ),
        Arc::new(ra_coding::skills::HostSkillsService::new(
            absolute(home.path()),
            false,
        )),
    );
    let adapter = services.protocol_adapter();
    let discoveries = |requests: &Requests| {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, path, _)| path.starts_with("/.well-known/"))
            .count()
    };

    for login in 0..2 {
        let started = adapter
            .start_mcp_oauth_login(&McpServerOauthLoginParams::new("docs").with_timeout_secs(1))
            .await
            .expect("plugin management resolves global logins")
            .expect("the executor route is available");
        let authorization = url::Url::parse(started.authorization_url()).unwrap();
        assert_eq!(
            authorization.origin(),
            url::Url::parse(URL).unwrap().origin()
        );
        assert!(
            authorization
                .query_pairs()
                .any(|(name, value)| name == "client_id" && value == "executor-client")
        );
        assert!(
            discoveries(&requests) > 0,
            "login {login}: discovery should travel through the executor"
        );
        // Later logins share the manager already prepared, not a rebuilt one.
        write_environments(home.path(), &other_url);
    }
    assert_eq!(
        connections.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "both logins share one executor connection"
    );
    assert_eq!(
        other_connections.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(discoveries(&other_requests), 0);
}

#[tokio::test]
async fn replacing_the_executor_under_the_same_id_routes_to_the_new_instance() {
    let home = TempHome::new();
    let key = executor_config().oauth_credential_name("docs").into_owned();
    save(home.path(), &key, "executor-token").await;
    let (runtime, old) = connect(home.path()).await;
    assert_eq!(
        runtime.get_mcp_status()[0].runtime_status(),
        Some(Status::Connected)
    );
    let (next, new) = executor().await;
    runtime
        .replace_mcp_servers(registrations(home.path(), &next))
        .await
        .unwrap();
    assert_eq!(
        runtime.connect_all().await.unwrap()[0].runtime_status(),
        Some(Status::Connected)
    );
    assert!(
        protocol_requests(&old)
            .iter()
            .any(|(method, _)| method == "DELETE")
    );
    assert!(
        protocol_requests(&new)
            .iter()
            .any(|(method, auth)| method == "POST" && auth.as_deref() == Some(ACCEPTED))
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn switching_oauth_home_with_identical_tokens_rebinds_future_reconnects() {
    let old = TempHome::new();
    let new = TempHome::new();
    let key = executor_config().oauth_credential_name("docs").into_owned();
    let credentials = tokens(&key, "executor-token");
    for home in [&old, &new] {
        save_oauth_tokens(
            home.path(),
            &key,
            &credentials,
            OAuthCredentialsStoreMode::File,
            AuthKeyringBackendKind::Direct,
        )
        .await
        .unwrap();
    }
    let (manager, requests) = executor().await;
    let runtime = CodingMcpRuntime::new(
        registrations(old.path(), &manager),
        McpDiscoveryOptions::new(),
    )
    .unwrap();
    assert_eq!(
        runtime.connect_all().await.unwrap()[0].runtime_status(),
        Some(Status::Connected)
    );
    runtime
        .replace_mcp_servers(registrations(new.path(), &manager))
        .await
        .unwrap();
    runtime.connect_all().await.unwrap();
    save(old.path(), &key, "stale-home").await;
    requests.lock().unwrap().clear();
    let status = runtime
        .reconnect_mcp_server(Some("docs"), false)
        .await
        .unwrap();
    assert_eq!(status[0].runtime_status(), Some(Status::Connected));
    let protocol = protocol_requests(&requests);
    assert!(protocol.iter().any(|(method, _)| method == "POST"));
    assert!(
        protocol
            .iter()
            .all(|(_, auth)| auth.as_deref() == Some(ACCEPTED))
    );
    runtime.shutdown().await.unwrap();
}
