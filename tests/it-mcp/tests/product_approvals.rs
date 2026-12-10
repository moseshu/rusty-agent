// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Product MCP approval through a real app-server thread and a counted stdio server.

use async_trait::async_trait;
use ra_coding::{
    CodingHost,
    config::ConfigBuilder,
    mcp::CodingMcpRuntime,
    plugins::{ConsumerBinding, PluginConfigManager, PluginServices},
    skills::HostSkillsService,
    thread_factory::CodingThreadFactory,
    thread_settings::CodingThreadSettingsAdapter,
};
use ra_config::{
    AskForApproval, ConfigLoadOptions, LoaderOverrides, NoopThreadConfigLoader, SandboxPolicy,
};
use ra_core::{
    agent::{AgentId, AgentSpec},
    context::RunContext,
    error::{Error, Result},
    item::{
        CallId, ItemId, Message, ModelInputItem, ModelResponse, OutputPhase, RunItem, RunItemKind,
        ToolCall,
    },
    model::{
        ApiProtocol, Model, ModelRequest, ModelResolver, ModelSelector, ModelSettings, ProviderKey,
        ResolvedModel,
    },
    session::SessionId,
    state::RunId,
    tool::{ToolApprovalRequest, ToolContext, ToolOutput, ToolResolver},
};
use ra_http::{HttpClientFactory, OutboundProxyPolicy};
use ra_mcp::tool::McpDiscoveryOptions;
use ra_paths::AbsolutePathBuf;
use ra_protocol::{
    frame::{JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, RequestId},
    server::{
        AppServer, ThreadSettingsAdapter, protocol::ThreadPolicyOverrides, test_api::ThreadLoader,
    },
    transport::{
        ConnectionId, ConnectionOrigin, QueuedOutgoingMessage, TransportEvent,
        test_api::connection_opened,
    },
};
use ra_runtime::{agent::AgentBinding, thread::AgentThread};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;

const FIXTURE: &str = env!("CARGO_BIN_EXE_mcp_fixture");
const PATIENCE: Duration = Duration::from_secs(10);

struct Script {
    responses: Mutex<VecDeque<ModelResponse>>,
    inputs: Mutex<Vec<Vec<ModelInputItem>>>,
    tools: Mutex<Vec<Vec<String>>>,
}
impl Script {
    fn new(responses: VecDeque<ModelResponse>) -> Self {
        Self {
            responses: Mutex::new(responses),
            inputs: Mutex::new(Vec::new()),
            tools: Mutex::new(Vec::new()),
        }
    }
    fn last_output(&self, call_id: &str) -> Option<String> {
        self.inputs.lock().unwrap().last()?.iter().find_map(|item| {
            let ModelInputItem::ToolCallOutput(output) = item else {
                return None;
            };
            if output.call_id().as_str() != call_id {
                return None;
            }
            Some(
                ToolOutput::from_stored(output.output())
                    .ok()
                    .flatten()
                    .and_then(|output| output.as_text().map(str::to_owned))
                    .unwrap_or_else(|| match output.output() {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    }),
            )
        })
    }
}
#[async_trait]
impl Model for Script {
    async fn get_response(&self, request: ModelRequest) -> Result<ModelResponse> {
        self.inputs.lock().unwrap().push(request.input().to_vec());
        self.tools.lock().unwrap().push(
            request
                .tools()
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect(),
        );
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| Error::caller("script exhausted"))
    }
}
struct Models(Arc<Script>);
impl ModelResolver for Models {
    fn resolve_model(&self, _: Option<&str>) -> Result<ResolvedModel> {
        Ok(ResolvedModel::new(
            ModelSelector::new(
                ProviderKey::new("test"),
                Some("test".into()),
                ApiProtocol::OpenAiResponses,
            ),
            self.0.clone(),
            ModelSettings::new(),
            ModelSettings::new(),
        ))
    }
}

/// How the harness's client and product configuration are set up.
#[derive(Default)]
struct Client {
    /// The `initialize` capabilities; by default only the experimental API.
    capabilities: Option<Value>,
    /// Whether `thread/start` asks for an ephemeral thread.
    ephemeral: bool,
    /// Extra `[features]` lines of the user config.
    features: &'static str,
    /// Managed `requirements.toml`, if any.
    requirements: Option<&'static str>,
}

struct Harness {
    thread_id: String,
    script: Arc<Script>,
    home: tempfile::TempDir,
    runtime: Arc<CodingMcpRuntime>,
    events: mpsc::Sender<TransportEvent>,
    messages: mpsc::Receiver<QueuedOutgoingMessage>,
    _binding: Option<ConsumerBinding>,
    _services: Arc<PluginServices>,
    task: tokio::task::JoinHandle<()>,
}
impl Harness {
    async fn start(
        mode: &str,
        elicitation: bool,
        approval: AskForApproval,
        sandbox: SandboxPolicy,
        calls: usize,
    ) -> Self {
        Self::start_with_config(
            mode,
            elicitation,
            approval,
            sandbox,
            calls,
            "--policy-fixture",
            "",
        )
        .await
    }

    async fn start_with_config(
        mode: &str,
        elicitation: bool,
        approval: AskForApproval,
        sandbox: SandboxPolicy,
        calls: usize,
        fixture_arg: &str,
        mcp_config: &str,
    ) -> Self {
        Self::start_with_client(
            mode,
            elicitation,
            approval,
            sandbox,
            calls,
            fixture_arg,
            mcp_config,
            Client {
                ephemeral: true,
                ..Client::default()
            },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_with_client(
        mode: &str,
        elicitation: bool,
        approval: AskForApproval,
        sandbox: SandboxPolicy,
        calls: usize,
        fixture_arg: &str,
        mcp_config: &str,
        client: Client,
    ) -> Self {
        let Client {
            capabilities,
            ephemeral,
            features,
            requirements,
        } = client;
        let home = tempfile::tempdir().unwrap();
        let absolute = AbsolutePathBuf::from_absolute_path(home.path()).unwrap();
        // Managed requirements are read from `requirements.toml` beside the managed config.
        let overrides = || match requirements {
            Some(_) => LoaderOverrides::with_managed_config_path_for_tests(
                home.path().join("managed_config.toml"),
            ),
            None => LoaderOverrides::without_managed_config_for_tests(),
        };
        if let Some(requirements) = requirements {
            std::fs::write(home.path().join("requirements.toml"), requirements).unwrap();
        }
        std::fs::write(home.path().join("config.toml"), format!(
            "[features]\n{features}tool_call_mcp_elicitation = {elicitation}\nnon_prefixed_mcp_tool_names = true\n[skills.bundled]\nenabled = false\n[mcp_servers.docs]\ncommand = {}\nargs = [\"{fixture_arg}\"]\ndefault_tools_approval_mode = \"{mode}\"\n{mcp_config}",
            toml::Value::String(FIXTURE.into())
        )).unwrap();
        let services = PluginServices::new(
            PluginConfigManager::new(
                ra_executor::LOCAL_FS.clone(),
                absolute.clone(),
                absolute.clone(),
                ConfigLoadOptions::from(overrides()),
                Arc::new(NoopThreadConfigLoader),
                HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
            ),
            Arc::new(HostSkillsService::new(absolute.clone(), false)),
        );
        let runtime = CodingMcpRuntime::new(vec![], McpDiscoveryOptions::new()).unwrap();
        let thread_owned = fixture_arg.starts_with("--elicitation=");
        let binding = if thread_owned {
            None
        } else {
            let binding = services.bind_mcp_runtime(&runtime, absolute);
            assert_eq!(
                binding
                    .wait_for(services.generation())
                    .await
                    .unwrap()
                    .error(),
                None
            );
            runtime.connect_all().await.unwrap();
            Some(binding)
        };
        let host = CodingHost::open(home.path())
            .unwrap()
            .with_mcp_runtime(runtime.clone());
        let agent = AgentSpec::builder()
            .id(AgentId::new("coding"))
            .name("coding")
            .tool_resolver(host.mcp_runtime().unwrap().clone())
            .build()
            .unwrap();
        let mut responses = VecDeque::new();
        for index in 0..calls {
            responses.push_back(ModelResponse::new(vec![RunItem::new(
                ItemId::new(format!("item-{index}")),
                RunItemKind::ToolCall(ToolCall::new(
                    CallId::new(format!("call-{index}")),
                    "record",
                    json!({}),
                )),
            )]));
        }
        responses.push_back(ModelResponse::new(vec![RunItem::new(
            ItemId::new("final"),
            RunItemKind::Message(Message::assistant("complete", OutputPhase::Final)),
        )]));
        let script = Arc::new(Script::new(responses));
        // A thread-owned harness selects its sandbox by the matching `thread/start` mode.
        let sandbox_mode = match &sandbox {
            SandboxPolicy::DangerFullAccess => "danger-full-access",
            SandboxPolicy::ReadOnly { .. } => "read-only",
            _ => "workspace-write",
        };
        let adapter = CodingThreadSettingsAdapter::new(home.path(), sandbox).unwrap();
        // A thread with no subscriber unloads at once, so tests can resume it from the store.
        let server = AppServer::new(home.path())
            .unwrap()
            .with_thread_unload_delay(Duration::ZERO)
            .with_thread_store(Arc::new(ra_session::store::InMemoryThreadStore::new())
                as Arc<dyn ra_session::store::ThreadStore>);
        let full_access_form = fixture_arg == "--elicitation=full-access-form";
        let (server, thread) = if thread_owned {
            let product_host = CodingHost::open(home.path())
                .unwrap()
                .with_plugin_skills(services.clone());
            let factory = CodingThreadFactory::new(
                product_host,
                Arc::new(Models(script.clone())),
                adapter.clone(),
            )
            .with_product_config(
                ConfigBuilder::default()
                    .codex_home(home.path().to_path_buf())
                    .loader_overrides(overrides()),
            );
            (server.with_thread_factory(Arc::new(factory)), None)
        } else {
            let config = adapter
                .prepare(
                    &adapter.initialize(host.build_run_config()),
                    &ThreadPolicyOverrides::new().with_approval_policy(approval),
                )
                .unwrap();
            let thread = AgentThread::builder(
                SessionId::new("mcp-approval"),
                AgentBinding::direct(agent),
                Arc::new(Models(script.clone())),
            )
            .with_config(config)
            .with_services(host.build_tool_services())
            .build();
            (server, Some(thread))
        };
        let loader = ThreadLoader::new(&server);
        let (events, incoming) = mpsc::channel(128);
        let task = tokio::spawn(server.run(incoming));
        let (writer, messages) = mpsc::channel(128);
        events
            .send(connection_opened(
                ConnectionId::new(1),
                ConnectionOrigin::WebSocket,
                writer,
                None,
            ))
            .await
            .unwrap();
        let mut harness = Self {
            thread_id: "mcp-approval".into(),
            script,
            home,
            runtime,
            events,
            messages,
            _binding: binding,
            _services: services,
            task,
        };
        let capabilities = capabilities.unwrap_or_else(|| {
            let mut capabilities = json!({"experimentalApi":true});
            if full_access_form {
                capabilities["extensions"] = json!({"openai/standard-form-input":{}});
            }
            capabilities
        });
        harness
            .send(JsonRpcRequest::new(1, "initialize").with_params(json!({
                "clientInfo":{"name":"test","version":"1"},
                "capabilities":capabilities
            })))
            .await;
        harness
            .until(|value| value["id"] == 1 && value.get("method").is_none())
            .await;
        harness.send(JsonRpcNotification::new("initialized")).await;
        if let Some(thread) = thread {
            loader
                .load_with_adapter(thread, &[ConnectionId::new(1)], Some(Arc::new(adapter)))
                .await;
        } else {
            harness.send(JsonRpcRequest::new(10, "thread/start").with_params(json!({
                "ephemeral":ephemeral,"threadSource":"user","approvalPolicy":approval,"sandbox":sandbox_mode
            }))).await;
            let started = harness
                .until(|value| value["id"] == 10 && value.get("method").is_none())
                .await;
            harness.thread_id = started["result"]["thread"]["id"]
                .as_str()
                .unwrap_or_else(|| panic!("{started}"))
                .into();
        }
        harness
    }
    async fn start_server_elicitation(scenario: &str, approval: AskForApproval) -> Self {
        Self::start_with_config(
            "approve",
            false,
            approval,
            SandboxPolicy::DangerFullAccess,
            1,
            &format!("--elicitation={scenario}"),
            if scenario == "legacy-form" {
                "tool_timeout_sec = 1\n"
            } else {
                ""
            },
        )
        .await
    }

    /// A thread whose client declares `capabilities` in `initialize`.
    async fn start_extension_elicitation(
        scenario: &str,
        approval: AskForApproval,
        capabilities: Value,
        ephemeral: bool,
    ) -> Self {
        Self::start_elicitation_client(
            scenario,
            approval,
            Client {
                capabilities: Some(capabilities),
                ephemeral,
                ..Client::default()
            },
        )
        .await
    }

    async fn start_elicitation_client(
        scenario: &str,
        approval: AskForApproval,
        client: Client,
    ) -> Self {
        Self::start_with_client(
            "approve",
            false,
            approval,
            SandboxPolicy::DangerFullAccess,
            1,
            &format!("--elicitation={scenario}"),
            "",
            client,
        )
        .await
    }

    /// The extensions the fixture server received in `initialize`.
    fn advertised_extensions(&self) -> Value {
        let advertised =
            std::fs::read_to_string(self.home.path().join("initialize-extensions")).unwrap();
        serde_json::from_str(&advertised).unwrap()
    }

    /// Opens and initializes another client connection to the same server.
    async fn connect(
        &self,
        connection: ConnectionId,
        capabilities: Value,
    ) -> mpsc::Receiver<QueuedOutgoingMessage> {
        let (writer, mut messages) = mpsc::channel(128);
        self.events
            .send(connection_opened(
                connection,
                ConnectionOrigin::WebSocket,
                writer,
                None,
            ))
            .await
            .unwrap();
        self.send_on(
            connection,
            JsonRpcRequest::new(1, "initialize").with_params(json!({
                "clientInfo":{"name":"other","version":"1"},"capabilities":capabilities
            })),
        )
        .await;
        loop {
            let queued = tokio::time::timeout(PATIENCE, messages.recv())
                .await
                .unwrap()
                .unwrap();
            let value = serde_json::to_value(queued.message()).unwrap();
            if value["id"] == 1 && value.get("method").is_none() {
                break;
            }
        }
        self.send_on(connection, JsonRpcNotification::new("initialized"))
            .await;
        messages
    }

    async fn send_on(&self, connection: ConnectionId, message: impl Into<JsonRpcMessage>) {
        self.events
            .send(TransportEvent::IncomingMessage {
                connection_id: connection,
                message: message.into(),
            })
            .await
            .unwrap();
    }

    async fn start_turn(&self) {
        self.send(JsonRpcRequest::new(2, "turn/start").with_params(json!({
            "threadId":self.thread_id,
            "input":[{"type":"text","text":"run","text_elements":[]}]
        })))
        .await;
    }

    async fn send(&self, message: impl Into<JsonRpcMessage>) {
        self.events
            .send(TransportEvent::IncomingMessage {
                connection_id: ConnectionId::new(1),
                message: message.into(),
            })
            .await
            .unwrap();
    }
    async fn next(&mut self) -> Value {
        let queued = tokio::time::timeout(PATIENCE, self.messages.recv())
            .await
            .unwrap()
            .unwrap();
        serde_json::to_value(queued.message()).unwrap()
    }
    async fn until(&mut self, predicate: impl Fn(&Value) -> bool) -> Value {
        loop {
            let value = self.next().await;
            if predicate(&value) {
                return value;
            }
        }
    }
    async fn run(&mut self, mut answer: impl FnMut(usize, &Value) -> Value) -> (usize, Value) {
        self.start_turn().await;
        let mut count = 0;
        let mut status = Value::Null;
        loop {
            let value = self.next().await;
            if value["method"] == "thread/status/changed" {
                status = value["params"]["status"].clone();
            }
            if value["method"] == "mcpServer/elicitation/request"
                || value["method"] == "item/tool/requestUserInput"
            {
                let expected = if value["method"] == "item/tool/requestUserInput" {
                    "waitingOnUserInput"
                } else {
                    "waitingOnApproval"
                };
                assert!(
                    status["activeFlags"]
                        .as_array()
                        .is_some_and(|flags| flags.iter().any(|flag| flag == expected)),
                    "{status}"
                );
                let result = answer(count, &value);
                count += 1;
                let id: RequestId = serde_json::from_value(value["id"].clone()).unwrap();
                self.send(JsonRpcResponse::new(id, result)).await;
            }
            if value["method"] == "turn/completed" {
                return (count, value["params"].clone());
            }
        }
    }
    async fn count(&self) -> usize {
        let agent = AgentSpec::builder()
            .id(AgentId::new("probe"))
            .name("probe")
            .build()
            .unwrap();
        let run = RunContext::new(RunId::new("probe"), &agent);
        let tools = self
            .runtime
            .get_tools(&run, &Default::default())
            .await
            .unwrap();
        let tool = tools
            .iter()
            .find(|tool| tool.schema().name() == "call_count")
            .unwrap();
        let id = CallId::new("probe");
        let arguments = json!({});
        let context = ToolContext::new(&run, tool.as_ref(), &id, &arguments);
        let result = tool.call(context).await;
        let output = match result {
            Ok(output) => output,
            Err(error) => {
                let approval = ToolApprovalRequest::of(&error).unwrap();
                tool.call(
                    ToolContext::new(&run, tool.as_ref(), &id, &arguments)
                        .with_resume_state(approval.state()),
                )
                .await
                .unwrap()
            }
        };
        output.as_text().unwrap().parse().unwrap()
    }
    async fn stop(self) {
        self.runtime.shutdown().await.unwrap();
        self.task.abort();
    }
}

fn allow(value: &Value, scope: Option<&str>) -> Value {
    if value["method"] == "mcpServer/elicitation/request" {
        let mut response = json!({"action":"accept", "content":null, "_meta":null});
        if let Some(scope) = scope {
            response["_meta"] = json!({"persist":scope});
        }
        response
    } else {
        let id = value["params"]["questions"][0]["id"].as_str().unwrap();
        json!({"answers":{id:{"answers":[if scope.is_some() { "Allow for this session" } else { "Allow" }]}}})
    }
}

#[tokio::test]
async fn both_client_request_paths_approve_and_remember_only_auto() {
    for elicitation in [false, true] {
        for mode in ["auto", "prompt", "writes"] {
            let mut harness = Harness::start(
                mode,
                elicitation,
                AskForApproval::OnRequest,
                SandboxPolicy::ReadOnly {
                    network_access: false,
                },
                2,
            )
            .await;
            let (asked, outcome) = harness
                .run(|_, request| {
                    assert_eq!(
                        request["method"],
                        if elicitation {
                            "mcpServer/elicitation/request"
                        } else {
                            "item/tool/requestUserInput"
                        }
                    );
                    if elicitation {
                        assert_eq!(request["params"]["mode"], "form");
                        assert_eq!(
                            request["params"]["requestedSchema"],
                            json!({"type":"object", "properties":{}})
                        );
                        assert_eq!(
                            request["params"]["_meta"]["persist"].is_null(),
                            mode != "auto"
                        );
                    } else {
                        assert_eq!(
                            request["params"]["questions"][0]["options"]
                                .as_array()
                                .unwrap()
                                .len(),
                            if mode == "auto" { 3 } else { 2 }
                        );
                    }
                    allow(request, Some("session"))
                })
                .await;
            assert_eq!(asked, if mode == "auto" { 1 } else { 2 });
            assert_eq!(outcome["turn"]["status"], "completed", "{outcome}");
            assert_eq!(harness.count().await, 2);
            harness.stop().await;
        }
    }
}

#[tokio::test]
async fn prompt_and_writes_downgrade_forged_persistent_decisions() {
    for mode in ["prompt", "writes"] {
        let mut harness = Harness::start(
            mode,
            true,
            AskForApproval::OnRequest,
            SandboxPolicy::DangerFullAccess,
            2,
        )
        .await;
        let original = std::fs::read_to_string(harness.home.path().join("config.toml")).unwrap();
        let (asked, _) = harness
            .run(|_, request| allow(request, Some("always")))
            .await;
        assert_eq!(asked, 2);
        assert_eq!(harness.count().await, 2);
        assert_eq!(
            std::fs::read_to_string(harness.home.path().join("config.toml")).unwrap(),
            original
        );
        harness.stop().await;
    }
}

#[tokio::test]
async fn rejected_and_cancelled_calls_never_execute() {
    for (elicitation, action) in [(true, "decline"), (true, "cancel"), (false, "cancel")] {
        let mut harness = Harness::start(
            "auto",
            elicitation,
            AskForApproval::OnRequest,
            SandboxPolicy::DangerFullAccess,
            1,
        )
        .await;
        let (asked, outcome) = harness
            .run(|_, request| {
                if elicitation {
                    json!({"action":action, "content":null, "_meta":null})
                } else {
                    let id = request["params"]["questions"][0]["id"].as_str().unwrap();
                    json!({"answers":{id:{"answers":["Cancel"]}}})
                }
            })
            .await;
        assert_eq!(asked, 1);
        assert_eq!(outcome["turn"]["status"], "completed");
        assert_eq!(
            harness.script.last_output("call-0").as_deref(),
            Some(if action == "cancel" {
                "user cancelled MCP tool call"
            } else {
                "user rejected MCP tool call"
            })
        );
        assert_eq!(harness.count().await, 0);
        harness.stop().await;
    }
}

#[tokio::test]
async fn never_auto_approves_only_full_write_profiles_or_approve_mode() {
    for (mode, sandbox, expected) in [
        ("auto", SandboxPolicy::DangerFullAccess, 1),
        ("prompt", SandboxPolicy::DangerFullAccess, 1),
        (
            "auto",
            SandboxPolicy::ExternalSandbox {
                network_access: ra_config::NetworkAccess::Restricted,
            },
            1,
        ),
        (
            "auto",
            SandboxPolicy::WorkspaceWrite {
                writable_roots: vec![
                    std::env::current_dir()
                        .unwrap()
                        .ancestors()
                        .last()
                        .unwrap()
                        .to_path_buf(),
                ],
                network_access: false,
                exclude_tmpdir_env_var: true,
                exclude_slash_tmp: true,
            },
            0,
        ),
        (
            "auto",
            SandboxPolicy::ReadOnly {
                network_access: false,
            },
            0,
        ),
        (
            "prompt",
            SandboxPolicy::ReadOnly {
                network_access: false,
            },
            0,
        ),
        (
            "approve",
            SandboxPolicy::ReadOnly {
                network_access: false,
            },
            1,
        ),
    ] {
        let mut harness = Harness::start(mode, false, AskForApproval::Never, sandbox, 1).await;
        let (asked, _) = harness
            .run(|_, _| panic!("never must not ask the client"))
            .await;
        assert_eq!(asked, 0);
        assert_eq!(harness.count().await, expected);
        harness.stop().await;
    }
}

#[tokio::test]
async fn auto_persistent_accept_updates_the_config_and_remembers_the_session() {
    let mut harness = Harness::start(
        "auto",
        true,
        AskForApproval::OnRequest,
        SandboxPolicy::ReadOnly {
            network_access: false,
        },
        2,
    )
    .await;
    let (asked, _) = harness
        .run(|_, request| allow(request, Some("always")))
        .await;
    assert_eq!(asked, 1);
    assert_eq!(harness.count().await, 2);
    let config: toml::Value = std::fs::read_to_string(harness.home.path().join("config.toml"))
        .unwrap()
        .parse::<toml::Table>()
        .unwrap()
        .into();
    assert_eq!(
        config["mcp_servers"]["docs"]["tools"]["record"]["approval_mode"].as_str(),
        Some("approve")
    );
    harness.stop().await;
}

#[test]
fn managed_root_write_uses_the_source_narrowing_rules() {
    use ra_coding::mcp::{
        McpPermissionPromptAutoApproveContext, mcp_permission_prompt_is_auto_approved,
    };
    use ra_filesystem::{
        models::{ManagedFileSystemPermissions, PermissionProfile},
        permissions::{
            FileSystemAccessMode, FileSystemPath, FileSystemSandboxEntry, FileSystemSpecialPath,
            NetworkSandboxPolicy,
        },
    };
    let context = McpPermissionPromptAutoApproveContext::default();
    let root = FileSystemSandboxEntry::new(
        FileSystemPath::Special {
            value: FileSystemSpecialPath::Root,
        },
        FileSystemAccessMode::Write,
    );
    let narrowed = FileSystemSandboxEntry::new(
        FileSystemPath::Special {
            value: FileSystemSpecialPath::project_roots(None),
        },
        FileSystemAccessMode::Read,
    );
    for (file_system, expected) in [
        (ManagedFileSystemPermissions::Unrestricted, true),
        (
            ManagedFileSystemPermissions::Restricted {
                entries: vec![root.clone()],
                glob_scan_max_depth: None,
            },
            true,
        ),
        (
            ManagedFileSystemPermissions::Restricted {
                entries: vec![root, narrowed],
                glob_scan_max_depth: None,
            },
            false,
        ),
    ] {
        for network in [
            NetworkSandboxPolicy::Enabled,
            NetworkSandboxPolicy::Restricted,
        ] {
            let profile = PermissionProfile::Managed {
                file_system: file_system.clone(),
                network,
            };
            assert_eq!(
                mcp_permission_prompt_is_auto_approved(AskForApproval::Never, &profile, context),
                expected
            );
            assert!(!mcp_permission_prompt_is_auto_approved(
                AskForApproval::OnRequest,
                &profile,
                context
            ));
            assert!(mcp_permission_prompt_is_auto_approved(
                AskForApproval::Never,
                &profile,
                McpPermissionPromptAutoApproveContext {
                    tool_approval_mode: Some(ra_config::AppToolApproval::Approve)
                }
            ));
        }
    }
}

#[tokio::test]
async fn sdk_always_approve_does_not_bypass_later_prompt_calls() {
    use ra_core::cancel::CancelScope;
    use ra_runtime::runner::{RunOutcome, RunRequest, Runner};
    for mode in ["prompt", "writes"] {
        let harness = Harness::start(
            mode,
            true,
            AskForApproval::OnRequest,
            SandboxPolicy::DangerFullAccess,
            0,
        )
        .await;
        let agent = AgentSpec::builder()
            .id(AgentId::new("sdk"))
            .name("sdk")
            .tool_resolver(harness.runtime.clone())
            .build()
            .unwrap();
        let mut responses = VecDeque::new();
        for index in 0..2 {
            responses.push_back(ModelResponse::new(vec![RunItem::new(
                ItemId::new(format!("sdk-{index}")),
                RunItemKind::ToolCall(ToolCall::new(
                    CallId::new(format!("sdk-{index}")),
                    "record",
                    json!({}),
                )),
            )]));
        }
        responses.push_back(ModelResponse::new(vec![RunItem::new(
            ItemId::new("final"),
            RunItemKind::Message(Message::assistant("complete", OutputPhase::Final)),
        )]));
        let models = Arc::new(Models(Arc::new(Script::new(responses))));
        let request = || {
            RunRequest::new(
                AgentBinding::direct(agent.clone()),
                models.clone(),
                RunId::new("sdk-run"),
                CancelScope::root(),
                vec![],
            )
        };
        let mut result = Runner::run(request()).await.unwrap();
        for count in 0..2 {
            let RunOutcome::Interrupted { items } = result.outcome() else {
                panic!("every product prompt needs its own approval");
            };
            assert_eq!(items.len(), 1);
            assert_eq!(harness.count().await, count);
            let mut state: ra_core::state::RunState =
                serde_json::from_value(serde_json::to_value(result.state()).unwrap()).unwrap();
            state.approve(&items[0], true).unwrap();
            result = Runner::run(request().with_state(state)).await.unwrap();
        }
        assert!(matches!(result.outcome(), RunOutcome::Completed { .. }));
        assert_eq!(harness.count().await, 2);
        harness.stop().await;
    }
}

#[tokio::test]
async fn fallback_rejects_non_root_calls_before_requesting_approval() {
    let harness = Harness::start(
        "auto",
        false,
        AskForApproval::OnRequest,
        SandboxPolicy::DangerFullAccess,
        0,
    )
    .await;
    let agent = AgentSpec::builder()
        .id(AgentId::new("child"))
        .name("child")
        .build()
        .unwrap();
    let run = RunContext::new(RunId::new("child"), &agent).with_parent_run_id(RunId::new("parent"));
    let tools = harness
        .runtime
        .get_tools(&run, &Default::default())
        .await
        .unwrap();
    let tool = tools
        .iter()
        .find(|tool| tool.schema().name() == "record")
        .unwrap();
    let id = CallId::new("child");
    let args = json!({});
    let error = tool
        .call(ToolContext::new(&run, tool.as_ref(), &id, &args))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("requires the root thread"));
    assert!(ToolApprovalRequest::of(&error).is_none());
    assert_eq!(harness.count().await, 0);
    harness.stop().await;
}

#[tokio::test]
async fn malformed_approval_responses_skip_without_execution() {
    for elicitation in [true, false] {
        let mut harness = Harness::start(
            "auto",
            elicitation,
            AskForApproval::OnRequest,
            SandboxPolicy::DangerFullAccess,
            1,
        )
        .await;
        let (asked, outcome) = harness.run(|_, _| json!({"unexpected":"response"})).await;
        assert_eq!(asked, 1);
        assert_eq!(outcome["turn"]["status"], "completed");
        assert_eq!(
            harness.script.last_output("call-0").as_deref(),
            Some(if elicitation {
                "user rejected MCP tool call"
            } else {
                "user cancelled MCP tool call"
            })
        );
        assert_eq!(harness.count().await, 0);
        harness.stop().await;
    }
}

#[tokio::test]
async fn interrupt_withdraws_mcp_approval_and_ignores_a_late_accept() {
    let mut harness = Harness::start(
        "auto",
        true,
        AskForApproval::OnRequest,
        SandboxPolicy::DangerFullAccess,
        1,
    )
    .await;
    harness.send(JsonRpcRequest::new(2, "turn/start").with_params(json!({"threadId":"mcp-approval", "input":[{"type":"text", "text":"run", "text_elements":[]}]}))).await;
    let request = harness
        .until(|value| value["method"] == "mcpServer/elicitation/request")
        .await;
    harness
        .send(
            JsonRpcRequest::new(3, "turn/interrupt").with_params(
                json!({"threadId":"mcp-approval", "turnId":request["params"]["turnId"]}),
            ),
        )
        .await;
    let outcome = harness
        .until(|value| value["method"] == "turn/completed")
        .await;
    assert_eq!(outcome["params"]["turn"]["status"], "interrupted");
    let id: RequestId = serde_json::from_value(request["id"].clone()).unwrap();
    harness
        .send(JsonRpcResponse::new(id, allow(&request, Some("always"))))
        .await;
    assert_eq!(harness.count().await, 0);
    let config = std::fs::read_to_string(harness.home.path().join("config.toml")).unwrap();
    assert!(!config.contains("approval_mode = \"approve\""));
    harness.stop().await;
}

#[tokio::test]
async fn client_errors_skip_calls_with_source_reasons() {
    for elicitation in [true, false] {
        let mut harness = Harness::start(
            "auto",
            elicitation,
            AskForApproval::OnRequest,
            SandboxPolicy::DangerFullAccess,
            1,
        )
        .await;
        harness.send(JsonRpcRequest::new(2, "turn/start").with_params(json!({"threadId":"mcp-approval", "input":[{"type":"text", "text":"run", "text_elements":[]}]}))).await;
        let request = harness
            .until(|value| {
                value["method"] == "mcpServer/elicitation/request"
                    || value["method"] == "item/tool/requestUserInput"
            })
            .await;
        let id: RequestId = serde_json::from_value(request["id"].clone()).unwrap();
        harness
            .send(ra_protocol::frame::JsonRpcError::new(
                id,
                ra_protocol::frame::JsonRpcErrorObject::invalid_request("client cannot answer"),
            ))
            .await;
        let outcome = harness
            .until(|value| value["method"] == "turn/completed")
            .await;
        assert_eq!(outcome["params"]["turn"]["status"], "completed");
        assert_eq!(
            harness.script.last_output("call-0").as_deref(),
            Some(if elicitation {
                "user rejected MCP tool call"
            } else {
                "user cancelled MCP tool call"
            })
        );
        assert_eq!(harness.count().await, 0);
        harness.stop().await;
    }
}

#[tokio::test]
async fn server_elicitation_round_trips_legacy_form_and_pauses_tool_deadline() {
    let mut harness =
        Harness::start_server_elicitation("legacy-form", AskForApproval::OnRequest).await;
    harness.start_turn().await;
    let turn = harness
        .until(|value| value["method"] == "turn/started")
        .await;
    let request = harness
        .until(|value| value["method"] == "mcpServer/elicitation/request")
        .await;
    assert_eq!(
        request["params"],
        json!({
            "threadId":harness.thread_id,"turnId":turn["params"]["turn"]["id"],
            "serverName":"docs","mode":"form","message":"Confirm the default values",
            "_meta":{"fixture":"request"},
            "requestedSchema":{"type":"object","properties":{
                "name":{"type":"string","default":"John Doe"},
                "confirmed":{"type":"boolean","default":true}
            },"required":["confirmed"]}
        })
    );
    tokio::time::sleep(Duration::from_millis(1250)).await;
    let answer =
        json!({"action":"accept","content":{"confirmed":true},"_meta":{"fixture":"response"}});
    let id: RequestId = serde_json::from_value(request["id"].clone()).unwrap();
    harness.send(JsonRpcResponse::new(id, answer.clone())).await;
    let resolved = harness
        .until(|value| value["method"] == "serverRequest/resolved")
        .await;
    assert_eq!(resolved["params"]["requestId"], request["id"]);
    harness
        .until(|value| value["method"] == "turn/completed")
        .await;
    assert_eq!(server_elicitation_output(&harness), answer);
    harness.stop().await;
}

#[tokio::test]
async fn server_elicitation_url_cancel_only_cancels_the_interaction() {
    let mut harness = Harness::start_server_elicitation("url", AskForApproval::OnRequest).await;
    let (asked, outcome) = harness
        .run(|_, request| {
            assert_eq!(request["params"]["mode"], "url");
            assert_eq!(request["params"]["url"], "https://example.invalid/form");
            assert_eq!(request["params"]["elicitationId"], "fixture-url");
            json!({"action":"cancel", "content":null, "_meta":null})
        })
        .await;
    assert_eq!(asked, 1);
    assert_eq!(outcome["turn"]["status"], "completed");
    assert_eq!(
        server_elicitation_output(&harness),
        json!({"action":"cancel"})
    );
    harness.stop().await;
}

#[tokio::test]
async fn server_elicitation_applies_never_and_full_access_confirmation() {
    for (scenario, expected) in [
        ("url", json!({"action":"decline"})),
        ("empty", json!({"action":"accept","content":{}})),
    ] {
        let mut harness = Harness::start_server_elicitation(scenario, AskForApproval::Never).await;
        let (asked, outcome) = harness.run(|_, _| panic!("unexpected prompt")).await;
        assert_eq!(asked, 0);
        assert_eq!(outcome["turn"]["status"], "completed");
        assert_eq!(server_elicitation_output(&harness), expected);
        harness.stop().await;
    }
}

#[tokio::test]
async fn server_elicitation_withdraws_the_pending_request_when_the_server_cancels() {
    let mut harness =
        Harness::start_server_elicitation("server-cancel", AskForApproval::OnRequest).await;
    harness.start_turn().await;
    let request = harness
        .until(|value| value["method"] == "mcpServer/elicitation/request")
        .await;
    let resolved = harness
        .until(|value| value["method"] == "serverRequest/resolved")
        .await;
    assert_eq!(resolved["params"]["requestId"], request["id"]);
    let id: RequestId = serde_json::from_value(request["id"].clone()).unwrap();
    harness
        .send(JsonRpcResponse::new(
            id,
            json!({"action":"accept","content":{"confirmed":true}}),
        ))
        .await;
    std::fs::write(harness.home.path().join("release-elicitation-tool"), "").unwrap();
    harness
        .until(|value| value["method"] == "turn/completed")
        .await;
    assert_eq!(
        harness.script.last_output("call-0").as_deref(),
        Some("withdrawn")
    );
    harness.stop().await;
}

fn server_elicitation_output(harness: &Harness) -> Value {
    let output = harness.script.last_output("call-0").unwrap();
    serde_json::from_str(&output).unwrap_or_else(|error| panic!("{error}: {output}"))
}

#[tokio::test]
async fn turn_interrupt_withdraws_a_server_elicitation() {
    let mut harness = Harness::start_server_elicitation("form", AskForApproval::OnRequest).await;
    harness.start_turn().await;
    let request = harness
        .until(|value| value["method"] == "mcpServer/elicitation/request")
        .await;
    harness
        .send(JsonRpcRequest::new(3, "turn/interrupt").with_params(json!({
            "threadId":harness.thread_id, "turnId":request["params"]["turnId"]
        })))
        .await;
    let mut resolved = false;
    let mut completed = false;
    while !resolved || !completed {
        let event = harness.next().await;
        match event["method"].as_str() {
            Some("serverRequest/resolved") => {
                assert_eq!(event["params"]["requestId"], request["id"]);
                resolved = true;
            }
            Some("turn/completed") => {
                assert_eq!(event["params"]["turn"]["status"], "interrupted");
                completed = true;
            }
            _ => {}
        }
    }
    harness.stop().await;
}

#[tokio::test]
async fn user_thread_with_standard_form_capability_can_prompt_in_full_access() {
    let mut harness =
        Harness::start_server_elicitation("full-access-form", AskForApproval::Never).await;
    let (asked, outcome) = harness
        .run(|_, request| {
            assert_eq!(request["params"]["mode"], "form");
            assert_eq!(
                request["params"]["requestedSchema"]["required"],
                json!(["confirmed"])
            );
            json!({"action":"accept","content":{"confirmed":true}})
        })
        .await;
    assert_eq!(asked, 1);
    assert_eq!(outcome["turn"]["status"], "completed");
    assert_eq!(
        server_elicitation_output(&harness),
        json!({"action":"accept","content":{"confirmed":true}})
    );
    harness.stop().await;
}

// Codex's Guardian reviews a strict request only for an active turn. Between turns a Full Access
// thread therefore gets the strict decline, not the automated approval it would get in a turn.
#[tokio::test]
async fn strict_auto_review_between_turns_is_declined_under_full_access() {
    let mut harness = Harness::start_server_elicitation("strict-idle", AskForApproval::Never).await;
    let (asked, outcome) = harness
        .run(|_, _| panic!("unexpected prompt during the tool call"))
        .await;
    assert_eq!(asked, 0);
    assert_eq!(outcome["turn"]["status"], "completed");

    std::fs::write(harness.home.path().join("request-idle-elicitation"), "").unwrap();
    let result = harness.home.path().join("idle-elicitation-answer");
    let written = tokio::time::timeout(PATIENCE, async {
        loop {
            if let Ok(contents) = tokio::fs::read_to_string(&result).await
                && let Ok(value) = serde_json::from_str::<Value>(&contents)
            {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        written,
        json!({"action":"decline","_meta":{"message":
            "Automated review of this operation failed. Do not proceed without asking the user for explicit approval."
        }})
    );
    harness.stop().await;
}

#[tokio::test]
async fn server_elicitation_routes_to_the_owning_thread_between_turns() {
    let mut harness = Harness::start_server_elicitation("idle", AskForApproval::OnRequest).await;
    let (asked, outcome) = harness
        .run(|_, _| panic!("unexpected prompt during the tool call"))
        .await;
    assert_eq!(asked, 0);
    assert_eq!(outcome["turn"]["status"], "completed");

    std::fs::write(harness.home.path().join("request-idle-elicitation"), "").unwrap();
    let request = harness
        .until(|message| message["method"] == "mcpServer/elicitation/request")
        .await;
    assert_eq!(request["params"]["threadId"], harness.thread_id);
    assert!(request["params"]["turnId"].is_null());
    assert_eq!(request["params"]["message"], "Input while idle");
    let id: RequestId = serde_json::from_value(request["id"].clone()).unwrap();
    let answer = json!({"action":"accept","content":{}});
    harness.send(JsonRpcResponse::new(id, answer.clone())).await;
    let result = harness.home.path().join("idle-elicitation-answer");
    let written = tokio::time::timeout(PATIENCE, async {
        loop {
            if let Ok(contents) = tokio::fs::read_to_string(&result).await
                && let Ok(value) = serde_json::from_str::<Value>(&contents)
            {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(written, answer);
    harness.stop().await;
}

#[tokio::test]
async fn legacy_stdio_elicitation_keeps_calls_concurrent_and_pauses_both_deadlines() {
    use ra_mcp::{
        client::{
            ElicitationResponse, McpClient, McpClientOptions, SendElicitation,
            stdio::McpStdioParams,
        },
        rmcp::model::ElicitationAction,
    };

    let prompted = Arc::new(tokio::sync::Notify::new());
    let answer = Arc::new(tokio::sync::Notify::new());
    let send: SendElicitation = {
        let prompted = Arc::clone(&prompted);
        let answer = Arc::clone(&answer);
        Arc::new(move |_| {
            let prompted = Arc::clone(&prompted);
            let answer = Arc::clone(&answer);
            Box::pin(async move {
                prompted.notify_one();
                answer.notified().await;
                ElicitationResponse::new(ElicitationAction::Accept)
            })
        })
    };
    let client = McpClient::connect_stdio(
        "parallel",
        McpStdioParams::new(FIXTURE).with_args(["--elicitation=parallel".into()]),
        McpClientOptions::default()
            .with_tool_timeout(Duration::from_secs(1))
            .with_elicitation(send),
    )
    .await
    .unwrap();
    let (first, second, ()) = tokio::join!(
        client.call_tool("record", None, None),
        client.call_tool("record", None, None),
        async {
            // The server only sends the prompt after both tools/call requests arrive.
            tokio::time::timeout(Duration::from_secs(1), prompted.notified())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(1250)).await;
            answer.notify_one();
        },
    );
    for result in [first, second] {
        let result = result.unwrap();
        assert_eq!(
            result.content[0].as_text().unwrap().text,
            r#"{"action":"accept"}"#
        );
    }
    client.cleanup().await.unwrap();
}

#[tokio::test]
async fn form_extensions_are_advertised_only_with_an_elicitation_handler() {
    use ra_mcp::{
        client::{ElicitationResponse, McpClient, McpClientOptions, stdio::McpStdioParams},
        rmcp::model::ElicitationAction,
    };

    let app_ui = json!({"mimeTypes":["text/html;profile=mcp-app"]});
    let form_and_verification = json!({
        "openai/form":{},
        "openai/elicitation":{"form":{},"userVerification":{}},
        "io.modelcontextprotocol/ui":app_ui,
    });
    // Only the `form` mode has a handler, so other modes are never advertised.
    let verification_only = json!({
        "openai/elicitation":{"userVerification":{}},"io.modelcontextprotocol/ui":app_ui,
    });
    for (extensions, handler, expected) in [
        (
            &form_and_verification,
            false,
            json!({"io.modelcontextprotocol/ui":app_ui}),
        ),
        (
            &form_and_verification,
            true,
            json!({
                "openai/form":{},"openai/elicitation":{"form":{}},"io.modelcontextprotocol/ui":app_ui,
            }),
        ),
        (
            &verification_only,
            true,
            json!({"io.modelcontextprotocol/ui":app_ui}),
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        let mut options = McpClientOptions::default().with_extensions(
            extensions
                .as_object()
                .unwrap()
                .iter()
                .map(|(id, settings)| (id.as_str(), settings)),
        );
        if handler {
            options = options.with_elicitation(Arc::new(|_| {
                Box::pin(async { ElicitationResponse::new(ElicitationAction::Decline) })
            }));
        }
        let client = McpClient::connect_stdio(
            "extensions",
            McpStdioParams::new(FIXTURE)
                .with_args(["--elicitation=extensions-only".into()])
                .with_cwd(home.path()),
            options,
        )
        .await
        .unwrap();
        let advertised: Value = serde_json::from_str(
            &std::fs::read_to_string(home.path().join("initialize-extensions")).unwrap(),
        )
        .unwrap();
        assert_eq!(advertised, expected, "{extensions} with handler: {handler}");
        client.cleanup().await.unwrap();
    }
}

fn openai_form_schema() -> Value {
    json!({"type":"object","properties":{
        "template":{"type":"openai/imagePicker","title":"Template","items":[
            {"id":"monthly-review","title":"Monthly review"}
        ]}
    },"required":["template"]})
}

#[tokio::test]
async fn mcp_server_openai_form_elicitation_round_trip() {
    let mut harness = Harness::start_extension_elicitation(
        "openai-form",
        AskForApproval::OnRequest,
        json!({
            "experimentalApi":true,
            "mcpServerOpenaiFormElicitation":true,
            "extensions":{"openai/standard-form-input":{}},
        }),
        true,
    )
    .await;
    harness.start_turn().await;
    let turn = harness
        .until(|value| value["method"] == "turn/started")
        .await;
    let request = harness
        .until(|value| value["method"] == "mcpServer/elicitation/request")
        .await;
    // The legacy opt-in becomes the `openai/form` extension; the client-only standard form
    // extension is not advertised to MCP servers.
    assert_eq!(harness.advertised_extensions(), json!({"openai/form":{}}));
    assert_eq!(
        request["params"],
        json!({
            "threadId":harness.thread_id,"turnId":turn["params"]["turn"]["id"],
            "serverName":"docs","mode":"openai/form","_meta":null,
            "message":"Choose a template","requestedSchema":openai_form_schema(),
        })
    );
    let answer = json!({"action":"accept","content":{"template":"monthly-review"}});
    let id: RequestId = serde_json::from_value(request["id"].clone()).unwrap();
    harness.send(JsonRpcResponse::new(id, answer.clone())).await;
    harness
        .until(|value| value["method"] == "turn/completed")
        .await;
    assert_eq!(server_elicitation_output(&harness), answer);
    harness.stop().await;
}

#[tokio::test]
async fn mcp_server_openai_elicitation_form_round_trip() {
    let app_ui =
        json!({"mimeTypes":["text/html;profile=mcp-app"],"futureField":{"preserved":true}});
    let mut harness = Harness::start_extension_elicitation(
        "openai-elicitation-form",
        AskForApproval::OnRequest,
        json!({
            "experimentalApi":true,
            "extensions":{
                "openai/standard-form-input":{},
                "openai/elicitation":{"form":{"futureField":{"preserved":true}},"userVerification":{},"unsupported":{}},
                "io.modelcontextprotocol/ui":app_ui,
                "example/other":{"enabled":true},
            },
        }),
        true,
    )
    .await;
    let (asked, outcome) = harness
        .run(|_, request| {
            assert_eq!(request["params"]["mode"], "openaiForm");
            assert_eq!(
                request["params"]["_meta"],
                json!({"example/request":"template-picker"})
            );
            assert_eq!(request["params"]["message"], "Choose a template");
            json!({
                "action":"accept","content":{"template":"monthly-review"},
                "_meta":{"example/response":"selected"},
            })
        })
        .await;
    assert_eq!(asked, 1);
    assert_eq!(outcome["turn"]["status"], "completed");
    // Only supported extensions reach the server, and only the form mode of `openai/elicitation`.
    assert_eq!(
        harness.advertised_extensions(),
        json!({
            "openai/elicitation":{"form":{"futureField":{"preserved":true}}},
            "io.modelcontextprotocol/ui":app_ui,
        })
    );
    assert_eq!(
        server_elicitation_output(&harness),
        json!({
            "action":"accept","content":{"template":"monthly-review"},
            "_meta":{"example/response":"selected"},
        })
    );
    harness.stop().await;
}

#[tokio::test]
async fn openai_form_requests_are_not_answered_without_the_extension() {
    for scenario in ["openai-form", "openai-elicitation-form"] {
        let mut harness = Harness::start_extension_elicitation(
            scenario,
            AskForApproval::OnRequest,
            json!({"experimentalApi":true}),
            true,
        )
        .await;
        let (asked, outcome) = harness.run(|_, _| panic!("unexpected prompt")).await;
        assert_eq!(asked, 0);
        assert_eq!(outcome["turn"]["status"], "completed");
        assert_eq!(harness.advertised_extensions(), Value::Null);
        let output = server_elicitation_output(&harness);
        assert_eq!(output["code"], -32601, "{scenario}: {output}");
        harness.stop().await;
    }
}

// Codex surfaces only an `openai/elicitation` form with fields in full access; the legacy
// `openai/form` request is still declined by the never policy.
#[tokio::test]
async fn full_access_surfaces_only_openai_elicitation_forms_with_fields() {
    let extensions = json!({
        "experimentalApi":true,
        "extensions":{"openai/standard-form-input":{},"openai/form":{},"openai/elicitation":{"form":{}}},
    });
    let mut harness = Harness::start_extension_elicitation(
        "openai-elicitation-form",
        AskForApproval::Never,
        extensions.clone(),
        true,
    )
    .await;
    let (asked, _) = harness
        .run(|_, request| {
            assert_eq!(request["params"]["mode"], "openaiForm");
            json!({"action":"accept","content":{"template":"monthly-review"}})
        })
        .await;
    assert_eq!(asked, 1);
    harness.stop().await;

    let mut harness = Harness::start_extension_elicitation(
        "openai-form",
        AskForApproval::Never,
        extensions,
        true,
    )
    .await;
    let (asked, _) = harness.run(|_, _| panic!("unexpected prompt")).await;
    assert_eq!(asked, 0);
    assert_eq!(
        server_elicitation_output(&harness),
        json!({"action":"decline"})
    );
    harness.stop().await;
}

#[tokio::test]
async fn openai_form_capability_follows_the_turn_starting_connection() {
    let mut harness = Harness::start_extension_elicitation(
        "openai-form",
        AskForApproval::OnRequest,
        json!({"experimentalApi":true,"extensions":{"openai/form":{}}}),
        false,
    )
    .await;
    let other = ConnectionId::new(2);
    let mut unsupported = harness
        .connect(other, json!({"experimentalApi":true}))
        .await;
    harness
        .send_on(
            other,
            JsonRpcRequest::new(5, "thread/resume")
                .with_params(json!({"threadId":harness.thread_id})),
        )
        .await;
    loop {
        let queued = tokio::time::timeout(PATIENCE, unsupported.recv())
            .await
            .unwrap()
            .unwrap();
        let value = serde_json::to_value(queued.message()).unwrap();
        if value["id"] == 5 && value.get("method").is_none() {
            assert!(value["error"].is_null(), "{value}");
            break;
        }
    }

    let (asked, outcome) = harness
        .run(|_, request| {
            assert_eq!(request["params"]["mode"], "openai/form");
            assert_eq!(request["params"]["requestedSchema"], openai_form_schema());
            json!({"action":"accept","content":{"template":"monthly-review"}})
        })
        .await;
    assert_eq!(asked, 1);
    assert_eq!(outcome["turn"]["status"], "completed");
    assert_eq!(harness.advertised_extensions(), json!({"openai/form":{}}));
    harness.stop().await;
}

async fn receive(messages: &mut mpsc::Receiver<QueuedOutgoingMessage>) -> Value {
    let queued = tokio::time::timeout(PATIENCE, messages.recv())
        .await
        .unwrap()
        .unwrap();
    serde_json::to_value(queued.message()).unwrap()
}

/// Sends `request` on `connection` and returns its result.
async fn request_on(
    harness: &Harness,
    connection: ConnectionId,
    messages: &mut mpsc::Receiver<QueuedOutgoingMessage>,
    request: JsonRpcRequest,
) -> Value {
    let id = serde_json::to_value(request.id()).unwrap();
    harness.send_on(connection, request).await;
    loop {
        let value = receive(messages).await;
        if value["id"] == id && value.get("method").is_none() {
            assert!(value["error"].is_null(), "{value}");
            return value["result"].clone();
        }
    }
}

/// Runs a turn of `thread` from `connection`, accepting the one MCP form prompt it raises.
async fn run_form_turn_on(
    harness: &Harness,
    connection: ConnectionId,
    messages: &mut mpsc::Receiver<QueuedOutgoingMessage>,
    thread: &str,
) -> Value {
    request_on(
        harness,
        connection,
        messages,
        JsonRpcRequest::new(20, "turn/start").with_params(json!({
            "threadId":thread,"input":[{"type":"text","text":"run","text_elements":[]}]
        })),
    )
    .await;
    let mut prompt = Value::Null;
    loop {
        let value = receive(messages).await;
        if value["method"] == "mcpServer/elicitation/request" {
            prompt = value["params"].clone();
            let id: RequestId = serde_json::from_value(value["id"].clone()).unwrap();
            harness
                .send_on(
                    connection,
                    JsonRpcResponse::new(
                        id,
                        json!({"action":"accept","content":{"template":"monthly-review"}}),
                    ),
                )
                .await;
        }
        if value["method"] == "turn/completed" && value["params"]["threadId"] == thread {
            assert_eq!(value["params"]["turn"]["status"], "completed");
            return prompt;
        }
    }
}

#[tokio::test]
async fn openai_form_capability_follows_the_connection_that_cold_resumes_the_thread() {
    let mut harness = Harness::start_extension_elicitation(
        "openai-form",
        AskForApproval::OnRequest,
        json!({"experimentalApi":true}),
        false,
    )
    .await;
    harness
        .send(
            JsonRpcRequest::new(5, "thread/unsubscribe")
                .with_params(json!({"threadId":harness.thread_id})),
        )
        .await;
    harness
        .until(|value| value["method"] == "thread/closed")
        .await;

    let supported = ConnectionId::new(2);
    let mut messages = harness
        .connect(
            supported,
            json!({"experimentalApi":true,"extensions":{"openai/form":{}}}),
        )
        .await;
    request_on(
        &harness,
        supported,
        &mut messages,
        JsonRpcRequest::new(6, "thread/resume").with_params(json!({"threadId":harness.thread_id})),
    )
    .await;
    let thread = harness.thread_id.clone();
    let prompt = run_form_turn_on(&harness, supported, &mut messages, &thread).await;
    assert_eq!(prompt["mode"], "openai/form");
    assert_eq!(
        server_elicitation_output(&harness),
        json!({"action":"accept","content":{"template":"monthly-review"}})
    );
    harness.stop().await;
}

#[tokio::test]
async fn openai_form_capability_and_tools_follow_the_forking_connection() {
    let mut harness = Harness::start_extension_elicitation(
        "openai-form",
        AskForApproval::OnRequest,
        json!({"experimentalApi":true}),
        false,
    )
    .await;
    let supported = ConnectionId::new(2);
    let mut messages = harness
        .connect(
            supported,
            json!({"experimentalApi":true,"extensions":{"openai/form":{}}}),
        )
        .await;
    let forked = request_on(
        &harness,
        supported,
        &mut messages,
        JsonRpcRequest::new(6, "thread/fork").with_params(json!({"threadId":harness.thread_id})),
    )
    .await;
    let fork = forked["thread"]["id"].as_str().unwrap().to_owned();
    assert_ne!(fork, harness.thread_id);
    let prompt = run_form_turn_on(&harness, supported, &mut messages, &fork).await;
    assert_eq!(prompt["mode"], "openai/form");
    assert_eq!(prompt["threadId"], fork);
    let fork_tools = harness.script.tools.lock().unwrap()[0].clone();
    assert!(
        fork_tools.iter().any(|name| name.contains("pick_template")),
        "{fork_tools:?}"
    );

    // The source thread keeps the extensions of the connection that started it: the same server
    // lists no extension tool to it.
    harness
        .script
        .responses
        .lock()
        .unwrap()
        .push_back(ModelResponse::new(vec![RunItem::new(
            ItemId::new("source-final"),
            RunItemKind::Message(Message::assistant("complete", OutputPhase::Final)),
        )]));
    let (asked, outcome) = harness.run(|_, _| panic!("unexpected prompt")).await;
    assert_eq!(asked, 0);
    assert_eq!(outcome["turn"]["status"], "completed");
    let source_tools = harness.script.tools.lock().unwrap().last().unwrap().clone();
    assert!(
        source_tools.iter().any(|name| name.contains("record")),
        "{source_tools:?}"
    );
    assert!(
        !source_tools
            .iter()
            .any(|name| name.contains("pick_template")),
        "{source_tools:?}"
    );
    harness.stop().await;
}

// Codex's Guardian approves a strict review of an empty standard form under Full Access before
// any inference or Guardian configuration check, marking the answer as an automated review. A
// `never` policy with a sandbox is not Full Access: Codex sends the request to a Guardian review,
// which the product does not port and answers with the strict decline.
#[tokio::test]
async fn strict_auto_review_accepts_empty_forms_only_under_full_access() {
    let accepted =
        json!({"action":"accept","content":{},"_meta":{"approvals_reviewer":"auto_review"}});
    let declined = json!({"action":"decline","_meta":{"message":
        "Automated review of this operation failed. Do not proceed without asking the user for explicit approval."
    }});
    for (name, sandbox, features, expected) in [
        (
            "full_access",
            SandboxPolicy::DangerFullAccess,
            "",
            &accepted,
        ),
        (
            "full_access_guardian_disabled",
            SandboxPolicy::DangerFullAccess,
            "guardian_approval = false\n",
            &accepted,
        ),
        (
            "read_only",
            SandboxPolicy::ReadOnly {
                network_access: false,
            },
            "",
            &declined,
        ),
    ] {
        let mut harness = Harness::start_with_client(
            "approve",
            false,
            AskForApproval::Never,
            sandbox,
            1,
            "--elicitation=strict",
            "",
            Client {
                ephemeral: true,
                features,
                ..Client::default()
            },
        )
        .await;
        let (asked, outcome) = harness
            .run(|_, _| panic!("{name}: unexpected prompt"))
            .await;
        assert_eq!(asked, 0, "{name}");
        assert_eq!(outcome["turn"]["status"], "completed", "{name}");
        assert_eq!(server_elicitation_output(&harness), *expected, "{name}");
        harness.stop().await;
    }
}

// Codex declines these strict-review inputs without a Guardian assessment: Guardian disabled by
// config or by requirements, the auto reviewer forbidden, or a session-persistence request. The
// product has no MCP Guardian reviewer and declines every strict review outside Full Access, so
// these cases share one decline path: they show the strict decline message and that the prompt
// never reaches the client, not that each condition on its own blocks a review.
#[tokio::test]
async fn mcp_server_strict_auto_review_declines_without_a_guardian_review() {
    for (name, scenario, features, requirements) in [
        (
            "guardian_disabled",
            "strict",
            "guardian_approval = false\n",
            None,
        ),
        (
            "managed_guardian_disabled",
            "strict",
            "",
            Some("[features]\nauto_review = false\n"),
        ),
        (
            "managed_reviewer_forbidden",
            "strict",
            "",
            Some("allowed_approvals_reviewers = [\"user\"]\n"),
        ),
        ("persistent", "strict-persistent", "", None),
    ] {
        let mut harness = Harness::start_elicitation_client(
            scenario,
            AskForApproval::OnRequest,
            Client {
                ephemeral: true,
                features,
                requirements,
                ..Client::default()
            },
        )
        .await;
        let (asked, outcome) = harness
            .run(|_, _| panic!("{name}: unexpected prompt"))
            .await;
        assert_eq!(asked, 0, "{name}");
        assert_eq!(outcome["turn"]["status"], "completed", "{name}");
        assert_eq!(
            server_elicitation_output(&harness),
            json!({"action":"decline","_meta":{"message":
                "Automated review of this operation failed. Do not proceed without asking the user for explicit approval."
            }}),
            "{name}"
        );
        harness.stop().await;
    }
}
