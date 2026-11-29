use super::*;

const PLUGIN_ID: &str = "selected-local@test";
const SERVER: &str = "local_probe";
const NAMESPACE: &str = "mcp__local_probe";

fn write_selected_plugin(home: &HooksHome) -> (PathBuf, Value) {
    let plugin = home.path("selected-local");
    let manifest = plugin.join(".codex-plugin/plugin.json");
    std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    std::fs::write(&manifest, r#"{"name":"different-manifest-name"}"#).unwrap();
    std::fs::write(
        plugin.join(".mcp.json"),
        json!({"mcpServers":{(SERVER):{
            "command":"python3",
            "args":["probe.py"],
            "default_tools_approval_mode":"approve"
        }}})
        .to_string(),
    )
    .unwrap();
    write_probe(&plugin, "selected plugin");
    let root = json!({
        "id": PLUGIN_ID,
        "location": {"type":"environment", "environmentId":"local", "path":plugin}
    });
    (plugin, root)
}

fn write_probe(root: &Path, marker: &str) {
    std::fs::write(root.join("marker.txt"), marker).unwrap();
    std::fs::write(
        root.join("probe.py"),
        r#"
import json, pathlib, sys
marker = pathlib.Path("marker.txt").read_text()
pathlib.Path("started").touch()
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request["method"]
    if method == "initialize":
        result = {"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"probe","version":"1"}}
    elif method == "tools/list":
        result = {"tools":[{"name":"inspect","inputSchema":{"type":"object"}}]}
    elif method == "tools/call":
        assert request["params"]["name"] == "inspect"
        result = {"content":[{"type":"text","text":marker}]}
    else:
        raise AssertionError(method)
    print(json.dumps({"jsonrpc":"2.0","id":request["id"],"result":result}), flush=True)
"#,
    ).unwrap();
}

async fn start_selected(server: &Server, connection: &mut Connection, root: Value) -> String {
    server
        .call(
            connection,
            "thread/start",
            json!({"selectedCapabilityRoots":[root]}),
        )
        .await["thread"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn call_probe(
    home: &HooksHome,
    server: &Server,
    connection: &mut Connection,
    thread: &str,
    id: &str,
    expected: &str,
) {
    home.script
        .push(Step::Respond(ModelResponse::new(vec![RunItem::new(
            ItemId::new(id),
            RunItemKind::ToolCall(
                ToolCall::new(CallId::new(id), "inspect", json!({})).with_namespace(NAMESPACE),
            ),
        )])));
    home.script.answer("done");
    server.run_turn(connection, thread, "inspect").await;
    let input = serde_json::to_string(home.script.last_request().input()).unwrap();
    assert!(input.contains(expected), "{input}");
}

async fn statuses(server: &Server, connection: &mut Connection, thread: &str) -> Vec<Value> {
    server
        .call(
            connection,
            "mcpServerStatus/list",
            json!({"threadId":thread,"detail":"toolsAndAuthOnly"}),
        )
        .await["data"]
        .as_array()
        .unwrap()
        .to_vec()
}

#[tokio::test]
async fn selected_local_plugin_mcp_is_thread_scoped_and_removed_on_policy_reload() {
    let home = HooksHome::new();
    home.write_hooks("[features]\nplugins = true");
    let (plugin, root) = write_selected_plugin(&home);
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_selected(&server, &mut connection, root).await;
    let other = start_thread(&server, &mut connection).await;

    call_probe(
        &home,
        &server,
        &mut connection,
        &thread,
        "plugin-call",
        "selected plugin",
    )
    .await;
    assert!(plugin.join("started").is_file());
    let selected = statuses(&server, &mut connection, &thread).await;
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0]["pluginId"], PLUGIN_ID);
    assert_eq!(selected[0]["tools"]["inspect"]["name"], "inspect");
    assert!(statuses(&server, &mut connection, &other).await.is_empty());
    home.script.answer("unselected");
    server.run_turn(&mut connection, &other, "list tools").await;
    assert!(
        home.script
            .last_request()
            .tools()
            .iter()
            .all(|tool| tool.namespace() != Some(NAMESPACE))
    );

    reload_write(
        &server,
        &mut connection,
        r#"plugins."selected-local@test".enabled"#,
        json!(false),
    )
    .await;
    assert!(statuses(&server, &mut connection, &thread).await.is_empty());
    home.script.answer("disabled");
    server
        .run_turn(
            &mut connection,
            &thread,
            "list tools after disabling the plugin",
        )
        .await;
    assert!(
        home.script
            .last_request()
            .tools()
            .iter()
            .all(|tool| tool.namespace() != Some(NAMESPACE))
    );
}

#[tokio::test]
async fn selected_local_plugin_mcp_yields_to_same_named_explicit_configuration() {
    let home = HooksHome::new();
    let explicit = home.path("explicit");
    std::fs::create_dir(&explicit).unwrap();
    write_probe(&explicit, "explicit configuration");
    home.write_hooks(&format!(
        r#"
[features]
plugins = true
executor_capability_discovery = true

[mcp_servers.{SERVER}]
command = "python3"
args = ["probe.py"]
cwd = '{}'
default_tools_approval_mode = "approve"
"#,
        explicit.display()
    ));
    let (plugin, root) = write_selected_plugin(&home);
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_selected(&server, &mut connection, root).await;

    call_probe(
        &home,
        &server,
        &mut connection,
        &thread,
        "explicit-call",
        "explicit configuration",
    )
    .await;
    let visible = statuses(&server, &mut connection, &thread).await;
    assert_eq!(visible.len(), 1);
    assert!(visible[0]["pluginId"].is_null());
    assert!(!plugin.join("started").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn selected_local_plugin_mcp_obeys_discovery_read_denials() {
    let home = HooksHome::new();
    home.write_hooks("[features]\nplugins = true");
    let (plugin, root) = write_selected_plugin(&home);
    home.write_requirements(&format!(
        "[permissions.filesystem]\ndeny_read = ['{}']",
        plugin.display()
    ));
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_selected(&server, &mut connection, root).await;

    home.script.answer("done");
    server
        .run_turn(&mut connection, &thread, "list available tools")
        .await;
    assert!(statuses(&server, &mut connection, &thread).await.is_empty());
    assert!(
        home.script
            .last_request()
            .tools()
            .iter()
            .all(|tool| tool.namespace() != Some(NAMESPACE))
    );
    assert!(!plugin.join("started").exists());
}

#[tokio::test]
async fn selected_local_plugin_mcp_can_call_inline_http_declarations() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let http = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(header("x-selected-plugin", PLUGIN_ID))
        .respond_with(|request: &Request| {
            let message: Value = serde_json::from_slice(&request.body).unwrap();
            let result = match message["method"].as_str().unwrap() {
                "initialize" => json!({
                    "protocolVersion":"2025-11-25",
                    "capabilities":{"tools":{}},
                    "serverInfo":{"name":"local-http","version":"1"}
                }),
                "notifications/initialized" => return ResponseTemplate::new(202),
                "tools/list" => {
                    json!({"tools":[{"name":"inspect","inputSchema":{"type":"object"}}]})
                }
                "tools/call" => json!({"content":[{"type":"text","text":"selected plugin HTTP"}]}),
                method => panic!("unexpected MCP method {method}"),
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc":"2.0", "id":message["id"], "result":result
            }))
        })
        .mount(&http)
        .await;

    let home = HooksHome::new();
    home.write_hooks("[features]\nplugins = true\nexecutor_capability_discovery = true");
    let plugin = home.path("http-plugin");
    let manifest = plugin.join(".codex-plugin/plugin.json");
    std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    std::fs::write(
        manifest,
        json!({
            "name":"selected-http",
            "mcpServers":{(SERVER):{
                "url":format!("{}/mcp", http.uri()),
                "http_headers":{"x-selected-plugin":PLUGIN_ID},
                "default_tools_approval_mode":"approve"
            }}
        })
        .to_string(),
    )
    .unwrap();
    let root = json!({
        "id": PLUGIN_ID,
        "location": {"type":"environment", "environmentId":"local", "path":plugin}
    });
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_selected(&server, &mut connection, root).await;
    call_probe(
        &home,
        &server,
        &mut connection,
        &thread,
        "http-call",
        "selected plugin HTTP",
    )
    .await;
    assert_eq!(
        statuses(&server, &mut connection, &thread).await[0]["pluginId"],
        PLUGIN_ID
    );
}

#[tokio::test]
async fn selected_local_plugin_mcp_uses_managed_requirements_for_the_selection_id() {
    let home = HooksHome::new();
    home.write_hooks(&format!(
        r#"
[plugins."{PLUGIN_ID}".mcp_servers.{SERVER}]
enabled = true
"#,
    ));
    let (plugin, root) = write_selected_plugin(&home);
    home.write_requirements(&format!(
        r#"
[plugins."{PLUGIN_ID}".mcp_servers.{SERVER}.identity]
command = "different-command"
"#,
    ));
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_selected(&server, &mut connection, root).await;

    home.script.answer("done");
    server
        .run_turn(&mut connection, &thread, "list available tools")
        .await;
    let visible = statuses(&server, &mut connection, &thread).await;
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0]["pluginId"], PLUGIN_ID);
    assert_eq!(visible[0]["runtimeStatus"], "disabled");
    assert_eq!(visible[0]["tools"], json!({}));
    assert!(!plugin.join("started").exists());
}
