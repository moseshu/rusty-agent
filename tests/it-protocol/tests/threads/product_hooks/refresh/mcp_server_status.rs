// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! `mcpServerStatus/list` against real MCP servers, ported from the source's
//! `mcp_server_status.rs` suite.
//!
//! The source's stdio server is a test binary; here it is a short Python script with the same
//! barrier, pid and exit files. The project configuration folder is `.rusty-agent`.

use super::*;
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::*,
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone)]
struct McpStatusServer {
    tool_name: Arc<String>,
}

impl ServerHandler for McpStatusServer {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::builder().enable_tools().build();
        capabilities.extensions = Some(BTreeMap::from([(
            "openai/settings".to_owned(),
            serde_json::from_value(
                json!({"readTool": "settings.read", "updateTool": "settings.update"}),
            )
            .unwrap(),
        )]));
        ServerConfig::new(capabilities).with_server_info(
            Implementation::new("lookup-server", "1.0.0").with_title("Lookup Server"),
        )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tool: rmcp::model::Tool = serde_json::from_value(json!({
            "name": self.tool_name.as_str(),
            "description": "Look up test data.",
            "inputSchema": {"type": "object", "additionalProperties": false},
            "annotations": {"readOnlyHint": true},
        }))
        .unwrap();
        Ok(ListToolsResult::with_all_items(vec![tool]))
    }
}

struct RunningMcpServer {
    url: String,
    shutdown: tokio_util::sync::CancellationToken,
}

impl Drop for RunningMcpServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

async fn start_mcp_server(tool_name: &str) -> RunningMcpServer {
    let shutdown = tokio_util::sync::CancellationToken::new();
    let mut config = StreamableHttpServerConfig::default();
    config.cancellation_token = shutdown.clone();
    let tool_name = Arc::new(tool_name.to_owned());
    let service = StreamableHttpService::new(
        move || {
            Ok(McpStatusServer {
                tool_name: Arc::clone(&tool_name),
            })
        },
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let app = axum::Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let cancelled = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(cancelled.cancelled_owned())
            .await
            .unwrap();
    });
    RunningMcpServer { url, shutdown }
}

/// A newline-delimited stdio MCP server. It waits for `MCP_TEST_INITIALIZE_BARRIER_FILE` to exist
/// before answering `initialize`, records its pid in `MCP_TEST_PID_FILE`, names itself and its
/// `echo` tool after that pid, and exits once `MCP_TEST_EXIT_FILE` appears.
const STDIO_SERVER: &str = r#"
import json, os, sys, threading, time
pid = os.getpid()
label = "rmcp-test-process-%d" % pid
pid_file = os.environ.get("MCP_TEST_PID_FILE")
if pid_file:
    with open(pid_file, "w") as handle:
        handle.write(str(pid))
exit_file = os.environ.get("MCP_TEST_EXIT_FILE")
if exit_file:
    def watch():
        while not os.path.exists(exit_file):
            time.sleep(0.02)
        os._exit(0)
    threading.Thread(target=watch, daemon=True).start()
barrier = os.environ.get("MCP_TEST_INITIALIZE_BARRIER_FILE")
def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    if "id" not in request:
        continue
    if method == "initialize":
        while barrier and not os.path.exists(barrier):
            time.sleep(0.02)
        result = {
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": label, "title": label, "version": "1.0.0"},
        }
    elif method == "tools/list":
        result = {"tools": [{
            "name": "echo",
            "description": "Echo from %s." % label,
            "inputSchema": {"type": "object"},
        }]}
    elif method == "ping":
        result = {}
    else:
        send({"jsonrpc": "2.0", "id": request["id"],
              "error": {"code": -32601, "message": "unsupported"}})
        continue
    send({"jsonrpc": "2.0", "id": request["id"], "result": result})
"#;

fn stdio_server(home: &HooksHome) -> String {
    let script = home.path("stdio_mcp_server.py");
    std::fs::write(&script, STDIO_SERVER).unwrap();
    format!(
        "command = \"python3\"\nargs = [{:?}]\n",
        script.to_str().unwrap()
    )
}

/// A server whose global MCP runtime is bound to the product configuration, with plugin
/// management attached.
async fn server_with_bound_mcp(home: &HooksHome) -> (Server, ra_coding::plugins::ConsumerBinding) {
    let (app, services) = app_with_plugins_and_source(home, home.config_builder(), None).await;
    let runtime = ra_coding::mcp::CodingMcpRuntime::new(Vec::new(), Default::default()).unwrap();
    let binding = services.bind_mcp_runtime(
        &runtime,
        absolute(&home.workspace.path().canonicalize().unwrap()),
    );
    let applied = tokio::time::timeout(Duration::from_secs(5), binding.wait_for(0))
        .await
        .unwrap()
        .unwrap();
    assert!(applied.error().is_none(), "{applied:?}");
    let app = app
        .with_mcp_runtime(runtime)
        .with_plugin_management(services.protocol_adapter());
    (Server::run(app, home.store.clone()), binding)
}

async fn status_list(server: &Server, connection: &mut Connection, params: Value) -> Value {
    let listed = server
        .call(connection, "mcpServerStatus/list", params)
        .await;
    assert!(listed["data"].is_array(), "{listed}");
    listed
}

fn tool_names(status: &Value) -> BTreeSet<String> {
    status["tools"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect()
}

async fn wait_for_new_pid(path: &Path, previous: Option<&str>) -> String {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(contents) = std::fs::read_to_string(path) {
                let pid = contents.trim();
                if !pid.is_empty() && Some(pid) != previous {
                    return pid.to_owned();
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stdio server records a new pid")
}

#[rstest::rstest]
#[case::configured_server(false)]
#[case::plugin_server(true)]
#[tokio::test]
async fn mcp_server_status_list_returns_raw_server_and_tool_names(#[case] plugin: bool) {
    let mcp_server = start_mcp_server("look-up.raw").await;
    let home = HooksHome::new();
    let endpoint = format!("{}/mcp?secret=not-for-clients", mcp_server.url);
    let http_config = if plugin {
        "[features]\nplugins = true\n".to_owned()
    } else {
        format!("[mcp_servers.some-server]\nurl = {endpoint:?}\n")
    };
    home.write_hooks(&format!(
        "{http_config}[mcp_servers.broken-server]\ncommand = {:?}\n",
        home.path("missing-mcp-server").to_str().unwrap()
    ));
    let (server, _binding) = server_with_bound_mcp(&home).await;
    let mut connection = server.connect(1).await;
    let plugin_root = tempfile::tempdir().unwrap();
    if plugin {
        let root = plugin_root.path();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join(".agents/plugins")).unwrap();
        std::fs::create_dir_all(root.join("sample/.codex-plugin")).unwrap();
        std::fs::write(
            root.join("sample/.codex-plugin/plugin.json"),
            json!({"name": "sample"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join("sample/.mcp.json"),
            json!({"mcpServers": {"some-server": {"type": "http", "url": endpoint}}}).to_string(),
        )
        .unwrap();
        let marketplace_path = root.join(".agents/plugins/marketplace.json");
        std::fs::write(
            &marketplace_path,
            json!({"name": "debug", "plugins": [
                {"name": "sample", "source": {"source": "local", "path": "./sample"}}
            ]})
            .to_string(),
        )
        .unwrap();
        let installed = server
            .call(
                &mut connection,
                "plugin/install",
                json!({"marketplacePath": marketplace_path, "pluginName": "sample"}),
            )
            .await;
        assert!(installed.get("authPolicy").is_some(), "{installed}");
    }

    let listed = status_list(&server, &mut connection, json!({})).await;

    assert_eq!(listed["nextCursor"], Value::Null, "{listed}");
    let data = listed["data"].as_array().unwrap();
    assert_eq!(data.len(), 2, "{listed}");
    let failed = data
        .iter()
        .find(|status| status["name"] == "broken-server")
        .expect("broken server status");
    assert_eq!(failed["tools"], json!({}), "{listed}");
    assert_eq!(failed["serverCapabilities"], Value::Null, "{listed}");
    assert_eq!(failed["httpOrigin"], Value::Null, "{listed}");
    assert!(
        failed["toolsError"]
            .as_str()
            .is_some_and(|error| error.contains("MCP startup failed")),
        "{listed}"
    );
    let status = data
        .iter()
        .find(|status| status["name"] == "some-server")
        .expect("configured server status");
    assert_eq!(
        status["serverCapabilities"]["extensions"],
        json!({"openai/settings": {"readTool": "settings.read", "updateTool": "settings.update"}}),
        "{listed}"
    );
    assert_eq!(status["toolsError"], Value::Null, "{listed}");
    assert_eq!(status["runtimeStatus"], Value::Null, "{listed}");
    assert_eq!(
        status["pluginId"],
        if plugin {
            json!("sample@debug")
        } else {
            Value::Null
        },
        "{listed}"
    );
    assert_eq!(status["httpOrigin"], json!(mcp_server.url), "{listed}");
    assert_eq!(
        tool_names(status),
        BTreeSet::from(["look-up.raw".to_owned()])
    );
    assert_eq!(status["tools"]["look-up.raw"]["name"], "look-up.raw");
    assert_eq!(status["serverInfo"]["title"], "Lookup Server", "{listed}");
}

#[tokio::test]
async fn mcp_server_status_list_waits_for_live_stdio_metadata_before_using_cached_tools() {
    let home = HooksHome::new();
    let barrier_file = home.path("allow-initialize");
    let pid_file = home.path("mcp.pid");
    std::fs::write(&barrier_file, "ready").unwrap();
    home.write_hooks(&format!(
        "[mcp_servers.cached-stdio]\n{}enabled_tools = [\"echo\"]\nstartup_timeout_sec = 10\n\n\
         [mcp_servers.cached-stdio.env]\nMCP_TEST_INITIALIZE_BARRIER_FILE = {:?}\nMCP_TEST_PID_FILE = {:?}\n",
        stdio_server(&home),
        barrier_file.to_str().unwrap(),
        pid_file.to_str().unwrap(),
    ));
    let (server, _binding) = server_with_bound_mcp(&home).await;
    let mut connection = server.connect(1).await;
    let assert_dynamic_status = |listed: &Value, label: &str| {
        let data = listed["data"].as_array().unwrap();
        assert_eq!(data.len(), 1, "{listed}");
        assert_eq!(data[0]["name"], "cached-stdio", "{listed}");
        assert_eq!(data[0]["serverInfo"]["title"], label, "{listed}");
        assert_eq!(
            data[0]["tools"]["echo"]["description"],
            format!("Echo from {label}."),
            "{listed}"
        );
    };

    let first = status_list(
        &server,
        &mut connection,
        json!({"detail": "toolsAndAuthOnly"}),
    )
    .await;
    let first_pid = wait_for_new_pid(&pid_file, None).await;
    assert_dynamic_status(&first, &format!("rmcp-test-process-{first_pid}"));

    std::fs::remove_file(&barrier_file).unwrap();
    let mut second_connection = server.connect(2).await;
    let second = server.call(
        &mut second_connection,
        "mcpServerStatus/list",
        json!({"detail": "toolsAndAuthOnly"}),
    );
    tokio::pin!(second);
    let second_pid = tokio::select! {
        pid = wait_for_new_pid(&pid_file, Some(&first_pid)) => pid,
        listed = &mut second => panic!("status/list answered without a live server: {listed}"),
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut second)
            .await
            .is_err(),
        "status/list should wait for the live stdio server to initialize"
    );
    std::fs::write(&barrier_file, "ready").unwrap();
    let second = tokio::time::timeout(Duration::from_secs(10), second)
        .await
        .unwrap();
    assert_dynamic_status(&second, &format!("rmcp-test-process-{second_pid}"));
}

#[tokio::test]
async fn mcp_server_status_list_uses_thread_project_local_config() {
    let mcp_server = start_mcp_server("project_lookup").await;
    let home = HooksHome::new();
    let workspace = home.workspace.path().canonicalize().unwrap();
    std::fs::create_dir_all(workspace.join(".git")).unwrap();
    home.write_hooks(&format!(
        "[projects.{:?}]\ntrust_level = \"trusted\"\n",
        workspace.to_str().unwrap()
    ));
    let (server, _binding) = server_with_bound_mcp(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_thread(&server, &mut connection).await;

    std::fs::create_dir_all(workspace.join(".rusty-agent")).unwrap();
    std::fs::write(
        workspace.join(".rusty-agent/config.toml"),
        format!(
            "[mcp_servers.project-server]\nurl = \"{}/mcp\"\n",
            mcp_server.url
        ),
    )
    .unwrap();

    let threadless = status_list(
        &server,
        &mut connection,
        json!({"detail": "toolsAndAuthOnly"}),
    )
    .await;
    assert_eq!(threadless["data"], json!([]), "{threadless}");

    let listed = status_list(
        &server,
        &mut connection,
        json!({"threadId": thread, "detail": "toolsAndAuthOnly"}),
    )
    .await;
    assert_eq!(listed["nextCursor"], Value::Null, "{listed}");
    let data = listed["data"].as_array().unwrap();
    assert_eq!(data.len(), 1, "{listed}");
    assert_eq!(data[0]["name"], "project-server");
    assert_eq!(data[0]["runtimeStatus"], Value::Null, "{listed}");
    assert_eq!(
        tool_names(&data[0]),
        BTreeSet::from(["project_lookup".to_owned()])
    );
}

#[tokio::test]
async fn mcp_server_status_list_omits_runtime_status_for_changed_server_config() {
    let published = start_mcp_server("published_lookup").await;
    let requested = start_mcp_server("requested_lookup").await;
    let home = HooksHome::new();
    let workspace = home.workspace.path().canonicalize().unwrap();
    std::fs::create_dir_all(workspace.join(".git")).unwrap();
    home.write_hooks(&format!(
        "[projects.{:?}]\ntrust_level = \"trusted\"\n",
        workspace.to_str().unwrap()
    ));
    let project_config = workspace.join(".rusty-agent/config.toml");
    std::fs::create_dir_all(project_config.parent().unwrap()).unwrap();
    let write_server = |url: &str| {
        std::fs::write(
            &project_config,
            format!("[mcp_servers.project-server]\nurl = \"{url}/mcp\"\n"),
        )
        .unwrap();
    };
    write_server(&published.url);
    let (server, _binding) = server_with_bound_mcp(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_thread(&server, &mut connection).await;
    let params = json!({"threadId": thread, "detail": "toolsAndAuthOnly"});

    let listed = status_list(&server, &mut connection, params.clone()).await;
    assert_ne!(listed["data"][0]["runtimeStatus"], Value::Null, "{listed}");

    // The thread has not reloaded, so its connection belongs to the previous configuration.
    write_server(&requested.url);
    let listed = status_list(&server, &mut connection, params).await;
    let data = listed["data"].as_array().unwrap();
    assert_eq!(data.len(), 1, "{listed}");
    assert_eq!(data[0]["runtimeStatus"], Value::Null, "{listed}");
    assert_eq!(
        tool_names(&data[0]),
        BTreeSet::from(["requested_lookup".to_owned()])
    );
}

#[tokio::test]
async fn mcp_server_status_list_reports_disconnected_stdio_transport() {
    let home = HooksHome::new();
    let exit_file = home.path("exit-mcp-server");
    home.write_hooks(&format!(
        "[mcp_servers.stdio]\n{}startup_timeout_sec = 2\n\n[mcp_servers.stdio.env]\nMCP_TEST_EXIT_FILE = {:?}\n",
        stdio_server(&home),
        exit_file.to_str().unwrap(),
    ));
    let (server, _binding) = server_with_bound_mcp(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_thread(&server, &mut connection).await;

    for expected in ["connected", "failed"] {
        if expected == "failed" {
            std::fs::write(&exit_file, "exit").unwrap();
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let listed = status_list(
                    &server,
                    &mut connection,
                    json!({"threadId": thread, "detail": "toolsAndAuthOnly"}),
                )
                .await;
                let statuses = listed["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|status| (status["name"].clone(), status["runtimeStatus"].clone()))
                    .collect::<Vec<_>>();
                if statuses == vec![(json!("stdio"), json!(expected))] {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the thread status reaches {expected}"));
    }
}

#[tokio::test]
async fn mcp_server_status_list_keeps_tools_for_sanitized_name_collisions() {
    let dash_server = start_mcp_server("dash_lookup").await;
    let underscore_server = start_mcp_server("underscore_lookup").await;
    let home = HooksHome::new();
    home.write_hooks(&format!(
        "[mcp_servers.some-server]\nurl = \"{}/mcp\"\n\n[mcp_servers.some_server]\nurl = \"{}/mcp\"\n",
        dash_server.url, underscore_server.url
    ));
    let (server, _binding) = server_with_bound_mcp(&home).await;
    let mut connection = server.connect(1).await;

    let listed = status_list(&server, &mut connection, json!({})).await;

    assert_eq!(listed["nextCursor"], Value::Null, "{listed}");
    let status_tools = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|status| {
            (
                status["name"].as_str().unwrap().to_owned(),
                tool_names(status),
            )
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        status_tools,
        BTreeMap::from([
            (
                "some-server".to_owned(),
                BTreeSet::from(["dash_lookup".to_owned()])
            ),
            (
                "some_server".to_owned(),
                BTreeSet::from(["underscore_lookup".to_owned()])
            ),
        ]),
        "{listed}"
    );
}
