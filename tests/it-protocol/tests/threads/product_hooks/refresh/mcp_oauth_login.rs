// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! `mcpServer/oauth/login` and `mcpServer/oauthLogin/completed`, ported from the source's
//! app-server `mcp_server_status.rs` login cases.
//!
//! This client hosts no Client ID Metadata Document, so the source's automatic-CIMD case is
//! replaced by automatic DCR, and CIMD-only servers and explicit CIMD requests are refused.
use super::*;

use std::collections::BTreeMap;
use std::io::Read as _;
use std::io::Write as _;

use async_trait::async_trait;
use futures::future::BoxFuture;
use ra_protocol::frame::JsonRpcErrorObject;
use ra_protocol::server::McpOAuthLoginStart;
use ra_protocol::server::McpRuntimeControl;
use ra_protocol::server::protocol::McpServerOauthLoginParams;
use ra_protocol::server::protocol::McpServerStatus;
use url::Url;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Request;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

/// Sends the browser's redirect to the login's loopback listener.
async fn send_callback(callback_url: Url) {
    tokio::task::spawn_blocking(move || {
        let host = callback_url.host_str().unwrap().to_owned();
        let port = callback_url.port().unwrap();
        let mut stream = std::net::TcpStream::connect((host.as_str(), port)).unwrap();
        let mut target = callback_url.path().to_owned();
        if let Some(query) = callback_url.query() {
            target.push('?');
            target.push_str(query);
        }
        write!(
            stream,
            "GET {target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    })
    .await
    .unwrap();
}

fn query(url: &Url) -> BTreeMap<String, String> {
    url.query_pairs().into_owned().collect()
}

struct IssuerCase {
    issuer_supported: bool,
    configured_callback: Option<&'static str>,
    global_callback: Option<&'static str>,
    callback_issuer: Option<&'static str>,
    client_secret: Option<&'static str>,
    expected_success: bool,
}

/// The source's issuer and callback table: a registered client's login runs discovery and the
/// token exchange through the headers helper, keeps a stable callback only with issuer binding,
/// validates the returned issuer before the exchange, and never exposes the client secret.
#[tokio::test]
async fn oauth_login_validates_callback_issuer_and_uses_http_headers_helper() {
    for case in [
        IssuerCase {
            issuer_supported: false,
            configured_callback: Some("http://127.0.0.1/callback/registered"),
            global_callback: None,
            callback_issuer: None,
            client_secret: None,
            expected_success: true,
        },
        IssuerCase {
            issuer_supported: false,
            configured_callback: Some("http://127.0.0.1/callback/registered"),
            global_callback: Some("http://127.0.0.1/global/callback"),
            callback_issuer: None,
            client_secret: None,
            expected_success: true,
        },
        IssuerCase {
            issuer_supported: false,
            configured_callback: Some("http://127.0.0.1/callback/registered"),
            global_callback: Some("http://127.0.0.1/global/callback"),
            callback_issuer: Some("https://unexpected.example"),
            client_secret: None,
            expected_success: false,
        },
        IssuerCase {
            issuer_supported: true,
            configured_callback: Some("http://127.0.0.1/callback"),
            global_callback: None,
            callback_issuer: Some("matching"),
            client_secret: None,
            expected_success: true,
        },
        IssuerCase {
            issuer_supported: true,
            configured_callback: Some("http://127.0.0.1/callback"),
            global_callback: None,
            callback_issuer: Some("https://unexpected.example"),
            client_secret: None,
            expected_success: false,
        },
        IssuerCase {
            issuer_supported: true,
            configured_callback: Some("http://127.0.0.1/callback"),
            global_callback: None,
            callback_issuer: None,
            client_secret: None,
            expected_success: false,
        },
        IssuerCase {
            issuer_supported: false,
            configured_callback: None,
            global_callback: None,
            callback_issuer: None,
            client_secret: Some("test-client-secret"),
            expected_success: true,
        },
        IssuerCase {
            issuer_supported: true,
            configured_callback: Some("http://127.0.0.1/callback"),
            global_callback: None,
            callback_issuer: Some("matching"),
            client_secret: Some("test-client-secret"),
            expected_success: true,
        },
    ] {
        assert_issuer_case(case).await;
    }
}

async fn assert_issuer_case(case: IssuerCase) {
    let oauth = MockServer::start().await;
    let issuer = format!("{}/mcp", oauth.uri());
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server/mcp"))
        .and(header("x-gateway", "gateway-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{}/oauth/authorize", oauth.uri()),
            "token_endpoint": format!("{}/oauth/token", oauth.uri()),
            "authorization_response_iss_parameter_supported": case.issuer_supported,
            "token_endpoint_auth_methods_supported": [if case.client_secret.is_some() {
                "client_secret_post"
            } else {
                "none"
            }],
        })))
        .mount(&oauth)
        .await;
    let client_secret = case.client_secret;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(header("x-gateway", "gateway-token"))
        .and(move |request: &Request| {
            let body: BTreeMap<_, _> = url::form_urlencoded::parse(&request.body)
                .into_owned()
                .collect();
            body.get("client_secret").map(String::as_str) == client_secret
                && body.get("client_id").map(String::as_str) == Some("test-client")
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "oauth-token",
            "token_type": "Bearer",
        })))
        .expect(u64::from(case.expected_success))
        .mount(&oauth)
        .await;

    let home = HooksHome::new();
    let helper = r#"printf '{"X-Gateway":"gateway-token"}'"#;
    let saved_callback = case
        .configured_callback
        .map(|callback| format!("callback_url = \"{callback}\"\n"))
        .unwrap_or_default();
    let saved_client_secret = case
        .client_secret
        .map(|secret| format!("client_secret = \"{secret}\"\n"))
        .unwrap_or_default();
    let global_callback_config = case
        .global_callback
        .map(|callback| format!("mcp_oauth_callback_url = \"{callback}\"\n"))
        .unwrap_or_default();
    home.write_hooks(&format!(
        "mcp_oauth_credentials_store = \"file\"\n\
         {global_callback_config}\
         [mcp_servers.gateway]\n\
         url = \"{}/mcp\"\n\
         startup_timeout_sec = 1\n\
         http_headers_helper = {}\n\
         [mcp_servers.gateway.oauth]\n\
         client_id = \"test-client\"\n\
         {saved_client_secret}\
         {saved_callback}",
        oauth.uri(),
        // A JSON string is also a TOML basic string here.
        serde_json::to_string(helper).unwrap(),
    ));
    let (server, _binding) = server_with_started_bound_mcp(&home).await;
    let mut connection = server.connect(1).await;

    let response = server
        .call(
            &mut connection,
            "mcpServer/oauth/login",
            json!({"name": "gateway", "timeoutSecs": 10}),
        )
        .await;
    let authorization_url = Url::parse(response["authorizationUrl"].as_str().unwrap()).unwrap();
    let login_id = response["loginId"].as_str().unwrap().to_owned();
    let parameters = query(&authorization_url);
    assert!(!parameters.contains_key("client_secret"));
    let mut callback_url = Url::parse(&parameters["redirect_uri"]).unwrap();
    let expected_callback = if case.issuer_supported {
        case.configured_callback.unwrap().to_owned()
    } else {
        ra_coding::mcp::oauth::resolve_mcp_oauth_callback_url(
            &issuer,
            case.global_callback,
            ra_coding::mcp::oauth::McpOAuthCallbackMode::CallbackSpecific,
        )
        .unwrap()
    };
    assert_eq!(
        callback_url.path(),
        Url::parse(&expected_callback).unwrap().path()
    );
    callback_url
        .query_pairs_mut()
        .append_pair("code", "test-code")
        .append_pair("state", &parameters["state"]);
    if let Some(callback_issuer) = case.callback_issuer {
        let callback_issuer = if callback_issuer == "matching" {
            issuer.as_str()
        } else {
            callback_issuer
        };
        callback_url
            .query_pairs_mut()
            .append_pair("iss", callback_issuer);
    }
    send_callback(callback_url).await;
    let completed = connection
        .notification("mcpServer/oauthLogin/completed")
        .await;
    assert_eq!(completed["loginId"], login_id.as_str());
    assert_eq!(
        (
            completed["name"].as_str(),
            completed["threadId"].clone(),
            completed["success"].as_bool(),
            completed.get("error").is_some(),
        ),
        (
            Some("gateway"),
            Value::Null,
            Some(case.expected_success),
            !case.expected_success
        ),
    );
    if case.expected_success {
        // The host's bound runtime is invalidated too and reconnects with the stored token.
        wait_for_bearer(&oauth, "Bearer oauth-token").await;
    }
    if let Some(client_secret) = case.client_secret {
        assert!(!authorization_url.as_str().contains(client_secret));
        let credentials =
            std::fs::read_to_string(home.home.path().join(".credentials.json")).unwrap();
        assert!(!credentials.contains(client_secret));
    }
    oauth.verify().await;
}

/// A server disabled by managed requirements is refused before its headers helper can run.
#[tokio::test]
async fn oauth_login_rejects_servers_disabled_by_managed_requirements() {
    for with_headers_helper in [false, true] {
        let home = HooksHome::new();
        let marker = home.path("helper-ran");
        let helper = if with_headers_helper {
            format!(
                "http_headers_helper = {}\n",
                serde_json::to_string(&format!("echo invoked > \"{}\"", marker.display())).unwrap()
            )
        } else {
            String::new()
        };
        home.write_hooks(&format!(
            "[mcp_servers.blocked]\nurl = \"https://example.com/mcp\"\n{helper}"
        ));
        home.write_requirements(
            "[mcp_servers.blocked.identity]\nurl = \"https://allowed.example.com/mcp\"\n",
        );
        let (server, _binding) = super::mcp_auth_status::server_with_bound_mcp(&home).await;
        let mut connection = server.connect(1).await;

        let error = server
            .call_error(
                &mut connection,
                "mcpServer/oauth/login",
                json!({"name": "blocked", "timeoutSecs": 10}),
            )
            .await;
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("disabled by managed requirements"),
            "{error}"
        );
        assert!(!marker.exists());
    }
}

/// The source's automatic-registration case on a thread: without a hosted CIMD the login
/// registers through DCR, the completion follows the runtime invalidation, and the thread's
/// server reconnects with the new access token.
#[tokio::test]
async fn thread_oauth_login_registers_dynamically_and_reconnects_with_the_token() {
    let oauth = dcr_oauth_server().await;

    let home = HooksHome::new();
    home.write_hooks(&format!(
        "mcp_oauth_credentials_store = \"file\"\n\
         [mcp_servers.dcr]\n\
         url = \"{}/mcp\"\n\
         startup_timeout_sec = 1\n",
        oauth.uri(),
    ));
    let (server, _services) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_thread(&server, &mut connection).await;

    let response = server
        .call(
            &mut connection,
            "mcpServer/oauth/login",
            json!({"name": "dcr", "threadId": thread, "timeoutSecs": 10}),
        )
        .await;
    let authorization_url = Url::parse(response["authorizationUrl"].as_str().unwrap()).unwrap();
    let parameters = query(&authorization_url);
    assert_eq!(parameters["client_id"], "dcr-client");
    assert_eq!(parameters["code_challenge_method"], "S256");
    let mut callback_url = Url::parse(&parameters["redirect_uri"]).unwrap();
    assert!(
        callback_url.path().starts_with("/callback/"),
        "an issuerless server uses a resource-specific callback"
    );
    callback_url
        .query_pairs_mut()
        .append_pair("code", "dcr-authorization-code")
        .append_pair("state", &parameters["state"]);
    send_callback(callback_url).await;

    let completed = connection
        .notification("mcpServer/oauthLogin/completed")
        .await;
    assert_eq!(
        completed,
        json!({
            "name": "dcr",
            "threadId": thread,
            "loginId": response["loginId"],
            "success": true,
        })
    );
    let token_requests: Vec<_> = oauth
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/token")
        .collect();
    let token_parameters: BTreeMap<_, _> = url::form_urlencoded::parse(&token_requests[0].body)
        .into_owned()
        .collect();
    assert_eq!(token_parameters["client_id"], "dcr-client");
    assert!(token_parameters.contains_key("code_verifier"));

    // The invalidation preceded the notification; the thread's runtime now reconnects with the
    // stored token.
    wait_for_bearer(&oauth, "Bearer dcr-access-token").await;
    oauth.verify().await;
}

/// A server whose host runtime is bound to the plugin services and started, so rebuilt
/// registrations connect.
async fn server_with_started_bound_mcp(
    home: &HooksHome,
) -> (Server, ra_coding::plugins::ConsumerBinding) {
    let (app, services) =
        super::app_with_plugins_and_source(home, home.config_builder(), None).await;
    let runtime = ra_coding::mcp::CodingMcpRuntime::new(Vec::new(), Default::default()).unwrap();
    runtime.start_background();
    let binding = services.bind_mcp_runtime(
        &runtime,
        super::absolute(&home.workspace.path().canonicalize().unwrap()),
    );
    let applied = tokio::time::timeout(Duration::from_secs(5), binding.wait_for(0))
        .await
        .unwrap()
        .unwrap();
    assert!(applied.error().is_none(), "{applied:?}");
    (
        Server::run(app.with_mcp_runtime(runtime), home.store.clone()),
        binding,
    )
}

/// An issuerless authorization server that advertises CIMD and DCR, with an MCP endpoint that
/// records startup requests.
async fn dcr_oauth_server() -> MockServer {
    let oauth = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server/mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "authorization_endpoint": format!("{}/authorize", oauth.uri()),
            "token_endpoint": format!("{}/token", oauth.uri()),
            "registration_endpoint": format!("{}/register", oauth.uri()),
            "client_id_metadata_document_supported": true,
            "token_endpoint_auth_methods_supported": ["none"],
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"],
        })))
        .mount(&oauth)
        .await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(|request: &Request| {
            let registration: Value = serde_json::from_slice(&request.body).unwrap();
            ResponseTemplate::new(201).set_body_json(json!({
                "client_id": "dcr-client",
                "redirect_uris": registration["redirect_uris"],
            }))
        })
        .expect(1)
        .mount(&oauth)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "dcr-access-token",
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_token": "test-refresh-token",
        })))
        .expect(1)
        .mount(&oauth)
        .await;
    // A streamable HTTP server without a session refuses GET; startup POSTs are only recorded.
    Mock::given(method("GET"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(405))
        .mount(&oauth)
        .await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&oauth)
        .await;
    oauth
}

/// Waits until an MCP request carries `authorization`.
async fn wait_for_bearer(server: &MockServer, authorization: &str) {
    let reconnected = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let authorized = server
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .any(|request| {
                    request.url.path() == "/mcp"
                        && request
                            .headers
                            .get("authorization")
                            .is_some_and(|value| value == authorization)
                });
            if authorized {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        reconnected.is_ok(),
        "MCP startup should use the access token"
    );
}

/// Codex resolves a login without a thread from the global configuration. A host with plugin
/// management and no installed MCP runtime logs in through that configuration, and a loaded
/// thread then reconnects with the new token.
#[tokio::test]
async fn global_oauth_login_uses_the_configuration_without_a_host_runtime() {
    let oauth = dcr_oauth_server().await;
    let home = HooksHome::new();
    home.write_hooks(&format!(
        "mcp_oauth_credentials_store = \"file\"\n\
         [mcp_servers.dcr]\n\
         url = \"{}/mcp\"\n\
         startup_timeout_sec = 1\n",
        oauth.uri(),
    ));
    let (server, _services) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_thread(&server, &mut connection).await;

    let response = server
        .call(
            &mut connection,
            "mcpServer/oauth/login",
            json!({"name": "dcr", "timeoutSecs": 10}),
        )
        .await;
    let authorization_url = Url::parse(response["authorizationUrl"].as_str().unwrap()).unwrap();
    let parameters = query(&authorization_url);
    let mut callback_url = Url::parse(&parameters["redirect_uri"]).unwrap();
    callback_url
        .query_pairs_mut()
        .append_pair("code", "dcr-authorization-code")
        .append_pair("state", &parameters["state"]);
    send_callback(callback_url).await;

    let completed = connection
        .notification("mcpServer/oauthLogin/completed")
        .await;
    assert_eq!(
        completed,
        json!({
            "name": "dcr",
            "threadId": null,
            "loginId": response["loginId"],
            "success": true,
        })
    );
    assert!(home.home.path().join(".credentials.json").exists());
    wait_for_bearer(&oauth, "Bearer dcr-access-token").await;
    let listed = server
        .call(
            &mut connection,
            "mcpServerStatus/list",
            json!({"threadId": thread, "serverName": "dcr", "detail": "toolsAndAuthOnly"}),
        )
        .await;
    assert_eq!(listed["data"][0]["authStatus"], "oAuth");
    oauth.verify().await;
}

/// Without a hosted client metadata document, an explicit CIMD request and a server that
/// supports only CIMD fail before registration, as do non-HTTP and unknown servers.
#[tokio::test]
async fn oauth_login_refuses_cimd_and_servers_it_cannot_log_in_to() {
    let oauth = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server/mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "authorization_endpoint": format!("{}/authorize", oauth.uri()),
            "token_endpoint": format!("{}/token", oauth.uri()),
            "client_id_metadata_document_supported": true,
            "token_endpoint_auth_methods_supported": ["none"],
            "code_challenge_methods_supported": ["S256"],
        })))
        .mount(&oauth)
        .await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&oauth)
        .await;

    let home = HooksHome::new();
    home.write_hooks(&format!(
        "mcp_oauth_credentials_store = \"file\"\n\
         [mcp_servers.cimd]\n\
         url = \"{}/mcp\"\n\
         startup_timeout_sec = 1\n\
         [mcp_servers.registered]\n\
         url = \"{}/mcp\"\n\
         startup_timeout_sec = 1\n\
         [mcp_servers.registered.oauth]\n\
         client_id = \"registered-client\"\n\
         [mcp_servers.local]\n\
         command = \"python3\"\n\
         args = [\"-c\", \"import sys; sys.exit(0)\"]\n",
        oauth.uri(),
        oauth.uri(),
    ));
    let (server, _binding) = super::mcp_auth_status::server_with_bound_mcp(&home).await;
    let mut connection = server.connect(1).await;

    for (params, expected) in [
        (
            json!({"name": "registered", "clientRegistration": "cimd", "timeoutSecs": 5}),
            "requires a hosted client metadata document",
        ),
        (
            json!({"name": "cimd", "timeoutSecs": 5}),
            "supports only Client ID Metadata Documents",
        ),
        (
            json!({"name": "cimd", "clientRegistration": "cimd", "timeoutSecs": 5}),
            "requires a hosted client metadata document",
        ),
        (
            json!({"name": "local"}),
            "OAuth login is only supported for streamable HTTP servers.",
        ),
        (json!({"name": "missing"}), "No MCP server named 'missing'"),
    ] {
        let error = server
            .call_error(&mut connection, "mcpServer/oauth/login", params)
            .await;
        assert!(
            error["message"].as_str().unwrap().contains(expected),
            "{error}"
        );
    }
    oauth.verify().await;
}

/// The app server answers with the authorization URL and a login ID first, and sends the
/// completion notification only once the product's completion resolves.
#[tokio::test]
async fn oauth_login_notifies_once_the_completion_resolves() {
    let control = Arc::new(ScriptedLogin::default());
    let home = HooksHome::new();
    home.write_hooks("");
    let (app, _services) =
        super::app_with_plugins_and_source(&home, home.config_builder(), None).await;
    let server = Server::run(
        app.with_mcp_runtime(Arc::clone(&control) as Arc<dyn McpRuntimeControl>),
        home.store.clone(),
    );
    let mut connection = server.connect(1).await;

    for outcome in [Ok(()), Err("token exchange failed".to_owned())] {
        let response = server
            .call(
                &mut connection,
                "mcpServer/oauth/login",
                json!({"name": "scripted", "scopes": ["read"], "timeoutSecs": 7}),
            )
            .await;
        assert_eq!(
            response["authorizationUrl"],
            "https://auth.example/authorize"
        );
        let login_id = response["loginId"].as_str().unwrap().to_owned();
        assert!(
            connection
                .drain()
                .await
                .iter()
                .all(|message| message["method"] != "mcpServer/oauthLogin/completed"),
            "nothing is notified before the login completes"
        );
        let (params, complete) = control.take();
        assert_eq!(
            params,
            McpServerOauthLoginParams::new("scripted")
                .with_scopes(vec!["read".to_owned()])
                .with_timeout_secs(7)
        );
        complete.send(outcome.clone()).unwrap();
        let completed = connection
            .notification("mcpServer/oauthLogin/completed")
            .await;
        let mut expected = json!({
            "name": "scripted",
            "threadId": null,
            "loginId": login_id,
            "success": outcome.is_ok(),
        });
        if let Err(error) = outcome {
            expected["error"] = json!(error);
        }
        assert_eq!(completed, expected);
    }
}

type PendingLogin = (
    McpServerOauthLoginParams,
    tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
);

#[derive(Default)]
struct ScriptedLogin(std::sync::Mutex<Option<PendingLogin>>);

impl ScriptedLogin {
    fn take(&self) -> PendingLogin {
        self.0.lock().unwrap().take().unwrap()
    }
}

#[async_trait]
impl McpRuntimeControl for ScriptedLogin {
    fn get_mcp_status(&self) -> Vec<McpServerStatus> {
        Vec::new()
    }
    fn inventory(&self, _name: &str, _full: bool) -> BoxFuture<'static, McpServerStatus> {
        unimplemented!("not listed")
    }
    async fn reload_mcp_servers(&self) -> std::result::Result<(), JsonRpcErrorObject> {
        Ok(())
    }
    async fn reconnect_mcp_server(
        &self,
        _name: Option<&str>,
        _failed_only: bool,
    ) -> std::result::Result<(), JsonRpcErrorObject> {
        Ok(())
    }
    async fn toggle_mcp_server(
        &self,
        _name: &str,
        _enabled: bool,
    ) -> std::result::Result<(), JsonRpcErrorObject> {
        Ok(())
    }
    async fn shutdown(&self) {}
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<McpServerStatus> {
        tokio::sync::broadcast::channel(1).1
    }
    async fn start_oauth_login(
        &self,
        params: &McpServerOauthLoginParams,
    ) -> std::result::Result<McpOAuthLoginStart, JsonRpcErrorObject> {
        let (complete, completion) = tokio::sync::oneshot::channel();
        *self.0.lock().unwrap() = Some((params.clone(), complete));
        Ok(McpOAuthLoginStart::new(
            "https://auth.example/authorize",
            async move { completion.await.unwrap() },
        ))
    }
}

/// Codex builds its shared executor environment manager from the server's startup
/// configuration. When a global login needs it before any thread, it is still built from the
/// host's startup configuration, so a later thread keeps the host's executable paths.
#[tokio::test]
async fn global_login_before_a_thread_builds_executor_environments_from_the_host_config() {
    for entry in [
        FactoryEntry::WithProductConfig,
        FactoryEntry::FromProductConfig,
        FactoryEntry::ReplacedWithProductConfig,
        FactoryEntry::ReplacedFromProductConfig,
    ] {
        global_login_first_keeps_the_host_executor_paths(entry).await;
    }
}

async fn global_login_first_keeps_the_host_executor_paths(entry: FactoryEntry) {
    let home = HooksHome::new();
    std::fs::write(
        home.path("environments.toml"),
        "default = 'local'\ninclude_local = true\n[[environments]]\nid = 'remote'\nurl = 'ws://127.0.0.1:1'\n",
    )
    .unwrap();
    home.write_hooks(
        "mcp_oauth_credentials_store = \"file\"\n\
         [mcp_servers.docs]\n\
         url = \"http://executor-only.invalid/mcp\"\n\
         environment_id = \"remote\"\n\
         startup_timeout_sec = 1\n\
         [mcp_servers.docs.oauth]\n\
         client_id = \"executor-client\"\n",
    );
    let host_exe = home.path("host-codex");
    let sandbox_exe = home.path("host-linux-sandbox");
    let builder = home.config_builder().harness_overrides(ConfigOverrides {
        bypass_hook_trust: Some(true),
        codex_self_exe: Some(host_exe.clone()),
        codex_linux_sandbox_exe: Some(sandbox_exe.clone()),
        ..ConfigOverrides::default()
    });
    let (server, services) = server_with_plugins_and_factory(&home, builder, entry).await;
    let mut connection = server.connect(1).await;
    assert!(services.executor_environments_for_test().is_none());

    // The executor is unreachable, so the login itself fails; it still prepares the routes.
    let id = server
        .request(
            &mut connection,
            "mcpServer/oauth/login",
            json!({"name": "docs", "timeoutSecs": 1}),
        )
        .await;
    let _ = connection.answer(id).await;
    let shared = services
        .executor_environments_for_test()
        .expect("the global login prepared the shared executor environments");
    let local = shared.try_local_environment().expect("local environment");
    let paths = local.local_runtime_paths().expect("local executable paths");
    assert_eq!(paths.codex_self_exe.as_path(), host_exe, "{entry:?}");
    assert_eq!(
        paths
            .codex_linux_sandbox_exe
            .as_ref()
            .map(|path| path.as_path()),
        Some(sandbox_exe.as_path()),
        "{entry:?}"
    );

    start_thread(&server, &mut connection).await;
    assert!(Arc::ptr_eq(
        &shared,
        &services.executor_environments_for_test().unwrap()
    ));
}
