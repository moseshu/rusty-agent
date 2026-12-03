//! A JSON-RPC client connected to an app server whose plugin management runs on real product
//! configuration under a temporary home.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use ra_coding::{
    plugins::{PluginConfigManager, PluginServices},
    skills::HostSkillsService,
};
use ra_config::{ConfigLoadOptions, LoaderOverrides, NoopThreadConfigLoader};
use ra_http::{HttpClientFactory, OutboundProxyPolicy};
use ra_paths::AbsolutePathBuf;
use ra_protocol::{
    frame::{JsonRpcMessage, JsonRpcRequest, RequestId},
    server::AppServer,
    transport::{
        ConnectionId, ConnectionOrigin, QueuedOutgoingMessage, TransportEvent,
        test_api::connection_opened,
    },
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::sync::mpsc;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

pub fn absolute(path: &Path) -> AbsolutePathBuf {
    AbsolutePathBuf::from_absolute_path(path).unwrap()
}

/// How the server under test is configured.
pub struct ServerOptions<'a> {
    /// The server's own working directory.
    pub cwd: Option<&'a Path>,
    /// Whether bundled system skills are installed.
    pub bundled_skills: bool,
    /// Extra loader overrides; requirements default to `home/requirements.toml`.
    pub loader_overrides: Option<LoaderOverrides>,
}

impl Default for ServerOptions<'_> {
    fn default() -> Self {
        Self {
            cwd: None,
            bundled_skills: false,
            loader_overrides: None,
        }
    }
}

pub struct Client {
    events: mpsc::Sender<TransportEvent>,
    messages: mpsc::Receiver<QueuedOutgoingMessage>,
    pub passed: Vec<Value>,
    next_id: i64,
    pub services: Arc<PluginServices>,
    _task: tokio::task::JoinHandle<()>,
}

impl Client {
    pub async fn start(home: &Path) -> Self {
        Self::start_with(home, ServerOptions::default()).await
    }

    pub async fn start_with(home: &Path, options: ServerOptions<'_>) -> Self {
        let loader_overrides = options.loader_overrides.unwrap_or_else(|| LoaderOverrides {
            system_requirements_path: Some(home.join("requirements.toml")),
            ..LoaderOverrides::without_managed_config_for_tests()
        });
        let manager = PluginConfigManager::new(
            ra_executor::LOCAL_FS.clone(),
            absolute(home),
            absolute(options.cwd.unwrap_or(home)),
            ConfigLoadOptions::from(loader_overrides),
            Arc::new(NoopThreadConfigLoader),
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        );
        let skills = Arc::new(HostSkillsService::new(
            absolute(home),
            options.bundled_skills,
        ));
        let services = PluginServices::new(manager, skills);
        let server = AppServer::new(home)
            .unwrap()
            .with_plugin_management(services.protocol_adapter());
        let (events, receiver) = mpsc::channel(128);
        let task = tokio::spawn(server.run(receiver));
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
        let mut client = Self {
            events,
            messages,
            passed: Vec::new(),
            next_id: 1,
            services,
            _task: task,
        };
        let initialized = client
            .call(
                "initialize",
                json!({"clientInfo":{"name":"wire-test","version":"1"}}),
            )
            .await;
        assert!(initialized.get("result").is_some(), "{initialized}");
        client
    }

    async fn next(&mut self) -> Value {
        let message = tokio::time::timeout(DEFAULT_TIMEOUT, self.messages.recv())
            .await
            .expect("the server writes a message")
            .expect("the server keeps the write queue");
        serde_json::to_value(message.message()).unwrap()
    }

    /// The raw response message to `method`.
    pub async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.events
            .send(TransportEvent::IncomingMessage {
                connection_id: ConnectionId::new(1),
                message: JsonRpcMessage::Request(
                    JsonRpcRequest::new(RequestId::Integer(id), method).with_params(params),
                ),
            })
            .await
            .unwrap();
        loop {
            let message = self.next().await;
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
            self.passed.push(message);
        }
    }

    /// The result of `method`, which must succeed.
    pub async fn result(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params).await;
        assert!(response.get("result").is_some(), "{response}");
        response["result"].clone()
    }

    /// The error of `method`, which must fail.
    pub async fn error(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params).await;
        assert!(response.get("error").is_some(), "{response}");
        response["error"].clone()
    }

    pub async fn notification(&mut self, method: &str) -> Value {
        if let Some(index) = self
            .passed
            .iter()
            .position(|message| message["method"] == method)
        {
            return self.passed.remove(index);
        }
        loop {
            let message = self.next().await;
            if message["method"] == method {
                return message;
            }
            self.passed.push(message);
        }
    }
}
