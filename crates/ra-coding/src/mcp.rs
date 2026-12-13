// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Coding product adapter for the shared MCP runtime, including login and approval policy.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, PoisonError},
};

use async_trait::async_trait;
use futures::future::BoxFuture;
use ra_core::{
    context::RunContext,
    error::{Error, Result},
    tool::{Tool, ToolResolver},
};
use ra_mcp::tool::McpDiscoveryOptions;
use ra_mcp_runtime::{McpBindingMetadata, McpRuntime, ToolCallBinding, status as shared};
use ra_protocol::{
    frame::JsonRpcErrorObject,
    server::{McpRuntimeControl, protocol::McpServerStatus},
};
use tokio::sync::broadcast;

mod approval;
mod elicitation;
mod hook_catalog;
pub mod oauth;
mod product;

pub(crate) use approval::{McpApprovalKey, McpApprovalState};
pub use approval::{McpPermissionPromptAutoApproveContext, mcp_permission_prompt_is_auto_approved};
pub(crate) use elicitation::ElicitationOwner;
pub use ra_mcp_runtime::{McpRuntimeServer, McpServerConfig};

#[derive(Default)]
pub(crate) struct RuntimeMcpPlan {
    pub(crate) servers: Vec<McpServerConfig>,
    pub(crate) unavailable: Vec<(String, String)>,
    unavailable_status: BTreeMap<String, shared::McpServerStatus>,
}

impl RuntimeMcpPlan {
    fn into_runtime(self) -> ra_mcp_runtime::RuntimeMcpPlan {
        ra_mcp_runtime::RuntimeMcpPlan {
            servers: self.servers,
            unavailable_status: self.unavailable_status,
        }
    }
}

#[derive(Clone, Default)]
struct CodingBinding {
    policy: Option<Arc<approval::ProductMcpPolicy>>,
    login: Option<Arc<oauth::OAuthLoginTarget>>,
}

impl CodingBinding {
    fn from_metadata(metadata: &McpBindingMetadata) -> Option<&Self> {
        metadata.host_context.as_ref()?.downcast_ref()
    }

    fn capture(self) -> McpBindingMetadata {
        McpBindingMetadata {
            plugin_id: self
                .policy
                .as_ref()
                .and_then(|policy| policy.plugin_id.clone()),
            http_origin: self
                .policy
                .as_ref()
                .and_then(|policy| policy.http_origin.clone()),
            executor_owned: self
                .policy
                .as_ref()
                .is_some_and(|policy| policy.executor_owned),
            host_context: Some(Arc::new(self)),
        }
    }
}

pub(crate) fn configure_tool_list_refresh(servers: &mut [McpServerConfig]) {
    for server in servers {
        server.enable_catalog_refresh();
    }
}

/// Builds authentication inventory and login targets from the same catalog as the connection
/// registrations.
#[expect(
    clippy::too_many_arguments,
    reason = "Each input is part of the source's per-server status and login context."
)]
pub(crate) fn configure_auth_status(
    home: &std::path::Path,
    plan: ProductMcpServers,
    catalog: &ra_mcp::ResolvedMcpCatalog,
    store_mode: ra_config::OAuthCredentialsStoreMode,
    keyring_backend_kind: ra_config::AuthKeyringBackendKind,
    http_client_factory: &ra_http::HttpClientFactory,
    remote_mcp: Option<&ra_executor::EnvironmentManager>,
    login: &oauth::OAuthLoginSettings,
) -> RuntimeMcpPlan {
    let local_http_client: Arc<dyn ra_executor::HttpClient> = Arc::new(
        ra_executor::RouteAwareHttpClient::new(http_client_factory.clone()),
    );
    let ProductMcpServers {
        mut servers,
        unavailable,
    } = plan;
    let resolved: BTreeMap<_, _> = catalog.servers().collect();
    for server in &mut servers {
        let name = server.name();
        let Some(resolved) = resolved.get(name) else {
            continue;
        };
        let probe = ra_mcp_runtime::AuthStatusProbe::new(
            home,
            name,
            resolved,
            store_mode,
            keyring_backend_kind,
            &local_http_client,
            remote_mcp,
        );
        let login_target = Arc::new(oauth_login_target(
            home,
            name,
            resolved,
            &probe,
            login,
            http_client_factory,
        ));
        let mut binding = CodingBinding::from_metadata(server.metadata())
            .cloned()
            .unwrap_or_default();
        binding.login = Some(login_target);
        server.set_metadata(binding.capture());
        server.set_auth_status(Arc::new(probe));
    }
    let unavailable_status = unavailable
        .iter()
        .filter_map(|(name, reason)| {
            let server = resolved.get(name.as_str())?;
            let config = server.config();
            let (connection, auth) = if config.enabled {
                (
                    shared::McpConnectionStatus::Failed,
                    ra_mcp_runtime::unavailable_auth_status(config),
                )
            } else {
                (
                    shared::McpConnectionStatus::Disabled,
                    shared::McpAuthStatus::Unsupported,
                )
            };
            Some((
                name.clone(),
                shared::McpServerStatus::new(name, connection)
                    .with_auth_status(auth)
                    .with_http_origin(product::http_origin(config))
                    .with_tools(BTreeMap::new(), config.enabled.then(|| reason.clone())),
            ))
        })
        .collect();
    RuntimeMcpPlan {
        servers,
        unavailable,
        unavailable_status,
    }
}

/// Uses a request-owned connection set for discovery, as Codex does for status listing.
pub(crate) async fn discover_status(
    plan: RuntimeMcpPlan,
    live: Option<&CodingMcpRuntime>,
    name: Option<&str>,
    full: bool,
) -> Result<Vec<McpServerStatus>> {
    ra_mcp_runtime::discover_status(
        plan.into_runtime(),
        live.map(|runtime| runtime.shared.as_ref()),
        name,
        full,
    )
    .await
}

/// One resolved server's interactive login inputs, routed as its status probe is.
fn oauth_login_target(
    home: &std::path::Path,
    name: &str,
    resolved: &ra_mcp::ResolvedMcpServer,
    probe: &ra_mcp_runtime::AuthStatusProbe,
    login: &oauth::OAuthLoginSettings,
    http_client_factory: &ra_http::HttpClientFactory,
) -> oauth::OAuthLoginTarget {
    oauth::OAuthLoginTarget::new(
        home,
        name,
        resolved.config().clone(),
        probe.store_mode(),
        probe.keyring_backend_kind(),
        probe.http_client(),
        probe.redirect_mode(),
        login.clone(),
        product::login_helper_params(resolved, &login.local_process_cwd, http_client_factory),
    )
}

/// The login inputs of `name` in a freshly loaded configuration, for a login that names no
/// thread. Executor-routed servers reach their executor through `remote_mcp`.
pub(crate) fn global_oauth_login_target(
    config: &crate::plugins::PluginRuntimeConfig,
    catalog: &ra_mcp::ResolvedMcpCatalog,
    name: &str,
    remote_mcp: Option<&ra_executor::EnvironmentManager>,
) -> Option<oauth::OAuthLoginTarget> {
    let resolved = catalog
        .servers()
        .find_map(|(server, resolved)| (server == name).then_some(resolved))?;
    let local_http_client: Arc<dyn ra_executor::HttpClient> = Arc::new(
        ra_executor::RouteAwareHttpClient::new(config.http_client_factory.clone()),
    );
    let probe = ra_mcp_runtime::AuthStatusProbe::new(
        config.home.as_path(),
        name,
        resolved,
        config.mcp_oauth_credentials_store_mode,
        crate::plugins::runtime_config::auth_keyring_backend_kind(config),
        &local_http_client,
        remote_mcp,
    );
    Some(oauth_login_target(
        config.home.as_path(),
        name,
        resolved,
        &probe,
        &oauth::OAuthLoginSettings::for_config(config),
        &config.http_client_factory,
    ))
}

pub(crate) fn configure_approval_sources(
    servers: &mut [McpServerConfig],
    stack: &ra_config::ConfigLayerStack,
    user_file: Option<&ra_paths::AbsolutePathBuf>,
    elicitation: bool,
) {
    for server in servers {
        let name = server.name();
        let mut binding = CodingBinding::from_metadata(server.metadata())
            .cloned()
            .unwrap_or_default();
        let Some(policy) = &mut binding.policy else {
            continue;
        };
        let policy = Arc::make_mut(policy);
        policy.elicitation = elicitation;
        let project_file = stack.layers_high_to_low().find_map(|layer| {
            if !matches!(layer.name, ra_config::ConfigLayerSource::Project { .. }) {
                return None;
            }
            let servers: std::collections::HashMap<String, ra_config::McpServerConfig> =
                layer.config.get("mcp_servers")?.clone().try_into().ok()?;
            if !servers.contains_key(name) {
                return None;
            }
            Some(layer.config_folder()?.join("config.toml").to_path_buf())
        });
        let user_configured = stack
            .effective_user_config()
            .as_ref()
            .and_then(|value| value.get("mcp_servers"))
            .cloned()
            .and_then(|servers| {
                servers
                    .try_into::<std::collections::HashMap<String, ra_config::McpServerConfig>>()
                    .ok()
            })
            .is_some_and(|servers| servers.contains_key(name));
        policy.persist_path = project_file.or_else(|| {
            (user_configured || policy.plugin_id.is_some())
                .then(|| user_file.map(ra_paths::AbsolutePathBuf::to_path_buf))
                .flatten()
        });
        server.set_metadata(binding.capture());
    }
}
pub(crate) use product::product_mcp_servers_with_owner;
pub use product::{ProductMcpServers, product_mcp_servers};
#[cfg(feature = "test-api")]
#[doc(hidden)]
pub fn product_mcp_servers_with_executor_for_test(
    catalog: &ra_mcp::ResolvedMcpCatalog,
    cwd: &std::path::Path,
    manager: &ra_executor::EnvironmentManager,
) -> ProductMcpServers {
    product_mcp_servers_with_owner(
        catalog,
        cwd,
        manager.http_client_factory(),
        None,
        Some(manager),
        None,
    )
}
/// Executor-routed registrations whose servers may connect with stored OAuth credentials.
#[cfg(feature = "test-api")]
#[doc(hidden)]
pub fn product_mcp_servers_with_executor_and_oauth_for_test(
    catalog: &ra_mcp::ResolvedMcpCatalog,
    cwd: &std::path::Path,
    manager: &ra_executor::EnvironmentManager,
    home: &std::path::Path,
    store_mode: ra_config::OAuthCredentialsStoreMode,
) -> ProductMcpServers {
    let policy = ra_mcp_runtime::OAuthConnectionPolicy::new(
        home.to_path_buf(),
        store_mode,
        ra_config::AuthKeyringBackendKind::Direct,
        oauth::McpOAuthRefreshMode::Legacy,
    );
    product_mcp_servers_with_owner(
        catalog,
        cwd,
        manager.http_client_factory(),
        None,
        Some(manager),
        Some(&policy),
    )
}

/// Coding product wrapper for the shared MCP connection runtime.
pub struct CodingMcpRuntime {
    shared: Arc<McpRuntime>,
    pub(crate) elicitation_owner: Option<Arc<ElicitationOwner>>,
    pub(crate) remote_mcp: Option<Arc<ra_executor::EnvironmentManager>>,
    oauth_login_invalidation: std::sync::RwLock<Option<oauth::OAuthLoginInvalidation>>,
}

impl CodingMcpRuntime {
    /// Creates a name-addressed registry without opening its connections.
    pub fn new(configs: Vec<McpServerConfig>, discovery: McpDiscoveryOptions) -> Result<Arc<Self>> {
        Self::new_with_owner(
            RuntimeMcpPlan {
                servers: configs,
                ..RuntimeMcpPlan::default()
            },
            discovery,
            None,
            None,
        )
    }

    pub(crate) fn new_with_owner(
        plan: RuntimeMcpPlan,
        discovery: McpDiscoveryOptions,
        elicitation_owner: Option<Arc<ElicitationOwner>>,
        remote_mcp: Option<Arc<ra_executor::EnvironmentManager>>,
    ) -> Result<Arc<Self>> {
        let shared = McpRuntime::from_plan(plan.into_runtime(), discovery)?;
        Ok(Arc::new(Self {
            shared,
            elicitation_owner,
            remote_mcp,
            oauth_login_invalidation: std::sync::RwLock::new(None),
        }))
    }

    pub(crate) fn set_oauth_login_invalidation(&self, invalidation: oauth::OAuthLoginInvalidation) {
        *self
            .oauth_login_invalidation
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(invalidation);
    }

    /// Reconciles connections with the supplied server registrations.
    pub async fn replace_mcp_servers(
        &self,
        configs: Vec<McpServerConfig>,
    ) -> Result<Vec<McpServerStatus>> {
        self.shared.replace_mcp_servers(configs).await
    }

    pub(crate) async fn replace_mcp_servers_with(
        &self,
        plan: RuntimeMcpPlan,
        commit: impl FnOnce(Box<dyn FnOnce() + '_>) -> bool + Send,
    ) -> Result<bool> {
        self.shared
            .replace_mcp_servers_with(plan.into_runtime(), commit)
            .await
    }

    /// Starts the enabled connections and waits for their outcomes.
    pub async fn connect_all(&self) -> Result<Vec<McpServerStatus>> {
        self.shared.connect_all().await
    }

    /// Starts enabled connections without waiting for their outcomes.
    pub fn start_background(&self) {
        self.shared.start_background();
    }

    /// Reloads connections for the current registry.
    pub async fn reload_mcp_servers(&self) -> Result<Vec<McpServerStatus>> {
        self.shared.reload_mcp_servers().await
    }

    /// Calls a tool outside a model step using the currently published connection.
    pub async fn call_tool_now(
        &self,
        server: &str,
        tool: &str,
        environment_id: Option<&str>,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Map<String, serde_json::Value>>,
        requested_timeout: Option<std::time::Duration>,
    ) -> anyhow::Result<ra_mcp::rmcp::model::CallToolResult> {
        self.shared
            .call_tool_now(
                server,
                tool,
                environment_id,
                arguments,
                meta,
                requested_timeout,
            )
            .await
    }

    /// Reads the current connection snapshots without doing network I/O.
    #[must_use]
    pub fn get_mcp_status(&self) -> Vec<McpServerStatus> {
        self.shared.get_mcp_status()
    }

    /// Retries one or all enabled connections.
    pub async fn reconnect_mcp_server(
        &self,
        name: Option<&str>,
        failed_only: bool,
    ) -> Result<Vec<McpServerStatus>> {
        self.shared.reconnect_mcp_server(name, failed_only).await
    }

    /// Enables a connection or stops and hides its tools.
    pub async fn toggle_mcp_server(
        &self,
        name: &str,
        enabled: bool,
    ) -> Result<Vec<McpServerStatus>> {
        self.shared.toggle_mcp_server(name, enabled).await
    }

    /// Cleans up the current connections in reverse order.
    pub async fn shutdown(&self) -> Result<Vec<McpServerStatus>> {
        self.shared.shutdown().await
    }

    /// Returns original lifecycle errors for host diagnostics.
    #[must_use]
    pub fn errors(&self) -> Vec<(String, &'static str, Arc<Error>)> {
        self.shared.errors()
    }

    pub(crate) async fn hook_tool_infos(
        &self,
        context: &RunContext,
    ) -> Result<Vec<ra_mcp::catalog::McpToolInfo>> {
        Ok(self
            .shared
            .hook_tool_infos(context)
            .await?
            .into_iter()
            .map(hook_catalog::app_tool_info)
            .collect())
    }

    pub(crate) async fn visible_server_names(&self, context: &RunContext) -> Result<Vec<String>> {
        self.shared.visible_server_names(context).await
    }
}

pub(super) fn product_tool(
    tool: Arc<ra_mcp::tool::McpTool>,
    metadata: &McpBindingMetadata,
    catalog: Option<ToolCallBinding>,
) -> approval::ProductMcpTool {
    let policy = CodingBinding::from_metadata(metadata).and_then(|binding| binding.policy.clone());
    approval::ProductMcpTool::new(tool, policy, catalog)
}

#[async_trait]
impl ToolResolver for CodingMcpRuntime {
    fn requires_reserved_tool_names(&self) -> bool {
        self.shared.requires_reserved_tool_names()
    }

    async fn get_tools(
        &self,
        context: &RunContext,
        reserved: &BTreeSet<String>,
    ) -> Result<Vec<Arc<dyn Tool>>> {
        self.shared
            .get_tools_with(context, reserved, |tool, metadata, catalog| {
                Arc::new(product_tool(tool, metadata, catalog))
            })
            .await
    }
}

#[async_trait]
impl McpRuntimeControl for CodingMcpRuntime {
    fn get_mcp_status(&self) -> Vec<McpServerStatus> {
        self.shared.status_with_unavailable()
    }
    fn inventory(&self, name: &str, full: bool) -> BoxFuture<'static, McpServerStatus> {
        self.shared.inventory(name, full)
    }
    async fn reload_mcp_servers(&self) -> std::result::Result<(), JsonRpcErrorObject> {
        self.reload_mcp_servers()
            .await
            .map(|_| ())
            .map_err(|error| JsonRpcErrorObject::internal_error(error.to_string()))
    }
    async fn reconnect_mcp_server(
        &self,
        name: Option<&str>,
        failed_only: bool,
    ) -> std::result::Result<(), JsonRpcErrorObject> {
        self.reconnect_mcp_server(name, failed_only)
            .await
            .map(|_| ())
            .map_err(|_| {
                JsonRpcErrorObject::invalid_request(
                    "MCP reconnect failed: check the configured server name",
                )
            })
    }
    async fn toggle_mcp_server(
        &self,
        name: &str,
        enabled: bool,
    ) -> std::result::Result<(), JsonRpcErrorObject> {
        self.toggle_mcp_server(name, enabled)
            .await
            .map(|_| ())
            .map_err(|_| {
                JsonRpcErrorObject::invalid_request(
                    "MCP toggle failed: check the configured server name",
                )
            })
    }
    async fn shutdown(&self) {
        let _ = self.shutdown().await;
    }
    fn subscribe(&self) -> broadcast::Receiver<McpServerStatus> {
        self.shared.subscribe()
    }
    async fn start_oauth_login(
        &self,
        params: &ra_protocol::server::protocol::McpServerOauthLoginParams,
    ) -> std::result::Result<ra_protocol::server::McpOAuthLoginStart, JsonRpcErrorObject> {
        let name = params.name();
        let (metadata, unavailable) = self.shared.host_binding(name);
        let target = metadata.as_ref().map(|metadata| {
            CodingBinding::from_metadata(metadata).and_then(|binding| binding.login.clone())
        });
        let target = match target {
            Some(Some(target)) => target,
            // The source resolves the server's runtime before logging in; a server left out of
            // the registry has none.
            Some(None) => {
                return Err(JsonRpcErrorObject::invalid_request(format!(
                    "MCP server '{name}' does not support OAuth login."
                )));
            }
            None if unavailable => {
                return Err(JsonRpcErrorObject::internal_error(format!(
                    "failed to resolve MCP server runtime: MCP server '{name}' is not available"
                )));
            }
            None => {
                return Err(JsonRpcErrorObject::invalid_request(format!(
                    "No MCP server named '{name}' found."
                )));
            }
        };
        let invalidation = self
            .oauth_login_invalidation
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        target.start(params, invalidation).await
    }
}

/// The captured product MCP recipient; ordinary tools with the same name remain ordinary tools.
pub(crate) fn hook_tool_name(tool: &dyn Tool) -> Option<&str> {
    let tool = tool as &dyn std::any::Any;
    tool.downcast_ref::<approval::ProductMcpTool>()
        .map(approval::ProductMcpTool::hook_name)
}
