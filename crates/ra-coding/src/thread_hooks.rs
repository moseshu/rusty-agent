// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! A thread's product hooks: what Codex keeps as a session's `services.hooks`, built when the
//! session is created (`core/src/session/session.rs`) from the configuration
//! `build_hooks_config` (`core/src/session/mod.rs`) derives.
//!
//! The hooks belong to the thread. The thread factory builds them from the thread's own product
//! configuration and installs them as the thread's host hooks; the app server binds them to the
//! thread's event stream once it is loaded, where their runs are reported in order with the turn
//! events, and closes them once it has shut down.
//!
//! # Differences from Codex
//!
//! - A thread is built only with a product configuration; without one it has no product hooks,
//!   since there is no configuration layer stack to read them from.
//! - The thread turn each hook run belongs to is resolved by the hook bridge from the runs it
//!   binds, rather than kept here.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use futures::FutureExt;
use futures::future::BoxFuture;
use ra_config::Feature;
use ra_core::session::SessionId;
use ra_protocol::{
    frame::JsonRpcErrorObject,
    server::{ThreadProductBinding, ThreadProductRuntime},
};
use ra_runtime::thread::ThreadEvent;

use crate::config::{Config, ConfigBuilder};
use crate::hook_mcp_executor::CodingHookMcpExecutor;
use crate::hooks::{
    HookMcpCall, HookMcpExecutor, HooksConfig, ProductHookRuntime, ProductHookSession,
};
use crate::host::CodingHost;
use crate::shell_command::shell_detect::{DetectedShell, ShellType, default_user_shell};
use crate::thread_config::{ThreadConfigGeneration, ThreadConfigRefresh};

/// Builds the hook configuration of one configuration snapshot, with the hooks of its enabled
/// plugins: Codex's `build_hooks_config`.
///
/// Plugins come from the host's package services, asked with this configuration's plugin input;
/// a host without them contributes none, and the user, project and managed layers still load.
/// The shell is the local environment's, as Codex derives it from the turn environment's shell.
pub(crate) async fn build_hooks_config(
    config: &Config,
    plugins: Option<&crate::plugins::PluginServices>,
    disabled_plugin_ids: &[String],
) -> HooksConfig {
    let (shell_program, shell_args) = hook_shell(&default_user_shell());
    let (plugin_hook_sources, plugin_hook_load_warnings) = match plugins {
        Some(plugins) => {
            let outcome = plugins
                .plugins_for_config(&config.plugins_config_input())
                .await
                .without_plugins(disabled_plugin_ids);
            (
                outcome.effective_plugin_hook_sources(),
                outcome.effective_plugin_hook_warnings(),
            )
        }
        None => (Vec::new(), Vec::new()),
    };
    HooksConfig {
        legacy_notify_argv: config.notify.clone(),
        feature_enabled: config.features.enabled(Feature::CodexHooks),
        bypass_hook_trust: config.bypass_hook_trust,
        config_layer_stack: Some(config.config_layer_stack.clone()),
        plugin_hook_sources,
        plugin_hook_load_warnings,
        shell_program: Some(shell_program),
        shell_args,
    }
}

/// Codex's `shell.derive_exec_args("", false)` with the program split off and the empty command
/// dropped.
fn hook_shell(shell: &DetectedShell) -> (String, Vec<String>) {
    let program = shell.shell_path.to_string_lossy().into_owned();
    let args = match shell.shell_type {
        ShellType::Zsh | ShellType::Bash | ShellType::Sh => vec!["-c".to_owned()],
        ShellType::PowerShell => vec!["-NoProfile".to_owned(), "-Command".to_owned()],
        ShellType::Cmd => vec!["/c".to_owned()],
    };
    (program, args)
}

/// One thread's product hooks, for the app server to bind and close with the thread.
pub struct CodingThreadHooks {
    runtime: Arc<ProductHookRuntime>,
    refresh: OnceLock<Arc<ThreadConfigRefresh>>,
    refresh_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    executor: Arc<crate::thread_environments::ThreadExecutorHooks>,
    /// Warnings from loading the hooks, shown once the thread can report them.
    startup_warnings: Mutex<Vec<String>>,
}

impl std::fmt::Debug for CodingThreadHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodingThreadHooks").finish_non_exhaustive()
    }
}

impl CodingThreadHooks {
    /// Builds the hooks of the thread `thread_id` from its configuration, as Codex builds a
    /// session's.
    ///
    /// # Errors
    ///
    /// When a required managed hook fails to load, which fails the thread's creation.
    pub(crate) async fn build(
        config: &Config,
        host: &CodingHost,
        thread_id: SessionId,
        discovery: Arc<crate::thread_environments::ThreadCapabilityDiscovery>,
        role: crate::hooks::HookThreadRole,
    ) -> anyhow::Result<Self> {
        let hooks_config =
            build_hooks_config(config, host.plugin_services().map(Arc::as_ref), &[]).await;
        let cwd = ra_paths::AbsolutePathBuf::from_absolute_path(host.workspace_root())?;
        let mcp_executor: Arc<dyn HookMcpExecutor> = match host.mcp_runtime() {
            Some(runtime) => Arc::new(CodingHookMcpExecutor::new(
                Arc::clone(runtime),
                thread_id.clone(),
            )),
            None => Arc::new(NoMcpRuntime),
        };
        let runtime = ProductHookRuntime::with_role(
            hooks_config,
            ProductHookSession {
                session_id: thread_id,
                cwd,
                model: config.model.clone().unwrap_or_default(),
                approval_policy: config.permissions.approval_policy.value(),
                transcript_path: None,
            },
            mcp_executor,
            role,
        )?;
        runtime.set_feedback_policy(config);
        let executor = crate::thread_environments::ThreadExecutorHooks::build(
            config, host, &runtime, discovery,
        );
        runtime.set_executor_hook_sources(executor.clone());
        let startup_warnings = Mutex::new(runtime.startup_warnings());
        Ok(Self {
            runtime,
            refresh: OnceLock::new(),
            refresh_task: Mutex::new(None),
            executor,
            startup_warnings,
        })
    }

    /// As Codex's threads share its process-wide environment manager, threads of one set of
    /// plugin services share theirs with each other and with global MCP OAuth logins, built from
    /// the host's startup configuration. Without plugin services a thread prepares its own.
    async fn executor_manager(
        config: &Config,
        builder: &ConfigBuilder,
        plugins: Option<&Arc<crate::plugins::PluginServices>>,
    ) -> anyhow::Result<Arc<ra_executor::EnvironmentManager>> {
        if let Some(plugins) = plugins {
            return plugins.executor_environments(Some(builder)).await;
        }
        crate::thread_environments::ThreadExecutorHooks::prepare_manager(
            config,
            builder.ignores_user_config(),
        )
        .await
    }

    pub(crate) async fn build_refreshing(
        config: Config,
        builder: ConfigBuilder,
        host: &mut CodingHost,
        thread_id: SessionId,
        generation: ThreadConfigGeneration,
        request: Option<&ra_protocol::server::ThreadFactoryRequest>,
        role: crate::hooks::HookThreadRole,
    ) -> anyhow::Result<Self> {
        use crate::thread_config::ThreadExecutorMcp;
        use crate::thread_executor_mcp::{
            ExecutorMcpReadiness, ExecutorMcpSelection, StartupRetry, ThreadMcpDiscovery,
        };
        use ra_protocol::server::{InternalSessionSource, SessionSource};

        let policy = request.map(|request| (request.policy(), request.session_source()));
        let plugins = host.plugin_services().cloned();
        let manager = Self::executor_manager(&config, &builder, plugins.as_ref()).await?;
        let environments = policy.and_then(|(policy, _)| policy.environments());
        crate::thread_environments::validate_selection(
            environments,
            host.workspace_root(),
            &manager,
        )?;
        let isolated = matches!(
            policy.map(|(_, source)| source),
            Some(SessionSource::Internal(InternalSessionSource::Guardian))
        );
        let discovery = Arc::new(crate::thread_environments::ThreadCapabilityDiscovery::new(
            Arc::clone(&manager),
            isolated,
        ));
        let default_environments;
        let environments = if let Some(environments) = environments {
            environments
        } else {
            default_environments =
                crate::thread_environments::default_thread_environments(&manager, &config.cwd);
            &default_environments
        };
        discovery
            .resolve_executors(
                config
                    .features
                    .enabled(ra_config::Feature::DeferredExecutor),
                environments,
                StartupRetry::Reuse,
            )
            .await;
        let executor_mcp = plugins.is_some().then(|| {
            let discovery = ThreadMcpDiscovery::new(Arc::clone(&discovery));
            let selection = ExecutorMcpSelection::new(
                environments,
                policy
                    .and_then(|(policy, _)| policy.selected_capability_roots())
                    .unwrap_or_default(),
                config.permissions.permission_profile().clone(),
            );
            let readiness = if host.mcp_runtime().is_none() {
                ExecutorMcpReadiness::capture(&discovery, &selection)
            } else {
                ExecutorMcpReadiness::default()
            };
            ThreadExecutorMcp {
                discovery,
                selection,
                readiness,
            }
        });
        let mcp = match &plugins {
            Some(plugins) if host.mcp_runtime().is_none() => {
                let mcp = ThreadConfigRefresh::build_mcp(
                    &config,
                    plugins,
                    Some(Arc::clone(&manager)),
                    executor_mcp.as_ref(),
                    request
                        .map(|request| request.client_mcp_extensions().clone())
                        .unwrap_or_default(),
                )
                .await?;
                mcp.set_oauth_login_invalidation(plugins.oauth_login_invalidation());
                *host = host.clone().with_mcp_runtime(Arc::clone(&mcp));
                Some(mcp)
            }
            _ => None,
        };
        let hooks = Self::build(&config, host, thread_id, discovery, role).await?;
        if let Some(plugins) = plugins {
            // Codex registers a loaded thread's skill roots when its listener attaches and
            // releases them when the thread unloads.
            let skills_watch = plugins
                .register_thread_skill_roots(&config, &manager, environments)
                .await;
            let refresh = Arc::new(ThreadConfigRefresh::new(
                config,
                generation,
                builder,
                plugins,
                Arc::clone(&hooks.runtime),
                mcp,
                executor_mcp,
            ));
            refresh.hold_skills_watch(skills_watch);
            hooks.bind_refresh(Arc::clone(&refresh));
            host.bind_thread_config(refresh);
        }
        Ok(hooks)
    }

    fn bind_refresh(&self, refresh: Arc<ThreadConfigRefresh>) {
        let mut changes = refresh.subscribe();
        let mut executor_changes = refresh.subscribe_executor_changes();
        refresh.register();
        let weak = Arc::downgrade(&refresh);
        self.refresh
            .set(refresh)
            .unwrap_or_else(|_| unreachable!("bound once"));
        let task = tokio::spawn(async move {
            loop {
                changes.borrow_and_update();
                executor_changes.borrow_and_update();
                let Some(refresh) = weak.upgrade() else { break };
                refresh.reconcile(false).await;
                drop(refresh);
                tokio::select! {
                    result = changes.changed() => if result.is_err() { break; },
                    result = executor_changes.changed() => if result.is_err() { break; },
                }
            }
        });
        *self
            .refresh_task
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(task);
    }

    pub(crate) fn install(
        &self,
        config: ra_runtime::runner::RunConfig,
    ) -> ra_runtime::runner::RunConfig {
        self.install_hooks(config, true)
    }

    pub(crate) fn install_spawned(
        &self,
        config: ra_runtime::runner::RunConfig,
    ) -> ra_runtime::runner::RunConfig {
        self.install_hooks(config, false)
    }

    fn install_hooks(
        &self,
        config: ra_runtime::runner::RunConfig,
        use_default_environments: bool,
    ) -> ra_runtime::runner::RunConfig {
        let mut config = config;
        if let Some(mut settings) = config
            .app_context()
            .and_then(|value| value.downcast_ref::<crate::thread_settings::CodingThreadSettings>())
            .cloned()
        {
            if use_default_environments {
                settings.environments = self.executor.default_environments();
            }
            settings.executor_environments = Some(self.executor.manager());
            settings.thread_config_refresh = self.refresh.get().map(Arc::downgrade);
            settings.tool_hook_results = Some(self.runtime.tool_hook_results());
            config = config.with_app_context(Arc::new(settings));
        }
        config
            .with_user_hooks(self.runtime.user_hooks())
            .with_step_execution_observer(self.executor.clone())
    }

    /// Tests the enabled projection of the production cleanup app policy.
    #[cfg(feature = "test-api")]
    #[doc(hidden)]
    #[must_use]
    pub fn app_tool_enabled_for_test(
        stack: &ra_config::ConfigLayerStack,
        info: &ra_mcp::catalog::McpToolInfo,
    ) -> bool {
        crate::thread_environments::app_policy::app_tool_enabled(stack, info)
    }

    /// Builds the production hook runtime for external integration tests.
    #[cfg(feature = "test-api")]
    #[doc(hidden)]
    pub async fn build_for_test(
        config: &Config,
        host: &CodingHost,
        thread_id: SessionId,
    ) -> anyhow::Result<Self> {
        use crate::thread_environments::{
            ThreadCapabilityDiscovery, ThreadExecutorHooks, validate_selection,
        };

        let manager = ThreadExecutorHooks::prepare_manager(config, false).await?;
        validate_selection(None, host.workspace_root(), &manager)?;
        Self::build(
            config,
            host,
            thread_id,
            Arc::new(ThreadCapabilityDiscovery::new(manager, false)),
            crate::hooks::HookThreadRole::Root,
        )
        .await
    }

    /// Builds and binds the production refresh path for integration tests.
    #[cfg(feature = "test-api")]
    #[doc(hidden)]
    pub async fn build_refreshing_for_test(
        builder: ConfigBuilder,
        host: &CodingHost,
        thread_id: SessionId,
    ) -> anyhow::Result<Self> {
        let generation = host
            .plugin_services()
            .map_or_else(Default::default, |plugins| {
                plugins.thread_config_generation()
            });
        let config = builder.clone().build().await?;
        Box::pin(Self::build_refreshing(
            config,
            builder,
            &mut host.clone(),
            thread_id,
            generation,
            None,
            crate::hooks::HookThreadRole::Root,
        ))
        .await
    }

    /// Returns the last successfully published source owner for integration tests.
    #[cfg(feature = "test-api")]
    #[doc(hidden)]
    pub async fn refresh_generation_for_test(&self) -> Option<u64> {
        match self.refresh.get() {
            Some(refresh) => Some(refresh.applied_generation().await),
            None => None,
        }
    }

    /// Returns the published plugin and MCP settings for integration tests.
    #[cfg(feature = "test-api")]
    #[doc(hidden)]
    pub async fn runtime_config_for_test(&self) -> Option<crate::plugins::PluginRuntimeConfig> {
        match self.refresh.get() {
            Some(refresh) => Some(refresh.runtime_config_for_test().await),
            None => None,
        }
    }

    /// Installs the same production hook and step bindings as the default factory.
    #[cfg(feature = "test-api")]
    #[doc(hidden)]
    pub fn install_for_test(
        &self,
        config: ra_runtime::runner::RunConfig,
    ) -> ra_runtime::runner::RunConfig {
        self.install(config)
    }

    /// The hooks, as the runtime's host hooks and the network approval path call them.
    #[must_use]
    pub fn runtime(&self) -> &Arc<ProductHookRuntime> {
        &self.runtime
    }

    /// The hooks of an agent this thread spawns, as session `session_id`: Codex's spawned
    /// session builds its own hook runtime from the configuration it copies, with an MCP executor
    /// naming its own thread, the same feedback limits, and executor hooks of its own over the same
    /// environments. Built before the agent's rollout exists; see
    /// [`ProductHookRuntime::set_own_rollout`].
    pub(crate) async fn spawn_child(
        &self,
        session_id: SessionId,
        identity: crate::hooks::ChildHookIdentity,
        host: &CodingHost,
        config: &ra_runtime::runner::RunConfig,
    ) -> anyhow::Result<(Self, Option<Arc<crate::mcp::CodingMcpRuntime>>)> {
        let refresh = self.refresh.get();
        let spawned_mcp = match refresh {
            Some(refresh) => Box::pin(refresh.build_spawned_mcp(&session_id, config)).await?,
            None => None,
        };
        let mcp = spawned_mcp
            .as_ref()
            .map(|spawned| Arc::clone(&spawned.runtime));
        let mcp_for_hooks = mcp.as_ref().or_else(|| host.mcp_runtime());
        let mcp_executor: Arc<dyn HookMcpExecutor> = match mcp_for_hooks {
            Some(runtime) => Arc::new(CodingHookMcpExecutor::new(
                Arc::clone(runtime),
                session_id.clone(),
            )),
            None => Arc::new(NoMcpRuntime),
        };
        let parent = self.runtime.session();
        let session = ProductHookSession {
            session_id,
            cwd: parent.cwd.clone(),
            model: parent.model.clone(),
            approval_policy: parent.approval_policy,
            transcript_path: None,
        };
        let runtime = self.runtime.spawn_child(session, identity, mcp_executor)?;
        let executor = self.executor.for_runtime(&runtime, mcp_for_hooks.cloned());
        runtime.set_executor_hook_sources(executor.clone());
        let hooks = Self {
            runtime,
            refresh: OnceLock::new(),
            refresh_task: Mutex::new(None),
            executor,
            startup_warnings: Mutex::new(Vec::new()),
        };
        if let Some((parent, spawned_mcp)) = refresh.zip(spawned_mcp) {
            hooks.bind_refresh(spawned_mcp.refresh(parent, Arc::clone(hooks.runtime())));
        }
        Ok((hooks, mcp))
    }

    /// Forgets what was kept for the turn `turn_id`: its executor steps and the tool results no
    /// post hook took. Done when a turn ends, not while it waits for approval.
    pub(crate) fn finish_turn(&self, turn_id: &str) {
        self.executor.finish_turn(turn_id);
        self.runtime.finish_turn_tool_results(turn_id);
    }
}

#[async_trait]
impl ThreadProductRuntime for CodingThreadHooks {
    fn bind_thread(&self, binding: ThreadProductBinding) {
        let events = binding.event_sender();
        // Codex shows the hooks' startup warnings among the session's first events, ahead of any
        // turn.
        let warnings = std::mem::take(
            &mut *self
                .startup_warnings
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        for message in warnings {
            let _ = events.send(ThreadEvent::Warning { message });
        }
        self.runtime.bind_thread_events(events);
        self.runtime.bind_transcript(binding.thread_handle());
        if let Some(refresh) = self.refresh.get() {
            refresh.bind_thread(Some((binding.thread_id().clone(), binding.thread_handle())));
        }
    }

    fn mcp_runtime(&self) -> Option<Arc<dyn ra_protocol::server::McpRuntimeControl>> {
        self.executor.mcp_runtime()
    }

    async fn discover_mcp_status(
        &self,
        server_name: Option<&str>,
        full: bool,
    ) -> Option<Result<Vec<ra_protocol::server::protocol::McpServerStatus>, JsonRpcErrorObject>>
    {
        Box::pin(self.refresh.get()?.discover_mcp_status(server_name, full))
            .await
            .map(|result| {
                result.map_err(|error| JsonRpcErrorObject::internal_error(error.to_string()))
            })
    }

    async fn activate_turn(&self) {
        if let Some(refresh) = self.refresh.get() {
            refresh.activate_turn().await;
        }
    }

    fn on_thread_event(&self, event: &ThreadEvent) {
        if let ThreadEvent::TurnComplete { turn_id, .. }
        | ThreadEvent::TurnAborted { turn_id, .. } = event
        {
            self.finish_turn(turn_id);
        }
    }

    async fn close(&self) {
        if let Some(refresh) = self.refresh.get() {
            refresh.bind_thread(None);
        }
        let task = self
            .refresh_task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        if let Some(refresh) = self.refresh.get() {
            refresh.close().await;
        }
        self.executor.close();
        self.runtime.stop_background().await;
        self.runtime.release_thread_events();
    }
}

impl Drop for CodingThreadHooks {
    fn drop(&mut self) {
        if let Some(task) = self
            .refresh_task
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }
}

/// The MCP executor of a host without an MCP runtime: MCP hooks fail and command hooks still run.
struct NoMcpRuntime;

impl HookMcpExecutor for NoMcpRuntime {
    fn execute(&self, call: HookMcpCall) -> BoxFuture<'_, anyhow::Result<String>> {
        async move {
            anyhow::bail!(
                "MCP server '{}' is not available: this host runs no MCP servers",
                call.server
            )
        }
        .boxed()
    }
}
