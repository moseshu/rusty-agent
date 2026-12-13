// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Session-owned configuration for product plugins, skills, hooks and local MCP.

use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, PoisonError},
};

use ra_config::{
    ConfigLayerSource, ConfigLayerStack, Constrained, Feature, FeatureConfigSource,
    FeatureOverrides, Features, FeaturesToml, ManagedFeatures, types::PluginsConfigToml,
};
use ra_core::session::SessionId;
use ra_mcp::tool::{McpDiscoveryOptions, McpToolNaming};
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;

use crate::{
    config::{Config, ConfigBuilder},
    hooks::ProductHookRuntime,
    mcp::{CodingMcpRuntime, RuntimeMcpPlan},
    plugins::{PluginConfigManager, PluginServices, PluginSnapshot},
    thread_executor_mcp::{
        ExecutorMcpProjection, ExecutorMcpReadiness, ExecutorMcpSelection, StartupRetry,
        ThreadMcpDiscovery,
    },
    thread_hooks::build_hooks_config,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ThreadConfigGeneration {
    pub reload: u64,
    pub sources: u64,
    /// Rebuilds only the MCP runtime, as after an OAuth login stores new credentials.
    pub mcp: u64,
}

struct RefreshState {
    config: Config,
    generation: ThreadConfigGeneration,
    closed: bool,
    selection: ExecutorMcpSelection,
    readiness: ExecutorMcpReadiness,
    executor_watchers: HashMap<String, AbortOnDropHandle<()>>,
}

impl RefreshState {
    fn deferred_executor(&self) -> bool {
        self.config
            .features
            .enabled(ra_config::Feature::DeferredExecutor)
    }
}

pub(crate) struct ThreadExecutorMcp {
    pub(crate) discovery: ThreadMcpDiscovery,
    pub(crate) selection: ExecutorMcpSelection,
    pub(crate) readiness: ExecutorMcpReadiness,
}

pub(crate) struct SpawnedMcp {
    pub(crate) runtime: Arc<CodingMcpRuntime>,
    config: Config,
    generation: ThreadConfigGeneration,
    executor_mcp: Option<ThreadExecutorMcp>,
}

impl SpawnedMcp {
    pub(crate) fn refresh(
        self,
        parent: &ThreadConfigRefresh,
        hooks: Arc<ProductHookRuntime>,
    ) -> Arc<ThreadConfigRefresh> {
        Arc::new(ThreadConfigRefresh::new(
            self.config,
            self.generation,
            parent.builder.clone(),
            Arc::clone(&parent.plugins),
            hooks,
            Some(self.runtime),
            self.executor_mcp,
        ))
    }
}

/// Serializes refresh and turn activation under the same configuration owner.
pub(crate) struct ThreadConfigRefresh {
    hooks: Arc<ProductHookRuntime>,
    mcp: Option<Arc<CodingMcpRuntime>>,
    plugins: Arc<PluginServices>,
    builder: ConfigBuilder,
    discovery: Option<ThreadMcpDiscovery>,
    executor_changes: watch::Sender<()>,
    loaded_thread: Mutex<Option<(SessionId, ra_runtime::thread::WeakAgentThread)>>,
    // Watches this thread's skill roots for as long as the thread stays loaded.
    skills_watch: Mutex<ra_file_watcher::WatchRegistration>,
    // The Host skill catalog whose changes are recorded before each turn's prompt.
    turn_start_catalog: Mutex<Option<crate::skills::SkillCatalogCapability>>,
    state: tokio::sync::Mutex<RefreshState>,
}

impl ThreadConfigRefresh {
    pub(crate) fn new(
        config: Config,
        generation: ThreadConfigGeneration,
        builder: ConfigBuilder,
        plugins: Arc<PluginServices>,
        hooks: Arc<ProductHookRuntime>,
        mcp: Option<Arc<CodingMcpRuntime>>,
        executor_mcp: Option<ThreadExecutorMcp>,
    ) -> Self {
        let (discovery, selection, readiness) = executor_mcp.map_or_else(
            || {
                (
                    None,
                    ExecutorMcpSelection::default(),
                    ExecutorMcpReadiness::default(),
                )
            },
            |mcp| (Some(mcp.discovery), mcp.selection, mcp.readiness),
        );
        let (executor_changes, _) = watch::channel(());
        let mut executor_watchers = HashMap::new();
        readiness.sync_watchers(
            config
                .features
                .enabled(ra_config::Feature::DeferredExecutor),
            &mut executor_watchers,
            &executor_changes,
        );
        Self {
            hooks,
            mcp,
            plugins,
            builder,
            discovery,
            executor_changes,
            loaded_thread: Mutex::new(None),
            skills_watch: Mutex::new(ra_file_watcher::WatchRegistration::default()),
            turn_start_catalog: Mutex::new(None),
            state: tokio::sync::Mutex::new(RefreshState {
                config,
                generation,
                closed: false,
                selection,
                readiness,
                executor_watchers,
            }),
        }
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<ThreadConfigGeneration> {
        self.plugins.subscribe_thread_changes()
    }

    pub(crate) fn subscribe_executor_changes(&self) -> watch::Receiver<()> {
        self.executor_changes.subscribe()
    }

    /// Holds the skill-root watch registered for this thread.
    pub(crate) fn hold_skills_watch(&self, registration: ra_file_watcher::WatchRegistration) {
        *self
            .skills_watch
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = registration;
    }

    /// Selects the catalog whose changes [`Self::activate_turn`] records.
    pub(crate) fn set_turn_start_catalog(&self, catalog: crate::skills::SkillCatalogCapability) {
        *self
            .turn_start_catalog
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(catalog);
    }

    pub(crate) fn register(self: &Arc<Self>) {
        self.plugins.register_thread_reload(self);
    }

    pub(crate) fn bind_thread(
        &self,
        thread: Option<(SessionId, ra_runtime::thread::WeakAgentThread)>,
    ) {
        *self
            .loaded_thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = thread;
    }

    pub(crate) fn is_bound_to(&self, thread_id: &str) -> bool {
        self.loaded_thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|(id, _)| id.as_str() == thread_id)
    }

    #[cfg(feature = "test-api")]
    pub(crate) async fn applied_generation(&self) -> u64 {
        let generation = self.state.lock().await.generation;
        generation.reload.wrapping_add(generation.sources)
    }

    #[cfg(feature = "test-api")]
    pub(crate) async fn runtime_config_for_test(&self) -> crate::plugins::PluginRuntimeConfig {
        self.state.lock().await.config.plugin_runtime_config()
    }

    pub(crate) async fn feature_config_context(
        &self,
    ) -> (ra_paths::AbsolutePathBuf, ra_config::ConfigLayerStack) {
        let state = self.state.lock().await;
        (
            state.config.cwd.clone(),
            state.config.config_layer_stack.clone(),
        )
    }

    pub(crate) async fn plugin_snapshot(&self) -> io::Result<PluginSnapshot> {
        let config = self.state.lock().await.config.plugin_runtime_config();
        self.plugins.snapshot_for_config(Arc::new(config)).await
    }

    pub(crate) async fn build_mcp(
        config: &Config,
        plugins: &PluginServices,
        remote_mcp: Option<Arc<ra_executor::EnvironmentManager>>,
        discovery: Option<&ThreadExecutorMcp>,
        client_mcp_extensions: ra_protocol::server::ClientMcpExtensions,
    ) -> ra_core::error::Result<Arc<CodingMcpRuntime>> {
        let owner = Arc::new(crate::mcp::ElicitationOwner::new(&client_mcp_extensions));
        Self::build_mcp_for_owner(config, plugins, remote_mcp, discovery, owner).await
    }

    /// Creates a spawned session's MCP connections from the thread configuration and the
    /// selected environments the new session inherits.
    pub(crate) async fn build_spawned_mcp(
        &self,
        session_id: &SessionId,
        run_config: &ra_runtime::runner::RunConfig,
    ) -> ra_core::error::Result<Option<SpawnedMcp>> {
        let Some(parent) = &self.mcp else {
            return Ok(None);
        };
        let Some(owner) = &parent.elicitation_owner else {
            return Ok(None);
        };
        let settings = run_config
            .app_context()
            .and_then(|context| {
                context.downcast_ref::<crate::thread_settings::CodingThreadSettings>()
            })
            .ok_or_else(|| {
                ra_core::error::Error::config("spawned MCP session requires coding thread settings")
            })?;
        let (config, generation) = {
            let state = self.state.lock().await;
            (state.config.clone(), state.generation)
        };
        let discovery = self.discovery.as_ref().map(|discovery| {
            let discovery = discovery.for_spawned_session();
            let selection = ExecutorMcpSelection::new(
                &settings.environments,
                &settings.selected_capability_roots,
                settings.permissions_state().permission_profile().clone(),
            );
            let readiness = ExecutorMcpReadiness::capture(&discovery, &selection);
            ThreadExecutorMcp {
                discovery,
                selection,
                readiness,
            }
        });
        let runtime = Self::build_mcp_for_owner(
            &config,
            &self.plugins,
            parent.remote_mcp.clone(),
            discovery.as_ref(),
            owner.for_spawned_session(session_id),
        )
        .await?;
        runtime.set_oauth_login_invalidation(self.plugins.oauth_login_invalidation());
        Ok(Some(SpawnedMcp {
            runtime,
            config,
            generation,
            executor_mcp: discovery,
        }))
    }

    async fn build_mcp_for_owner(
        config: &Config,
        plugins: &PluginServices,
        remote_mcp: Option<Arc<ra_executor::EnvironmentManager>>,
        discovery: Option<&ThreadExecutorMcp>,
        owner: Arc<crate::mcp::ElicitationOwner>,
    ) -> ra_core::error::Result<Arc<CodingMcpRuntime>> {
        let plan = mcp_plan(
            config,
            plugins,
            Some(&owner),
            remote_mcp.as_deref(),
            discovery.map(|mcp| (&mcp.discovery, &mcp.selection, &mcp.readiness)),
            ExecutorMcpProjection::Refresh,
        )
        .await;
        let naming = if config.prefix_mcp_tool_names() {
            McpToolNaming::Namespaced
        } else {
            McpToolNaming::Original
        };
        CodingMcpRuntime::new_with_owner(
            plan,
            McpDiscoveryOptions::new().with_naming(naming),
            Some(owner),
            remote_mcp,
        )
    }

    /// Collects current status without publishing configuration into the live thread.
    pub(crate) async fn discover_mcp_status(
        &self,
        name: Option<&str>,
        full: bool,
    ) -> Option<ra_core::error::Result<Vec<ra_protocol::server::protocol::McpServerStatus>>> {
        use ra_protocol::server::McpRuntimeControl;
        let live = self.mcp.as_deref()?;
        if let Some(name) = name {
            // Codex uses the thread's published runtime for a named-server request.
            let statuses = if live
                .get_mcp_status()
                .iter()
                .any(|status| status.name() == name)
            {
                vec![live.inventory(name, full).await]
            } else {
                Vec::new()
            };
            return Some(Ok(statuses));
        }
        let (layer_stack, selection) = {
            let state = self.state.lock().await;
            (
                state.config.config_layer_stack.clone(),
                state.selection.clone(),
            )
        };
        let mut config = match self
            .builder
            .clone()
            .build_with_session_layers(&layer_stack)
            .await
        {
            Ok(config) => config,
            Err(error) => {
                return Some(Err(ra_core::error::Error::config(format!(
                    "failed to reload config: {error}"
                ))));
            }
        };
        self.plugins
            .config_manager
            .apply_runtime_feature_enablement(&mut config.features, &config.config_layer_stack);
        let readiness = self
            .discovery
            .as_ref()
            .map(|discovery| ExecutorMcpReadiness::capture(discovery, &selection));
        let discovery = self
            .discovery
            .as_ref()
            .zip(readiness.as_ref())
            .map(|(discovery, readiness)| (discovery, &selection, readiness));
        // Match the thread's handshake without forwarding discovery prompts to its user.
        // An unattached owner declines requests on the temporary connection.
        let discovery_owner = live.elicitation_owner.as_ref().map(|owner| {
            Arc::new(crate::mcp::ElicitationOwner::new(
                owner.mcp_server_extensions(),
            ))
        });
        let plan = mcp_plan(
            &config,
            &self.plugins,
            discovery_owner.as_ref(),
            live.remote_mcp.as_deref(),
            discovery,
            ExecutorMcpProjection::Published,
        )
        .await;
        Some(crate::mcp::discover_status(plan, Some(live), None, full).await)
    }

    pub(crate) async fn close(&self) {
        let mut state = self.state.lock().await;
        state.closed = true;
        state.executor_watchers.clear();
        if let Some(mcp) = &self.mcp
            && let Err(error) = mcp.shutdown().await
        {
            tracing::warn!(%error, "failed to shut down thread MCP connections");
        }
    }

    pub(crate) async fn update_executor_mcp_selection(&self, selection: ExecutorMcpSelection) {
        let Some(discovery) = &self.discovery else {
            return;
        };
        let (deferred, retry) = {
            let state = self.state.lock().await;
            if state.closed || state.selection == selection {
                return;
            }
            let retry = if state.selection.environments() == selection.environments() {
                StartupRetry::Reuse
            } else {
                StartupRetry::AfterSelectionUpdate
            };
            (state.deferred_executor(), retry)
        };
        // The request owns the settings update, but a config reload can publish while startup
        // is pending. Reacquire the state before projecting so the reload's policy is included.
        discovery
            .resolve_executors(deferred, &selection, retry)
            .await;
        let mut state = self.state.lock().await;
        if state.closed || state.selection == selection {
            return;
        }
        let Some(mcp) = &self.mcp else {
            state.selection = selection;
            return;
        };
        let readiness = ExecutorMcpReadiness::capture(discovery, &selection);
        // Reproject the committed configuration with the new selection. A concurrent reload
        // takes the same lock and reuses this selection when it publishes a newer config.
        let plan = mcp_plan(
            &state.config,
            &self.plugins,
            mcp.elicitation_owner.as_ref(),
            mcp.remote_mcp.as_deref(),
            Some((discovery, &selection, &readiness)),
            ExecutorMcpProjection::Refresh,
        )
        .await;
        if let Err(error) = Box::pin(mcp.replace_mcp_servers_with(plan, |publish| {
            publish();
            state.selection = selection;
            readiness.sync_watchers(
                state.deferred_executor(),
                &mut state.executor_watchers,
                &self.executor_changes,
            );
            state.readiness = readiness;
            true
        }))
        .await
        {
            tracing::warn!(%error, "failed to reconcile the thread executor MCP selection");
        }
    }

    pub(crate) async fn activate_turn(&self) {
        if let Some(discovery) = &self.discovery
            && let Some((selection, deferred)) = self.executor_selection_for_turn().await
        {
            discovery
                .resolve_executors(deferred, &selection, StartupRetry::OnNewTurn)
                .await;
        }
        self.reconcile(true).await;
        self.record_turn_start_catalog().await;
    }

    /// Records a changed Host skill catalog in the idle thread's history, ahead of the prompt
    /// the turn is about to record: Codex's world-state update at turn start. Changes found
    /// between model calls are recorded by the catalog's context processor.
    async fn record_turn_start_catalog(&self) {
        let Some(catalog) = self
            .turn_start_catalog
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let Some(thread) = self
            .loaded_thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|(_, thread)| thread.upgrade())
        else {
            return;
        };
        if thread.is_running() {
            return;
        }
        // Settings a turn submission overrides are installed after activation, so a turn that
        // switches models renders here with the previous model's budget; its first model call
        // then records any difference.
        let model = thread.resolved_model_name(&thread.run_config());
        match catalog
            .turn_start_update(model.as_deref(), &thread.history())
            .await
        {
            Ok(Some(message)) => thread.inject_context(vec![message]).await,
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "failed to render the Host skill catalog"),
        }
    }

    async fn executor_selection_for_turn(&self) -> Option<(ExecutorMcpSelection, bool)> {
        let thread = self
            .loaded_thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|(_, thread)| thread.upgrade())?;
        if thread.is_running() {
            return None;
        }
        let config = thread.run_config();
        let committed = config
            .app_context()?
            .downcast_ref::<crate::thread_settings::CodingThreadSettings>()?;
        let state = self.state.lock().await;
        // Turn submission installs the aligned settings after activation. A changed selection
        // already resolved startup during alignment and must not retry again in this turn.
        if state.closed || state.selection.environments() != committed.environments {
            return None;
        }
        Some((state.selection.clone(), state.deferred_executor()))
    }

    pub(crate) async fn reconcile(&self, activate: bool) {
        let mut state = self.state.lock().await;
        Box::pin(self.reconcile_locked(&mut state, activate)).await;
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Thread config, hooks and MCP publish together."
    )]
    async fn reconcile_locked(&self, state: &mut RefreshState, activate: bool) {
        let mut generation = self.plugins.thread_config_generation();
        for attempt in 0..4 {
            if attempt > 0 {
                generation = self.plugins.thread_config_generation();
            }
            let reload = generation.reload != state.generation.reload;
            let refresh_sources = generation.sources != state.generation.sources;
            let refresh_mcp = refresh_sources || generation.mcp != state.generation.mcp;
            let executor_changed = state.readiness.changed();
            if state.closed || (!reload && !refresh_mcp && !activate && !executor_changed) {
                return;
            }
            let config = if reload {
                match self.reload(&state.config).await {
                    Ok(config) => config,
                    Err(error) => {
                        tracing::warn!(%error, "failed to reload thread configuration");
                        state.generation.reload = generation.reload;
                        if !executor_changed {
                            return;
                        }
                        state.config.clone()
                    }
                }
            } else {
                state.config.clone()
            };
            let hooks = build_hooks_config(&config, Some(&self.plugins), &[]).await;
            let changed = reload
                || refresh_sources
                || !self.hooks.current().matches_plugin_hooks(
                    &hooks.plugin_hook_sources,
                    &hooks.plugin_hook_load_warnings,
                );
            let refresh_mcp = reload || refresh_mcp || executor_changed;
            let readiness = self
                .discovery
                .as_ref()
                .filter(|_| refresh_mcp && self.mcp.is_some())
                .map(|discovery| ExecutorMcpReadiness::capture(discovery, &state.selection));
            let plan = match &self.mcp {
                Some(mcp) if refresh_mcp => Some((
                    mcp,
                    mcp_plan(
                        &config,
                        &self.plugins,
                        mcp.elicitation_owner.as_ref(),
                        mcp.remote_mcp.as_deref(),
                        self.discovery
                            .as_ref()
                            .zip(readiness.as_ref())
                            .map(|(discovery, readiness)| (discovery, &state.selection, readiness)),
                        ExecutorMcpProjection::Refresh,
                    )
                    .await,
                )),
                _ => None,
            };
            let publish_config = || {
                if changed {
                    self.hooks.refresh(hooks);
                }
                state.config = config;
                state.generation = generation;
                if let Some(readiness) = readiness {
                    readiness.sync_watchers(
                        state.deferred_executor(),
                        &mut state.executor_watchers,
                        &self.executor_changes,
                    );
                    state.readiness = readiness;
                }
            };
            let published = if let Some((mcp, plan)) = plan {
                // The publication owns a complete config snapshot.
                match Box::pin(mcp.replace_mcp_servers_with(plan, |publish_mcp| {
                    self.plugins.publish_runtime_if_current(generation, || {
                        publish_mcp();
                        publish_config();
                    })
                }))
                .await
                {
                    Ok(published) => published,
                    Err(error) => {
                        tracing::warn!(%error, "failed to reconcile thread MCP connections");
                        state.generation.reload = generation.reload;
                        return;
                    }
                }
            } else {
                self.plugins
                    .publish_runtime_if_current(generation, publish_config)
            };
            if published {
                return;
            }
            // Retry from the latest owner if an invalidation raced with the build.
        }
        // A rejected reload belongs to its request. Source invalidations must not replay it.
        state.generation.reload = generation.reload;
        tracing::warn!("thread configuration kept changing during refresh");
    }

    async fn reload(&self, current: &Config) -> io::Result<Config> {
        let mut incoming = self
            .builder
            .clone()
            .build_with_session_layers(&current.config_layer_stack)
            .await?;
        let manager = &self.plugins.config_manager;
        manager
            .apply_runtime_feature_enablement(&mut incoming.features, &incoming.config_layer_stack);
        let current_requirements = current.config_layer_stack.requirements();
        let next_requirements = incoming.config_layer_stack.requirements();
        let promote_mcp = current_requirements.mcp_servers != next_requirements.mcp_servers
            || current_requirements.plugins != next_requirements.plugins
            || current_requirements.feature_requirements != next_requirements.feature_requirements;

        // Resolve the policy promotion before accepting the user layers. Publish the resulting
        // snapshot once so hooks and MCP connections see the same generation.
        let promoted;
        let current = if promote_mcp {
            let layers = incoming
                .config_layer_stack
                .with_user_layer_from(&current.config_layer_stack);
            match refreshed_config(current, &incoming, layers, manager) {
                Ok(config) => {
                    promoted = config;
                    &promoted
                }
                Err(error) => return Ok(rejected_refresh(current, &incoming, true, &error)),
            }
        } else {
            current
        };

        let layers = current
            .config_layer_stack
            .with_user_layer_from(&incoming.config_layer_stack);
        match refreshed_config(current, &incoming, layers, manager) {
            Ok(mut config) => {
                config.active_project = incoming.active_project;
                Ok(config)
            }
            Err(error) => Ok(rejected_refresh(current, &incoming, false, &error)),
        }
    }
}

async fn mcp_plan(
    config: &Config,
    plugins: &PluginServices,
    owner: Option<&Arc<crate::mcp::ElicitationOwner>>,
    remote_mcp: Option<&ra_executor::EnvironmentManager>,
    discovery: Option<(
        &ThreadMcpDiscovery,
        &ExecutorMcpSelection,
        &ExecutorMcpReadiness,
    )>,
    projection: ExecutorMcpProjection,
) -> RuntimeMcpPlan {
    let plugin_config = config.plugin_runtime_config();
    let outcome = plugins
        .plugins_for_config(&plugin_config.plugins_config_input())
        .await;
    let catalog = plugin_config.mcp_catalog(&outcome);
    let catalog = match discovery {
        Some((discovery, selection, readiness)) => {
            discovery
                .project(
                    config,
                    &plugin_config,
                    catalog,
                    selection,
                    readiness,
                    projection,
                )
                .await
        }
        None => catalog,
    };
    let user_file = config
        .config_layer_stack
        .all_layers_low_to_high()
        .find_map(|layer| match &layer.name {
            ConfigLayerSource::User {
                file,
                profile: None,
            } => Some(file.clone()),
            _ => None,
        })
        .or_else(|| plugins.config_manager.user_config_path().ok());
    let plan = crate::plugins::runtime_config::runtime_mcp_servers(
        &plugin_config,
        &catalog,
        user_file.as_ref(),
        owner,
        remote_mcp,
    );
    for (server, reason) in &plan.unavailable {
        tracing::warn!(%server, %reason, "MCP server is unavailable in the thread runtime");
    }
    plan
}

fn refreshed_config(
    current: &Config,
    incoming: &Config,
    layers: ConfigLayerStack,
    manager: &PluginConfigManager,
) -> io::Result<Config> {
    #[derive(serde::Deserialize)]
    struct RefreshToml {
        #[serde(default)]
        plugins: PluginsConfigToml,
        features: Option<FeaturesToml>,
    }
    let values: RefreshToml = layers
        .effective_config()
        .try_into()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut configured_features = Features::from_sources(
        FeatureConfigSource {
            features: values.features.as_ref(),
            ..Default::default()
        },
        FeatureConfigSource::default(),
        FeatureOverrides::default(),
    );
    for feature in [
        Feature::SecretAuthStorage,
        Feature::McpOAuthRefreshCoordination,
    ] {
        configured_features.set_enabled(feature, incoming.features.enabled(feature));
    }
    let mut features = ManagedFeatures::from_configured(
        configured_features,
        layers.requirements().feature_requirements.clone(),
    )?;
    manager.apply_runtime_feature_enablement(&mut features, &layers);
    let mut config = current.clone();
    config.config_layer_stack = layers;
    config.plugins = values.plugins;
    config.mcp_servers = incoming.mcp_servers.clone();
    config.mcp_oauth_credentials_store_mode = incoming.mcp_oauth_credentials_store_mode;
    config
        .features
        .refresh_mcp_features(&features)
        .map_err(io::Error::other)?;
    Ok(config)
}

fn rejected_refresh(
    current: &Config,
    incoming: &Config,
    promote_mcp: bool,
    error: &io::Error,
) -> Config {
    tracing::warn!(%error, "rejected thread configuration refresh");
    let mut config = current.clone();
    // Keep the host-resolved server revocations even when retained layers fail to merge.
    if promote_mcp {
        config.mcp_servers = incoming.mcp_servers.clone();
    }
    config.config_layer_stack = config
        .config_layer_stack
        .with_mcp_requirements_from(&incoming.config_layer_stack);
    if let Err(error) = config.features.refresh_mcp_features(&incoming.features) {
        tracing::warn!(%error, "failed to apply managed MCP feature restrictions");
        config.mcp_servers = Constrained::allow_any(HashMap::new());
    }
    config
}
