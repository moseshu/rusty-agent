// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! `plugin/install` starts a silent OAuth login for each of the new plugin's MCP servers that
//! supports it, and skips disabled, enterprise-managed and executor-routed servers.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/wire_client.rs"]
mod wire_client;

use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, process::Command};
use tempfile::TempDir;
use url::Url;
use wire_client::Client;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PROXY_CHILD: &str = "RA_PLUGIN_INSTALL_OAUTH_PROXY_CHILD";

trait Install {
    async fn install(&mut self, repo_root: &Path) -> Value;
}

impl Install for Client {
    async fn install(&mut self, repo_root: &Path) -> Value {
        self.result(
            "plugin/install",
            json!({
                "marketplacePath": repo_root.join(".agents/plugins/marketplace.json"),
                "pluginName": "sample-plugin",
            }),
        )
        .await
    }
}

fn write_home(home: &Path, config: &str) {
    std::fs::write(
        home.join("config.toml"),
        format!("{config}\n[features]\nplugins = true\n"),
    )
    .unwrap();
}

fn write_plugin(repo_root: &Path, mcp_config: &Value) {
    std::fs::create_dir_all(repo_root.join(".git")).unwrap();
    std::fs::create_dir_all(repo_root.join(".agents/plugins")).unwrap();
    std::fs::write(
        repo_root.join(".agents/plugins/marketplace.json"),
        json!({
            "name": "debug",
            "plugins": [{
                "name": "sample-plugin",
                "source": {"source": "local", "path": "./sample-plugin"},
            }],
        })
        .to_string(),
    )
    .unwrap();
    let plugin_root = repo_root.join("sample-plugin");
    std::fs::create_dir_all(plugin_root.join(".codex-plugin")).unwrap();
    std::fs::write(
        plugin_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"sample-plugin"}"#,
    )
    .unwrap();
    std::fs::write(plugin_root.join(".mcp.json"), mcp_config.to_string()).unwrap();
}

fn plugin_mcp_config(mcp_base_url: &str) -> Value {
    json!({"mcpServers":{"sample-mcp":{"type":"http","url":format!("{mcp_base_url}/mcp")}}})
}

async fn oauth_discovery_request_count(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path().contains("oauth-authorization-server"))
        .count()
}

async fn send_oauth_callback(callback_url: Url) {
    tokio::task::spawn_blocking(move || {
        use std::io::{Read, Write};
        let host = callback_url.host_str().unwrap().to_owned();
        let port = callback_url.port().unwrap();
        let mut stream = std::net::TcpStream::connect((host.as_str(), port)).unwrap();
        let mut path = callback_url.path().to_owned();
        if let Some(query) = callback_url.query() {
            path.push('?');
            path.push_str(query);
        }
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(
            response.starts_with("HTTP/1.1 200"),
            "OAuth callback failed: {response}"
        );
    })
    .await
    .unwrap();
}

async fn received_nothing(server: &MockServer) -> bool {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .is_empty()
}

#[tokio::test]
async fn plugin_install_skips_mcp_oauth_disabled_by_plugin_requirements() {
    let oauth_server = MockServer::start().await;
    let home = TempDir::new().unwrap();
    write_home(home.path(), "");
    std::fs::write(
        home.path().join("requirements.toml"),
        r#"[plugins."sample-plugin@debug".mcp_servers.allowed.identity]
url = "https://example.com/allowed-mcp"
"#,
    )
    .unwrap();
    let repo_root = TempDir::new().unwrap();
    write_plugin(repo_root.path(), &plugin_mcp_config(&oauth_server.uri()));

    let mut client = Client::start(home.path()).await;
    client.install(repo_root.path()).await;

    assert!(received_nothing(&oauth_server).await);
}

#[tokio::test]
async fn plugin_install_skips_mcp_oauth_for_disabled_server() {
    let oauth_server = MockServer::start().await;
    let mcp_settings = "enabled = false";
    let home = TempDir::new().unwrap();
    write_home(
        home.path(),
        &format!("[plugins.\"sample-plugin@debug\".mcp_servers.sample-mcp]\n{mcp_settings}\n"),
    );
    let repo_root = TempDir::new().unwrap();
    write_plugin(repo_root.path(), &plugin_mcp_config(&oauth_server.uri()));

    let mut client = Client::start(home.path()).await;
    client.install(repo_root.path()).await;

    assert!(received_nothing(&oauth_server).await);
    let persisted_config = toml::from_str::<toml::Value>(
        &std::fs::read_to_string(home.path().join("config.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        persisted_config
            .get("plugins")
            .and_then(|plugins| plugins.get("sample-plugin@debug"))
            .and_then(|plugin| plugin.get("mcp_servers"))
            .and_then(|servers| servers.get("sample-mcp")),
        Some(&toml::from_str::<toml::Value>(mcp_settings).unwrap())
    );
}

/// The source routes the server through a running executor; the skip depends only on the
/// server's environment, so no executor is started here.
#[tokio::test]
async fn plugin_install_skips_mcp_oauth_for_unowned_environment() {
    let oauth_server = MockServer::start().await;
    let home = TempDir::new().unwrap();
    write_home(home.path(), "");
    let repo_root = TempDir::new().unwrap();
    write_plugin(
        repo_root.path(),
        &json!({"mcpServers":{"sample-mcp":{
            "type":"http",
            "url":format!("{}/mcp", oauth_server.uri()),
            "environment_id":"plugin-unowned-executor",
        }}}),
    );

    let mut client = Client::start(home.path()).await;
    client.install(repo_root.path()).await;

    assert!(received_nothing(&oauth_server).await);
}

/// The source's API-key dual-surface case: without account apps the plugin's server is probed
/// for OAuth as part of the install.
#[tokio::test]
async fn plugin_install_starts_mcp_oauth_discovery_for_plugin_servers() {
    let oauth_server = MockServer::start().await;
    let home = TempDir::new().unwrap();
    write_home(home.path(), "mcp_oauth_credentials_store = \"file\"");
    let repo_root = TempDir::new().unwrap();
    write_plugin(repo_root.path(), &plugin_mcp_config(&oauth_server.uri()));

    let mut client = Client::start(home.path()).await;
    let response = client.install(repo_root.path()).await;

    assert_eq!(response["authPolicy"], "ON_INSTALL");
    assert!(oauth_discovery_request_count(&oauth_server).await > 0);
}

async fn mount_oauth_metadata(proxy: &MockServer, resource_url: &str, authorization_url: &str) {
    let challenge = format!("Bearer resource_metadata=\"{resource_url}/oauth-resource\"");
    Mock::given(method("GET"))
        .and(path("/mcp"))
        .respond_with(
            ResponseTemplate::new(401).insert_header("WWW-Authenticate", challenge.as_str()),
        )
        .mount(proxy)
        .await;
    Mock::given(method("GET"))
        .and(path("/oauth-resource"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": resource_url,
            "authorization_servers": [authorization_url],
        })))
        .mount(proxy)
        .await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "authorization_endpoint": format!("{authorization_url}/oauth/authorize"),
            "token_endpoint": format!("{authorization_url}/oauth/token"),
            "registration_endpoint": format!("{authorization_url}/oauth/register"),
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"],
        })))
        .mount(proxy)
        .await;
}

/// The login reaches an unresolvable server only through the configured HTTP proxy, registers
/// its plugin-specific callback, and reports the refused registration to the client.
///
/// The proxy comes from the environment, so the case reruns itself in a child process whose
/// environment names a reserved port the child then serves the proxy on.
#[tokio::test]
async fn plugin_install_starts_mcp_oauth_through_configured_http_proxy() {
    let Ok(proxy_uri) = std::env::var(PROXY_CHILD) else {
        let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_uri = format!("http://{}", reserved.local_addr().unwrap());
        drop(reserved);
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "plugin_install_starts_mcp_oauth_through_configured_http_proxy",
                "--nocapture",
            ])
            .env(PROXY_CHILD, &proxy_uri)
            .env("HTTP_PROXY", &proxy_uri)
            .env("http_proxy", &proxy_uri)
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    };
    let address = Url::parse(&proxy_uri)
        .unwrap()
        .socket_addrs(|| None)
        .unwrap()[0];
    let proxy = MockServer::builder()
        .listener(std::net::TcpListener::bind(address).unwrap())
        .start()
        .await;
    let resource_url = "http://plugin-mcp.invalid";
    let authorization_url = "http://plugin-oauth.invalid";
    mount_oauth_metadata(&proxy, resource_url, authorization_url).await;
    Mock::given(method("POST"))
        .and(path("/oauth/register"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&proxy)
        .await;

    let plugin_callback_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let plugin_callback_port = plugin_callback_listener.local_addr().unwrap().port();
    let global_callback_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let global_callback_port = global_callback_listener.local_addr().unwrap().port();
    drop(plugin_callback_listener);

    let home = TempDir::new().unwrap();
    write_home(
        home.path(),
        &format!("mcp_oauth_callback_port = {global_callback_port}"),
    );
    let repo_root = TempDir::new().unwrap();
    write_plugin(
        repo_root.path(),
        &json!({"mcpServers":{"sample-mcp":{
            "type":"http",
            "url":format!("{resource_url}/mcp"),
            "oauth":{
                "callbackPort":plugin_callback_port,
                "callbackUrl":"http://127.0.0.1/plugin/callback",
            },
        }}}),
    );

    let mut client = Client::start(home.path()).await;
    client.install(repo_root.path()).await;
    let completed = client.notification("mcpServer/oauthLogin/completed").await;
    assert_eq!(completed["params"]["name"], "sample-mcp");
    assert_eq!(completed["params"]["success"], false);
    assert_eq!(completed["params"]["threadId"], Value::Null);
    assert_eq!(completed["params"]["loginId"], Value::Null);

    let requests = proxy.received_requests().await.unwrap_or_default();
    assert!(
        requests
            .iter()
            .any(|request| request.url.path() == "/oauth-resource")
    );
    let registration_request = requests
        .iter()
        .find(|request| request.url.path() == "/oauth/register")
        .expect("OAuth client registration request");
    let registration: Value = serde_json::from_slice(&registration_request.body).unwrap();
    let redirect_uri = Url::parse(registration["redirect_uris"][0].as_str().unwrap()).unwrap();
    let expected_redirect_uri = Url::parse(&format!(
        "http://127.0.0.1:{plugin_callback_port}/plugin/callback/Jb0pRxZ4-luq"
    ))
    .unwrap();
    assert_eq!(redirect_uri, expected_redirect_uri);
    drop(global_callback_listener);
}

/// A plugin server's registered client keeps its callback when the provider binds the issuer or
/// the callback is already server specific; otherwise the legacy per-server callback is used.
/// Metadata is exposed only after the install so its automatic login cannot open a browser.
#[rstest::rstest]
#[case::legacy_provider_falls_back_to_default_callback(false, false, false)]
#[case::legacy_provider_falls_back_to_global_callback(false, true, false)]
#[case::issuer_bound_provider_preserves_registered_callback(true, true, false)]
#[case::legacy_provider_preserves_server_specific_registered_callback(false, true, true)]
#[tokio::test]
async fn plugin_oauth_login_preserves_registered_callbacks_or_uses_legacy_fallback(
    #[case] issuer_supported: bool,
    #[case] use_global_callback: bool,
    #[case] callback_already_server_specific: bool,
) {
    let oauth = MockServer::start().await;
    let authorization_server = oauth.uri();
    let server_url = format!("{authorization_server}/mcp");
    let challenge = format!("Bearer resource_metadata=\"{authorization_server}/oauth-resource\"");

    let global_callback = use_global_callback.then_some("http://127.0.0.1/global/callback");
    let legacy_callback = ra_coding::mcp::oauth::resolve_mcp_oauth_callback_url(
        &server_url,
        global_callback,
        ra_coding::mcp::oauth::McpOAuthCallbackMode::CallbackSpecific,
    )
    .unwrap();
    let callback_id = legacy_callback.rsplit('/').next().unwrap();
    let registered_callback = if callback_already_server_specific {
        format!("http://127.0.0.1/callback/registered/{callback_id}")
    } else {
        "http://127.0.0.1/callback/registered".to_owned()
    };

    let home = TempDir::new().unwrap();
    let global_callback_config = global_callback
        .map(|callback| format!("mcp_oauth_callback_url = \"{callback}\"\n"))
        .unwrap_or_default();
    write_home(
        home.path(),
        &format!("mcp_oauth_credentials_store = \"file\"\n{global_callback_config}"),
    );
    let repo_root = TempDir::new().unwrap();
    write_plugin(
        repo_root.path(),
        &json!({"mcpServers":{"sample-mcp":{
            "type":"http",
            "url":server_url,
            "oauth":{"clientId":"registered-client","callbackUrl":registered_callback},
        }}}),
    );

    let mut client = Client::start(home.path()).await;
    client.install(repo_root.path()).await;

    Mock::given(method("GET"))
        .and(path("/mcp"))
        .respond_with(
            ResponseTemplate::new(401).insert_header("WWW-Authenticate", challenge.as_str()),
        )
        .mount(&oauth)
        .await;
    Mock::given(method("GET"))
        .and(path("/oauth-resource"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": authorization_server,
            "authorization_servers": [authorization_server],
        })))
        .mount(&oauth)
        .await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": authorization_server,
            "authorization_endpoint": format!("{authorization_server}/oauth/authorize"),
            "token_endpoint": format!("{authorization_server}/oauth/token"),
            "registration_endpoint": format!("{authorization_server}/oauth/register"),
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"],
            "authorization_response_iss_parameter_supported": issuer_supported,
        })))
        .mount(&oauth)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/register"))
        .respond_with(ResponseTemplate::new(400))
        .expect(0)
        .mount(&oauth)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "registered-plugin-token",
            "token_type": "Bearer",
        })))
        .expect(1)
        .mount(&oauth)
        .await;

    let response = client
        .call(
            "mcpServer/oauth/login",
            json!({"name":"sample-mcp","scopes":["read"],"timeoutSecs":10}),
        )
        .await;
    let result = &response["result"];
    let authorization_url = Url::parse(result["authorizationUrl"].as_str().unwrap()).unwrap();
    let query: BTreeMap<_, _> = authorization_url.query_pairs().into_owned().collect();
    assert_eq!(
        query.get("client_id").map(String::as_str),
        Some("registered-client")
    );

    let mut callback_url = Url::parse(&query["redirect_uri"]).unwrap();
    let expected_callback = if issuer_supported || callback_already_server_specific {
        registered_callback.as_str()
    } else {
        legacy_callback.as_str()
    };
    assert_eq!(
        callback_url.path(),
        Url::parse(expected_callback).unwrap().path()
    );
    callback_url
        .query_pairs_mut()
        .append_pair("code", "registered-plugin-code")
        .append_pair("state", &query["state"]);
    if issuer_supported {
        callback_url
            .query_pairs_mut()
            .append_pair("iss", &authorization_server);
    }
    send_oauth_callback(callback_url).await;

    let completed = client.notification("mcpServer/oauthLogin/completed").await;
    assert_eq!(
        completed["params"],
        json!({
            "name": "sample-mcp",
            "threadId": null,
            "loginId": result["loginId"],
            "success": true,
        })
    );
    oauth.verify().await;
}
