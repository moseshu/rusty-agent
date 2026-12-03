// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Explicit product services joining configuration, package management and immutable consumers.
#![allow(
    missing_docs,
    reason = "Preserve the source plugin-management service operations."
)]
use super::experimental_feature::{apply_runtime_feature_enablement, feature_config_error};
use super::installed_bundle_sync::InstalledPluginSync;
use super::marketplace::MarketplaceListError;
use super::marketplace_add::{MarketplaceAddOutcome, MarketplaceAddRequest, add_marketplace};
use super::marketplace_remove::{
    MarketplaceRemoveOutcome, MarketplaceRemoveRequest, remove_marketplace,
};
use super::marketplace_upgrade::{ConfigLayerReload, ConfiguredMarketplaceUpgradeOutcome};
use super::protocol::internal;
use super::{
    EffectivePluginsChangedCallback, PluginInstallOutcome, PluginInstallRequest, PluginLoadOutcome,
    PluginMarketplaceContext, PluginMarketplaceScope, PluginReadOutcome, PluginReadRequest,
    PluginRuntimeConfig, PluginsManager,
};
use crate::config::model_catalog_remote::ApiKeyModelDiscovery;
use crate::skills::{HostSkillsLoadInput, HostSkillsService, HostSkillsSnapshot};
use crate::thread_config::{ThreadConfigGeneration, ThreadConfigRefresh};
use futures::StreamExt;
use ra_config::{ConfigLayerSource, Feature, ManagedFeatures};
use ra_config::{ConfigLayerStack, ConfigLoadOptions, McpServerConfig, ThreadConfigLoader};
use ra_filesystem::ExecutorFileSystem;
use ra_http::HttpClientFactory;
use ra_paths::AbsolutePathBuf;
use ra_protocol::frame::JsonRpcErrorObject;
use std::collections::BTreeMap;
use std::{
    io,
    path::PathBuf,
    sync::{Arc, RwLock, Weak},
};
use tokio::sync::{Mutex, watch};

/// Captures the actual loader and entry-point options for every subsequent reload.
#[derive(Clone)]
pub struct PluginConfigManager {
    fs: Arc<dyn ExecutorFileSystem>,
    home: AbsolutePathBuf,
    cwd: AbsolutePathBuf,
    cli_overrides: Vec<(String, toml::Value)>,
    options: ConfigLoadOptions,
    thread_config_loader: Arc<dyn ThreadConfigLoader>,
    http_client_factory: HttpClientFactory,
    runtime_feature_enablement: Arc<RwLock<BTreeMap<String, bool>>>,
}
impl PluginConfigManager {
    pub fn new(
        fs: Arc<dyn ExecutorFileSystem>,
        home: AbsolutePathBuf,
        cwd: AbsolutePathBuf,
        options: ConfigLoadOptions,
        thread_config_loader: Arc<dyn ThreadConfigLoader>,
        http_client_factory: HttpClientFactory,
    ) -> Self {
        Self {
            fs,
            home,
            cwd,
            cli_overrides: Vec::new(),
            options,
            thread_config_loader,
            http_client_factory,
            runtime_feature_enablement: Arc::default(),
        }
    }
    #[must_use]
    pub fn with_cli_overrides(mut self, overrides: Vec<(String, toml::Value)>) -> Self {
        self.cli_overrides = overrides;
        self
    }
    #[must_use]
    pub fn home(&self) -> &AbsolutePathBuf {
        &self.home
    }
    /// The only file the configuration writer accepts: the overridden or default user config.
    pub fn user_config_path(&self) -> io::Result<AbsolutePathBuf> {
        self.options
            .loader_overrides
            .user_config_path(self.home.as_path())
    }
    #[must_use]
    pub fn cwd(&self) -> &AbsolutePathBuf {
        &self.cwd
    }
    pub async fn load_config_layers_for_cwd(
        &self,
        cwd: Option<AbsolutePathBuf>,
    ) -> io::Result<ConfigLayerStack> {
        ra_config::loader::load_config_layers_state(
            self.fs.as_ref(),
            self.home.as_path(),
            cwd,
            &self.cli_overrides,
            self.options.clone(),
            self.thread_config_loader.as_ref(),
        )
        .await
    }
    /// Prepares executor environments using the source entry-point selection.
    /// Ignoring the user configuration also skips environments.toml discovery.
    pub async fn prepare_environment_manager(
        &self,
    ) -> Result<ra_executor::PreparedEnvironmentManager, ra_executor::ExecServerError> {
        if self.options.loader_overrides.ignore_user_config {
            ra_executor::EnvironmentManager::prepare_from_env().await
        } else {
            ra_executor::EnvironmentManager::prepare_from_codex_home(self.home.as_path()).await
        }
    }

    pub async fn load_for_cwd(&self, cwd: AbsolutePathBuf) -> io::Result<PluginRuntimeConfig> {
        let layers = self.load_config_layers_for_cwd(Some(cwd.clone())).await?;
        self.project(layers, cwd)
    }
    pub async fn load_latest_config(&self) -> io::Result<PluginRuntimeConfig> {
        self.load_non_project_config().await
    }
    pub async fn load_non_project_config(&self) -> io::Result<PluginRuntimeConfig> {
        let layers = self.load_config_layers_for_cwd(None).await?;
        self.project(layers, self.cwd.clone())
    }
    /// Refreshes on-disk and managed layers while retaining the loaded thread's session flags.
    pub(super) async fn load_with_session_layers(
        &self,
        cwd: AbsolutePathBuf,
        session: &ConfigLayerStack,
    ) -> io::Result<PluginRuntimeConfig> {
        let refreshed = self.load_config_layers_for_cwd(Some(cwd.clone())).await?;
        let mut layers: Vec<_> = refreshed
            .all_layers_low_to_high()
            .filter(|layer| layer.name != ConfigLayerSource::SessionFlags)
            .chain(
                session
                    .all_layers_low_to_high()
                    .filter(|layer| layer.name == ConfigLayerSource::SessionFlags),
            )
            .cloned()
            .collect();
        layers.sort_by_key(|layer| layer.name.precedence());
        let layers = ConfigLayerStack::new(
            layers,
            refreshed.requirements().clone(),
            refreshed.requirements_toml().clone(),
        )?
        .with_cloud_config_binding(refreshed.cloud_config_binding().cloned())
        .with_user_and_project_exec_policy_rules_ignored(
            refreshed.ignore_user_and_project_exec_policy_rules(),
        );
        self.project(layers, cwd)
    }

    fn extend_runtime_feature_enablement(
        &self,
        enablement: &BTreeMap<String, bool>,
    ) -> Result<(), ()> {
        self.runtime_feature_enablement
            .write()
            .map_err(|_| ())?
            .extend(
                enablement
                    .iter()
                    .map(|(key, enabled)| (key.clone(), *enabled)),
            );
        Ok(())
    }

    pub(crate) fn apply_runtime_feature_enablement(
        &self,
        features: &mut ManagedFeatures,
        layers: &ConfigLayerStack,
    ) {
        if let Ok(enablement) = self.runtime_feature_enablement.read()
            && !enablement.is_empty()
        {
            apply_runtime_feature_enablement(features, layers, &enablement);
        }
    }

    fn project(
        &self,
        layers: ConfigLayerStack,
        cwd: AbsolutePathBuf,
    ) -> io::Result<PluginRuntimeConfig> {
        let mut config = PluginRuntimeConfig::from_layer_stack(
            layers,
            self.home.clone(),
            cwd,
            self.http_client_factory.clone(),
        )?;
        self.apply_runtime_feature_enablement(&mut config.features, &config.config_layer_stack);
        Ok(config)
    }
    /// Adapts the same loader to the source blocking Git/activation worker.
    #[must_use]
    pub fn config_reloader(&self, cwd: Option<AbsolutePathBuf>) -> ConfigLayerReload {
        let runtime = tokio::runtime::Handle::current();
        let manager = self.clone();
        Arc::new(move || runtime.block_on(manager.load_config_layers_for_cwd(cwd.clone())))
    }
    /// The configuration a catalog request reads, as Codex's `load_catalog_config`: the
    /// non-project configuration without `cwds`, and otherwise the latest configuration.
    pub(crate) async fn catalog_config(
        &self,
        cwds: &[AbsolutePathBuf],
    ) -> io::Result<PluginRuntimeConfig> {
        if cwds.is_empty() {
            self.load_non_project_config().await
        } else {
            self.load_latest_config().await
        }
    }
    pub async fn marketplace_context(
        &self,
        cwds: Vec<AbsolutePathBuf>,
    ) -> io::Result<PluginMarketplaceContext> {
        let catalog = self.catalog_config(&cwds).await?;
        let global_config = catalog.plugins_config_input();
        if cwds.is_empty() {
            return Ok(PluginMarketplaceContext {
                global_config: global_config.clone(),
                scopes: vec![PluginMarketplaceScope {
                    cwd: None,
                    config: global_config,
                }],
                load_errors: Vec::new(),
            });
        }
        let outcomes = futures::stream::iter(cwds)
            .map(|cwd| async move {
                self.load_for_cwd(cwd.clone())
                    .await
                    .map(|config| PluginMarketplaceScope {
                        cwd: Some(cwd.clone()),
                        config: config.plugins_config_input(),
                    })
                    .map_err(|err| MarketplaceListError {
                        path: cwd,
                        message: format!("failed to reload config: {err}"),
                    })
            })
            .buffered(5)
            .collect::<Vec<_>>()
            .await;
        let mut scopes = Vec::new();
        let mut load_errors = Vec::new();
        for outcome in outcomes {
            match outcome {
                Ok(scope) => scopes.push(scope),
                Err(err) => load_errors.push(err),
            }
        }
        Ok(PluginMarketplaceContext {
            global_config,
            scopes,
            load_errors,
        })
    }
}

/// One source-resolved generation. Keeping it retains the exact skill filesystems and attribution.
#[derive(Clone)]
pub struct PluginSnapshot {
    pub config: Arc<PluginRuntimeConfig>,
    pub plugins: Arc<PluginLoadOutcome<McpServerConfig>>,
    pub skills: HostSkillsSnapshot,
    pub mcp_catalog: Arc<ra_mcp::ResolvedMcpCatalog>,
}
impl PluginSnapshot {
    #[must_use]
    pub fn hooks_config(&self) -> crate::hooks::HooksConfig {
        self.config.hooks_config(&self.plugins)
    }
    #[must_use]
    pub fn explicit_plugin_instructions(
        &self,
        input: &[ra_protocol::server::protocol::UserInput],
        visible_mcp_servers: &[String],
    ) -> Vec<String> {
        let attribution = self.mcp_catalog.plugin_attributions_by_server_name();
        super::collect_explicit_plugin_mentions(input, self.plugins.capability_summaries())
            .iter()
            .filter_map(|plugin| {
                let available = visible_mcp_servers
                    .iter()
                    .filter(|name| {
                        attribution
                            .get(*name)
                            .is_some_and(|owner| owner.display_name() == plugin.display_name)
                    })
                    .cloned()
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>();
                // Local app declarations do not install an account-backed app tool runtime.
                super::render_explicit_plugin_instructions(plugin, &available, &[])
            })
            .collect()
    }
    #[must_use]
    pub fn explicit_skills(
        &self,
        input: &[ra_protocol::server::protocol::UserInput],
    ) -> Vec<crate::skills::SkillMetadata> {
        crate::skills::collect_explicit_skill_mentions(
            input,
            self.skills.outcome(),
            &std::collections::HashMap::default(),
        )
    }
}

/// Process-owned package services. Hosts select them explicitly; SDK agents remain unaffected.
pub struct PluginServices {
    pub config_manager: PluginConfigManager,
    pub plugins: Arc<PluginsManager>,
    pub skills: Arc<HostSkillsService>,
    changes: watch::Sender<u64>,
    // Bound standalone MCP runtimes also reconcile on this, without a capability change.
    mcp_runtime_changes: watch::Sender<u64>,
    thread_changes: watch::Sender<ThreadConfigGeneration>,
    // Direct callers receive the same serialization as app-server's global config queue.
    pub(super) writes: Mutex<()>,
    // Loaded threads' runtime refreshes, which a write asking to reload user config waits for.
    thread_reloads: std::sync::Mutex<Vec<Weak<ThreadConfigRefresh>>>,
    pub(super) installed_plugin_sync: Option<InstalledPluginSync>,
    pub(crate) api_key_model_discovery: ApiKeyModelDiscovery,
    // The executor environments shared by these services' threads and global MCP OAuth logins.
    executor_environments: tokio::sync::OnceCell<Arc<ra_executor::EnvironmentManager>>,
    // The host startup configuration the shared executor environments are built from.
    executor_environment_source: RwLock<Option<Arc<crate::config::ConfigBuilder>>>,
    // Advanced when watched skill roots change on disk; forwarded as `skills/changed`.
    skills_changes: watch::Sender<u64>,
    // Started on first use, from an async context, and stopped when these services drop.
    skills_watcher: std::sync::OnceLock<Arc<crate::skills::SkillsWatcher>>,
    skills_watch_throttle: std::sync::Mutex<std::time::Duration>,
}
impl PluginServices {
    pub fn new(config_manager: PluginConfigManager, skills: Arc<HostSkillsService>) -> Arc<Self> {
        Self::with_installed_plugin_sync(config_manager, skills, None)
    }

    /// Creates services using an explicitly selected, trusted installed-bundle catalog.
    pub fn with_installed_plugin_source(
        config_manager: PluginConfigManager,
        skills: Arc<HostSkillsService>,
        source: Arc<dyn super::InstalledPluginSource>,
    ) -> Arc<Self> {
        let installed_plugin_sync = InstalledPluginSync::new(config_manager.home(), source);
        Self::with_installed_plugin_sync(config_manager, skills, Some(installed_plugin_sync))
    }

    fn with_installed_plugin_sync(
        config_manager: PluginConfigManager,
        skills: Arc<HostSkillsService>,
        installed_plugin_sync: Option<InstalledPluginSync>,
    ) -> Arc<Self> {
        let plugins = Arc::new(PluginsManager::new(
            config_manager.home().to_path_buf(),
            skills.clone(),
        ));
        Arc::new(Self {
            config_manager,
            plugins,
            skills,
            changes: watch::channel(0).0,
            mcp_runtime_changes: watch::channel(0).0,
            thread_changes: watch::channel(ThreadConfigGeneration::default()).0,
            writes: Mutex::new(()),
            thread_reloads: std::sync::Mutex::new(Vec::new()),
            installed_plugin_sync,
            api_key_model_discovery: ApiKeyModelDiscovery::default(),
            executor_environments: tokio::sync::OnceCell::new(),
            executor_environment_source: RwLock::new(None),
            skills_changes: watch::channel(0).0,
            skills_watcher: std::sync::OnceLock::new(),
            skills_watch_throttle: std::sync::Mutex::new(
                crate::skills::SKILLS_WATCHER_THROTTLE_INTERVAL,
            ),
        })
    }
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
    /// Advances whenever watched skill roots change on disk, after the skill cache is cleared.
    /// The protocol server forwards each advance as `skills/changed`.
    pub fn subscribe_skills_changes(&self) -> watch::Receiver<u64> {
        self.skills_changes.subscribe()
    }

    /// Sets how long skill-root changes coalesce; only takes effect before the watcher starts.
    #[cfg(feature = "test-api")]
    #[doc(hidden)]
    pub fn set_skills_watch_throttle_for_test(&self, interval: std::time::Duration) {
        *self
            .skills_watch_throttle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = interval;
    }

    /// The skills watcher shared by these services, as Codex's app server keeps one per process.
    pub(crate) fn skills_watcher(&self) -> &Arc<crate::skills::SkillsWatcher> {
        self.skills_watcher.get_or_init(|| {
            let throttle = *self
                .skills_watch_throttle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::skills::SkillsWatcher::new(
                Arc::clone(&self.skills),
                self.config_manager.home(),
                self.skills_changes.clone(),
                throttle,
            )
        })
    }

    /// Watches a loaded thread's skill roots while the returned registration lives.
    pub(crate) async fn register_thread_skill_roots(
        &self,
        config: &crate::config::Config,
        environment_manager: &ra_executor::EnvironmentManager,
        environments: &[ra_protocol::server::protocol::TurnEnvironmentParams],
    ) -> ra_file_watcher::WatchRegistration {
        self.skills_watcher()
            .register_thread_config(
                config,
                &self.skills,
                &self.plugins,
                environment_manager,
                environments,
            )
            .await
    }

    pub fn effective_plugins_changed_callback(self: &Arc<Self>) -> EffectivePluginsChangedCallback {
        let weak: Weak<Self> = Arc::downgrade(self);
        Arc::new(move |_| {
            if let Some(services) = weak.upgrade() {
                services.invalidate();
            }
        })
    }
    /// Refreshes sources using the configuration already loaded in each thread.
    pub fn invalidate(&self) {
        self.invalidate_caches();
        self.thread_changes.send_modify(|generation| {
            generation.sources = generation.sources.wrapping_add(1);
        });
    }

    /// Binds the installed thread factory's final startup configuration. A manager already
    /// built for this host remains shared for the lifetime of these services.
    pub(crate) fn set_executor_environment_source(
        &self,
        builder: Option<&crate::config::ConfigBuilder>,
    ) {
        *self
            .executor_environment_source
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = builder.cloned().map(Arc::new);
    }

    /// The executor environment manager shared by these services' threads and global MCP OAuth
    /// logins, as Codex's threads and app server share its process-wide manager. It is built
    /// once, from the registered startup configuration exactly as a thread builds its own
    /// (executable paths, network routing and `environments.toml` selection), whichever entry
    /// point asks first. An uninstalled factory may supply its thread configuration as a
    /// fallback. Without either source, login uses the plugin configuration with this executable.
    /// A failed preparation can be retried. Recreating the services picks up changes to
    /// `environments.toml`.
    pub(crate) async fn executor_environments(
        &self,
        thread_source: Option<&crate::config::ConfigBuilder>,
    ) -> anyhow::Result<Arc<ra_executor::EnvironmentManager>> {
        self.executor_environments
            .get_or_try_init(|| async {
                let source = self
                    .executor_environment_source
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(builder) = source.as_deref().or(thread_source) {
                    let config = builder.clone().build().await?;
                    return crate::thread_environments::ThreadExecutorHooks::prepare_manager(
                        &config,
                        builder.ignores_user_config(),
                    )
                    .await;
                }
                let config = self.config_manager.load_non_project_config().await?;
                let prepared = self.config_manager.prepare_environment_manager().await?;
                let runtime_paths = std::env::current_exe()
                    .ok()
                    .and_then(|exe| ra_executor::ExecServerRuntimeOptions::new(exe, None).ok());
                Ok(Arc::new(prepared.build(
                    runtime_paths,
                    config.http_client_factory.clone(),
                )?))
            })
            .await
            .cloned()
    }

    /// The shared executor environment manager, if it has been built.
    #[cfg(feature = "test-api")]
    #[doc(hidden)]
    #[must_use]
    pub fn executor_environments_for_test(&self) -> Option<Arc<ra_executor::EnvironmentManager>> {
        self.executor_environments.get().cloned()
    }

    /// Refreshes every MCP runtime these services keep reconciled, as the source invalidates its
    /// threads' MCP runtimes after an OAuth login. Configuration, plugin caches and capability
    /// subscribers are untouched; rebuilt registrations reread stored credentials.
    pub(crate) fn invalidate_mcp_runtimes(&self) {
        self.thread_changes.send_modify(|generation| {
            generation.mcp = generation.mcp.wrapping_add(1);
        });
        self.mcp_runtime_changes
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// What a successful MCP OAuth login started by these services invalidates; it holds only
    /// the invalidation channels, so it never keeps the services alive.
    fn mcp_runtime_invalidation(&self) -> crate::mcp::oauth::OAuthLoginInvalidation {
        let thread_changes = self.thread_changes.clone();
        let mcp_runtime_changes = self.mcp_runtime_changes.clone();
        Arc::new(move || {
            thread_changes.send_modify(|generation| {
                generation.mcp = generation.mcp.wrapping_add(1);
            });
            mcp_runtime_changes.send_modify(|generation| *generation = generation.wrapping_add(1));
        })
    }

    /// What a successful MCP OAuth login invalidates; holds the services weakly.
    pub(crate) fn oauth_login_invalidation(
        self: &Arc<Self>,
    ) -> crate::mcp::oauth::OAuthLoginInvalidation {
        let services = Arc::downgrade(self);
        Arc::new(move || {
            if let Some(services) = services.upgrade() {
                services.invalidate_mcp_runtimes();
            }
        })
    }

    /// Refreshes shared caches and standalone consumers.
    pub(crate) fn invalidate_caches(&self) {
        self.clear_source_caches();
        self.changes
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    pub(crate) fn subscribe_thread_changes(&self) -> watch::Receiver<ThreadConfigGeneration> {
        self.thread_changes.subscribe()
    }

    pub(crate) fn thread_config_generation(&self) -> ThreadConfigGeneration {
        *self.thread_changes.borrow()
    }

    pub(crate) fn publish_runtime_if_current(
        &self,
        expected: ThreadConfigGeneration,
        publish: impl FnOnce(),
    ) -> bool {
        let owner = self.thread_changes.borrow();
        if *owner != expected {
            return false;
        }
        publish();
        true
    }
    fn clear_source_caches(&self) {
        self.plugins.clear_cache();
        self.skills.clear_cache();
    }
    /// The plugins `input` selects, as Codex's session asks its plugin manager when it builds the
    /// session's hook configuration from the session's own configuration.
    pub async fn plugins_for_config(
        &self,
        input: &super::PluginsConfigInput,
    ) -> PluginLoadOutcome<McpServerConfig> {
        self.plugins.plugins_for_config(input).await
    }
    /// Skill snapshots for `skills/list`, one per requested cwd in request order.
    ///
    /// As in Codex, every cwd shares one request-scoped view of host roots, project roots are
    /// read through `fs` (the default executor environment's filesystem; none skips them), and
    /// `force_reload` bypasses the per-cwd cache. A relative cwd resolves against the server's
    /// working directory.
    pub async fn skills_for_cwds(
        &self,
        cwds: Vec<PathBuf>,
        force_reload: bool,
        fs: Option<Arc<dyn ExecutorFileSystem>>,
    ) -> Vec<(PathBuf, io::Result<HostSkillsSnapshot>)> {
        const SKILLS_LIST_CWD_CONCURRENCY: usize = 5;
        if force_reload {
            self.plugins.clear_cache();
            self.skills.clear_cache();
        }
        let request = self.skills.for_request();
        let request = &request;
        let mut data = futures::stream::iter(cwds.into_iter().enumerate())
            .map(|(index, cwd)| {
                let fs = fs.clone();
                async move {
                    let snapshot = Box::pin(async {
                        let absolute = AbsolutePathBuf::from_absolute_path(&cwd)?;
                        let config = self.config_manager.load_for_cwd(absolute).await?;
                        let input = config.plugins_config_input();
                        let plugins = self.plugins.plugins_for_config(&input).await;
                        let skills_input = HostSkillsLoadInput::new(
                            config.cwd.clone(),
                            plugins.effective_plugin_skill_roots(),
                            config.config_layer_stack.clone(),
                        )
                        .with_plugin_skill_snapshots(
                            self.plugins.plugin_skill_snapshots_for_config(&input),
                        );
                        Ok(request
                            .snapshot_for_cwd(&skills_input, force_reload, fs)
                            .await)
                    })
                    .await;
                    (index, cwd, snapshot)
                }
            })
            .buffer_unordered(SKILLS_LIST_CWD_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        data.sort_unstable_by_key(|(index, _, _)| *index);
        data.into_iter()
            .map(|(_, cwd, snapshot)| (cwd, snapshot))
            .collect()
    }
    pub async fn snapshot(&self, cwd: AbsolutePathBuf) -> io::Result<PluginSnapshot> {
        let config = Arc::new(self.config_manager.load_for_cwd(cwd).await?);
        self.snapshot_for_config(config).await
    }
    pub async fn snapshot_for_config(
        &self,
        config: Arc<PluginRuntimeConfig>,
    ) -> io::Result<PluginSnapshot> {
        let input = config.plugins_config_input();
        let plugins = Arc::new(self.plugins.plugins_for_config(&input).await);
        let skill_input = HostSkillsLoadInput::new(
            config.cwd.clone(),
            plugins.effective_plugin_skill_roots(),
            config.config_layer_stack.clone(),
        )
        .with_plugin_skill_snapshots(self.plugins.plugin_skill_snapshots_for_config(&input));
        let skills = self
            .skills
            .snapshot_for_config(&skill_input, Some(self.config_manager.fs.clone()))
            .await;
        let mcp_catalog = Arc::new(config.mcp_catalog(&plugins));
        Ok(PluginSnapshot {
            config,
            plugins,
            skills,
            mcp_catalog,
        })
    }
    pub async fn install(
        &self,
        request: PluginInstallRequest,
    ) -> Result<PluginInstallOutcome, super::PluginInstallError> {
        Box::pin(self.install_with_notifications(request, None)).await
    }

    pub(super) async fn install_with_notifications(
        &self,
        request: PluginInstallRequest,
        notifications: Option<ra_protocol::server::PluginInstallNotifications>,
    ) -> Result<PluginInstallOutcome, super::PluginInstallError> {
        let write = self.writes.lock().await;
        let config = self
            .config_manager
            .load_for_cwd(
                request
                    .marketplace_path
                    .parent()
                    .map(AbsolutePathBuf::from_absolute_path)
                    .transpose()
                    .map_err(|err| super::PluginInstallError::Config(anyhow::Error::new(err)))?
                    .unwrap_or_else(|| self.config_manager.home().clone()),
            )
            .await
            .map_err(|err| super::PluginInstallError::Config(anyhow::Error::new(err)))?;
        let config_cwd = config.cwd.clone();
        let outcome = self
            .plugins
            .install_plugin(&config.config_layer_stack, request)
            .await?;
        let config = match self.config_manager.load_for_cwd(config_cwd).await {
            Ok(reloaded_config) => reloaded_config,
            Err(err) => {
                tracing::warn!(
                    "failed to reload config after plugin install, using current config: {err:?}"
                );
                config
            }
        };
        self.reload_user_config().await;
        drop(write);

        // Codex starts a silent login for each of the plugin's MCP servers that supports OAuth.
        let plugin_mcp_servers = super::loader::load_configured_plugin_mcp_servers(
            outcome.installed_path.as_path(),
            &outcome.plugin_id,
            &config.config_layer_stack,
            config.home.as_path(),
        )
        .await;
        if !plugin_mcp_servers.is_empty() {
            let redirect_mode =
                crate::mcp::oauth::plugin_redirect_mode(outcome.installed_path.as_path());
            crate::mcp::oauth::start_plugin_mcp_oauth_logins(
                &config,
                &outcome.plugin_id.as_key(),
                plugin_mcp_servers,
                redirect_mode,
                self.mcp_runtime_invalidation(),
                notifications,
            )
            .await;
        }
        Ok(outcome)
    }
    pub async fn uninstall(&self, id: String) -> Result<(), super::PluginUninstallError> {
        let _write = self.writes.lock().await;
        self.plugins.uninstall_plugin(id).await?;
        self.refresh_plugin_sources().await;
        Ok(())
    }
    pub async fn set_enabled(&self, id: String, enabled: bool) -> io::Result<()> {
        let _write = self.writes.lock().await;
        // Match a single-value configuration write, which only clears shared caches.
        ra_config::set_user_plugin_enabled(self.config_manager.home().as_path(), id, enabled)
            .await?;
        self.invalidate_caches();
        Ok(())
    }
    /// Writes one user-config value; plugin toggles go through this path as in the source.
    pub async fn write_config_value(
        &self,
        params: ra_protocol::server::protocol::ConfigValueWriteParams,
    ) -> Result<
        ra_protocol::server::protocol::ConfigWriteResponse,
        crate::config_manager_service::ConfigManagerError,
    > {
        let _write = self.writes.lock().await;
        let response = Box::pin(self.config_manager.write_value(params)).await?;
        self.invalidate_caches();
        Ok(response)
    }
    /// Writes ordered user-config edits. Edits limited to session-static defaults do not clear
    /// plugin or skill caches, matching the source mutation handling.
    pub async fn batch_write_config(
        &self,
        params: ra_protocol::server::protocol::ConfigBatchWriteParams,
    ) -> Result<
        ra_protocol::server::protocol::ConfigWriteResponse,
        crate::config_manager_service::ConfigManagerError,
    > {
        let _write = self.writes.lock().await;
        Box::pin(self.batch_write_config_locked(params)).await
    }

    pub(super) async fn batch_write_config_locked(
        &self,
        params: ra_protocol::server::protocol::ConfigBatchWriteParams,
    ) -> Result<
        ra_protocol::server::protocol::ConfigWriteResponse,
        crate::config_manager_service::ConfigManagerError,
    > {
        let session_defaults_only = !params.edits.is_empty()
            && params.edits.iter().all(|edit| {
                matches!(
                    edit.key_path.as_str(),
                    "model"
                        | "model_reasoning_effort"
                        | "plan_mode_reasoning_effort"
                        | "service_tier"
                        | "personality"
                )
            });
        let reload = params.reload_user_config;
        let response = Box::pin(self.config_manager.batch_write(params)).await?;
        if !session_defaults_only {
            if reload {
                self.reload_user_config().await;
            } else {
                self.invalidate_caches();
            }
        }
        Ok(response)
    }

    pub(super) async fn update_runtime_feature_enablement(
        &self,
        enablement: &BTreeMap<String, bool>,
    ) -> Result<(), JsonRpcErrorObject> {
        let _write = self.writes.lock().await;
        if enablement.is_empty() {
            self.clear_source_caches();
            return Ok(());
        }
        self.config_manager
            .extend_runtime_feature_enablement(enablement)
            .map_err(|()| internal("failed to update feature enablement"))?;
        let config = self
            .config_manager
            .load_latest_config()
            .await
            .map_err(|err| feature_config_error(&err))?;
        self.api_key_model_discovery
            .set_enabled(config.features.enabled(Feature::ApiKeyModelDiscovery));
        self.reload_user_config().await;
        Ok(())
    }

    pub(super) fn loaded_config_refresh(
        &self,
        thread_id: &str,
    ) -> Option<Arc<ThreadConfigRefresh>> {
        self.thread_reloads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(Weak::upgrade)
            .find(|refresh| refresh.is_bound_to(thread_id))
    }

    /// Registers a loaded thread's runtime refresh for writes that reload user configuration.
    pub(crate) fn register_thread_reload(&self, refresh: &Arc<ThreadConfigRefresh>) {
        let mut reloads = self
            .thread_reloads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reloads.retain(|refresh| refresh.strong_count() > 0);
        reloads.push(Arc::downgrade(refresh));
    }

    /// Codex's `reload_user_config` refreshes every loaded thread before the write responds.
    /// Standalone consumers retain their independent subscription.
    async fn reload_user_config(&self) {
        self.invalidate_caches();
        self.thread_changes.send_modify(|generation| {
            generation.reload = generation.reload.wrapping_add(1);
        });
        self.reconcile_threads().await;
    }

    pub(super) async fn refresh_plugin_sources(&self) {
        self.invalidate();
        self.reconcile_threads().await;
    }

    async fn reconcile_threads(&self) {
        let reloads: Vec<_> = self
            .thread_reloads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for refresh in reloads {
            Box::pin(refresh.reconcile(false)).await;
        }
    }
    /// Persists a skill enablement override in the product home config.
    pub async fn write_skill_config(&self, edit: ra_config::ConfigEdit) -> anyhow::Result<()> {
        let _write = self.writes.lock().await;
        ra_config::ConfigEditsBuilder::new(self.config_manager.home().as_path())
            .with_edits([edit])
            .apply()
            .await?;
        self.invalidate_caches();
        Ok(())
    }
    pub async fn read(&self, request: PluginReadRequest) -> Result<PluginReadOutcome, String> {
        let config = self
            .config_manager
            .load_non_project_config()
            .await
            .map_err(|err| err.to_string())?;
        self.plugins
            .read_plugin_for_config(&config.plugins_config_input(), &request)
            .await
            .map_err(|err| err.to_string())
    }
    pub async fn add_marketplace(
        &self,
        request: MarketplaceAddRequest,
    ) -> Result<MarketplaceAddOutcome, super::marketplace_add::MarketplaceAddError> {
        let _write = self.writes.lock().await;
        let config = self
            .config_manager
            .load_non_project_config()
            .await
            .map_err(|err| {
                super::marketplace_add::MarketplaceAddError::Internal(err.to_string())
            })?;
        let outcome = add_marketplace(
            self.config_manager.home().to_path_buf(),
            config.config_layer_stack.requirements().clone(),
            request,
        )
        .await?;
        self.invalidate_caches();
        Ok(outcome)
    }
    pub async fn remove_marketplace(
        &self,
        request: MarketplaceRemoveRequest,
    ) -> Result<MarketplaceRemoveOutcome, super::marketplace_remove::MarketplaceRemoveError> {
        let _write = self.writes.lock().await;
        let config = self
            .config_manager
            .load_non_project_config()
            .await
            .map_err(|err| {
                super::marketplace_remove::MarketplaceRemoveError::Internal(err.to_string())
            })?;
        let outcome = remove_marketplace(
            self.config_manager.home().to_path_buf(),
            config.config_layer_stack,
            request,
        )
        .await?;
        self.invalidate_caches();
        Ok(outcome)
    }
    pub async fn upgrade_marketplaces(
        &self,
        name: Option<String>,
    ) -> Result<ConfiguredMarketplaceUpgradeOutcome, String> {
        let _write = self.writes.lock().await;
        let config = self
            .config_manager
            .load_non_project_config()
            .await
            .map_err(|err| err.to_string())?;
        let input = config.plugins_config_input();
        let reload = self.config_manager.config_reloader(None);
        let plugins = self.plugins.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            plugins.upgrade_configured_marketplaces_for_config(&input, name.as_deref(), &reload)
        })
        .await
        .map_err(|err| err.to_string())??;
        if !outcome.upgraded_roots.is_empty() {
            self.refresh_plugin_sources().await;
        }
        Ok(outcome)
    }
    /// Explicit startup entry point; ordinary read/list calls need not initiate downloads.
    pub async fn start_background_updates(self: &Arc<Self>) -> io::Result<()> {
        let config = self.config_manager.load_non_project_config().await?;
        self.start_installed_bundle_sync(None);
        self.plugins.maybe_start_plugin_startup_tasks_for_config(
            &config.plugins_config_input(),
            self.config_manager.config_reloader(None),
            Some(self.effective_plugins_changed_callback()),
        );
        Ok(())
    }
}

/// The outcome of the latest reconciliation of a bound consumer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConsumerReconcile {
    /// The service invalidation generation this outcome reflects.
    generation: u64,
    /// Declarations left out of the consumer, with the reason.
    unavailable: Vec<(String, String)>,
    /// A configuration or replacement failure; the consumer keeps its previous state.
    error: Option<String>,
}

impl ConsumerReconcile {
    /// The service invalidation generation this outcome reflects.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Declarations left out of the consumer, with the reason.
    #[must_use]
    pub fn unavailable(&self) -> &[(String, String)] {
        &self.unavailable
    }

    /// A configuration or replacement failure; the consumer keeps its previous state.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

/// Keeps a consumer reconciled with the services' effective configuration and plugins.
///
/// Dropping the binding stops future reconciliation; the consumer keeps its last applied state.
pub struct ConsumerBinding {
    task: tokio::task::JoinHandle<()>,
    applied: watch::Receiver<Option<ConsumerReconcile>>,
}
impl ConsumerBinding {
    /// Observes reconciliation outcomes; empty until the first one is published.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<Option<ConsumerReconcile>> {
        self.applied.clone()
    }
    /// Waits until an outcome for `generation` or a later invalidation is published. Returns the
    /// latest outcome, or none when the binding ended first.
    pub async fn wait_for(&self, generation: u64) -> Option<ConsumerReconcile> {
        let mut applied = self.applied.clone();
        applied
            .wait_for(|outcome| {
                outcome
                    .as_ref()
                    .is_some_and(|outcome| outcome.generation >= generation)
            })
            .await
            .ok()
            .and_then(|outcome| outcome.clone())
    }
}
impl Drop for ConsumerBinding {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl PluginServices {
    /// The current invalidation generation; each successful mutation advances it.
    pub fn generation(&self) -> u64 {
        *self.changes.borrow()
    }

    /// Applies the effective state for `cwd` now and after every invalidation. Requests coalesce:
    /// only the newest state is applied. `consumer` is held weakly, so the binding ends with it.
    fn bind_consumer<T, F, Fut>(
        self: &Arc<Self>,
        consumer: &Arc<T>,
        cwd: AbsolutePathBuf,
        mut extra_changes: Option<watch::Receiver<u64>>,
        apply: F,
    ) -> ConsumerBinding
    where
        T: Send + Sync + 'static,
        F: Fn(Arc<T>, PluginSnapshot) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = (Vec<(String, String)>, Option<String>)> + Send,
    {
        let services = Arc::downgrade(self);
        let consumer = Arc::downgrade(consumer);
        let mut changes = self.changes.subscribe();
        let (publish, applied) = watch::channel(None);
        let task = tokio::spawn(async move {
            loop {
                let generation = *changes.borrow_and_update();
                if let Some(extra) = &mut extra_changes {
                    extra.borrow_and_update();
                }
                let (Some(services), Some(consumer)) = (services.upgrade(), consumer.upgrade())
                else {
                    break;
                };
                let outcome = match services.snapshot(cwd.clone()).await {
                    Ok(snapshot) => {
                        let (unavailable, error) = apply(consumer, snapshot).await;
                        ConsumerReconcile {
                            generation,
                            unavailable,
                            error,
                        }
                    }
                    Err(error) => ConsumerReconcile {
                        generation,
                        unavailable: Vec::new(),
                        error: Some(format!("failed to reload config: {error}")),
                    },
                };
                drop(services);
                publish.send_replace(Some(outcome));
                let next = match &mut extra_changes {
                    Some(extra) => {
                        tokio::select! {
                            result = changes.changed() => result,
                            result = extra.changed() => result,
                        }
                    }
                    None => changes.changed().await,
                };
                if next.is_err() {
                    break;
                }
            }
        });
        ConsumerBinding { task, applied }
    }

    /// Keeps `runtime` reconciled with the effective MCP catalog, as the source requests an MCP
    /// runtime refresh for each loaded thread when effective plugins change.
    pub fn bind_mcp_runtime(
        self: &Arc<Self>,
        runtime: &Arc<crate::mcp::CodingMcpRuntime>,
        cwd: AbsolutePathBuf,
    ) -> ConsumerBinding {
        let user_file = self.config_manager.user_config_path().ok();
        runtime.set_oauth_login_invalidation(self.oauth_login_invalidation());
        let mcp_runtime_changes = Some(self.mcp_runtime_changes.subscribe());
        self.bind_consumer(
            runtime,
            cwd,
            mcp_runtime_changes,
            move |runtime, snapshot| {
                let mut plan = super::runtime_config::runtime_mcp_servers(
                    &snapshot.config,
                    &snapshot.mcp_catalog,
                    user_file.as_ref(),
                    runtime.elicitation_owner.as_ref(),
                    runtime.remote_mcp.as_deref(),
                );
                async move {
                    let unavailable = std::mem::take(&mut plan.unavailable);
                    let error = runtime
                        .replace_mcp_servers_with(plan, |publish| {
                            publish();
                            true
                        })
                        .await
                        .err()
                        .map(|error| error.to_string());
                    (unavailable, error)
                }
            },
        )
    }

    /// Keeps `runtime` on the effective hook configuration, as the source refreshes loaded hook
    /// runtimes when effective plugins change. Running background handlers are kept.
    pub fn bind_hook_runtime(
        self: &Arc<Self>,
        runtime: &Arc<crate::hooks::ProductHookRuntime>,
        cwd: AbsolutePathBuf,
    ) -> ConsumerBinding {
        self.bind_consumer(runtime, cwd, None, |runtime, snapshot| {
            runtime.refresh(snapshot.hooks_config());
            async { (Vec::new(), None) }
        })
    }
}
