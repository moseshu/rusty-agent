//! Explicit product plugin-management port and invalidation notifications.
use super::{
    outgoing::{OutgoingMessageSender, ServerNotification},
    protocol::PluginManagementRequest,
};
use crate::frame::JsonRpcErrorObject;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::{Arc, PoisonError, RwLock};
use tokio::sync::watch;

/// The app server's exclusive configuration queue for product-owned follow-up work.
#[derive(Clone)]
pub struct PluginConfigQueue {
    queues: super::request_serialization::RequestSerializationQueues,
}

impl PluginConfigQueue {
    pub(crate) fn new(queues: super::request_serialization::RequestSerializationQueues) -> Self {
        Self { queues }
    }

    /// Runs connection-independent work in config request order.
    /// Call this from an unqueued plugin operation after releasing its resource locks.
    ///
    /// # Errors
    /// Returns an error if the queued task ends without returning a result.
    pub async fn run<T, F>(&self, work: F) -> Result<T, JsonRpcErrorObject>
    where
        T: Send + 'static,
        F: std::future::Future<Output = T> + Send + 'static,
    {
        let (complete, completion) = tokio::sync::oneshot::channel();
        self.queues
            .enqueue_config_background(Box::pin(async move {
                let _ = complete.send(work.await);
            }))
            .await;
        completion
            .await
            .map_err(|error| JsonRpcErrorObject::internal_error(error.to_string()))
    }
}

/// The app-server notification sink for OAuth logins started during plugin installation.
#[derive(Clone)]
pub struct PluginInstallNotifications(Arc<OutgoingMessageSender>);

impl PluginInstallNotifications {
    pub(crate) fn new(outgoing: Arc<OutgoingMessageSender>) -> Self {
        Self(outgoing)
    }

    /// Queues the outcome for initialized clients, waiting for output capacity.
    pub async fn oauth_login_completed(&self, name: String, error: Option<String>) {
        let notification = super::protocol::McpServerOauthLoginCompletedNotification {
            name,
            thread_id: None,
            login_id: None,
            success: error.is_none(),
            error,
        };
        self.0
            .send_server_notification(ServerNotification::new(
                "mcpServer/oauthLogin/completed",
                serde_json::to_value(notification).unwrap_or(Value::Null),
            ))
            .await;
    }
}

/// Product-owned configuration and package operations, installed independently of
/// provider-neutral threads.
#[async_trait]
pub trait PluginManagement: Send + Sync + 'static {
    /// Handles an already parsed operation using the product's real config and package services.
    async fn handle(&self, request: PluginManagementRequest) -> Result<Value, JsonRpcErrorObject>;
    /// Handles an unqueued catalog or reconciliation operation that may enqueue config work.
    async fn handle_with_config_queue(
        &self,
        request: PluginManagementRequest,
        _config_queue: PluginConfigQueue,
    ) -> Result<Value, JsonRpcErrorObject> {
        self.handle(request).await
    }

    /// Receives invalidations; notification acknowledges a state change, not runtime readiness.
    fn subscribe(&self) -> watch::Receiver<u64>;

    /// Receives on-disk skill changes the product detected; each is forwarded as
    /// `skills/changed`. Products that do not watch skill roots keep the default.
    fn subscribe_skills_changes(&self) -> Option<watch::Receiver<u64>> {
        None
    }

    /// Handles plugin installation with the app-server's OAuth notification sink.
    async fn install_with_notifications(
        &self,
        params: super::protocol::PluginInstallParams,
        _notifications: PluginInstallNotifications,
    ) -> Result<Value, JsonRpcErrorObject> {
        self.handle(PluginManagementRequest::PluginInstall(params))
            .await
    }

    /// Discovers status from a current product configuration, when this runtime supplies it.
    async fn discover_mcp_status(
        &self,
        _server_name: Option<&str>,
        _full: bool,
    ) -> Option<Result<Vec<super::protocol::McpServerStatus>, crate::frame::JsonRpcErrorObject>>
    {
        None
    }

    /// Prepares an interactive MCP OAuth login against the global configuration, as Codex's
    /// `mcpServer/oauth/login` does when it names no thread. The contract of the returned
    /// completion is that of [`McpRuntimeControl::start_oauth_login`](super::McpRuntimeControl).
    /// Products without this capability keep the default, and the server then uses its installed
    /// MCP runtime.
    async fn start_mcp_oauth_login(
        &self,
        params: &super::protocol::McpServerOauthLoginParams,
    ) -> Option<Result<super::McpOAuthLoginStart, JsonRpcErrorObject>> {
        let _ = params;
        None
    }
}
#[derive(Default)]
pub(crate) struct PluginControlSlot(RwLock<Option<Arc<dyn PluginManagement>>>);
impl std::fmt::Debug for PluginControlSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginControlSlot").finish_non_exhaustive()
    }
}
impl PluginControlSlot {
    pub(crate) fn set(&self, control: Arc<dyn PluginManagement>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Some(control);
    }
    pub(crate) fn get(&self) -> Result<Arc<dyn PluginManagement>, JsonRpcErrorObject> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                JsonRpcErrorObject::invalid_request("Plugin management is not configured")
            })
    }
    pub(crate) fn forward(&self, outgoing: Arc<OutgoingMessageSender>) -> Option<PluginForwarder> {
        let control = self.get().ok()?;
        let mut changes = control.subscribe();
        let mut skills_changes = control.subscribe_skills_changes();
        let changes = tokio::spawn(async move {
            loop {
                let result = match &mut skills_changes {
                    Some(skills_changes) => tokio::select! {
                        result = changes.changed() => result,
                        result = skills_changes.changed() => result,
                    },
                    None => changes.changed().await,
                };
                if result.is_err() {
                    break;
                }
                changes.borrow_and_update();
                if let Some(skills_changes) = &mut skills_changes {
                    skills_changes.borrow_and_update();
                }
                outgoing
                    .send_server_notification(ServerNotification::new(
                        "skills/changed",
                        serde_json::json!({}),
                    ))
                    .await;
            }
        });
        Some(PluginForwarder(changes))
    }
}
pub(crate) struct PluginForwarder(tokio::task::JoinHandle<()>);
impl Drop for PluginForwarder {
    fn drop(&mut self) {
        self.0.abort();
    }
}
