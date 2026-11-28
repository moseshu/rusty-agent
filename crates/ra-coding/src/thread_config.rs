// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Session-owned configuration for product plugins, skills, hooks and local MCP.

use std::{
    io,
    sync::{Arc, Mutex, PoisonError},
};

use ra_config::ConfigLayerSource;
use ra_core::session::SessionId;
use ra_mcp::tool::{McpDiscoveryOptions, McpToolNaming};
use tokio::sync::watch;

use crate::{
    config::{Config, ConfigBuilder},
    hooks::ProductHookRuntime,
    mcp::{CodingMcpRuntime, ProductMcpServers},
    plugins::{PluginServices, PluginSnapshot},
    thread_executor_mcp::{ExecutorMcpSelection, ThreadMcpDiscovery},
    thread_hooks::build_hooks_config,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ThreadConfigGeneration {
    pub reload: u64,
    pub sources: u64,
}

struct RefreshState {
    config: Config,
    generation: ThreadConfigGeneration,
    closed: bool,
    selection: ExecutorMcpSelection,
}

/// Serializes refresh and turn activation under the same configuration owner.
pub(crate) struct ThreadConfigRefresh {
    hooks: Arc<ProductHookRuntime>,
    mcp: Option<Arc<CodingMcpRuntime>>,
    plugins: Arc<PluginServices>,
    builder: ConfigBuilder,
    discovery: Option<ThreadMcpDiscovery>,
    loaded_thread_id: Mutex<Option<SessionId>>,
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
        executor_mcp: Option<(ThreadMcpDiscovery, ExecutorMcpSelection)>,
    ) -> Self {
        let (discovery, selection) = executor_mcp.map_or_else(
            || (None, ExecutorMcpSelection::default()),
            |(discovery, selection)| (Some(discovery), selection),
        );
        Self {
            hooks,
            mcp,
            plugins,
            builder,
            discovery,
            loaded_thread_id: Mutex::new(None),
            state: tokio::sync::Mutex::new(RefreshState {
                config,
                generation,
                closed: false,
                selection,
            }),
        }
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<ThreadConfigGeneration> {
        self.plugins.subscribe_thread_changes()
    }

    pub(crate) fn register(self: &Arc<Self>) {
        self.plugins.register_thread_reload(self);
    }

    pub(crate) fn bind_thread(&self, thread_id: Option<SessionId>) {
        *self
            .loaded_thread_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = thread_id;
    }

    pub(crate) fn is_bound_to(&self, thread_id: &str) -> bool {
        self.loaded_thread_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|id| id.as_str() == thread_id)
    }

    #[cfg(feature = "test-api")]
    pub(crate) async fn applied_generation(&self) -> u64 {
        let generation = self.state.lock().await.generation;
        generation.reload.wrapping_add(generation.sources)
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
        discovery: Option<&(ThreadMcpDiscovery, ExecutorMcpSelection)>,
    ) -> ra_core::error::Result<Arc<CodingMcpRuntime>> {
        let owner = Arc::new(crate::mcp::ElicitationOwner::default());
        let plan = mcp_plan(
            config,
            plugins,
            Some(&owner),
            remote_mcp.as_deref(),
            discovery.map(|(discovery, selection)| (discovery, selection)),
        )
        .await;
        let naming = if config.prefix_mcp_tool_names() {
            McpToolNaming::Namespaced
        } else {
            McpToolNaming::Original
        };
        CodingMcpRuntime::new_with_owner(
            plan.servers,
            McpDiscoveryOptions::new().with_naming(naming),
            Some(owner),
            remote_mcp,
        )
    }

    pub(crate) async fn close(&self) {
        let mut state = self.state.lock().await;
        state.closed = true;
        if let Some(mcp) = &self.mcp
            && let Err(error) = mcp.shutdown().await
        {
            tracing::warn!(%error, "failed to shut down thread MCP connections");
        }
    }

    pub(crate) async fn update_executor_mcp_selection(&self, selection: ExecutorMcpSelection) {
        let (Some(mcp), Some(discovery)) = (&self.mcp, &self.discovery) else {
            return;
        };
        let mut state = self.state.lock().await;
        if state.closed || state.selection == selection {
            return;
        }
        // Reproject the committed configuration with the new selection. A concurrent reload
        // takes the same lock and reuses this selection when it publishes a newer config.
        let plan = mcp_plan(
            &state.config,
            &self.plugins,
            mcp.elicitation_owner.as_ref(),
            mcp.remote_mcp.as_deref(),
            Some((discovery, &selection)),
        )
        .await;
        if let Err(error) = Box::pin(mcp.replace_mcp_servers_with(plan.servers, |publish| {
            publish();
            state.selection = selection;
            true
        }))
        .await
        {
            tracing::warn!(%error, "failed to reconcile the thread executor MCP selection");
        }
    }

    pub(crate) async fn reconcile(&self, activate: bool) {
        let mut state = self.state.lock().await;
        let mut generation = self.plugins.thread_config_generation();
        for attempt in 0..4 {
            if attempt > 0 {
                generation = self.plugins.thread_config_generation();
            }
            let reload = generation.reload != state.generation.reload;
            let refresh_sources = generation.sources != state.generation.sources;
            if state.closed || (!reload && !refresh_sources && !activate) {
                return;
            }
            let config = if reload {
                match self.reload(&state.config).await {
                    Ok(config) => config,
                    Err(error) => {
                        tracing::warn!(%error, "failed to reload thread configuration");
                        state.generation.reload = generation.reload;
                        return;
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
            let plan = match &self.mcp {
                Some(mcp) if reload || refresh_sources => Some((
                    mcp,
                    mcp_plan(
                        &config,
                        &self.plugins,
                        mcp.elicitation_owner.as_ref(),
                        mcp.remote_mcp.as_deref(),
                        self.discovery
                            .as_ref()
                            .map(|discovery| (discovery, &state.selection)),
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
            };
            let published = if let Some((mcp, plan)) = plan {
                // The publication owns a complete config snapshot.
                match Box::pin(mcp.replace_mcp_servers_with(plan.servers, |publish_mcp| {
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
        let mut incoming = self.builder.clone().build().await?;
        self.plugins
            .config_manager
            .apply_runtime_feature_enablement(&mut incoming.features, &incoming.config_layer_stack);
        refreshed_config(current, &incoming)
    }
}

async fn mcp_plan(
    config: &Config,
    plugins: &PluginServices,
    owner: Option<&Arc<crate::mcp::ElicitationOwner>>,
    remote_mcp: Option<&ra_executor::EnvironmentManager>,
    discovery: Option<(&ThreadMcpDiscovery, &ExecutorMcpSelection)>,
) -> ProductMcpServers {
    let plugin_config = config.plugin_runtime_config();
    let outcome = plugins
        .plugins_for_config(&plugin_config.plugins_config_input())
        .await;
    let catalog = plugin_config.mcp_catalog(&outcome);
    let catalog = match discovery {
        Some((discovery, selection)) => {
            discovery
                .project(config, &plugin_config, catalog, selection)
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

/// Port Codex's user refresh: merge the user layers, retain the session's other layers, and
/// refresh host-resolved MCP servers and their current requirements.
fn refreshed_config(current: &Config, incoming: &Config) -> io::Result<Config> {
    #[derive(serde::Deserialize)]
    struct RefreshToml {
        #[serde(default)]
        plugins: ra_config::types::PluginsConfigToml,
    }
    let layers = current
        .config_layer_stack
        .with_mcp_requirements_from(&incoming.config_layer_stack)
        .with_user_layer_from(&incoming.config_layer_stack);
    let values: RefreshToml = layers
        .effective_config()
        .try_into()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut config = current.clone();
    config.config_layer_stack = layers;
    config.plugins = values.plugins;
    config.active_project = incoming.active_project.clone();
    config.mcp_servers = incoming.mcp_servers.clone();
    config
        .features
        .refresh_mcp_features(&incoming.features)
        .map_err(io::Error::other)?;
    Ok(config)
}
