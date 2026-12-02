use super::*;

/// `mcpServerStatus/list` reports each thread server's authentication state beside its inventory,
/// as Codex lists it. The credential and metadata branches have their own fixtures.
#[tokio::test]
async fn thread_mcp_status_reports_authentication_decided_by_configuration() {
    let home = HooksHome::new();
    home.write_hooks(
        r#"
[mcp_servers.stdio_probe]
command = "python3"
args = ["-c", "import sys; sys.exit(0)"]

[mcp_servers.bearer_probe]
url = "http://127.0.0.1:9/mcp"
bearer_token_env_var = "RA_TEST_MCP_AUTH_STATUS_UNSET"

[mcp_servers.header_probe]
url = "http://127.0.0.1:9/mcp"
http_headers = { Authorization = "Bearer static" }
"#,
    );
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_thread(&server, &mut connection).await;

    let listed = server
        .call(
            &mut connection,
            "mcpServerStatus/list",
            json!({"threadId": thread, "detail": "toolsAndAuthOnly"}),
        )
        .await;
    let statuses: std::collections::BTreeMap<String, String> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|status| {
            (
                status["name"].as_str().unwrap().to_owned(),
                status["authStatus"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        statuses,
        std::collections::BTreeMap::from([
            ("bearer_probe".to_owned(), "bearerToken".to_owned()),
            ("header_probe".to_owned(), "bearerToken".to_owned()),
            ("stdio_probe".to_owned(), "unsupported".to_owned()),
        ])
    );
}

#[tokio::test]
async fn mcp_status_follows_runtime_toggles_without_discovering_disabled_servers() {
    let http = wiremock::MockServer::start().await;
    let home = HooksHome::new();
    home.write_hooks(&format!(
        r#"
mcp_oauth_credentials_store = "file"

[mcp_servers.local_probe]
url = "{}/local"
startup_timeout_sec = 1

[mcp_servers.toggle_probe]
url = "{}/toggle"
enabled = false
bearer_token_env_var = "RA_TEST_MCP_AUTH_STATUS_UNSET"
"#,
        http.uri(),
        http.uri()
    ));
    let (server, _binding) = server_with_bound_mcp(&home).await;
    let mut connection = server.connect(1).await;

    server
        .call(
            &mut connection,
            "mcpServer/toggle",
            json!({"name": "local_probe", "enabled": false}),
        )
        .await;
    http.reset().await;
    let disabled = server
        .call(
            &mut connection,
            "mcpServerStatus/list",
            json!({"serverName": "local_probe", "detail": "toolsAndAuthOnly"}),
        )
        .await;
    assert_eq!(disabled["data"][0]["runtimeStatus"], "disabled");
    assert_eq!(disabled["data"][0]["authStatus"], "unsupported");
    assert!(http.received_requests().await.unwrap().is_empty());

    server
        .call(
            &mut connection,
            "mcpServer/toggle",
            json!({"name": "toggle_probe", "enabled": true}),
        )
        .await;
    let reenabled = server
        .call(
            &mut connection,
            "mcpServerStatus/list",
            json!({"serverName": "toggle_probe", "detail": "toolsAndAuthOnly"}),
        )
        .await;
    assert_eq!(reenabled["data"][0]["authStatus"], "bearerToken");
}

#[tokio::test]
async fn mcp_status_lists_configured_server_with_no_executor_route() {
    let home = HooksHome::new();
    home.write_hooks(
        r#"
[mcp_servers.remote_probe]
url = "http://127.0.0.1:9/mcp"
environment_id = "missing-executor"
"#,
    );
    let (server, _binding) = server_with_bound_mcp(&home).await;
    let mut connection = server.connect(1).await;
    let listed = server
        .call(
            &mut connection,
            "mcpServerStatus/list",
            json!({"serverName": "remote_probe", "detail": "toolsAndAuthOnly"}),
        )
        .await;
    assert_eq!(listed["data"][0]["name"], "remote_probe");
    assert_eq!(listed["data"][0]["runtimeStatus"], "failed");
    assert_eq!(listed["data"][0]["authStatus"], "unknown");
}

#[tokio::test]
async fn mcp_status_reports_unknown_when_reconnect_invalidates_discovery() {
    let http = wiremock::MockServer::start().await;
    let discovery_started = Arc::new(tokio::sync::Notify::new());
    let request_signal = Arc::clone(&discovery_started);
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            request_signal.notify_one();
            wiremock::ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(10))
        })
        .mount(&http)
        .await;

    let home = HooksHome::new();
    home.write_hooks(&format!(
        r#"
mcp_oauth_credentials_store = "file"

[mcp_servers.probe]
url = "{}/mcp"
startup_timeout_sec = 1
"#,
        http.uri(),
    ));
    let (server, _binding) = server_with_bound_mcp(&home).await;
    let mut listing_connection = server.connect(1).await;
    let mut control_connection = server.connect(2).await;
    let listing = server.call(
        &mut listing_connection,
        "mcpServerStatus/list",
        json!({"serverName": "probe", "detail": "toolsAndAuthOnly"}),
    );
    let reconnect = async {
        discovery_started.notified().await;
        server
            .call(
                &mut control_connection,
                "mcpServer/reconnect",
                json!({"name": "probe", "failedOnly": false}),
            )
            .await;
    };
    let (listed, ()) = tokio::time::timeout(std::time::Duration::from_secs(4), async {
        tokio::join!(listing, reconnect)
    })
    .await
    .expect("reconnect cancels the discovery before its HTTP timeout");
    assert_eq!(listed["data"][0]["name"], "probe");
    assert_eq!(listed["data"][0]["authStatus"], "unknown");
}

pub(super) async fn server_with_bound_mcp(
    home: &HooksHome,
) -> (Server, ra_coding::plugins::ConsumerBinding) {
    let (app, services) = app_with_plugins_and_source(home, home.config_builder(), None).await;
    let runtime = ra_coding::mcp::CodingMcpRuntime::new(Vec::new(), Default::default()).unwrap();
    let binding = services.bind_mcp_runtime(
        &runtime,
        absolute(&home.workspace.path().canonicalize().unwrap()),
    );
    let applied = tokio::time::timeout(std::time::Duration::from_secs(5), binding.wait_for(0))
        .await
        .unwrap()
        .unwrap();
    assert!(applied.error().is_none(), "{applied:?}");
    let server = Server::run(app.with_mcp_runtime(runtime), home.store.clone());
    (server, binding)
}
