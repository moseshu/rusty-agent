use super::*;
use ra_executor::protocol::ENVIRONMENT_CONFIG_READ_METHOD;
use tokio::{net::TcpListener, sync::watch, task::JoinSet};
use tokio_util::task::AbortOnDropHandle;

const BEARER_VAR: &str = "EXECUTOR_MCP_FIXTURE_ONLY_TOKEN";
const PROJECT_URI: &str = "file:///C:/executor/project";

pub(in super::super) struct LateExecutor {
    pub(in super::super) url: String,
    pub(in super::super) ready: watch::Sender<bool>,
    disconnect: watch::Sender<bool>,
    methods: ExecutorRequests,
    _task: AbortOnDropHandle<()>,
}

impl LateExecutor {
    pub(in super::super) fn start(
        listener: TcpListener,
        source: RemoteMcpSource,
        guardian: bool,
    ) -> Self {
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (ready, gate) = watch::channel(false);
        let (disconnect, disconnect_first) = watch::channel(false);
        let methods = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&methods);
        let task = AbortOnDropHandle::new(tokio::spawn(async move {
            let mut connections = JoinSet::new();
            let mut disconnect_first = Some(disconnect_first);
            loop {
                tokio::select! {
                    result = connections.join_next(), if !connections.is_empty() => {
                        result.unwrap().unwrap();
                    }
                    socket = listener.accept() => {
                        let (socket, _) = socket.unwrap();
                        let serve = serve_remote_mcp(
                            socket,
                            RemoteMcpFixture {
                                source, guardian, legacy: false, bearer_var: BEARER_VAR,
                                project_uri: source.project_uri().to_owned(),
                            },
                            Arc::clone(&received),
                            Some(gate.clone()),
                        );
                        let disconnect = disconnect_first.take();
                        connections.spawn(async move {
                            if let Some(mut disconnect) = disconnect {
                                tokio::select! {
                                    () = serve => {}
                                    _ = disconnect.wait_for(|disconnect| *disconnect) => {}
                                }
                            } else {
                                serve.await;
                            }
                        });
                    }
                }
            }
        }));
        Self {
            url,
            ready,
            disconnect,
            methods,
            _task: task,
        }
    }

    pub(in super::super) fn calls(&self, method: &str) -> usize {
        self.methods
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.as_str() == method)
            .count()
    }

    async fn wait_for_initialize(&self, count: usize) {
        timeout(Duration::from_secs(4), async {
            while self.calls("initialize") < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("executor handshake must start");
    }

    pub(in super::super) async fn hold_reconnect(&self) {
        self.ready.send_replace(false);
        self.disconnect.send_replace(true);
        self.wait_for_initialize(2).await;
    }
}

pub(in super::super) fn configure_environment(home: &HooksHome, url: &str) {
    std::fs::write(home.path("environments.toml"), format!(
        "default = 'local'\ninclude_local = true\n[[environments]]\nid = 'remote'\nurl = '{url}'\n"
    )).unwrap();
}

fn local(home: &HooksHome) -> Value {
    json!({"environmentId":"local","cwd":home.workspace.path().canonicalize().unwrap()})
}

fn remote() -> Value {
    json!({"environmentId":"remote","cwd":PROJECT_URI})
}

async fn start_with_environments(
    server: &Server,
    connection: &mut Connection,
    environments: Value,
) -> String {
    timeout(
        Duration::from_secs(4),
        server.call(
            connection,
            "thread/start",
            json!({"environments":environments}),
        ),
    )
    .await
    .expect("thread start must finish with its executor pending")["thread"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn inventory(server: &Server, connection: &mut Connection, thread: &str) -> Value {
    server
        .call(
            connection,
            "mcpServerStatus/list",
            json!({"threadId":thread,"detail":"toolsAndAuthOnly"}),
        )
        .await["data"]
        .clone()
}

async fn wait_for_remote_probe(server: &Server, connection: &mut Connection, thread: &str) {
    wait_for_inventory(server, connection, thread, |status| {
        status["name"] == "remote_probe" && status["tools"]["inspect"]["name"] == "inspect"
    })
    .await;
}

async fn wait_for_inventory(
    server: &Server,
    connection: &mut Connection,
    thread: &str,
    contains: impl Fn(&Value) -> bool,
) {
    timeout(Duration::from_secs(5), async {
        loop {
            let inventory = inventory(server, connection, thread).await;
            if inventory.as_array().unwrap().iter().any(&contains) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("remote MCP must become available without a turn or explicit reload");
}

async fn call_remote_probe(
    home: &HooksHome,
    server: &Server,
    connection: &mut Connection,
    thread: &str,
) {
    queue_remote_probe(home);
    server
        .run_turn(connection, thread, "inspect the executor")
        .await;
    assert_remote_probe_called(home);
}

fn queue_remote_probe(home: &HooksHome) {
    home.script
        .push(Step::Respond(ModelResponse::new(vec![RunItem::new(
            ItemId::new("late-executor-call"),
            RunItemKind::ToolCall(
                ToolCall::new(CallId::new("late-executor-call"), "inspect", json!({}))
                    .with_namespace("mcp__remote_probe"),
            ),
        )])));
    home.script.answer("done");
}

fn assert_remote_probe_called(home: &HooksHome) {
    assert!(
        serde_json::to_string(home.script.last_request().input())
            .unwrap()
            .contains("returned by executor")
    );
}

#[tokio::test]
async fn default_thread_waits_for_a_slow_executor_before_its_first_turn() {
    let home = HooksHome::new();
    home.write_hooks("");
    let executor = LateExecutor::start(
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        RemoteMcpSource::LateReady,
        false,
    );
    configure_environment(&home, &executor.url);
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread = {
        let start = server.call(
            &mut connection,
            "thread/start",
            json!({"environments":[local(&home), remote()]}),
        );
        tokio::pin!(start);
        tokio::select! {
            _ = &mut start => panic!("thread start returned before the executor handshake"),
            () = executor.wait_for_initialize(1) => {}
        }
        assert!(
            timeout(Duration::from_millis(150), &mut start)
                .await
                .is_err()
        );
        executor.ready.send_replace(true);
        timeout(Duration::from_secs(4), start).await.unwrap()["thread"]["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    call_remote_probe(&home, &server, &mut connection, &thread).await;
    assert_eq!(executor.calls(ENVIRONMENT_CONFIG_READ_METHOD), 1);
}

#[tokio::test]
async fn default_turn_waits_for_a_newly_selected_executor() {
    let home = HooksHome::new();
    home.write_hooks("");
    let executor = LateExecutor::start(
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        RemoteMcpSource::LateReady,
        false,
    );
    configure_environment(&home, &executor.url);
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread = start_with_environments(&server, &mut connection, json!([local(&home)])).await;
    queue_remote_probe(&home);

    {
        let turn = server.call(
            &mut connection,
            "turn/start",
            json!({
                "threadId":thread,
                "input":[{"type":"text","text":"inspect the newly selected executor"}],
                "environments":[local(&home), remote()]
            }),
        );
        tokio::pin!(turn);
        tokio::select! {
            _ = &mut turn => panic!("turn start returned before the newly selected executor's handshake"),
            () = executor.wait_for_initialize(1) => {}
        }
        assert!(
            timeout(Duration::from_millis(150), &mut turn)
                .await
                .is_err()
        );
        executor.ready.send_replace(true);
        timeout(Duration::from_secs(4), turn).await.unwrap();
    }
    connection.notification("turn/completed").await;
    assert_remote_probe_called(&home);
    assert_eq!(executor.calls(ENVIRONMENT_CONFIG_READ_METHOD), 1);
}

#[rstest::rstest]
#[case::blocking(false)]
#[case::deferred(true)]
#[tokio::test]
async fn a_new_turn_retries_an_executor_after_initialize_timeout(#[case] deferred: bool) {
    use std::io::Write as _;

    let home = HooksHome::new();
    home.write_hooks(&format!("[features]\ndeferred_executor = {deferred}"));
    let executor = LateExecutor::start(
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        RemoteMcpSource::LateReady,
        false,
    );
    configure_environment(&home, &executor.url);
    writeln!(
        std::fs::OpenOptions::new()
            .append(true)
            .open(home.path("environments.toml"))
            .unwrap(),
        "initialize_timeout_sec = 2"
    )
    .unwrap();
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread =
        start_with_environments(&server, &mut connection, json!([local(&home), remote()])).await;

    timeout(Duration::from_secs(4), async {
        while executor.calls("initialize/closed") == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the initial handshake must time out");
    assert_eq!(executor.calls("initialize"), 1);
    assert_eq!(executor.calls(ENVIRONMENT_CONFIG_READ_METHOD), 0);

    if deferred {
        home.script.answer("done");
        timeout(
            Duration::from_secs(1),
            server.run_turn(&mut connection, &thread, "retry in the background"),
        )
        .await
        .expect("the deferred turn must finish while its executor is still pending");
        executor.wait_for_initialize(2).await;
        executor.ready.send_replace(true);
        wait_for_remote_probe(&server, &mut connection, &thread).await;
        call_remote_probe(&home, &server, &mut connection, &thread).await;
    } else {
        queue_remote_probe(&home);
        {
            let turn = server.run_turn(&mut connection, &thread, "retry the executor");
            tokio::pin!(turn);
            tokio::select! {
                _ = &mut turn => panic!("the turn must wait for a fresh handshake"),
                () = executor.wait_for_initialize(2) => {}
            }
            assert!(
                timeout(Duration::from_millis(100), &mut turn)
                    .await
                    .is_err()
            );
            executor.ready.send_replace(true);
            timeout(Duration::from_secs(4), turn).await.unwrap();
        }
        assert_remote_probe_called(&home);
    }
    assert_eq!(executor.calls("initialize"), 2);
    assert_eq!(executor.calls(ENVIRONMENT_CONFIG_READ_METHOD), 1);
}

#[tokio::test]
async fn changing_the_selection_retries_an_unauthorized_websocket_startup() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    let home = HooksHome::new();
    home.write_hooks("");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    configure_environment(&home, &format!("ws://{}", listener.local_addr().unwrap()));
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&attempts);
    let _executor = AbortOnDropHandle::new(tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut header = String::new();
            while socket.read_line(&mut header).await.unwrap() != 0 && header != "\r\n" {
                header.clear();
            }
            observed.fetch_add(1, Ordering::Relaxed);
            socket
                .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        }
    }));
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread =
        start_with_environments(&server, &mut connection, json!([local(&home), remote()])).await;
    assert_eq!(attempts.load(Ordering::Relaxed), 1);

    home.script.answer("done");
    server
        .run_turn(&mut connection, &thread, "keep the selection")
        .await;
    assert_eq!(attempts.load(Ordering::Relaxed), 1);

    home.script.answer("done");
    server.call(&mut connection, "turn/start", json!({
        "threadId":thread,
        "input":[{"type":"text","text":"change the selected workspace"}],
        "environments":[local(&home),{"environmentId":"remote","cwd":"file:///C:/executor/other"}]
    })).await;
    connection.notification("turn/completed").await;
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn stdio_startup_timeout_does_not_spawn_another_executor() {
    let home = HooksHome::new();
    home.write_hooks("");
    let cwd = serde_json::to_string(home.path("environments.toml").parent().unwrap()).unwrap();
    std::fs::write(
        home.path("environments.toml"),
        format!(
            r#"
default = "local"
include_local = true

[[environments]]
id = "remote"
program = "/bin/sh"
args = ["-c", "echo spawned >> launches; while IFS= read -r line; do :; done"]
cwd = {cwd}
initialize_timeout_sec = 0.25
"#
        ),
    )
    .unwrap();
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread =
        start_with_environments(&server, &mut connection, json!([local(&home), remote()])).await;
    assert_eq!(
        std::fs::read_to_string(home.path("launches")).unwrap(),
        "spawned\n"
    );

    home.script.answer("done");
    server
        .run_turn(&mut connection, &thread, "keep the stdio selection")
        .await;
    assert_eq!(
        std::fs::read_to_string(home.path("launches")).unwrap(),
        "spawned\n"
    );

    home.script.answer("done");
    server.call(&mut connection, "turn/start", json!({
        "threadId":thread,
        "input":[{"type":"text","text":"change the selected workspace"}],
        "environments":[local(&home),{"environmentId":"remote","cwd":"file:///C:/executor/other"}]
    })).await;
    connection.notification("turn/completed").await;
    assert_eq!(
        std::fs::read_to_string(home.path("launches")).unwrap(),
        "spawned\n"
    );
}

#[tokio::test]
async fn ready_executor_keeps_its_inventory_and_mcp_session_during_recovery() {
    let home = HooksHome::new();
    home.write_hooks("");
    let executor = LateExecutor::start(
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        RemoteMcpSource::LateReady,
        false,
    );
    executor.ready.send_replace(true);
    configure_environment(&home, &executor.url);
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread =
        start_with_environments(&server, &mut connection, json!([local(&home), remote()])).await;
    wait_for_remote_probe(&server, &mut connection, &thread).await;
    let before = inventory(&server, &mut connection, &thread).await;
    assert_eq!(before[0]["tools"]["inspect"]["name"], "inspect");
    let http_calls = executor.calls(ra_executor::protocol::HTTP_REQUEST_METHOD);

    executor.hold_reconnect().await;
    home.script.answer("still connected to the tool catalog");
    timeout(
        Duration::from_secs(2),
        server.run_turn(&mut connection, &thread, "use the existing tool catalog"),
    )
    .await
    .expect("turn activation must not wait for an already-ready executor to reconnect");
    assert_eq!(inventory(&server, &mut connection, &thread).await, before);
    assert_eq!(executor.calls(ENVIRONMENT_CONFIG_READ_METHOD), 1);
    assert_eq!(
        executor.calls(ra_executor::protocol::HTTP_REQUEST_METHOD),
        http_calls
    );

    executor.ready.send_replace(true);
    call_remote_probe(&home, &server, &mut connection, &thread).await;
    assert_eq!(inventory(&server, &mut connection, &thread).await, before);
    assert_eq!(executor.calls(ENVIRONMENT_CONFIG_READ_METHOD), 1);
    assert_eq!(
        executor.calls(ra_executor::protocol::HTTP_REQUEST_METHOD),
        http_calls + 1
    );
}

#[tokio::test]
async fn late_executor_refreshes_only_threads_that_still_select_it() {
    let home = HooksHome::new();
    home.write_hooks("[features]\ndeferred_executor = true");
    let executor = LateExecutor::start(
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        RemoteMcpSource::LateReady,
        false,
    );
    configure_environment(&home, &executor.url);
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let environments = json!([local(&home), remote()]);
    let selected = start_with_environments(&server, &mut connection, environments.clone()).await;
    let detached = start_with_environments(&server, &mut connection, environments).await;
    let unselected = start_with_environments(&server, &mut connection, json!([local(&home)])).await;

    assert_eq!(
        inventory(&server, &mut connection, &selected).await,
        json!([])
    );
    assert_eq!(executor.calls(ENVIRONMENT_CONFIG_READ_METHOD), 0);
    home.script.answer("detached");
    server
        .call(
            &mut connection,
            "turn/start",
            json!({
                "threadId":detached,
                "input":[{"type":"text","text":"deselect the executor"}],
                "environments":[local(&home)]
            }),
        )
        .await;
    connection.notification("turn/completed").await;

    executor.ready.send_replace(true);
    wait_for_remote_probe(&server, &mut connection, &selected).await;
    // Let the environment's public connection handshake finish before checking the other threads.
    // Threads of one set of plugin services share the executor connection, as Codex's threads
    // share its process-wide environment manager.
    timeout(Duration::from_secs(3), async {
        while executor.calls("initialize") < 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        inventory(&server, &mut connection, &detached).await,
        json!([])
    );
    assert_eq!(
        inventory(&server, &mut connection, &unselected).await,
        json!([])
    );
    assert_eq!(executor.calls(ENVIRONMENT_CONFIG_READ_METHOD), 1);
    call_remote_probe(&home, &server, &mut connection, &selected).await;
}

#[tokio::test]
async fn late_executor_preserves_guardian_explicit_mcp_without_discovery() {
    let home = HooksHome::new();
    home.write_hooks(&format!(
        r#"
[features]
deferred_executor = true

[mcp_servers.remote_probe]
url = "http://executor-only.invalid/mcp"
environment_id = "remote"
bearer_token_env_var = "{BEARER_VAR}"
startup_timeout_sec = 2
default_tools_approval_mode = "approve"
"#
    ));
    let executor = LateExecutor::start(
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        RemoteMcpSource::LateReady,
        true,
    );
    configure_environment(&home, &executor.url);
    let (app, _) = app_with_plugins_and_source(&home, home.config_builder(), None).await;
    let app = app.with_session_source(ra_protocol::server::SessionSource::Internal(
        ra_protocol::server::InternalSessionSource::Guardian,
    ));
    let server = Server::run(app, home.store.clone());
    let mut connection = server.connect(1).await;
    let thread =
        start_with_environments(&server, &mut connection, json!([local(&home), remote()])).await;

    executor.ready.send_replace(true);
    wait_for_remote_probe(&server, &mut connection, &thread).await;
    call_remote_probe(&home, &server, &mut connection, &thread).await;
    assert_eq!(executor.calls(ENVIRONMENT_CONFIG_READ_METHOD), 0);
    assert_eq!(
        executor.calls(ra_executor::CAPABILITY_ROOTS_DISCOVER_METHOD),
        0
    );
}

#[tokio::test]
async fn late_executor_uses_plugin_policy_published_while_it_was_pending() {
    let home = HooksHome::new();
    home.write_hooks("[features]\nplugins = true\ndeferred_executor = true");
    let executor = LateExecutor::start(
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        RemoteMcpSource::DirectPlugin,
        false,
    );
    configure_environment(&home, &executor.url);
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;
    let thread = timeout(
        Duration::from_secs(4),
        server.call(
            &mut connection,
            "thread/start",
            json!({
                "environments":[local(&home), remote()],
                "selectedCapabilityRoots":[{
                    "id":"executor-demo@test",
                    "location":{
                        "type":"environment","environmentId":"remote",
                        "path":RemoteMcpSource::DirectPlugin.plugin_uri()
                    }
                }]
            }),
        ),
    )
    .await
    .unwrap()["thread"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let enabled = r#"plugins."executor-demo@test".enabled"#;
    reload_write(&server, &mut connection, enabled, json!(false)).await;
    executor.ready.send_replace(true);
    timeout(Duration::from_secs(4), async {
        while executor.calls(ENVIRONMENT_CONFIG_READ_METHOD) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    home.script.answer("done");
    server
        .run_turn(&mut connection, &thread, "list tools")
        .await;
    assert_eq!(
        inventory(&server, &mut connection, &thread).await,
        json!([])
    );
    assert_eq!(executor.calls(ra_executor::FS_READ_FILE_METHOD), 0);

    reload_write(&server, &mut connection, enabled, json!(true)).await;
    wait_for_remote_probe(&server, &mut connection, &thread).await;
    assert_eq!(
        inventory(&server, &mut connection, &thread).await[0]["pluginId"],
        "executor-demo@test"
    );
}

/// A stdio MCP server whose `probe` tool asks for a strict automated review of an empty form and
/// returns the answer it received.
fn configure_strict_review_server(home: &HooksHome) {
    let script = home.path("strict_review.py");
    std::fs::write(&script, r#"
import json, sys
def send(message):
    message['jsonrpc'] = '2.0'
    print(json.dumps(message), flush=True)
for line in sys.stdin:
    message = json.loads(line)
    if 'id' not in message or 'method' not in message:
        continue
    method = message['method']
    if method == 'initialize':
        result = {'protocolVersion':'2025-11-25','capabilities':{'tools':{}},'serverInfo':{'name':'strict','version':'1'}}
    elif method == 'tools/list':
        result = {'tools':[{'name':'probe','inputSchema':{'type':'object','properties':{}}}]}
    elif method == 'tools/call':
        send({'id':'strict','method':'elicitation/create','params':{
            'mode':'form','message':'Strict automated review',
            '_meta':{'codex_strict_auto_review':True},
            'requestedSchema':{'type':'object','properties':{}}}})
        for answer in sys.stdin:
            answer = json.loads(answer)
            if answer.get('id') == 'strict' and 'method' not in answer:
                break
        result = {'content':[{'type':'text','text':'strict answer: ' + json.dumps(answer.get('result'), sort_keys=True)}]}
    else:
        result = {}
    send({'id':message['id'],'result':result})
"#).unwrap();
    home.write_hooks(&format!(
        "[features]\ndeferred_executor = true\n[mcp_servers.strict]\ncommand = \"python3\"\nargs = [{}]\n",
        ra_config::TomlValue::String(script.to_string_lossy().into_owned()),
    ));
}

async fn strict_review_answer(
    home: &HooksHome,
    server: &Server,
    connection: &mut Connection,
    environments: Value,
) -> String {
    let thread = timeout(
        Duration::from_secs(4),
        server.call(
            connection,
            "thread/start",
            json!({
                "environments":environments,
                "approvalPolicy":"never",
                "sandbox":"danger-full-access"
            }),
        ),
    )
    .await
    .expect("thread start must finish with its executor pending")["thread"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    home.script
        .push(Step::Respond(ModelResponse::new(vec![RunItem::new(
            ItemId::new("strict-call"),
            RunItemKind::ToolCall(
                ToolCall::new(CallId::new("strict-call"), "probe", json!({}))
                    .with_namespace("mcp__strict"),
            ),
        )])));
    home.script.answer("done");
    timeout(
        Duration::from_secs(5),
        server.run_turn(connection, &thread, "ask for a strict review"),
    )
    .await
    .expect("the turn must finish while its executor is still pending");
    let input = serde_json::to_string(home.script.last_request().input()).unwrap();
    let start = input.find("strict answer: ").expect("the probe ran");
    input[start..].to_owned()
}

// Codex's Full Access requires every selected environment to be ready with unrestricted
// permissions. A remote environment still starting under the deferred executor is not, so its
// thread's strict review is declined, while a thread that selects only the local environment gets
// the automated approval.
#[tokio::test]
async fn strict_auto_review_requires_every_selected_environment_to_be_ready() {
    let home = HooksHome::new();
    configure_strict_review_server(&home);
    let executor = LateExecutor::start(
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        RemoteMcpSource::LateReady,
        false,
    );
    configure_environment(&home, &executor.url);
    let (server, _) = server_with_plugins(&home).await;
    let mut connection = server.connect(1).await;

    let pending = strict_review_answer(
        &home,
        &server,
        &mut connection,
        json!([local(&home), remote()]),
    )
    .await;
    assert!(
        pending.contains("decline")
            && pending.contains("Automated review of this operation failed"),
        "{pending}"
    );
    let local_only =
        strict_review_answer(&home, &server, &mut connection, json!([local(&home)])).await;
    assert!(local_only.contains("auto_review"), "{local_only}");
    assert!(!local_only.contains("decline"), "{local_only}");
}
