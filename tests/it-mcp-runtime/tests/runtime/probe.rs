//! Initialized MCP test servers with explicit lifecycle and inventory fault injection.
#![allow(
    dead_code,
    reason = "The product and standalone suites use different probe controls."
)]

use async_trait::async_trait;
use ra_core::error::{Error, Result};
use ra_mcp::rmcp::{self, RoleServer, ServerHandler, model::*, service::RequestContext};
use ra_mcp::{
    McpServer,
    client::{McpClient, McpClientOptions},
    in_process::InProcessToolServer,
    resolver::McpClientSource,
};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::{Notify, Semaphore};

pub(crate) struct InventoryGate {
    pub(crate) blocked: AtomicBool,
    pub(crate) started: Notify,
    pub(crate) permits: Semaphore,
}

pub(crate) struct Catalog(
    pub(crate) usize,
    pub(crate) Arc<AtomicBool>,
    pub(crate) Arc<AtomicUsize>,
    pub(crate) Option<Arc<InventoryGate>>,
);
impl ServerHandler for Catalog {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, rmcp::ErrorData> {
        if let Some(gate) = &self.3
            && gate.blocked.load(Ordering::SeqCst)
        {
            gate.started.notify_one();
            gate.permits.acquire().await.unwrap().forget();
        }
        if self.1.load(Ordering::SeqCst) {
            return Err(rmcp::ErrorData::internal_error("catalog unavailable", None));
        }
        Ok(ListToolsResult {
            tools: vec![
                serde_json::from_value(json!({
                    "name":format!("echo_{}", self.0),
                    "inputSchema":{"type":"object","properties":{}}
                }))
                .unwrap(),
            ],
            ..Default::default()
        })
    }
    async fn call_tool(
        &self,
        _: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, rmcp::ErrorData> {
        Ok(CallToolResult::success(vec![ContentBlock::text("called")]).into())
    }
    async fn list_resources(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourcesResult, rmcp::ErrorData> {
        self.2.fetch_add(1, Ordering::SeqCst);
        Ok(ListResourcesResult::default())
    }
    async fn list_resource_templates(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourceTemplatesResult, rmcp::ErrorData> {
        self.2.fetch_add(1, Ordering::SeqCst);
        Ok(ListResourceTemplatesResult::default())
    }
    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceResponse, rmcp::ErrorData> {
        Ok(
            serde_json::from_value::<ReadResourceResult>(json!({"contents":[{
                "uri":request.uri,"text":format!("session generation {}",self.0)
            }]}))
            .unwrap()
            .into(),
        )
    }
}
pub(crate) struct Probe {
    pub(crate) name: String,
    pub(crate) fail_listing: Arc<AtomicBool>,
    pub(crate) inventory_gate: Arc<InventoryGate>,
    pub(crate) resource_calls: Arc<AtomicUsize>,
    pub(crate) client: Mutex<Option<McpClient>>,
    pub(crate) session: tokio::sync::Mutex<Option<InProcessToolServer>>,
    pub(crate) connects: AtomicUsize,
    pub(crate) cleanups: AtomicUsize,
    pub(crate) failures: AtomicUsize,
    pub(crate) owner: Mutex<Option<tokio::task::Id>>,
    pub(crate) block_connect: AtomicBool,
    pub(crate) block_cleanup: AtomicBool,
    pub(crate) fail_cleanup: AtomicBool,
    pub(crate) started: Notify,
    pub(crate) cleanup_started: Notify,
    pub(crate) gate: Semaphore,
    pub(crate) cleanup_gate: Semaphore,
}
impl Probe {
    pub(crate) fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            fail_listing: Arc::new(AtomicBool::new(false)),
            inventory_gate: Arc::new(InventoryGate {
                blocked: AtomicBool::new(false),
                started: Notify::new(),
                permits: Semaphore::new(0),
            }),
            resource_calls: Arc::new(AtomicUsize::new(0)),
            client: Mutex::new(None),
            session: tokio::sync::Mutex::new(None),
            connects: AtomicUsize::new(0),
            cleanups: AtomicUsize::new(0),
            failures: AtomicUsize::new(0),
            owner: Mutex::new(None),
            block_connect: AtomicBool::new(false),
            block_cleanup: AtomicBool::new(false),
            fail_cleanup: AtomicBool::new(false),
            started: Notify::new(),
            cleanup_started: Notify::new(),
            gate: Semaphore::new(0),
            cleanup_gate: Semaphore::new(0),
        })
    }
}
impl McpClientSource for Probe {
    fn current_client(&self) -> Result<McpClient> {
        self.client
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::config("not initialized"))
    }
}
#[async_trait]
impl McpServer for Probe {
    fn name(&self) -> &str {
        &self.name
    }
    async fn connect(&self) -> Result<()> {
        let count = self.connects.fetch_add(1, Ordering::SeqCst) + 1;
        *self.owner.lock().unwrap() = Some(tokio::task::id());
        self.started.notify_one();
        if self.block_connect.load(Ordering::SeqCst) {
            self.gate.acquire().await.unwrap().forget();
        }
        if self
            .failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(
                Error::config("MCP handshake rejected: unsupported protocol")
                    .with_source(std::io::Error::other("secret-token-123 connect failed")),
            );
        }
        let session = InProcessToolServer::connect(
            &self.name,
            Catalog(
                count,
                self.fail_listing.clone(),
                self.resource_calls.clone(),
                Some(self.inventory_gate.clone()),
            ),
            McpClientOptions::default(),
        )
        .await?;
        *self.client.lock().unwrap() = Some(session.client());
        *self.session.lock().await = Some(session);
        Ok(())
    }
    async fn cleanup(&self) -> Result<()> {
        self.cleanups.fetch_add(1, Ordering::SeqCst);
        assert_eq!(*self.owner.lock().unwrap(), Some(tokio::task::id()));
        self.cleanup_started.notify_one();
        if self.block_cleanup.load(Ordering::SeqCst) {
            self.cleanup_gate.acquire().await.unwrap().forget();
        }
        if self.fail_cleanup.load(Ordering::SeqCst) {
            return Err(Error::config("secret cleanup failed"));
        }
        // Closing the fixture wakes in-flight requests before joining its handler task.
        if self.inventory_gate.blocked.swap(false, Ordering::SeqCst) {
            self.inventory_gate.permits.add_permits(1);
        }
        self.client.lock().unwrap().take();
        if let Some(mut session) = self.session.lock().await.take() {
            session.cleanup().await?;
        }
        Ok(())
    }
    async fn list_tools(&self) -> Result<Vec<Tool>> {
        self.current_client()?.list_tools().await
    }
    async fn call_tool(
        &self,
        name: &str,
        args: Option<Value>,
        meta: Option<JsonObject>,
    ) -> Result<CallToolResult> {
        self.current_client()?.call_tool(name, args, meta).await
    }
    async fn list_prompts(&self) -> Result<ListPromptsResult> {
        self.current_client()?.list_prompts().await
    }
    async fn get_prompt(&self, name: &str, args: Option<JsonObject>) -> Result<GetPromptResult> {
        self.current_client()?.get_prompt(name, args).await
    }
}
