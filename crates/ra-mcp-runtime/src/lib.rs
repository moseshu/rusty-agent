// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Host-independent MCP connection controls built on the Python-compatible lifecycle manager.
//!
//! Registry names are unique because UI commands address names. This does not constrain the
//! framework manager, whose identity remains the server instance. All lifecycle work keeps its
//! manager worker; cancelling a command waiter does not cancel the accepted operation.
//!
//! **Stability**: Evolving. The coding product retains its existing protocol-facing wrapper.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
};

use async_trait::async_trait;
use futures::{
    FutureExt,
    future::{BoxFuture, join_all},
};
use ra_config::McpStartupReadiness;
use ra_core::{
    context::RunContext,
    error::{Error, Result},
    tool::{Tool, ToolResolver},
};
use ra_mcp::{
    McpServer, McpServerManager, McpServerManagerOptions,
    filter::ToolFilter,
    resolver::{McpClientSource, McpToolResolver},
    tool::{
        McpDiscoveryOptions, McpToolCatalog, McpToolCatalogSource, McpToolClientSource,
        discover_catalog_tools,
    },
};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

mod auth;
mod executor_http;
mod live_tool_catalog;
mod registration;
mod startup;
pub mod status;
mod tool_catalog_cache;

pub use auth::{AuthStatusProbe, unavailable_auth_status};
use executor_http::executor_http_params;
pub use ra_mcp::oauth::OAuthConnectionPolicy;
pub use registration::{McpRegistrationContext, config_login_helper_params, http_origin};

/// Resolves an executor-owned route without falling back to the local environment.
#[must_use]
fn remote_environment(
    manager: Option<&ra_executor::EnvironmentManager>,
    id: &str,
) -> Option<Arc<ra_executor::Environment>> {
    manager
        .and_then(|manager| manager.get_environment(id))
        .filter(|environment| environment.is_remote())
}

/// One server's pending forms or URLs are routed to the owner captured when it connects.
pub fn bind_elicitation(
    server: &str,
    route: impl Fn(
        String,
        ra_mcp::client::Elicitation,
    ) -> BoxFuture<'static, ra_mcp::client::ElicitationResponse>
    + Send
    + Sync
    + 'static,
) -> ra_mcp::client::SendElicitation {
    let server = server.to_owned();
    Arc::new(move |elicitation| route(server.clone(), elicitation))
}
use live_tool_catalog::CatalogListing;
use live_tool_catalog::{CatalogBinding, LiveToolCatalog};
use ra_mcp::oauth;
use startup::{DeferredClient, startup_error_display};
use status::{
    McpAuthStatus, McpConnectionStatus as Status, McpServerStartupFailureReason, McpServerStatus,
};
use tool_catalog_cache::CacheKey;
use tool_catalog_cache::{CacheEntry, ToolCatalogCache};

#[cfg(feature = "test-api")]
#[doc(hidden)]
pub use auth::test_api as auth_test_api;

/// Registrations and diagnostic-only servers from a host's resolved configuration.
#[derive(Default)]
pub struct RuntimeMcpPlan {
    /// Servers that have a connection route.
    pub servers: Vec<McpServerConfig>,
    /// Status of servers that have no connection route.
    pub unavailable_status: BTreeMap<String, McpServerStatus>,
}

/// Metadata captured with a registration when a model call binds to it.
#[derive(Clone, Default)]
pub struct McpBindingMetadata {
    /// Plugin that contributed the server, if any.
    pub plugin_id: Option<String>,
    /// Credential-safe HTTP origin, if any.
    pub http_origin: Option<String>,
    /// Whether discovery must use the registered executor connection.
    pub executor_owned: bool,
    /// Host state that travels with the binding, such as tool policy and login context.
    pub host_context: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

/// Uses a request-owned connection set for discovery, as Codex does for status listing.
pub async fn discover_status(
    mut plan: RuntimeMcpPlan,
    live: Option<&McpRuntime>,
    name: Option<&str>,
    full: bool,
) -> Result<Vec<McpServerStatus>> {
    plan.servers
        .retain(|server| name.is_none_or(|name| server.server.name() == name));
    let mut reused = Vec::new();
    let mut to_discover = Vec::new();
    let live_entries = live.map(McpRuntime::entries);
    // Codex reports a thread connection's state only while its published server matches the
    // requested configuration.
    let mut matching = std::collections::BTreeSet::new();
    for mut server in std::mem::take(&mut plan.servers) {
        let live_entry = live_entries.as_ref().and_then(|entries| {
            entries.iter().find(|entry| {
                entry.server.name() == server.server.name()
                    && server.identity.is_some()
                    && entry.identity == server.identity
                    && entry.configured_enabled == server.enabled
            })
        });
        if live_entry.is_some() {
            matching.insert(server.server.name().to_owned());
        }
        let published = live_entry.filter(|_| server.metadata.executor_owned);
        if let Some(entry) = published {
            reused.push(Arc::clone(entry).inventory(full));
        } else {
            server.lazy_startup = false;
            to_discover.push(server);
        }
    }
    plan.servers = to_discover;
    plan.unavailable_status
        .retain(|server, _| name.is_none_or(|name| server == name));
    // A server with no connection route has no transport identity to compare.
    matching.extend(plan.unavailable_status.keys().cloned());
    let runtime = McpRuntime::from_plan(plan, McpDiscoveryOptions::new())?;
    runtime.connect_all().await?;
    let statuses = join_all(
        runtime
            .get_mcp_status()
            .iter()
            .map(|status| runtime.inventory(status.name(), full)),
    )
    .await;
    // Discovery has its own connections. Report lifecycle state from the loaded thread.
    let live_status: BTreeMap<_, _> = live
        .into_iter()
        .flat_map(McpRuntime::get_mcp_status)
        .filter(|status| matching.contains(status.name()))
        .map(|status| (status.name().to_owned(), status.runtime_status()))
        .collect();
    // The statuses are already collected; Codex drops its request-owned connections, and a
    // failure to close them does not fail the listing.
    if let Err(error) = runtime.shutdown().await {
        tracing::warn!(%error, "failed to close MCP status discovery connections");
    }
    let mut statuses: Vec<_> = statuses
        .into_iter()
        .map(|mut status| {
            let connection = live_status.get(status.name()).copied().flatten();
            if let Some(error) = status.startup_error() {
                let error = format!("MCP startup failed: {error}");
                status = status.with_tools(BTreeMap::new(), Some(error));
            }
            status.with_runtime_status(connection)
        })
        .collect();
    statuses.extend(join_all(reused).await);
    Ok(statuses)
}

/// A configured server whose current initialized session can be captured for a model call.
pub trait McpRuntimeServer: McpServer + McpClientSource {}
impl<T: McpServer + McpClientSource> McpRuntimeServer for T {}

/// Explicit product registration, enabled by default with Python's ten-second deadlines.
pub struct McpServerConfig {
    server: Arc<dyn McpRuntimeServer>,
    enabled: bool,
    filter: ToolFilter,
    options: McpServerManagerOptions,
    cached_catalog: Option<McpToolCatalog>,
    lazy_startup: bool,
    automatic_retry: bool,
    identity: Option<String>,
    binding_options: Option<ra_mcp::client::McpClientOptions>,
    metadata: McpBindingMetadata,
    shared_catalog_key: Option<CacheKey>,
    startup_readiness: McpStartupReadiness,
    catalog_listing: Option<CatalogListing>,
    auth_status: Option<Arc<AuthStatusProbe>>,
    oauth: Option<OAuthReuse>,
}

/// The stored OAuth state of a registration, used to decide whether a live connection is reused.
struct OAuthReuse {
    /// OAuth transport owner used to read and apply recovered credentials.
    factory: Arc<oauth::OAuthConnectionFactory>,
    /// The credentials read when the registration was built.
    startup_credentials:
        std::result::Result<Option<oauth::StoredOAuthTokens>, oauth::OAuthSnapshotError>,
}

impl OAuthReuse {
    /// The source's rule: an unchanged registration keeps its connection unless the stored
    /// credentials it manages were removed; otherwise the live connection must already manage
    /// the credentials now stored, so a refresh by that connection does not force a reconnect
    /// while a new login does.
    async fn reusable_for(&self, desired: &Self) -> bool {
        let Ok(desired) = &desired.startup_credentials else {
            return true;
        };
        if self
            .startup_credentials
            .as_ref()
            .is_ok_and(|current| current == desired)
        {
            if desired.is_some() {
                return true;
            }
            return !matches!(
                self.factory.managed_credentials().now_or_never(),
                Some(Some(Some(_)))
            );
        }
        match self.factory.managed_credentials().await {
            Some(live) => live.as_ref() == desired.as_ref(),
            None => false,
        }
    }
}

impl McpServerConfig {
    /// Registers a reconnectable server without opening its transport.
    pub fn new(server: Arc<dyn McpRuntimeServer>) -> Self {
        Self {
            server,
            enabled: true,
            filter: ToolFilter::default(),
            options: McpServerManagerOptions::default(),
            cached_catalog: None,
            lazy_startup: false,
            automatic_retry: false,
            identity: None,
            binding_options: None,
            metadata: McpBindingMetadata::default(),
            shared_catalog_key: None,
            startup_readiness: McpStartupReadiness::Connection,
            catalog_listing: None,
            auth_status: None,
            oauth: None,
        }
    }
    /// The connection identity this registration carries, if any.
    #[must_use]
    pub fn connection_identity(&self) -> Option<&str> {
        self.identity.as_deref()
    }
    /// The registered server's name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.server.name()
    }
    /// Names the connection inputs this registration was built from. A later
    /// [`McpRuntime::replace_mcp_servers`] keeps the live entry of a same-named server whose
    /// identity is unchanged; registrations without an identity are always replaced.
    #[must_use]
    pub fn with_connection_identity(mut self, identity: impl Into<String>) -> Self {
        self.identity = Some(identity.into());
        self
    }
    /// Seeds a complete cache with the configured server's approval, guardrails and filters.
    #[must_use]
    pub fn with_cached_catalog(mut self, catalog: McpToolCatalog) -> Self {
        self.cached_catalog = Some(catalog);
        self
    }
    /// Opts into cached, model-visible lazy startup, disabled by default.
    /// Deferring a first startup from a host-provided cache is a product extension.
    #[must_use]
    pub const fn with_lazy_startup(mut self, enabled: bool) -> Self {
        self.lazy_startup = enabled;
        self
    }
    /// Opts into shared startup recovery on discovery or invocation, disabled by default.
    /// This product extension adapts Codex Apps' one-to-thirty-second exponential backoff.
    #[must_use]
    pub const fn with_automatic_retry(mut self, enabled: bool) -> Self {
        self.automatic_retry = enabled;
        self
    }
    /// Selects its initial enabled state.
    #[must_use]
    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    /// Selects a per-run tool filter.
    #[must_use]
    pub fn with_filter(mut self, filter: ToolFilter) -> Self {
        self.filter = filter;
        self
    }
    /// Captures product request deadlines and tool approval policy independently of the
    /// reusable connection. Previously discovered tools retain their captured policy.
    #[must_use]
    pub fn with_binding_options(mut self, options: ra_mcp::client::McpClientOptions) -> Self {
        self.binding_options = Some(options);
        self
    }
    /// Selects independent connect and cleanup deadlines. Scheduling and failure isolation are
    /// product-owned; the remaining manager policy switches are not used by this registry.
    #[must_use]
    pub fn with_lifecycle_options(mut self, options: McpServerManagerOptions) -> Self {
        self.options = options;
        self
    }
    /// Whether the configuration enables this registration.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    /// Captures host metadata alongside the connection and tool binding.
    pub fn set_metadata(&mut self, metadata: McpBindingMetadata) {
        self.metadata = metadata;
    }

    /// The registration's captured host metadata.
    #[must_use]
    pub const fn metadata(&self) -> &McpBindingMetadata {
        &self.metadata
    }

    /// Sets startup readiness and the source's discovery and cache policy.
    fn set_catalog_policy(
        &mut self,
        readiness: McpStartupReadiness,
        listing: CatalogListing,
        key: Option<CacheKey>,
    ) {
        self.startup_readiness = readiness;
        self.catalog_listing = Some(listing);
        self.shared_catalog_key = key;
    }

    /// Refreshes a listed catalog when its server sends a `tools/list_changed` notification.
    pub fn enable_catalog_refresh(&mut self) {
        if let Some(listing) = &mut self.catalog_listing {
            listing.refresh_after_notification = true;
        }
    }

    /// Sets the server's stored credentials probe and connection recovery inputs independently.
    pub fn set_auth_status(&mut self, probe: Arc<AuthStatusProbe>) {
        self.auth_status = Some(probe);
    }

    /// Captures OAuth credentials and their owner for runtime reconciliation.
    fn set_oauth(&mut self, oauth: Option<OAuthReuse>) {
        self.oauth = oauth;
    }
}

#[derive(Clone)]
enum CatalogCallBinding {
    Live(CatalogBinding),
    Startup(Arc<DeferredClient>),
}

impl CatalogCallBinding {
    fn server_name(&self) -> &str {
        match self {
            Self::Live(binding) => binding.snapshot.catalog.server_name(),
            Self::Startup(binding) => binding.entry.server.name(),
        }
    }
}

/// The catalog revision or pending startup captured by one advertised tool.
#[derive(Clone)]
pub struct ToolCallBinding(CatalogCallBinding);

impl ToolCallBinding {
    fn server_name(&self) -> &str {
        self.0.server_name()
    }

    /// False when a live tool's catalog has changed since it was advertised.
    #[must_use]
    pub fn is_current(&self) -> bool {
        !matches!(&self.0, CatalogCallBinding::Live(catalog) if !catalog.is_current())
    }

    /// Rejects a call if its advertised declaration no longer belongs to the live catalog.
    pub fn check_current(&self, tool: &ra_mcp::tool::McpTool) -> Result<()> {
        if self.is_current() {
            return Ok(());
        }
        let info = tool.info();
        Err(Error::tool(
            ra_core::error::ToolErrorKind::ExecutionFailed,
            tool.origin().name(),
            format!(
                "tool call rejected because the catalog changed after `{}/{}` was prepared",
                ra_mcp::catalog::safe_server_name(info.server_name()),
                info.tool().name,
            ),
        ))
    }

    /// Resolves a startup binding before the host applies its tool policy.
    pub async fn prepare_startup(
        &self,
        advertised: &ra_mcp::tool::McpTool,
        context: &ra_core::tool::ToolContext<'_>,
    ) -> Result<Option<PreparedTool>> {
        match &self.0 {
            CatalogCallBinding::Startup(client) => {
                client.prepare_tool(advertised, context).await.map(Some)
            }
            CatalogCallBinding::Live(_) => Ok(None),
        }
    }
}

/// A tool and its current binding after deferred startup.
pub struct PreparedTool {
    tool: Arc<ra_mcp::tool::McpTool>,
    metadata: McpBindingMetadata,
    binding: Option<ToolCallBinding>,
}

impl PreparedTool {
    /// Transfers the prepared tool and the metadata and catalog guard from the same snapshot.
    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        Arc<ra_mcp::tool::McpTool>,
        McpBindingMetadata,
        Option<ToolCallBinding>,
    ) {
        (self.tool, self.metadata, self.binding)
    }
}

struct Entry {
    server: Arc<dyn McpRuntimeServer>,
    manager: McpServerManager,
    view: Mutex<BindingView>,
    identity: Option<String>,
    configured_enabled: bool,
    operation: tokio::sync::Mutex<()>,
    state: Mutex<EntryState>,
    changes: broadcast::Sender<McpServerStatus>,
    lazy_startup: bool,
    automatic_retry: bool,
    startup_trigger: watch::Sender<bool>,
    shared_catalog: Option<Arc<CacheEntry>>,
    oauth: Option<OAuthReuse>,
}

/// The source's per-step view is separate from connection identity and lifecycle ownership.
#[derive(Clone)]
struct BindingView {
    filter: ToolFilter,
    options: Option<ra_mcp::client::McpClientOptions>,
    metadata: McpBindingMetadata,
    startup_readiness: McpStartupReadiness,
    catalog_listing: Option<CatalogListing>,
    auth_status: Option<Arc<AuthStatusProbe>>,
}
impl BindingView {
    fn client(&self, client: ra_mcp::client::McpClient) -> ra_mcp::client::McpClient {
        match &self.options {
            Some(options) => client.with_binding_options(options.clone()),
            None => client,
        }
    }
    fn catalog(&self, catalog: McpToolCatalog) -> McpToolCatalog {
        match &self.options {
            Some(options) => catalog.with_binding_options(options.clone()),
            None => catalog,
        }
    }
}
type StartupResult = std::result::Result<ra_mcp::client::McpClient, Arc<Error>>;
type StartupAttempt = watch::Receiver<Option<StartupResult>>;
struct EntryState {
    enabled: bool,
    generation: u64,
    status: Status,
    failure: Option<(&'static str, Arc<Error>)>,
    failure_reason: Option<McpServerStartupFailureReason>,
    cleanup_failed: bool,
    tools_error: Option<Arc<Error>>,
    cached_catalog: Option<McpToolCatalog>,
    catalog_ticket: Option<u64>,
    live_tool_catalog: Arc<LiveToolCatalog>,
    stopped: bool,
    epoch: u64,
    pending: Option<StartupAttempt>,
    startup_cancel: CancellationToken,
    consecutive_failures: u32,
    retry_not_before: Option<tokio::time::Instant>,
}

struct PublishedServers {
    entries: Arc<Vec<Arc<Entry>>>,
    unavailable_status: BTreeMap<String, McpServerStatus>,
}

/// A host-owned MCP connection registry and per-model-call tool resolver.
/// The host must await shutdown while its Tokio runtime is still alive.
pub struct McpRuntime {
    // Readers capture one published set; replacement publishes a new one under `registry`.
    servers: std::sync::RwLock<PublishedServers>,
    changes: broadcast::Sender<McpServerStatus>,
    discovery: McpDiscoveryOptions,
    tool_catalog_cache: ToolCatalogCache,
    registry: Arc<tokio::sync::Mutex<()>>,
    // Whether the host has asked for startup; replacement starts new entries only after that.
    started: std::sync::atomic::AtomicBool,
}
impl McpRuntime {
    /// Creates a name-addressed registry; duplicates fail before any connection opens.
    pub fn new(configs: Vec<McpServerConfig>, discovery: McpDiscoveryOptions) -> Result<Arc<Self>> {
        Self::from_plan(
            RuntimeMcpPlan {
                servers: configs,
                ..RuntimeMcpPlan::default()
            },
            discovery,
        )
    }

    /// Creates a registry from registrations and their unavailable server diagnostics.
    pub fn from_plan(plan: RuntimeMcpPlan, discovery: McpDiscoveryOptions) -> Result<Arc<Self>> {
        validate_configs(&plan.servers)?;
        let (changes, _) = broadcast::channel(256);
        let tool_catalog_cache = ToolCatalogCache::default();
        let entries = plan
            .servers
            .into_iter()
            .map(|config| Entry::new(config, changes.clone(), &tool_catalog_cache, false))
            .collect();
        Ok(Arc::new(Self {
            servers: std::sync::RwLock::new(PublishedServers {
                entries: Arc::new(entries),
                unavailable_status: plan.unavailable_status,
            }),
            changes,
            discovery,
            tool_catalog_cache,
            registry: Arc::new(tokio::sync::Mutex::new(())),
            started: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    fn entries(&self) -> Arc<Vec<Arc<Entry>>> {
        self.servers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .clone()
    }

    /// Reconciles the registry with a new set of registrations, as the source's connection set
    /// does on refresh. A same-named enabled server with an unchanged connection identity keeps
    /// its healthy connection or compatible pending startup and takes the new binding policy; every
    /// other previous entry is stopped and released, and new entries start in the background
    /// once the host has started the runtime. Order follows `configs`. Each server's failure
    /// stays its own; the accepted replacement finishes even if the caller stops waiting.
    pub async fn replace_mcp_servers(
        &self,
        configs: Vec<McpServerConfig>,
    ) -> Result<Vec<McpServerStatus>> {
        self.replace_mcp_servers_with(
            RuntimeMcpPlan {
                servers: configs,
                ..RuntimeMcpPlan::default()
            },
            |publish| {
                publish();
                true
            },
        )
        .await?;
        Ok(self.get_mcp_status())
    }

    /// Lets the thread publish the registry and the configuration that produced it together.
    /// The callback returns false if a newer configuration already owns publication.
    pub async fn replace_mcp_servers_with(
        &self,
        plan: RuntimeMcpPlan,
        commit: impl FnOnce(Box<dyn FnOnce() + '_>) -> bool + Send,
    ) -> Result<bool> {
        validate_configs(&plan.servers)?;
        // Hold the registry from reading the current set until the replaced entries are stopped,
        // so concurrent replacements and lifecycle commands see one consistent set.
        let registry = Arc::clone(&self.registry).lock_owned().await;
        let previous = self.entries();
        let mut retained = std::collections::HashSet::new();
        let mut next = Vec::with_capacity(plan.servers.len());
        let mut added = Vec::new();
        let mut view_updates = Vec::new();
        for config in plan.servers {
            // A registration enabled by configuration again gets a fresh entry; a runtime toggle
            // of a retained entry survives the refresh.
            let mut existing = (config.enabled && config.identity.is_some())
                .then(|| {
                    previous.iter().find(|entry| {
                        entry.configured_enabled
                            && entry.server.name() == config.server.name()
                            && entry.identity == config.identity
                            && entry.can_reuse(&config)
                    })
                })
                .flatten();
            let mut runtime_disabled = false;
            if let Some(entry) = existing
                && let Some(disabled) = entry.oauth_replacement_state()
                && let (Some(current), Some(desired)) = (&entry.oauth, &config.oauth)
                && !current.reusable_for(desired).await
            {
                runtime_disabled = disabled;
                existing = None;
            }
            if let Some(entry) = existing {
                view_updates.push((
                    entry.clone(),
                    BindingView {
                        filter: config.filter,
                        options: config.binding_options,
                        metadata: config.metadata,
                        startup_readiness: config.startup_readiness,
                        catalog_listing: config.catalog_listing,
                        auth_status: config.auth_status,
                    },
                ));
                retained.insert(Arc::as_ptr(entry).addr());
                next.push(entry.clone());
            } else {
                let entry = Entry::new(
                    config,
                    self.changes.clone(),
                    &self.tool_catalog_cache,
                    runtime_disabled,
                );
                added.push(entry.clone());
                next.push(entry);
            }
        }
        let removed = previous
            .iter()
            .filter(|entry| !retained.contains(&Arc::as_ptr(entry).addr()))
            .cloned()
            .collect::<Vec<_>>();
        let started = self.started.load(std::sync::atomic::Ordering::Acquire);
        let applied = commit(Box::new(|| {
            // Publish before the old entries are stopped so no model call captures a removed one.
            let mut servers = self.servers.write().unwrap_or_else(PoisonError::into_inner);
            for (entry, view) in view_updates {
                *entry.view.lock().unwrap_or_else(PoisonError::into_inner) = view;
            }
            *servers = PublishedServers {
                entries: Arc::new(next),
                unavailable_status: plan.unavailable_status,
            };
        }));
        if !applied {
            return Ok(false);
        }
        tokio::spawn(async move {
            let _registry = registry;
            let mut failure = None;
            for result in
                join_all(removed.into_iter().map(|entry| run(entry, Operation::Stop))).await
            {
                if let Err(error) = result {
                    failure.get_or_insert(error);
                }
            }
            if started {
                for entry in &added {
                    entry.start_background();
                }
            }
            failure.map_or(Ok(()), Err)
        })
        .await
        .map_err(|error| Error::config("MCP registry replacement failed").with_source(error))??;
        Ok(true)
    }

    /// Connects enabled servers concurrently, retaining each server's independent outcome.
    pub async fn connect_all(&self) -> Result<Vec<McpServerStatus>> {
        self.started
            .store(true, std::sync::atomic::Ordering::Release);
        self.apply(None, Operation::Connect).await
    }

    /// Schedules shared startup without making thread preparation wait for network I/O.
    /// A usable catalog defers transport startup until invocation; otherwise discovery waits
    /// for this attempt. Preparing another thread reuses startup and respects recovery backoff.
    pub fn start_background(&self) {
        self.started
            .store(true, std::sync::atomic::Ordering::Release);
        for entry in self.entries().iter() {
            entry.start_background();
        }
    }

    /// Reconciles the installed registry, retaining healthy and pending connections. A host with
    /// immutable registrations has no changed transport identity to replace on reload.
    pub async fn reload_mcp_servers(&self) -> Result<Vec<McpServerStatus>> {
        self.apply(None, Operation::Reload).await
    }

    /// Calls `tool` on the server registered as `server` with its current connection, without
    /// waiting for it to start: Codex's `McpRuntime::latest_call_tool` with `wait_for_server`
    /// false, for callers outside a model step such as MCP hooks.
    ///
    /// The checks follow Codex's `McpConnectionSet::call_tool`: an unknown server (a disabled
    /// one included, as Codex's connection set holds enabled servers only), a server in another
    /// environment than `environment_id`, a tool the server's filter excludes, and a server that
    /// is not connected are refused before any request is sent. The deadline is the
    /// shorter of the server's tool timeout and `requested_timeout`.
    ///
    /// # Differences from Codex
    ///
    /// - Every product server runs in the local environment, so any other `environment_id` is
    ///   refused.
    /// - A dynamic tool filter needs a run to evaluate, which a call outside a model step has
    ///   not; such a tool is refused rather than called unchecked. Codex filters are static.
    /// - Codex strips its host-owned entitlement key from `meta`; the product has no such key.
    /// - The product client checks the arguments against the required properties of the tool's
    ///   cached schema before sending, as it does for every call; Codex sends them as they are and
    ///   lets the server refuse them. Either way the call fails, with a different message.
    ///
    /// # Errors
    ///
    /// The refusals above, the request's failure, or its deadline passing.
    pub async fn call_tool_now(
        &self,
        server: &str,
        tool: &str,
        environment_id: Option<&str>,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Map<String, serde_json::Value>>,
        requested_timeout: Option<std::time::Duration>,
    ) -> anyhow::Result<ra_mcp::rmcp::model::CallToolResult> {
        let entries = self.entries();
        // Codex's connection set holds enabled servers only, so a disabled one is unknown to it.
        let entry = entries
            .iter()
            .find(|entry| {
                entry.server.name() == server
                    && entry
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .enabled
            })
            .ok_or_else(|| anyhow::anyhow!("unknown MCP server '{server}'"))?;
        if let Some(environment_id) = environment_id
            && environment_id != ra_executor::LOCAL_ENVIRONMENT_ID
        {
            anyhow::bail!(
                "MCP server `{server}` is running in environment `{}`, expected `{environment_id}`",
                ra_executor::LOCAL_ENVIRONMENT_ID
            );
        }
        let view = entry.binding_view();
        let allowed = match &view.filter {
            ToolFilter::Static(filter) => filter.allows(tool),
            _ => false,
        };
        if !allowed {
            anyhow::bail!("tool '{tool}' is disabled for MCP server '{server}'");
        }
        let connected = {
            let state = entry.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.enabled && !state.stopped && state.status == Status::Connected
        };
        let client = connected
            .then(|| entry.server.current_client().ok())
            .flatten()
            .map(|client| view.client(client))
            .ok_or_else(|| anyhow::anyhow!("MCP server '{server}' is not connected"))?;
        if client.is_closed() {
            anyhow::bail!("MCP server '{server}' is not connected");
        }
        let call = client.call_tool(tool, arguments, meta);
        let result = match requested_timeout {
            Some(deadline) => tokio::time::timeout(deadline, call)
                .await
                .map_err(|_| anyhow::anyhow!("timed out after {deadline:?}"))
                .and_then(|result| result.map_err(anyhow::Error::from)),
            None => call.await.map_err(anyhow::Error::from),
        };
        result.map_err(|error| error.context(format!("tool call failed for `{server}/{tool}`")))
    }

    /// Reads detached connection snapshots without network I/O or lifecycle locks.
    #[must_use]
    pub fn get_mcp_status(&self) -> Vec<McpServerStatus> {
        self.entries()
            .iter()
            .map(|entry| entry.snapshot())
            .collect()
    }

    /// Retries one or all enabled servers; failed-only defaults belong to the caller's API.
    pub async fn reconnect_mcp_server(
        &self,
        name: Option<&str>,
        failed_only: bool,
    ) -> Result<Vec<McpServerStatus>> {
        self.apply(name, Operation::Reconnect(failed_only)).await
    }

    /// Enables and connects a server, or hides its tools and cleans its owning worker.
    pub async fn toggle_mcp_server(
        &self,
        name: &str,
        enabled: bool,
    ) -> Result<Vec<McpServerStatus>> {
        self.apply(Some(name), Operation::Toggle(enabled)).await
    }

    /// Cleans connections in reverse registry order, recording failures and keeping ownership.
    pub async fn shutdown(&self) -> Result<Vec<McpServerStatus>> {
        let entries = self.entries();
        let registry = self.registry.clone();
        tokio::spawn(async move {
            let _registry = registry.lock().await;
            for entry in entries.iter().rev() {
                run(entry.clone(), Operation::Stop).await?;
            }
            Ok::<(), Error>(())
        })
        .await
        .map_err(|error| Error::config("MCP shutdown task failed").with_source(error))??;
        Ok(self.get_mcp_status())
    }

    /// Original lifecycle failures for host diagnostics, including their phase and source.
    #[must_use]
    pub fn errors(&self) -> Vec<(String, &'static str, Arc<Error>)> {
        self.entries()
            .iter()
            .filter_map(|entry| {
                let state = entry.state.lock().unwrap_or_else(PoisonError::into_inner);
                state
                    .failure
                    .as_ref()
                    .map(|(phase, error)| (entry.server.name().to_owned(), *phase, error.clone()))
                    .or_else(|| {
                        state.tools_error.as_ref().map(|error| {
                            (entry.server.name().to_owned(), "tools/list", error.clone())
                        })
                    })
            })
            .collect()
    }

    async fn apply(
        &self,
        name: Option<&str>,
        operation: Operation,
    ) -> Result<Vec<McpServerStatus>> {
        let targets: Vec<_> = self
            .entries()
            .iter()
            .filter(|entry| name.is_none_or(|name| entry.server.name() == name))
            .cloned()
            .collect();
        if name.is_some() && targets.is_empty() {
            return Err(Error::config("No MCP server with the requested name found"));
        }
        let registry = self.registry.clone();
        tokio::spawn(async move {
            let _registry = registry.lock().await;
            for result in join_all(targets.into_iter().map(|entry| run(entry, operation))).await {
                result?;
            }
            Ok::<(), Error>(())
        })
        .await
        .map_err(|error| Error::config("MCP registry operation failed").with_source(error))??;
        Ok(self.get_mcp_status())
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Connect,
    Reload,
    Reconnect(bool),
    Toggle(bool),
    Stop,
}

async fn run(entry: Arc<Entry>, operation: Operation) -> Result<()> {
    // The task owns the accepted command even if its caller disconnects or drops its future.
    tokio::spawn(async move {
        let operation_guard = entry.operation.lock().await;
        let outcome = std::panic::AssertUnwindSafe(entry.operate(operation))
            .catch_unwind()
            .await;
        let pending = if let Ok(pending) = outcome {
            pending
        } else {
            entry.fail(
                "runtime",
                Arc::new(Error::config("MCP runtime operation panicked")),
            );
            None
        };
        // Startup uses the same operation lock. Release command admission before joining it.
        drop(operation_guard);
        if let Some(mut pending) = pending {
            while pending.borrow().is_none() {
                if pending.changed().await.is_err() {
                    break;
                }
            }
        }
    })
    .await
    .map_err(|error| Error::config("MCP control task failed").with_source(error))
}

fn validate_configs(configs: &[McpServerConfig]) -> Result<()> {
    let mut names = BTreeSet::new();
    for config in configs {
        if !names.insert(config.server.name().to_owned()) {
            return Err(Error::config("MCP runtime server names must be unique"));
        }
        if config
            .cached_catalog
            .as_ref()
            .is_some_and(|catalog| catalog.server_name() != config.server.name())
        {
            return Err(Error::config(
                "cached MCP catalog belongs to a different server",
            ));
        }
    }
    Ok(())
}

impl Entry {
    fn new(
        config: McpServerConfig,
        changes: broadcast::Sender<McpServerStatus>,
        tool_catalog_cache: &ToolCatalogCache,
        runtime_disabled: bool,
    ) -> Arc<Self> {
        let shared_catalog = config
            .shared_catalog_key
            .map(|key| tool_catalog_cache.entry(key));
        let enabled = config.enabled && !runtime_disabled;
        let server: Arc<dyn McpServer> = config.server.clone();
        let options = config
            .options
            .with_connect_in_parallel(true)
            .with_strict(false)
            .with_drop_failed_servers(true)
            .with_suppress_cancelled_error(false);
        Arc::new(Self {
            server: config.server,
            shared_catalog,
            manager: McpServerManager::with_options([server], options),
            view: Mutex::new(BindingView {
                filter: config.filter,
                options: config.binding_options,
                metadata: config.metadata,
                startup_readiness: config.startup_readiness,
                catalog_listing: config.catalog_listing,
                auth_status: config.auth_status,
            }),
            identity: config.identity,
            oauth: config.oauth,
            configured_enabled: config.enabled,
            operation: tokio::sync::Mutex::new(()),
            state: Mutex::new(EntryState {
                enabled,
                generation: 0,
                status: if enabled {
                    Status::NotStarted
                } else {
                    Status::Disabled
                },
                failure: None,
                failure_reason: None,
                cleanup_failed: false,
                tools_error: None,
                cached_catalog: config.cached_catalog,
                catalog_ticket: None,
                live_tool_catalog: Arc::default(),
                stopped: false,
                epoch: 0,
                pending: None,
                startup_cancel: CancellationToken::new(),
                consecutive_failures: 0,
                retry_not_before: None,
            }),
            changes,
            lazy_startup: config.lazy_startup,
            automatic_retry: config.automatic_retry,
            startup_trigger: watch::channel(false).0,
        })
    }
    fn inventory(self: Arc<Self>, full: bool) -> BoxFuture<'static, McpServerStatus> {
        let entry = self;
        let (mut status, generation) = entry.snapshot_with_generation();
        let view = entry.binding_view();
        let auth_status = view.auth_status.clone();
        status = status.with_http_origin(view.metadata.http_origin.clone());
        if let Some(plugin_id) = &view.metadata.plugin_id {
            status = status.with_plugin_id(plugin_id.clone());
        }
        let client = entry
            .ready()
            .then(|| entry.server.current_client().ok())
            .flatten()
            .map(|client| view.client(client));
        let (live, cancel, enabled) = {
            let state = entry.state.lock().unwrap_or_else(PoisonError::into_inner);
            (
                state.live_tool_catalog.clone(),
                state.startup_cancel.clone(),
                state.enabled,
            )
        };
        let auth_cancel = cancel.clone();
        let auth_entry = Arc::clone(&entry);
        let inventory = async move {
            if entry.snapshot_with_generation().1 != generation {
                return entry.snapshot();
            }
            let Some(client) = client else {
                return status;
            };
            let info = client.server_initialize_result();
            let status = status.with_server_info(
                serde_json::to_value(&info.server_info).unwrap_or_default(),
                serde_json::to_value(&info.capabilities).unwrap_or_default(),
            );
            let tools = match view.catalog_listing {
                Some(listing) => {
                    let result = tokio::select! {
                        biased;
                        () = cancel.cancelled() => return entry.snapshot(),
                        result = live.get(&client, listing) => result,
                    };
                    match result {
                        Ok(catalog) => {
                            let Some((catalog, _)) =
                                entry.record_catalog(generation, &cancel, &view, &client, catalog)
                            else {
                                return entry.snapshot();
                            };
                            Ok(catalog.tools())
                        }
                        Err(error) => Err(error),
                    }
                }
                None => client.list_tools().await,
            };
            let status = match tools {
                Ok(tools) => status.with_tools(
                    tools
                        .into_iter()
                        .map(|tool| {
                            (
                                tool.name.to_string(),
                                serde_json::to_value(tool).unwrap_or_default(),
                            )
                        })
                        .collect(),
                    None,
                ),
                Err(error) => status.with_tools(BTreeMap::new(), Some(error.to_string())),
            };
            let status = if full {
                let resources = catalogs(&client).await.unwrap_or_default();
                status.with_resources(resources.0, resources.1)
            } else {
                status
            };
            let current_generation = entry
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .generation;
            if current_generation == generation {
                status
            } else {
                entry.snapshot()
            }
        };
        async move {
            let auth = inventory_auth_status(auth_status.as_deref(), enabled, &auth_cancel);
            let (status, auth) = futures::join!(inventory, auth);
            if auth_cancel.is_cancelled() {
                return auth_entry.invalidated_inventory(auth_status.as_deref());
            }
            with_attempted_auth_status(status, auth)
        }
        .boxed()
    }
    fn invalidated_inventory(&self, probe: Option<&AuthStatusProbe>) -> McpServerStatus {
        let status = self.snapshot();
        let Some(probe) = probe else {
            return status;
        };
        let enabled = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .enabled;
        status.with_auth_status(probe.invalidated_status(enabled))
    }
    fn filter(&self) -> ToolFilter {
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .filter
            .clone()
    }
    fn binding_view(&self) -> BindingView {
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
    /// A new registration can carry the runtime toggle after the old worker is cleaned up.
    fn oauth_replacement_state(&self) -> Option<bool> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        (!state.cleanup_failed).then_some(!state.enabled)
    }

    fn can_reuse(&self, desired: &McpServerConfig) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // Runtime disable survives config refresh. A failed cleanup must keep its manager
        // worker so refresh cannot open another transport over unconfirmed cleanup.
        if !state.enabled || state.cleanup_failed {
            return true;
        }
        if state.stopped
            || self
                .binding_view()
                .catalog_listing
                .is_some_and(|listing| listing.refresh_after_notification)
                != desired
                    .catalog_listing
                    .is_some_and(|listing| listing.refresh_after_notification)
        {
            return false;
        }
        // A contended read retains the last known credentials and startup outcome.
        if desired.oauth.as_ref().is_some_and(|oauth| {
            oauth.startup_credentials == Err(oauth::OAuthSnapshotError::Contended)
        }) && self
            .oauth
            .as_ref()
            .is_some_and(|oauth| matches!(oauth.startup_credentials, Ok(Some(_))))
            && state.failure.as_ref().is_some_and(|(phase, error)| {
                *phase == "connect" && startup::authentication_required(error)
            })
        {
            return true;
        }
        if state.status == Status::Connected {
            return self
                .server
                .current_client()
                .is_ok_and(|client| !client.is_closed());
        }
        if let Some(pending) = &state.pending {
            return pending.borrow().is_none()
                && !self.startup_is_dormant()
                && !state.startup_cancel.is_cancelled()
                && self.manager.connect_timeout() == desired.options.connect_timeout();
        }
        state.status == Status::NotStarted
            && self.manager.connect_timeout() == desired.options.connect_timeout()
    }
    fn snapshot(&self) -> McpServerStatus {
        self.snapshot_with_generation().0
    }
    fn snapshot_with_generation(&self) -> (McpServerStatus, u64) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let disconnected = state.status == Status::Connected
            && self
                .server
                .current_client()
                .map_or(true, |client| client.is_closed());
        if disconnected {
            state.status = Status::Failed;
            state.generation = state.generation.wrapping_add(1);
            state.failure = Some((
                "session",
                Arc::new(Error::config("MCP transport disconnected")),
            ));
        }
        let authentication = match &state.failure {
            Some(("connect", error)) if startup::authentication_required(error) => {
                Some(state.failure_reason)
            }
            _ => None,
        };
        // The source reports a startup authentication failure as its own connection state.
        let runtime_status = if state.status == Status::Failed && authentication.is_some() {
            Status::AuthenticationRequired
        } else {
            state.status
        };
        let mut status = McpServerStatus::new(self.server.name(), runtime_status);
        if let Some((phase, error)) = &state.failure {
            status = status
                .with_lifecycle_failure(*phase, error.code())
                .with_startup_error(match authentication {
                    Some(reason) => {
                        startup::authentication_error_display(self.server.name(), reason)
                    }
                    None => startup_error_display(
                        self.server.name(),
                        self.manager.connect_timeout(),
                        phase,
                        error,
                    ),
                });
            if let Some(Some(reason)) = authentication {
                status = status.with_startup_failure_reason(reason);
            }
        }
        if let Some(error) = &state.tools_error {
            status = status.with_tools(BTreeMap::new(), Some(error.to_string()));
        }
        let generation = state.generation;
        drop(state);
        if disconnected {
            let _ = self.changes.send(status.clone());
        }
        (status, generation)
    }
    fn publish(&self, status: Status) {
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.status = status;
            state.generation = state.generation.wrapping_add(1);
        }
        let _ = self.changes.send(self.snapshot());
    }
    fn fail(&self, phase: &'static str, error: Arc<Error>) {
        self.fail_with_reason(phase, error, None);
    }
    fn fail_with_reason(
        &self,
        phase: &'static str,
        error: Arc<Error>,
        reason: Option<McpServerStartupFailureReason>,
    ) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.failure_reason = reason;
        let status = if !state.enabled {
            Status::Disabled
        } else if error.is_cancelled() {
            Status::Cancelled
        } else {
            Status::Failed
        };
        state.failure = Some((phase, error));
        drop(state);
        self.publish(status);
    }
    fn record_catalog(
        &self,
        generation: u64,
        cancel: &CancellationToken,
        view: &BindingView,
        client: &ra_mcp::client::McpClient,
        mut catalog: McpToolCatalog,
    ) -> Option<(McpToolCatalog, Option<CatalogBinding>)> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if cancel.is_cancelled() || state.generation != generation {
            return None;
        }
        let binding = view.catalog_listing.and_then(|listing| {
            // Capture the declarations and the binding from the same publication.
            let live = &state.live_tool_catalog;
            let snapshot = live.latest()?;
            catalog = view.catalog(snapshot.catalog.clone());
            listing.refresh_after_notification.then(|| CatalogBinding {
                live: live.clone(),
                snapshot,
            })
        });
        // An existing entry retains the last live catalog even if sharing is disallowed.
        state.cached_catalog = Some(catalog.clone());
        if let Some(cache) = &self.shared_catalog
            && let Some(ticket) = state.catalog_ticket.take()
        {
            cache.publish_if_newest(
                ticket,
                client,
                &catalog,
                view.catalog_listing
                    .is_some_and(|listing| listing.refresh_after_notification),
            );
        }
        state.tools_error = None;
        Some((catalog, binding))
    }
    fn clear_diagnostics(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.failure = None;
        state.failure_reason = None;
        state.tools_error = None;
    }
    fn ready(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.enabled && state.status == Status::Connected
    }
    /// Whether the completed startup failed because the server required authentication, as
    /// the snapshot reports it.
    fn authentication_failed(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.enabled
            && !state.stopped
            && state.status == Status::Failed
            && matches!(&state.failure, Some(("connect", error)) if startup::authentication_required(error))
    }
    async fn cleanup(&self) -> bool {
        let retained_cleanup_failure = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cleanup_failed;
        let previous = self
            .manager
            .errors()
            .first()
            .map(|(_, error)| error.clone());
        let result = self.manager.cleanup_all().await;
        let error = result.err().or_else(|| {
            self.manager
                .errors()
                .into_iter()
                .map(|(_, error)| error)
                .find(|error| {
                    retained_cleanup_failure
                        || previous.as_ref().is_none_or(|old| !Arc::ptr_eq(old, error))
                })
        });
        if let Some(error) = error {
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .cleanup_failed = true;
            self.fail("cleanup", error);
            false
        } else {
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .cleanup_failed = false;
            true
        }
    }
    async fn operate(self: &Arc<Self>, operation: Operation) -> Option<StartupAttempt> {
        let _ = self.snapshot();
        let (enabled, status, pending) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Operation::Toggle(enabled) = operation {
                state.enabled = enabled;
            }
            if matches!(operation, Operation::Connect | Operation::Toggle(true)) {
                state.stopped = false;
            }
            (state.enabled, state.status, state.pending.clone())
        };
        if matches!(operation, Operation::Stop | Operation::Toggle(false)) {
            self.invalidate_startup(true);
            self.clear_diagnostics();
            self.publish(if enabled {
                Status::NotStarted
            } else {
                Status::Disabled
            });
            if self.cleanup().await {
                self.clear_diagnostics();
                self.publish(if enabled {
                    Status::NotStarted
                } else {
                    Status::Disabled
                });
            }
            return None;
        }
        if !enabled
            || (matches!(operation, Operation::Reconnect(true))
                && !matches!(status, Status::Failed | Status::Cancelled))
        {
            return None;
        }
        if matches!(operation, Operation::Connect | Operation::Reload) {
            if status == Status::Connected {
                return None;
            }
            if pending.is_some() {
                return if self.startup_is_dormant() {
                    None
                } else {
                    pending
                };
            }
        }
        if matches!(operation, Operation::Toggle(true)) && status == Status::Connected {
            return None;
        }
        if matches!(operation, Operation::Reconnect(_) | Operation::Toggle(true)) {
            self.invalidate_startup(false);
        }
        if matches!(operation, Operation::Connect | Operation::Reload)
            && status == Status::NotStarted
            && self.lazy_startup
        {
            let can_defer = self
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .cached_catalog
                .as_ref()
                .is_some_and(|catalog| catalog.allows_deferred_startup(&self.filter()));
            if can_defer {
                let pending = self.launch_startup(true, false);
                return if self.startup_is_dormant() {
                    None
                } else {
                    pending
                };
            }
        }
        self.launch_explicit_startup(matches!(operation, Operation::Reconnect(_)))
    }

    async fn connect_now(&self, force: bool) {
        let status = self.snapshot().runtime_status();
        if status == Some(Status::Connected) && !force {
            return;
        }
        self.clear_diagnostics();
        self.publish(Status::Starting);
        let cleanup_failed = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cleanup_failed;
        if (cleanup_failed || !matches!(status, Some(Status::NotStarted | Status::Disabled)))
            && !self.cleanup().await
        {
            return;
        }
        let fetch = self
            .shared_catalog
            .as_ref()
            .map(|cache| (cache, cache.begin_fetch()));
        let result = self.manager.connect_all().await;
        if let Some(error) = result.err().or_else(|| {
            self.manager
                .errors()
                .first()
                .map(|(_, error)| error.clone())
        }) {
            // As in the source, only an authentication failure reads the stored credentials,
            // which tell a rejected login apart from one that never happened.
            let reason = match self.binding_view().auth_status {
                Some(probe) if startup::authentication_required(&error) => {
                    auth::startup_failure_reason(probe.stored_auth_state().await, true)
                }
                _ => None,
            };
            self.fail_with_reason("connect", error, reason);
        } else {
            let catalog_ticket = fetch
                .filter(|_| {
                    self.oauth
                        .as_ref()
                        .is_none_or(|oauth| !oauth.factory.uses_stored_credentials())
                })
                .and_then(|(cache, ticket)| {
                    self.server
                        .current_client()
                        .is_ok_and(|client| cache.observe_initialize(&client))
                        .then_some(ticket)
                });
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.catalog_ticket = catalog_ticket;
            state.live_tool_catalog = Arc::default();
            state.consecutive_failures = 0;
            state.retry_not_before = None;
            drop(state);
            self.publish(Status::Connected);
        }
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.state
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .startup_cancel
            .cancel();
    }
}

impl Drop for McpRuntime {
    fn drop(&mut self) {
        // Deferred bindings and recovery tasks may still retain an entry. The runtime's owner
        // must nevertheless cancel startup and release its connections, as Codex's owner does.
        for entry in self.entries().iter() {
            entry.invalidate_startup(true);
            entry.manager.request_shutdown();
        }
    }
}

impl McpRuntime {
    /// Returns the enabled MCP tool declarations captured for a run.
    pub async fn hook_tool_infos(
        &self,
        run: &RunContext,
    ) -> Result<Vec<ra_mcp::catalog::McpToolInfo>> {
        let bindings = self.bindings();
        let catalogs = self.tool_catalogs(&bindings).await;
        let mut infos = Vec::new();
        for ((catalog, _, filter), _) in catalogs {
            infos.extend(catalog.enabled_tool_infos(&filter, run).await?);
        }
        Ok(infos)
    }

    /// Returns servers with model-visible tools in this run.
    pub async fn visible_server_names(&self, context: &RunContext) -> Result<Vec<String>> {
        let bindings = self.bindings();
        let catalogs = self
            .tool_catalogs(&bindings)
            .await
            .into_iter()
            .map(|(source, _)| source)
            .collect::<Vec<_>>();
        let tools = discover_catalog_tools(
            &catalogs,
            &self.discovery,
            &BTreeSet::new(),
            Some(context),
            Some(context.agent()),
        )
        .await?;
        Ok(tools
            .iter()
            .map(|tool| tool.info().server_name().to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect())
    }
    /// Port of the source's per-step OAuth recovery (`updated_oauth_credentials_after_auth_failure`
    /// with `OAuthCredentialsRecovered`): a server that failed authentication and whose stored
    /// credentials have since changed, for example through a login in another process, starts
    /// again before this step's tools are resolved, so they are visible to the model call.
    ///
    /// The source rebuilds its runtime and then waits for the recovered servers. Here the
    /// registration is unchanged and its connection factory rereads the store at each connection.
    /// The check only reads the store. Under the registry lock, a server whose same failed attempt
    /// is still current is pinned to the store holding the new credentials and reconnects in
    /// place, all in one owned task, while this call waits for that startup. The baseline is what the latest attempt read, so a server that keeps
    /// failing with the same credentials is not retried at every step.
    async fn recover_oauth_credentials(&self) {
        let candidates: Vec<_> = self
            .entries()
            .iter()
            .filter(|entry| entry.oauth.is_some() && entry.authentication_failed())
            .cloned()
            .collect();
        if candidates.is_empty() {
            return;
        }
        let recovered = tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .filter_map(|entry| {
                    let recovered = entry
                        .oauth
                        .as_ref()?
                        .factory
                        .detect_recovered_credentials()?;
                    Some((entry, recovered))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        if recovered.is_empty() {
            return;
        }
        let registry = self.registry.clone();
        let restarted = tokio::spawn(async move {
            let _registry = registry.lock().await;
            // Another step or a reload may already have replaced the failed connection.
            join_all(
                recovered
                    .into_iter()
                    .filter(|(entry, recovered)| {
                        // Apply only to the same failed attempt; a reconnect or reload may have
                        // replaced it meanwhile.
                        entry.authentication_failed()
                            && entry.oauth.as_ref().is_some_and(|oauth| {
                                oauth.factory.apply_recovered_credentials(recovered)
                            })
                    })
                    .map(|(entry, _)| run(entry, Operation::Reconnect(false))),
            )
            .await
        })
        .await;
        if !restarted.is_ok_and(|results| results.iter().all(Result::is_ok)) {
            tracing::warn!("failed to restart MCP servers with recovered OAuth credentials");
        }
    }

    fn bindings(&self) -> Vec<(Arc<Entry>, BindingView)> {
        self.servers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .iter()
            .map(|entry| (entry.clone(), entry.binding_view()))
            .collect()
    }
    /// Resource-helper sources for one model call.
    fn resource_sources(
        bindings: &[(Arc<Entry>, BindingView)],
    ) -> Vec<(String, Arc<dyn McpToolClientSource>)> {
        // Codex advertises resource helpers whenever MCP servers are configured and lets each
        // request wait for its connection. A connected session is captured as is; any other
        // enabled server gets the same deferred binding as cached function tools.
        bindings
            .iter()
            .filter_map(|(entry, view)| {
                let state = entry.state.lock().unwrap_or_else(PoisonError::into_inner);
                if !state.enabled || state.stopped {
                    return None;
                }
                let connected = (state.status == Status::Connected)
                    .then(|| entry.server.current_client().ok())
                    .flatten();
                let source = match connected {
                    Some(client) => Arc::new(view.client(client)) as Arc<dyn McpToolClientSource>,
                    None => Arc::new(DeferredClient {
                        entry: entry.clone(),
                        epoch: state.epoch,
                        resolved: tokio::sync::OnceCell::new(),
                        view: view.clone(),
                    }),
                };
                Some((entry.server.name().to_owned(), source))
            })
            .collect()
    }
}

impl McpRuntime {
    /// Whether discovery must take other advertised names into account.
    pub fn requires_reserved_tool_names(&self) -> bool {
        McpToolResolver::new(Vec::new(), self.discovery.clone()).requires_reserved_tool_names()
    }
    /// Discovers a joint catalog, allowing the host to wrap each bound tool with its policy.
    pub async fn get_tools_with(
        &self,
        context: &RunContext,
        reserved: &BTreeSet<String>,
        wrap: impl Fn(
            Arc<ra_mcp::tool::McpTool>,
            &McpBindingMetadata,
            Option<ToolCallBinding>,
        ) -> Arc<dyn Tool>
        + Send,
    ) -> Result<Vec<Arc<dyn Tool>>> {
        self.recover_oauth_credentials().await;
        let _ = self.get_mcp_status();
        let bindings = self.bindings();
        let resource_sources = Self::resource_sources(&bindings);
        let (catalogs, call_bindings): (Vec<_>, Vec<_>) =
            self.tool_catalogs(&bindings).await.into_iter().unzip();
        let default_metadata = McpBindingMetadata::default();
        let mut tools = discover_catalog_tools(
            &catalogs,
            &self.discovery,
            reserved,
            Some(context),
            Some(context.agent()),
        )
        .await?
        .into_iter()
        .map(|tool| {
            let name = tool.info().server_name();
            let metadata = bindings
                .iter()
                .find(|(entry, _)| entry.server.name() == name)
                .map_or(&default_metadata, |(_, view)| &view.metadata);
            let catalog = call_bindings
                .iter()
                .flatten()
                .find(|binding| binding.server_name() == name)
                .cloned();
            wrap(tool, metadata, catalog)
        })
        .collect::<Vec<_>>();
        // Resource helpers are ordinary advertised tools, independent of server tool filtering,
        // tools/list failures and deferred function discovery. Their sessions share the same owner.
        if !resource_sources.is_empty() {
            tools.extend(ra_tools::mcp_ns::resource_tools_from_sources(
                resource_sources,
            )?);
        }
        Ok(tools)
    }
}

#[async_trait]
impl ToolResolver for McpRuntime {
    fn requires_reserved_tool_names(&self) -> bool {
        self.requires_reserved_tool_names()
    }

    async fn get_tools(
        &self,
        context: &RunContext,
        reserved: &BTreeSet<String>,
    ) -> Result<Vec<Arc<dyn Tool>>> {
        self.get_tools_with(context, reserved, |tool, _, binding| {
            if let Some(binding) = binding {
                Arc::new(BoundTool { tool, binding })
            } else {
                tool
            }
        })
        .await
    }
}

struct BoundTool {
    tool: Arc<ra_mcp::tool::McpTool>,
    binding: ToolCallBinding,
}

#[async_trait]
impl Tool for BoundTool {
    fn origin(&self) -> &ra_core::tool::ToolOrigin {
        self.tool.origin()
    }

    fn recipient_binding(&self) -> Option<serde_json::Value> {
        self.tool.recipient_binding()
    }

    fn schema(&self) -> &ra_core::tool::ToolSchema {
        self.tool.schema()
    }

    fn title(&self) -> Option<&str> {
        self.tool.title()
    }

    fn options(&self) -> ra_core::tool::ToolOptions {
        self.tool.options()
    }

    async fn needs_approval(&self, context: &ra_core::tool::ToolContext<'_>) -> Result<bool> {
        self.tool.needs_approval(context).await
    }

    async fn call(
        &self,
        context: ra_core::tool::ToolContext<'_>,
    ) -> Result<ra_core::tool::ToolOutput> {
        let prepared = self.binding.prepare_startup(&self.tool, &context).await?;
        if let Some(prepared) = prepared {
            let (tool, _, binding) = prepared.into_parts();
            if let Some(binding) = binding {
                binding.check_current(&tool)?;
            }
            return tool.call(context).await;
        }
        self.binding.check_current(&self.tool)?;
        self.tool.call(context).await
    }
}

/// As in the source, the completed connection attempt overrides credential presence: stored
/// OAuth credentials the server rejected no longer count as signed in.
fn with_attempted_auth_status(status: McpServerStatus, auth: McpAuthStatus) -> McpServerStatus {
    let auth = if auth == McpAuthStatus::OAuth
        && status.runtime_status() == Some(Status::AuthenticationRequired)
    {
        McpAuthStatus::NotLoggedIn
    } else {
        auth
    };
    status.with_auth_status(auth)
}

async fn inventory_auth_status(
    probe: Option<&AuthStatusProbe>,
    enabled: bool,
    cancel: &CancellationToken,
) -> McpAuthStatus {
    let Some(probe) = probe else {
        return McpAuthStatus::Unsupported;
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => probe.invalidated_status(enabled),
        status = probe.status(enabled) => status,
    }
}

impl McpRuntime {
    /// Returns connection snapshots and diagnostics for servers without routes.
    pub fn status_with_unavailable(&self) -> Vec<McpServerStatus> {
        let (entries, unavailable) = {
            let servers = self.servers.read().unwrap_or_else(PoisonError::into_inner);
            (
                Arc::clone(&servers.entries),
                servers.unavailable_status.clone(),
            )
        };
        entries
            .iter()
            .map(|entry| entry.snapshot())
            .chain(unavailable.into_values())
            .collect()
    }
    /// Captures the inventory for one name, with optional resource detail.
    pub fn inventory(&self, name: &str, full: bool) -> BoxFuture<'static, McpServerStatus> {
        let entry = {
            let servers = self.servers.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(status) = servers.unavailable_status.get(name) {
                return futures::future::ready(status.clone()).boxed();
            }
            servers
                .entries
                .iter()
                .find(|entry| entry.server.name() == name)
                .cloned()
        };
        let Some(entry) = entry else {
            return futures::future::ready(McpServerStatus::new(name, Status::NotStarted)).boxed();
        };
        entry.inventory(full)
    }

    /// Receives status updates from published registrations.
    pub fn subscribe(&self) -> broadcast::Receiver<McpServerStatus> {
        self.changes.subscribe()
    }

    /// Captures a server's current host binding, including whether only an unavailable record exists.
    pub fn host_binding(&self, name: &str) -> (Option<McpBindingMetadata>, bool) {
        let servers = self.servers.read().unwrap_or_else(PoisonError::into_inner);
        let metadata = servers
            .entries
            .iter()
            .find(|entry| entry.server.name() == name)
            .map(|entry| entry.binding_view().metadata);
        (metadata, servers.unavailable_status.contains_key(name))
    }
}

async fn catalogs(
    client: &ra_mcp::client::McpClient,
) -> Result<(Vec<serde_json::Value>, Vec<serde_json::Value>)> {
    let mut resources = Vec::new();
    let mut templates = Vec::new();
    if client
        .server_initialize_result()
        .capabilities
        .resources
        .is_some()
    {
        let mut cursor = None;
        let mut seen = BTreeSet::new();
        loop {
            let page = client.list_resources(cursor).await?;
            resources.extend(
                page.resources
                    .into_iter()
                    .map(|item| serde_json::to_value(item).unwrap_or_default()),
            );
            cursor = page.next_cursor;
            let Some(next) = &cursor else {
                break;
            };
            if !seen.insert(next.clone()) {
                return Err(Error::config("resources/list returned a repeated cursor"));
            }
        }
        let mut cursor = None;
        let mut seen = BTreeSet::new();
        loop {
            let page = client.list_resource_templates(cursor).await?;
            templates.extend(
                page.resource_templates
                    .into_iter()
                    .map(|item| serde_json::to_value(item).unwrap_or_default()),
            );
            cursor = page.next_cursor;
            let Some(next) = &cursor else {
                break;
            };
            if !seen.insert(next.clone()) {
                return Err(Error::config(
                    "resources/templates/list returned a repeated cursor",
                ));
            }
        }
    }
    Ok((resources, templates))
}

impl McpRuntime {
    /// Captures the same available catalogs for plugin hints and model tool discovery.
    async fn tool_catalogs(
        &self,
        bindings: &[(Arc<Entry>, BindingView)],
    ) -> Vec<(McpToolCatalogSource, Option<ToolCallBinding>)> {
        join_all(bindings.iter().map(|(entry, view)| async {
            let shared = entry.wait_for_catalog(view).await;
            let (enabled, stopped, status, cached, epoch, generation, cancel, live) = {
                let state = entry.state.lock().unwrap_or_else(PoisonError::into_inner);
                (
                    state.enabled,
                    state.stopped,
                    state.status,
                    state.cached_catalog.clone().filter(|_| {
                        matches!(state.status, Status::NotStarted | Status::Starting)
                            || (entry.automatic_retry
                                && matches!(state.status, Status::Failed | Status::Cancelled)
                                && !state.cleanup_failed)
                    }),
                    state.epoch,
                    state.generation,
                    state.startup_cancel.clone(),
                    state.live_tool_catalog.clone(),
                )
            };
            if !enabled || stopped {
                return None;
            }
            if status == Status::Connected {
                let client = match entry.server.current_client() {
                    Ok(client) => view.client(client),
                    Err(error) => {
                        entry.fail("session", Arc::new(error));
                        return None;
                    }
                };
                let result = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return None,
                    result = async {
                        match view.catalog_listing {
                            Some(listing) => live.get(&client, listing).await,
                            None => McpToolCatalog::fetch(&client).await,
                        }
                    } => result,
                };
                match result {
                    Ok(catalog) => entry
                        .record_catalog(generation, &cancel, view, &client, catalog)
                        .map(|(catalog, binding)| {
                            (
                                (
                                    catalog,
                                    Arc::new(client) as Arc<dyn McpToolClientSource>,
                                    view.filter.clone(),
                                ),
                                binding.map(|binding| {
                                    ToolCallBinding(CatalogCallBinding::Live(binding))
                                }),
                            )
                        }),
                    Err(error) => {
                        let mut state = entry.state.lock().unwrap_or_else(PoisonError::into_inner);
                        if !cancel.is_cancelled() && state.generation == generation {
                            state.tools_error = Some(Arc::new(error));
                        }
                        drop(state);
                        let _ = entry.changes.send(entry.snapshot());
                        None
                    }
                }
            } else {
                let shared =
                    shared.filter(|_| matches!(status, Status::NotStarted | Status::Starting));
                cached.or(shared).map(|catalog| {
                    let deferred = Arc::new(DeferredClient {
                        entry: entry.clone(),
                        epoch,
                        resolved: tokio::sync::OnceCell::new(),
                        view: view.clone(),
                    });
                    let binding = view
                        .catalog_listing
                        .map(|_| ToolCallBinding(CatalogCallBinding::Startup(deferred.clone())));
                    (
                        (
                            view.catalog(catalog),
                            deferred as Arc<dyn McpToolClientSource>,
                            view.filter.clone(),
                        ),
                        binding,
                    )
                })
            }
        }))
        .await
        .into_iter()
        .flatten()
        .collect()
    }
}
