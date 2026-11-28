//! Refresh through the default factory and real turn/config requests.
use super::*;
use ra_coding::plugins::{PluginConfigManager, PluginServices};
use ra_coding::skills::HostSkillsService;
use ra_paths::AbsolutePathBuf;

fn absolute(path: &Path) -> AbsolutePathBuf {
    AbsolutePathBuf::from_absolute_path(path).unwrap()
}

pub(super) async fn server_with_plugins(home: &HooksHome) -> (Server, Arc<PluginServices>) {
    server_with_plugins_and_builder(home, home.config_builder()).await
}

pub(super) async fn server_with_plugins_and_builder(
    home: &HooksHome,
    builder: ConfigBuilder,
) -> (Server, Arc<PluginServices>) {
    server_with_plugins_and_source(home, builder, None).await
}

pub(super) async fn server_with_plugins_and_source(
    home: &HooksHome,
    builder: ConfigBuilder,
    source: Option<Arc<dyn ra_coding::plugins::InstalledPluginSource>>,
) -> (Server, Arc<PluginServices>) {
    let (app, services) = app_with_plugins_and_source(home, builder, source).await;
    let app = app.with_plugin_management(services.protocol_adapter());
    (Server::run(app, home.store.clone()), services)
}

pub(super) async fn app_with_plugins_and_source(
    home: &HooksHome,
    builder: ConfigBuilder,
    source: Option<Arc<dyn ra_coding::plugins::InstalledPluginSource>>,
) -> (AppServer, Arc<PluginServices>) {
    let root = home.workspace.path().canonicalize().unwrap();
    let product_home = home.home.path().canonicalize().unwrap();
    let config = home.config_builder().build().await.unwrap();
    let manager = PluginConfigManager::new(
        ra_executor::LOCAL_FS.clone(),
        absolute(&product_home),
        absolute(&root),
        ra_config::ConfigLoadOptions::from(LoaderOverrides {
            managed_config_path: Some(product_home.join("managed_config.toml")),
            system_config_path: Some(product_home.join("system_config.toml")),
            system_requirements_path: Some(product_home.join("requirements.toml")),
            ..LoaderOverrides::without_managed_config_for_tests()
        }),
        Arc::new(ra_config::NoopThreadConfigLoader),
        config.http_client_factory().clone(),
    );
    let skills = Arc::new(HostSkillsService::new(absolute(&product_home), false));
    let services = match source {
        Some(source) => PluginServices::with_installed_plugin_source(manager, skills, source),
        None => PluginServices::new(manager, skills),
    };
    let host = CodingHost::open(&root)
        .unwrap()
        .with_plugin_skills(services.clone());
    let settings = CodingThreadSettingsAdapter::new(
        &root,
        SandboxPolicy::ReadOnly {
            network_access: false,
        },
    )
    .unwrap()
    .with_rules_home(home.home.path());
    let factory = CodingThreadFactory::new(host, Arc::new(Resolver(home.script.clone())), settings)
        .with_product_config(builder);
    let app = AppServer::new(&root)
        .unwrap()
        .with_thread_store(home.store.clone())
        .with_thread_factory(Arc::new(factory))
        .with_thread_unload_delay(Duration::ZERO);
    (app, services)
}

#[tokio::test]
async fn config_write_refreshes_hooks_on_a_turn_without_policy_overrides() {
    let home = HooksHome::new();
    let log = home.path("refreshed.log");
    let notify = home.path("initial-notify.log");
    let replacement_notify = home.path("replacement-notify.log");
    home.write_hooks(&format!(
        "notify = ['sh', '-c', \"echo initial >> {}\"]\n[features]\ncodex_hooks = true",
        notify.display()
    ));
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread_id = start_thread(&server, &mut connection).await;
    server
        .call(
            &mut connection,
            "config/batchWrite",
            json!({"reloadUserConfig":true, "edits":[{
                "keyPath":"hooks.UserPromptSubmit", "mergeStrategy":"replace",
                "value":[{"hooks":[{"type":"command","command":logging(&log)}]}]
            }]}),
        )
        .await;
    server
        .call(
            &mut connection,
            "config/value/write",
            json!({
                "keyPath":"features.codex_hooks", "mergeStrategy":"replace", "value":true
            }),
        )
        .await;
    home.script.answer("done");
    server
        .turn_start(&mut connection, &thread_id, "hello")
        .await;
    connection.notification("turn/completed").await;
    assert_eq!(events_of(&logged(&log)), ["UserPromptSubmit"]);
    server
        .call(
            &mut connection,
            "config/value/write",
            json!({
                "keyPath":"features.codex_hooks", "mergeStrategy":"replace", "value":false
            }),
        )
        .await;
    server.call(&mut connection, "config/value/write", json!({
        "keyPath":"notify", "mergeStrategy":"replace",
        "value":["sh", "-c", format!("echo replacement >> {}", replacement_notify.display())]
    })).await;
    home.script.answer("done again");
    server.turn_start(&mut connection, &thread_id, "next").await;
    connection.notification("turn/completed").await;
    assert_eq!(logged(&log).len(), 2);
    timeout(PATIENCE, async {
        loop {
            if std::fs::read_to_string(&notify)
                .unwrap_or_default()
                .lines()
                .count()
                == 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert!(!replacement_notify.exists());
}

fn install(home: &HooksHome, version: &str, log: &Path) -> PathBuf {
    let source = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(source.path().join(".codex-plugin")).unwrap();
    std::fs::create_dir_all(source.path().join("hooks")).unwrap();
    std::fs::write(
        source.path().join(".codex-plugin/plugin.json"),
        format!(r#"{{"name":"sample","version":"{version}"}}"#),
    )
    .unwrap();
    std::fs::write(source.path().join("hooks/hooks.json"), json!({"hooks":{"UserPromptSubmit":[{"hooks":[{"type":"command","command":logging(log)}]}]}}).to_string()).unwrap();
    ra_coding::plugins::store::PluginStore::new(home.home.path().to_path_buf())
        .install(
            absolute(source.path()),
            ra_coding::plugins::PluginId::parse("sample@test").unwrap(),
        )
        .unwrap()
        .installed_path
        .to_path_buf()
}

#[tokio::test]
async fn turn_without_policy_overrides_detects_another_process_plugin_cache_change() {
    let home = HooksHome::new();
    home.write_hooks(
        "[features]\ncodex_hooks = true\nplugins = true\n[plugins.\"sample@test\"]\nenabled = true",
    );
    let first = home.path("first.log");
    let second = home.path("second.log");
    install(&home, "1.0.0", &first);
    let (server, services) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread_id = start_thread(&server, &mut connection).await;
    home.script.answer("first");
    server.turn_start(&mut connection, &thread_id, "one").await;
    connection.notification("turn/completed").await;
    assert_eq!(logged(&first).len(), 1);
    let generation = services.generation();
    install(&home, "2.0.0", &second);
    home.script.answer("second");
    server.turn_start(&mut connection, &thread_id, "two").await;
    connection.notification("turn/completed").await;
    assert_eq!(services.generation(), generation);
    assert_eq!(logged(&first).len(), 1);
    assert_eq!(events_of(&logged(&second)), ["UserPromptSubmit"]);
}

#[tokio::test]
async fn config_write_does_not_enable_hooks_in_a_disabled_thread() {
    let home = HooksHome::new();
    let log = home.path("disabled.log");
    home.write_hooks(&format!(
        "[features]\ncodex_hooks = false\n{}",
        hook_section("UserPromptSubmit", &logging(&log))
    ));
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread_id = start_thread(&server, &mut connection).await;
    server
        .call(
            &mut connection,
            "config/value/write",
            json!({"keyPath":"features.codex_hooks", "mergeStrategy":"replace", "value":true}),
        )
        .await;
    home.script.answer("done");
    server
        .turn_start(&mut connection, &thread_id, "hello")
        .await;
    connection.notification("turn/completed").await;
    assert!(!log.exists());
}

/// Codex reloads loaded threads only for a `config/batchWrite` that asks for it, and does so
/// before it responds.
async fn reload_write(server: &Server, connection: &mut Connection, key: &str, value: Value) {
    server
        .call(
            connection,
            "config/batchWrite",
            json!({
                "edits":[{"keyPath":key, "mergeStrategy":"replace", "value":value}],
                "reloadUserConfig":true
            }),
        )
        .await;
}

fn log_lines(log: &Path) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
}

/// Codex refreshes a loaded session from the user layer only, so hooks the thread's builder adds
/// through CLI overrides survive a user-layer write alongside the hooks the write adds.
#[tokio::test]
async fn config_write_keeps_the_builders_cli_override_hooks() {
    let home = HooksHome::new();
    let cli_log = home.path("cli.log");
    let user_log = home.path("user.log");
    home.write_hooks("[features]\ncodex_hooks = true");
    let cli = ra_config::TomlValue::try_from(
        json!([{"hooks":[{"type":"command","command":logging(&cli_log)}]}]),
    )
    .unwrap();
    let builder = home
        .config_builder()
        .cli_overrides(vec![("hooks.UserPromptSubmit".to_owned(), cli)]);
    let (server, _) = server_with_plugins_and_builder(&home, builder).await;
    let mut connection = server.connect(1).await;
    let thread_id = start_thread(&server, &mut connection).await;
    home.script.answer("before");
    server.run_turn(&mut connection, &thread_id, "before").await;
    assert_eq!((log_lines(&cli_log), log_lines(&user_log)), (1, 0));
    reload_write(
        &server,
        &mut connection,
        "hooks.UserPromptSubmit",
        json!([{"hooks":[{"type":"command","command":logging(&user_log)}]}]),
    )
    .await;
    home.script.answer("after");
    server.run_turn(&mut connection, &thread_id, "after").await;
    assert_eq!((log_lines(&cli_log), log_lines(&user_log)), (2, 1));
}

/// A write to an idle loaded thread's user configuration is what its SessionEnd runs when the
/// thread is unloaded next, with no turn in between.
#[tokio::test]
async fn an_idle_threads_session_end_uses_the_handler_written_after_its_last_turn() {
    let home = HooksHome::new();
    let old_log = home.path("old-end.log");
    let new_log = home.path("new-end.log");
    home.write_hooks(&format!(
        "[features]\ncodex_hooks = true\n{}",
        hook_section("SessionEnd", &logging(&old_log))
    ));
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread_id = start_thread(&server, &mut connection).await;
    home.script.answer("done");
    server.run_turn(&mut connection, &thread_id, "hello").await;
    reload_write(
        &server,
        &mut connection,
        "hooks.SessionEnd",
        json!([{"hooks":[{"type":"command","command":logging(&new_log)}]}]),
    )
    .await;
    super::super::unload(&server, &mut connection, &thread_id).await;
    assert!(!old_log.exists());
    assert_eq!(events_of(&logged(&new_log)), ["SessionEnd"]);
}

/// Enabling or disabling a plugin through a reloading config write adds or removes its hooks from a
/// loaded thread's next turn.
#[tokio::test]
async fn plugin_enablement_writes_toggle_its_hooks_on_a_loaded_thread() {
    let home = HooksHome::new();
    home.write_hooks(
        "[features]\ncodex_hooks = true\nplugins = true\n[plugins.\"sample@test\"]\nenabled = true",
    );
    let log = home.path("plugin.log");
    install(&home, "1.0.0", &log);
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread_id = start_thread(&server, &mut connection).await;
    let mut turn = async |enabled: Option<bool>, expected: usize| {
        if let Some(enabled) = enabled {
            reload_write(
                &server,
                &mut connection,
                "plugins.\"sample@test\".enabled",
                json!(enabled),
            )
            .await;
        }
        home.script.answer("done");
        server.run_turn(&mut connection, &thread_id, "turn").await;
        assert_eq!(log_lines(&log), expected, "enabled = {enabled:?}");
    };
    turn(None, 1).await;
    turn(Some(false), 1).await;
    turn(Some(true), 2).await;
}

/// Codex reloads loaded sessions only for a write that asks for it: single-value writes,
/// non-reloading batches and skill writes clear caches and leave loaded hooks unchanged.
#[tokio::test]
async fn ordinary_config_writes_wait_for_an_explicit_reload_before_changing_loaded_hooks() {
    let home = HooksHome::new();
    let old = home.path("old.log");
    let new = home.path("new.log");
    home.write_hooks(&hook_section("UserPromptSubmit", &logging(&old)));
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_thread(&server, &mut connection).await;
    let handlers = json!([{"hooks":[{"type":"command","command":logging(&new)}]}]);
    server
        .call(
            &mut connection,
            "config/value/write",
            json!({
                "keyPath":"hooks.UserPromptSubmit", "mergeStrategy":"replace", "value":handlers
            }),
        )
        .await;
    home.script.answer("after single write");
    server
        .run_turn(&mut connection, &thread, "single write")
        .await;
    assert_eq!((log_lines(&old), log_lines(&new)), (1, 0));
    server.call(&mut connection, "config/batchWrite", json!({
        "edits":[{"keyPath":"hooks.UserPromptSubmit", "mergeStrategy":"replace", "value":handlers}],
        "reloadUserConfig":false
    })).await;
    home.script.answer("after batch write");
    server
        .run_turn(&mut connection, &thread, "batch write")
        .await;
    assert_eq!((log_lines(&old), log_lines(&new)), (2, 0));
    // Codex's skill writes clear the skill and plugin caches only.
    server
        .call(
            &mut connection,
            "skills/config/write",
            json!({"name":"sample:test","enabled":false}),
        )
        .await;
    server
        .call(
            &mut connection,
            "skills/extraRoots/set",
            json!({"extraRoots":[]}),
        )
        .await;
    home.script.answer("after skill writes");
    server
        .run_turn(&mut connection, &thread, "skill writes")
        .await;
    assert_eq!((log_lines(&old), log_lines(&new)), (3, 0));
    reload_write(&server, &mut connection, "hooks.UserPromptSubmit", handlers).await;
    home.script.answer("after reload");
    server.run_turn(&mut connection, &thread, "reload").await;
    assert_eq!((log_lines(&old), log_lines(&new)), (3, 1));
}

pub(super) fn write_reload_probe_server(home: &HooksHome) -> PathBuf {
    let fixture = home.path("mcp_server.py");
    std::fs::write(
        &fixture,
        r#"
import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if 'id' not in message:
        continue
    if message['method'] == 'initialize':
        result = {'protocolVersion':'2024-11-05','capabilities':{'tools':{}},'serverInfo':{'name':'probe','version':'1'}}
    else:
        result = {'tools':[{'name':'reload_probe','inputSchema':{'type':'object'}}]}
    print(json.dumps({'jsonrpc':'2.0','id':message['id'],'result':result}), flush=True)
"#,
    )
    .unwrap();
    fixture
}

#[tokio::test]
async fn explicit_reload_updates_plugin_skills_mcp_and_hooks_on_the_loaded_thread() {
    let home = HooksHome::new();
    let log = home.path("reload.log");
    let plugin = install(&home, "1.0.0", &log);
    let skill = plugin.join("skills/probe/SKILL.md");
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::write(
        skill,
        "---\nname: probe\ndescription: Find the reload probe.\n---\nReload probe body.\n",
    )
    .unwrap();
    let fixture = write_reload_probe_server(&home);
    std::fs::write(
        plugin.join(".mcp.json"),
        json!({"mcpServers": {"reload_probe": {"command": "python3", "args": [fixture]}}})
            .to_string(),
    )
    .unwrap();
    home.write_hooks(
        "[features]\ncodex_hooks = true\nplugins = true\n[plugins.\"sample@test\"]\nenabled = true",
    );

    let (server, services) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_thread(&server, &mut connection).await;
    let plugin_enabled = "plugins.\"sample@test\".enabled";
    for (phase, enabled, hook_count, mention_count) in [
        ("initial", true, 1, 1),
        ("cache-only write", true, 2, 2),
        ("plugin sources invalidated", true, 3, 3),
        ("reload disabled", false, 3, 3),
        ("reload enabled", true, 4, 4),
        ("uninstalled", false, 4, 4),
    ] {
        match phase {
            "cache-only write" => {
                server
                    .call(
                        &mut connection,
                        "config/value/write",
                        json!({"keyPath":plugin_enabled, "mergeStrategy":"replace", "value":false}),
                    )
                    .await;
            }
            "plugin sources invalidated" => services.invalidate(),
            "reload disabled" | "reload enabled" => {
                reload_write(&server, &mut connection, plugin_enabled, json!(enabled)).await;
            }
            "uninstalled" => {
                server
                    .call(
                        &mut connection,
                        "plugin/uninstall",
                        json!({"pluginId":"sample@test"}),
                    )
                    .await;
            }
            _ => {}
        }
        home.script.answer("done");
        server
            .run_turn(
                &mut connection,
                &thread,
                "Use [@sample](plugin://sample@test)",
            )
            .await;
        let request = home.script.last_request();
        let model_input = serde_json::to_string(request.input()).unwrap();
        assert_eq!(
            request
                .system_instructions()
                .unwrap_or_default()
                .contains("Find the reload probe"),
            enabled,
            "{phase}",
        );
        assert_eq!(
            model_input
                .matches("Capabilities from the `sample` plugin:")
                .count(),
            mention_count,
            "{phase}",
        );
        assert_eq!(
            request
                .tools()
                .iter()
                .any(|tool| tool.namespace() == Some("mcp__reload_probe")
                    && tool.name() == "reload_probe"),
            enabled,
            "{phase}",
        );
        assert_eq!(log_lines(&log), hook_count, "{phase}");
    }
}

#[tokio::test]
async fn reload_refreshes_configured_mcp_and_adopts_new_managed_restrictions() {
    let home = HooksHome::new();
    home.write_hooks("");
    let fixture = write_reload_probe_server(&home);
    let cli = ra_config::TomlValue::try_from(json!({
        "command": "python3", "args": [fixture]
    }))
    .unwrap();
    let builder = home
        .config_builder()
        .cli_overrides(vec![("mcp_servers.cli_probe".to_owned(), cli)]);
    let (server, _) = server_with_plugins_and_builder(&home, builder).await;
    let mut connection = server.connect(1).await;
    let thread = start_thread(&server, &mut connection).await;
    let configured = json!({"command": "python3", "args": [fixture]});
    for (phase, expected) in [
        ("initial", vec!["mcp__cli_probe"]),
        ("new server", vec!["mcp__cli_probe", "mcp__config_probe"]),
        ("managed allowlist", vec!["mcp__cli_probe"]),
    ] {
        if phase == "managed allowlist" {
            home.write_requirements("[mcp_servers.cli_probe.identity]\ncommand = 'python3'");
        }
        if phase != "initial" {
            reload_write(
                &server,
                &mut connection,
                "mcp_servers.config_probe",
                configured.clone(),
            )
            .await;
        }
        home.script.answer("done");
        server.run_turn(&mut connection, &thread, phase).await;
        let request = home.script.last_request();
        let mut namespaces: Vec<_> = request
            .tools()
            .iter()
            .filter(|tool| tool.name() == "reload_probe")
            .filter_map(|tool| tool.namespace())
            .collect();
        namespaces.sort_unstable();
        assert_eq!(namespaces, expected, "{phase}");
    }
}

#[tokio::test]
async fn configured_remote_mcp_discovers_and_calls_tools_through_the_executor() {
    remote_mcp_round_trip(false, false).await;
}

#[tokio::test]
async fn guardian_inherits_explicit_remote_mcp() {
    remote_mcp_round_trip(true, false).await;
}

#[tokio::test]
async fn host_owned_remote_mcp_resolves_host_credentials_for_a_legacy_executor() {
    remote_mcp_round_trip(false, true).await;
}

async fn remote_mcp_round_trip(guardian: bool, legacy: bool) {
    use futures::{SinkExt, StreamExt};
    use ra_executor::protocol::{
        HTTP_REQUEST_BODY_DELTA_METHOD, HTTP_REQUEST_METHOD, HttpHeader, HttpRedirectPolicy,
        HttpRequestBodyDeltaNotification, HttpRequestParams, HttpRequestResponse, JSONRPCMessage,
        JSONRPCNotification, JSONRPCResponse,
    };
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let bearer_var = if legacy {
        "PATH"
    } else {
        "EXECUTOR_MCP_FIXTURE_ONLY_TOKEN"
    };
    let executor = tokio::spawn(async move {
        let mut initialize_budget = None;
        let (socket, _) = listener.accept().await.unwrap();
        let mut websocket = tokio_tungstenite::accept_async(socket).await.unwrap();
        while let Some(Ok(WsMessage::Text(text))) = websocket.next().await {
            let JSONRPCMessage::Request(request) = serde_json::from_str(&text).unwrap() else {
                continue;
            };
            if request.method == "initialize" {
                websocket
                    .send(WsMessage::Text(
                        serde_json::to_string(&JSONRPCResponse {
                            id: request.id,
                            result: json!({"sessionId":"executor-mcp","environmentInfo":{
                                "shell":{"name":"bash","path":"/bin/bash"},
                                "capabilities":{"httpHeaderEnvVars":!legacy}
                            }}),
                        })
                        .unwrap()
                        .into(),
                    ))
                    .await
                    .unwrap();
                continue;
            }
            assert_eq!(request.method, HTTP_REQUEST_METHOD);
            let params: HttpRequestParams =
                serde_json::from_value(request.params.unwrap()).unwrap();
            assert_eq!(params.url, "http://executor-only.invalid/mcp");
            assert_eq!(params.redirect_policy, HttpRedirectPolicy::Stop);
            assert!(params.stream_response);
            let auth = params
                .headers
                .iter()
                .filter(|header| header.name.eq_ignore_ascii_case("authorization"))
                .collect::<Vec<_>>();
            assert_eq!(auth.len(), 1);
            if legacy {
                assert!(auth[0].value_env_var.is_none());
                assert!(auth[0].value == format!("Bearer {}", std::env::var(bearer_var).unwrap()));
            } else {
                assert_eq!(auth[0].value_env_var.as_deref(), Some(bearer_var));
                assert_eq!(auth[0].value, "Bearer ");
            }
            let message = params.body.as_ref().map_or(Value::Null, |body| {
                serde_json::from_slice(body.as_ref()).unwrap()
            });
            match message["method"].as_str() {
                Some("initialize") => {
                    let budget = params.timeout_ms.unwrap();
                    assert!((1..=2000).contains(&budget));
                    initialize_budget = Some(budget);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                Some("notifications/initialized") => {
                    let budget = params.timeout_ms.unwrap();
                    assert!(budget > 0 && budget < initialize_budget.unwrap());
                }
                _ => assert_eq!(params.timeout_ms, None),
            }
            let (status, result) = match message["method"].as_str() {
                Some("initialize") => (
                    200,
                    json!({
                        "protocolVersion":"2025-11-25","capabilities":{"tools":{}},
                        "serverInfo":{"name":"executor-only","version":"1"}
                    }),
                ),
                Some("tools/list") => (
                    200,
                    json!({"tools":[{
                        "name":"inspect","inputSchema":{"type":"object","properties":{}},
                        "annotations":{"readOnlyHint":true}
                    }]}),
                ),
                Some("tools/call") => {
                    assert_eq!(message["params"]["name"], "inspect");
                    (
                        200,
                        json!({"content":[{"type":"text","text":"returned by executor"}]}),
                    )
                }
                Some("notifications/initialized") => (202, Value::Null),
                None => (405, Value::Null),
                method => panic!("unexpected MCP method {method:?}"),
            };
            let response = HttpRequestResponse {
                status,
                headers: vec![HttpHeader {
                    name: "content-type".into(),
                    value: "application/json".into(),
                    value_env_var: None,
                }],
                body: Vec::new().into(),
            };
            websocket
                .send(WsMessage::Text(
                    serde_json::to_string(&JSONRPCResponse {
                        id: request.id,
                        result: serde_json::to_value(response).unwrap(),
                    })
                    .unwrap()
                    .into(),
                ))
                .await
                .unwrap();
            let delta = HttpRequestBodyDeltaNotification {
                request_id: params.request_id,
                seq: 1,
                delta: if status == 200 {
                    serde_json::to_vec(&json!({"jsonrpc":"2.0","id":message["id"],"result":result}))
                        .unwrap()
                        .into()
                } else {
                    Vec::new().into()
                },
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
    });

    let home = HooksHome::new();
    std::fs::write(home.path("environments.toml"), format!(
        "default = 'local'\ninclude_local = true\n[[environments]]\nid = 'remote'\nurl = '{url}'\n"
    )).unwrap();
    home.write_hooks(&format!(
        r#"
[mcp_servers.remote_probe]
url = "http://executor-only.invalid/mcp"
environment_id = "remote"
bearer_token_env_var = "{bearer_var}"
startup_timeout_sec = 2
default_tools_approval_mode = "approve"
"#,
    ));
    home.script
        .push(Step::Respond(ModelResponse::new(vec![RunItem::new(
            ItemId::new("executor-tool-call"),
            RunItemKind::ToolCall(
                ToolCall::new(CallId::new("executor-tool-call"), "inspect", json!({}))
                    .with_namespace("mcp__remote_probe"),
            ),
        )])));
    home.script.answer("done");
    let (app, _) = app_with_plugins_and_source(&home, home.config_builder(), None).await;
    let app = if guardian {
        app.with_session_source(ra_protocol::server::SessionSource::Internal(
            ra_protocol::server::InternalSessionSource::Guardian,
        ))
    } else {
        app
    };
    let server = Server::run(app, home.store.clone());
    let mut connection = server.connect(1).await;
    let thread = server.call(
        &mut connection,
        "thread/start",
        json!({"environments":[{"environmentId":"local","cwd":home.workspace.path().canonicalize().unwrap()}]}),
    ).await["thread"]["id"].as_str().unwrap().to_owned();
    server
        .run_turn(&mut connection, &thread, "inspect the executor")
        .await;
    assert!(
        serde_json::to_string(home.script.last_request().input())
            .unwrap()
            .contains("returned by executor")
    );
    executor.abort();
}

#[tokio::test]
async fn executor_mcp_rejects_host_credentials_and_preserves_startup_diagnostics() {
    use futures::{SinkExt, StreamExt};
    use ra_coding::mcp::{CodingMcpRuntime, product_mcp_servers_with_executor_for_test};
    use ra_executor::protocol::{JSONRPCMessage, JSONRPCResponse};
    use ra_mcp::{McpServerRegistration, ResolvedMcpCatalog, tool::McpDiscoveryOptions};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (finished, finish) = tokio::sync::oneshot::channel();
    let executor = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut websocket = tokio_tungstenite::accept_async(socket).await.unwrap();
        tokio::pin!(finish);
        loop {
            let frame = tokio::select! {
                biased;
                frame = websocket.next() => frame,
                _ = &mut finish => break,
            };
            let Some(Ok(frame)) = frame else {
                break;
            };
            let WsMessage::Text(text) = frame else {
                continue;
            };
            let JSONRPCMessage::Request(request) = serde_json::from_str(&text).unwrap() else {
                continue;
            };
            assert_eq!(
                request.method, "initialize",
                "credentials must be refused before an HTTP request is sent"
            );
            websocket.send(WsMessage::Text(serde_json::to_string(&JSONRPCResponse {
                id: request.id,
                result: json!({"sessionId":"legacy-executor","environmentInfo":{
                    "shell":{"name":"bash","path":"/bin/bash"},"capabilities":{"httpHeaderEnvVars":false}
                }}),
            }).unwrap().into())).await.unwrap();
        }
    });
    let cwd = tempfile::tempdir().unwrap();
    let manager = ra_executor::EnvironmentManager::create_for_tests(Some(url), None).await;
    let mut catalog = ResolvedMcpCatalog::builder();
    let config = |extra: Value| {
        let mut value = json!({
            "url":"http://executor-only.invalid/mcp",
            "startup_timeout_sec":2
        });
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        // Executor registrations can carry a programmatically assigned environment.
        let mut config = serde_json::from_value::<ra_config::McpServerConfig>(value).unwrap();
        config.environment_id = "remote".to_owned();
        config
    };
    catalog.register(McpServerRegistration::from_executor_config(
        "env_headers".into(),
        config(json!({"env_http_headers":{"Authorization":"PATH"}})),
    ));
    catalog.register(McpServerRegistration::from_executor_config(
        "helper".into(),
        config(json!({"http_headers_helper":"should-never-run"})),
    ));
    catalog.register(McpServerRegistration::from_executor_config(
        "executor_only".into(),
        config(json!({"bearer_token_env_var":"PATH"})),
    ));
    catalog.register(McpServerRegistration::from_config(
        "missing_host_token".into(),
        config(json!({"bearer_token_env_var":"RA_TEST_EXECUTOR_MCP_ABSENT_36196F8C"})),
    ));
    assert!(std::env::var_os("RA_TEST_EXECUTOR_MCP_ABSENT_36196F8C").is_none());
    let plan = product_mcp_servers_with_executor_for_test(&catalog.build(), cwd.path(), &manager);
    assert_eq!(plan.unavailable.len(), 2, "{:?}", plan.unavailable);
    for name in ["env_headers", "helper"] {
        assert!(
            plan.unavailable
                .iter()
                .any(|(server, message)| server == name
                    && message.contains("without host environment credentials or helpers"))
        );
    }
    let runtime = CodingMcpRuntime::new(plan.servers, McpDiscoveryOptions::new()).unwrap();
    let statuses = runtime.connect_all().await.unwrap();
    for (name, expected) in [
        (
            "executor_only",
            "requires executor-side environment credential resolution",
        ),
        (
            "missing_host_token",
            "MCP bearer token environment variable is missing or empty",
        ),
    ] {
        let status = statuses
            .iter()
            .find(|status| status.name() == name)
            .unwrap();
        let error = status.startup_error().unwrap();
        assert!(error.contains(expected), "{name}: {error}");
    }
    runtime.shutdown().await.unwrap();
    finished.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), executor)
        .await
        .unwrap()
        .unwrap();
}
