//! Host-owned MCP runtime controls; no transport or provider dependencies enter the protocol.

use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio::sync::broadcast;

use super::{
    outgoing::{OutgoingMessageSender, ServerNotification},
    protocol::{
        ListMcpServerStatusParams, ListMcpServerStatusResponse, McpServerOauthLoginParams,
        McpServerStatus,
    },
};
use crate::frame::JsonRpcErrorObject;

/// A product's explicitly installed MCP control port. Connections remain owned by the host.
#[async_trait]
pub trait McpRuntimeControl: Send + Sync + 'static {
    /// Reads connection snapshots without waiting for startup or doing network I/O.
    fn get_mcp_status(&self) -> Vec<McpServerStatus>;
    /// Captures one server's status and session synchronously, returning detached inventory I/O.
    /// Implementations must discard inventory if that captured session's generation changes.
    fn inventory(&self, name: &str, full: bool) -> BoxFuture<'static, McpServerStatus>;
    /// Reloads effective registrations while retaining unchanged healthy connections.
    async fn reload_mcp_servers(&self) -> Result<(), JsonRpcErrorObject>;
    /// Retries one or all enabled servers, optionally limiting retries to failed connections.
    async fn reconnect_mcp_server(
        &self,
        name: Option<&str>,
        failed_only: bool,
    ) -> Result<(), JsonRpcErrorObject>;
    /// Enables or disables a configured server for subsequent model calls.
    async fn toggle_mcp_server(&self, name: &str, enabled: bool) -> Result<(), JsonRpcErrorObject>;
    /// Cleans the host runtime when the app server stops.
    async fn shutdown(&self);
    /// Receives live state changes. A lagged consumer can resynchronize through the snapshot.
    fn subscribe(&self) -> broadcast::Receiver<McpServerStatus>;
    /// Prepares an interactive OAuth login for one configured server: the product half of
    /// Codex's `mcpServer/oauth/login`. The server answers with the returned authorization URL
    /// and sends `mcpServer/oauthLogin/completed` once the completion resolves.
    ///
    /// The completion stores the credentials and, on success, invalidates the MCP runtimes that
    /// use them before it resolves, as Codex invalidates its threads' runtimes before notifying.
    /// Hosts without interactive login keep the default, which refuses the request.
    async fn start_oauth_login(
        &self,
        params: &McpServerOauthLoginParams,
    ) -> Result<McpOAuthLoginStart, JsonRpcErrorObject> {
        let _ = params;
        Err(JsonRpcErrorObject::invalid_request(
            "MCP OAuth login is not supported by this host",
        ))
    }
}

/// A prepared MCP OAuth login: the authorization URL and the login's pending completion.
pub struct McpOAuthLoginStart {
    authorization_url: String,
    completion: BoxFuture<'static, Result<(), String>>,
}

impl McpOAuthLoginStart {
    /// Pairs the authorization URL with a completion that resolves to the login's outcome, its
    /// error text being what the completion notification reports.
    #[must_use]
    pub fn new(
        authorization_url: impl Into<String>,
        completion: impl std::future::Future<Output = Result<(), String>> + Send + 'static,
    ) -> Self {
        Self {
            authorization_url: authorization_url.into(),
            completion: Box::pin(completion),
        }
    }

    /// The URL the user opens to authorize the login.
    #[must_use]
    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }

    pub(crate) fn into_parts(self) -> (String, BoxFuture<'static, Result<(), String>>) {
        (self.authorization_url, self.completion)
    }
}

impl std::fmt::Debug for McpOAuthLoginStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpOAuthLoginStart")
            .field("authorization_url", &self.authorization_url)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
pub(crate) struct McpControlSlot(RwLock<Option<Arc<dyn McpRuntimeControl>>>);

impl std::fmt::Debug for McpControlSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpControlSlot").finish_non_exhaustive()
    }
}

impl McpControlSlot {
    pub(crate) fn set(&self, control: Arc<dyn McpRuntimeControl>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Some(control);
    }

    pub(crate) fn get(&self) -> Result<Arc<dyn McpRuntimeControl>, JsonRpcErrorObject> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                JsonRpcErrorObject::invalid_request("MCP runtime control is not configured")
            })
    }

    pub(crate) fn forward(&self, outgoing: Arc<OutgoingMessageSender>) -> Option<Forwarder> {
        let control = self.get().ok()?;
        let mut receiver = control.subscribe();
        Some(Forwarder(tokio::spawn(async move {
            loop {
                let statuses = match receiver.recv().await {
                    Ok(status) => vec![status],
                    Err(broadcast::error::RecvError::Lagged(_)) => control.get_mcp_status(),
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                for status in statuses {
                    use super::protocol::McpServerConnectionStatus as State;
                    let startup = match status.runtime_status() {
                        Some(State::Starting) => Some("starting"),
                        Some(State::Connected) => Some("ready"),
                        Some(State::Failed | State::AuthenticationRequired) => Some("failed"),
                        Some(State::Cancelled) => Some("cancelled"),
                        _ => None,
                    };
                    if let Some(startup) = startup {
                        let (error, failure_reason) = if startup == "failed" {
                            (status.startup_error(), status.startup_failure_reason())
                        } else {
                            (None, None)
                        };
                        let params = serde_json::json!({
                            "threadId": null, "name": status.name(), "status": startup,
                            "error": error,
                            "failureReason": failure_reason,
                        });
                        outgoing
                            .send_server_notification(ServerNotification::new(
                                "mcpServer/startupStatus/updated",
                                params,
                            ))
                            .await;
                    }
                    // Toggle is a product extension: Codex's startup enum has no disabled state.
                    outgoing
                        .send_server_notification(ServerNotification::new(
                            "mcpServer/status/updated",
                            serde_json::json!({"server": status}),
                        ))
                        .await;
                }
            }
        })))
    }
}

pub(crate) struct Forwarder(tokio::task::JoinHandle<()>);
impl Drop for Forwarder {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) fn list_status(
    product: Option<Arc<dyn super::ThreadProductRuntime>>,
    plugins: Option<Arc<dyn super::PluginManagement>>,
    control: Result<Arc<dyn McpRuntimeControl>, JsonRpcErrorObject>,
    params: ListMcpServerStatusParams,
) -> BoxFuture<'static, Result<ListMcpServerStatusResponse, JsonRpcErrorObject>> {
    let product = product.filter(|_| params.thread_id.is_some());
    let plugins = plugins.filter(|_| params.thread_id.is_none());
    if product.is_none() && plugins.is_none() {
        // Embedded control hosts take the registry snapshot before releasing the request queue.
        let fallback = control.and_then(|control| prepare_list(control.as_ref(), &params));
        return Box::pin(async move { Ok(fallback?.await) });
    }
    Box::pin(async move {
        let full = params.detail != Some(super::protocol::McpServerStatusDetail::ToolsAndAuthOnly);
        let name = params.server_name.as_deref();
        let discovered = match (product, plugins) {
            (Some(product), _) => product.discover_mcp_status(name, full).await,
            (_, Some(plugins)) => plugins.discover_mcp_status(name, full).await,
            (None, None) => None,
        };
        if let Some(discovered) = discovered {
            return page_discovered_status(discovered?, &params);
        }
        Ok(prepare_list(control?.as_ref(), &params)?.await)
    })
}

fn prepare_list(
    control: &dyn McpRuntimeControl,
    params: &ListMcpServerStatusParams,
) -> Result<BoxFuture<'static, ListMcpServerStatusResponse>, JsonRpcErrorObject> {
    let mut statuses = control.get_mcp_status();
    let (start, end, total) = status_page(&mut statuses, params)?;
    let full = params.detail != Some(super::protocol::McpServerStatusDetail::ToolsAndAuthOnly);
    let inventories: Vec<_> = statuses[start..end]
        .iter()
        .map(|status| control.inventory(status.name(), full))
        .collect();
    Ok(Box::pin(async move {
        ListMcpServerStatusResponse {
            data: futures::future::join_all(inventories).await,
            next_cursor: (end < total).then(|| end.to_string()),
        }
    }))
}

fn page_discovered_status(
    mut statuses: Vec<McpServerStatus>,
    params: &ListMcpServerStatusParams,
) -> Result<ListMcpServerStatusResponse, JsonRpcErrorObject> {
    let (start, end, total) = status_page(&mut statuses, params)?;
    Ok(ListMcpServerStatusResponse {
        data: statuses.drain(start..end).collect(),
        next_cursor: (end < total).then(|| end.to_string()),
    })
}

fn status_page(
    statuses: &mut Vec<McpServerStatus>,
    params: &ListMcpServerStatusParams,
) -> Result<(usize, usize, usize), JsonRpcErrorObject> {
    statuses.sort_by(|a, b| a.name().cmp(b.name()));
    statuses.retain(|status| {
        params
            .server_name
            .as_deref()
            .is_none_or(|name| status.name() == name)
    });
    let total = statuses.len();
    let start = params.cursor.as_deref().map_or(Ok(0), |cursor| {
        cursor
            .parse::<usize>()
            .map_err(|_| JsonRpcErrorObject::invalid_request(format!("invalid cursor: {cursor}")))
    })?;
    if start > total {
        return Err(JsonRpcErrorObject::invalid_request(format!(
            "cursor {start} exceeds total MCP servers {total}"
        )));
    }
    let limit = params.limit.map_or(total, |n| n.max(1) as usize);
    let end = start.saturating_add(limit).min(total);
    Ok((start, end, total))
}
