// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Selected environment discovery and the execution-step contexts retained for hook cleanup.
//!
//! The primary execution environment is local. Additional remote selections supply MCP only.

pub(crate) mod app_policy;

use crate::{
    config::Config,
    hooks::{ExecutorHookSourceProvider, ProductHookRuntime},
    plugins::ExecutorPluginHookSource,
    thread_settings::CodingThreadSettings,
};
use async_trait::async_trait;
use ra_core::{
    cancel::CancelScope,
    context::RunContext,
    error::{Error, Result},
};
use ra_executor::{
    EnvironmentManager, ExecutorCapabilityDiscoveryCache, ExecutorCapabilityDiscoverySnapshot,
    LOCAL_ENVIRONMENT_ID,
};
use ra_filesystem::{FileSystemSandboxContext, models::PermissionProfile};
use ra_protocol::server::protocol::SelectedCapabilityRoot;
use ra_protocol::server::protocol::{CapabilityRootLocation, TurnEnvironmentParams};
use ra_runtime::runner::StepExecutionObserver;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
};

pub(super) fn default_thread_environments(
    manager: &EnvironmentManager,
    cwd: &ra_paths::AbsolutePathBuf,
) -> Vec<TurnEnvironmentParams> {
    let cwd = ra_paths::LegacyAppPathString::from_string(
        ra_paths::PathUri::from_abs_path(cwd).to_string(),
    );
    manager
        .default_environment_ids()
        .into_iter()
        .map(|environment_id| TurnEnvironmentParams {
            environment_id,
            cwd: cwd.clone(),
            runtime_workspace_roots: None,
        })
        .collect()
}

pub(super) fn validate_selection(
    environments: Option<&[TurnEnvironmentParams]>,
    cwd: &Path,
    manager: &EnvironmentManager,
) -> anyhow::Result<()> {
    if let Some(environments) = environments {
        validate_local_selection(environments, cwd, manager)
            .map_err(ra_protocol::frame::JsonRpcErrorObject::invalid_request)?;
    } else if manager.default_environment_id() != Some(ra_executor::LOCAL_ENVIRONMENT_ID) {
        anyhow::bail!(
            "unsupported default environment selection: this product currently routes execution only to local"
        );
    }
    Ok(())
}

pub(crate) fn validate_local_selection(
    environments: &[TurnEnvironmentParams],
    cwd: &Path,
    manager: &EnvironmentManager,
) -> std::result::Result<(), String> {
    let mut ids = std::collections::HashSet::new();
    let Some(primary) = environments.first() else {
        return Err("unsupported empty environment selection: disabling the local execution tools is not implemented".into());
    };
    for environment in environments {
        let path = environment_path(&environment.cwd)?;
        if path.inferred_native_path_string().len() > 8 * 1024 {
            return Err("turn environment working directory exceeds the maximum size".into());
        }
        if !ids.insert(&environment.environment_id) {
            return Err(format!(
                "duplicate turn environment id `{}`",
                environment.environment_id
            ));
        }
        if manager
            .get_environment(&environment.environment_id)
            .is_none()
        {
            return Err(format!(
                "unknown turn environment id `{}`",
                environment.environment_id
            ));
        }
    }
    if primary.environment_id != ra_executor::LOCAL_ENVIRONMENT_ID {
        return Err(format!(
            "unsupported environment `{}`: the primary command execution environment must be local",
            primary.environment_id
        ));
    }
    for environment in environments {
        if environment.environment_id != ra_executor::LOCAL_ENVIRONMENT_ID {
            if environment.runtime_workspace_roots.is_some() {
                return Err(
                    "unsupported runtimeWorkspaceRoots for an additional remote environment".into(),
                );
            }
            continue;
        }
        let path = environment_path(&environment.cwd)?;
        if path
            .to_abs_path()
            .map_err(|error| error.to_string())?
            .as_path()
            != cwd
        {
            return Err("unsupported environment cwd: changing the local execution directory is not implemented".into());
        }
        if let Some(roots) = &environment.runtime_workspace_roots {
            let [root] = roots.as_slice() else {
                return Err("unsupported runtimeWorkspaceRoots: changing execution workspace roots is not implemented".into());
            };
            if environment_path(root)?
                .to_abs_path()
                .map_err(|error| error.to_string())?
                .as_path()
                != cwd
            {
                return Err("unsupported runtimeWorkspaceRoots: changing execution workspace roots is not implemented".into());
            }
        }
    }
    Ok(())
}

pub(super) fn environment_path(
    value: &ra_paths::LegacyAppPathString,
) -> std::result::Result<ra_paths::PathUri, String> {
    if let Ok(path) = ra_paths::PathUri::parse(value.as_str()) {
        Ok(path)
    } else {
        value
            .to_inferred_path_uri()
            .ok_or_else(|| format!("invalid absolute environment path: {value}"))
    }
}

pub(super) fn capability_discovery_requires_sandbox(
    environments: &[TurnEnvironmentParams],
    permissions: &PermissionProfile,
) -> bool {
    let policy = permissions.file_system_sandbox_policy();
    environments.iter().any(|selection| {
        let convention = if selection.environment_id == LOCAL_ENVIRONMENT_ID {
            Some(ra_paths::PathConvention::native())
        } else {
            environment_path(&selection.cwd)
                .ok()
                .and_then(|path| path.infer_path_convention())
        };
        !policy.has_full_disk_read_access_for_convention(convention)
    })
}

/// One thread owns the capability cache used by both the catalog and hooks.
pub(crate) struct ThreadCapabilityDiscovery {
    pub(crate) manager: Arc<EnvironmentManager>,
    cache: ExecutorCapabilityDiscoveryCache,
    startups: crate::thread_executor_mcp::ExecutorStartups,
    request: tokio::sync::Mutex<()>,
    pub(crate) isolated: bool,
}

impl ThreadCapabilityDiscovery {
    pub(crate) fn new(manager: Arc<EnvironmentManager>, isolated: bool) -> Self {
        Self {
            cache: ExecutorCapabilityDiscoveryCache::new(Arc::clone(&manager)),
            startups: crate::thread_executor_mcp::ExecutorStartups::default(),
            manager,
            request: tokio::sync::Mutex::new(()),
            isolated,
        }
    }

    pub(crate) async fn resolve_executors(
        &self,
        deferred: bool,
        environments: &[TurnEnvironmentParams],
        retry: crate::thread_executor_mcp::StartupRetry,
    ) {
        if !self.isolated {
            self.startups
                .resolve(&self.manager, environments, deferred, retry)
                .await;
        }
    }

    pub(crate) async fn snapshot(
        &self,
        config: &Config,
        environments: &[TurnEnvironmentParams],
        selected_roots: &[SelectedCapabilityRoot],
        permissions: &PermissionProfile,
    ) -> Option<ExecutorCapabilityDiscoverySnapshot> {
        let restricted = capability_discovery_requires_sandbox(environments, permissions);
        if selected_roots.is_empty()
            || (!restricted
                && !config
                    .features
                    .enabled(ra_config::Feature::ExecutorCapabilityDiscovery))
        {
            return None;
        }
        let mut sandboxes = HashMap::new();
        let mut roots = Vec::new();
        let mut seen = HashMap::new();
        for root in selected_roots {
            let CapabilityRootLocation::Environment { environment_id, .. } = &root.location;
            if environment_id != LOCAL_ENVIRONMENT_ID
                && (self.isolated
                    || !self
                        .manager
                        .get_environment(environment_id)
                        .is_some_and(|environment| environment.has_connected_once()))
            {
                continue;
            }
            let Some(selection) = environments
                .iter()
                .find(|env| &env.environment_id == environment_id)
            else {
                continue;
            };
            if let Some(location) = seen.get(&root.id) {
                if location != &root.location {
                    tracing::warn!(root_id = %root.id, "ignoring selected capability root with conflicting location");
                }
                continue;
            }
            seen.insert(root.id.clone(), root.location.clone());
            if restricted && !sandboxes.contains_key(environment_id) {
                let Some(sandbox) = self.sandbox(config, selection, permissions).await else {
                    tracing::warn!(root_id = %root.id, %environment_id, "skipping capability root without a filesystem sandbox context");
                    continue;
                };
                sandboxes.insert(environment_id.clone(), sandbox);
            }
            roots.push(root.clone());
        }
        if roots.is_empty() {
            return None;
        }
        let _request = self.request.lock().await;
        Some(self.cache.snapshot(&roots, &sandboxes).await)
    }

    async fn sandbox(
        &self,
        config: &Config,
        selection: &TurnEnvironmentParams,
        permissions: &PermissionProfile,
    ) -> Option<FileSystemSandboxContext> {
        let environment = self.manager.get_environment(&selection.environment_id)?;
        let cwd = if environment.is_remote() {
            environment_path(&selection.cwd).ok()?
        } else {
            ra_paths::PathUri::from_abs_path(&config.cwd)
        };
        let mut sandbox =
            FileSystemSandboxContext::from_permission_profile(permissions.clone(), cwd);
        // A known sandbox must still identify the cached capability bundle during recovery.
        let info = match environment.cached_info() {
            Some(info) => info,
            None => environment.info().await.ok()?,
        };
        sandbox.user_home_dir = info.user_home_dir;
        sandbox.temporary_directories = info.temporary_directories;
        sandbox.windows_sandbox_selection = if environment.is_remote() {
            if !info.capabilities.capability_discovery_sandbox {
                return None;
            }
            match sandbox.cwd.infer_path_convention() {
                Some(ra_paths::PathConvention::Windows) if info.capabilities.windows_mxc => {
                    ra_filesystem::WindowsSandboxSelection::Mxc
                }
                Some(ra_paths::PathConvention::Posix) => {
                    ra_filesystem::WindowsSandboxSelection::Disabled
                }
                _ => return None,
            }
        } else {
            match config.effective_local_windows_sandbox_type() {
                ra_filesystem::sandbox::SandboxType::WindowsMxc => {
                    ra_filesystem::WindowsSandboxSelection::Mxc
                }
                ra_filesystem::sandbox::SandboxType::WindowsRestrictedToken => {
                    if config.permissions.windows_sandbox_mode
                        == Some(ra_config::types::WindowsSandboxModeToml::Elevated)
                    {
                        ra_filesystem::WindowsSandboxSelection::Elevated
                    } else {
                        ra_filesystem::WindowsSandboxSelection::RestrictedToken
                    }
                }
                _ => ra_filesystem::WindowsSandboxSelection::Disabled,
            }
        };
        Some(sandbox)
    }
}

/// One executing context per run; the key includes its owning turn so sibling runs never race for
/// a common last-step slot. Approval recovery retains this entry until the turn actually ends.
struct ExecutingStep {
    sources: Vec<ExecutorPluginHookSource>,
}

pub(crate) struct ThreadExecutorHooks {
    runtime: std::sync::Weak<ProductHookRuntime>,
    discovery: Arc<ThreadCapabilityDiscovery>,
    config: Arc<Config>,
    mcp: Option<Arc<crate::mcp::CodingMcpRuntime>>,
    steps: Mutex<HashMap<(String, String), Arc<ExecutingStep>>>,
}

impl ThreadExecutorHooks {
    pub(crate) async fn prepare_manager(
        config: &Config,
        ignore_user_config: bool,
    ) -> anyhow::Result<Arc<EnvironmentManager>> {
        let exe = config
            .codex_self_exe
            .clone()
            .map_or_else(std::env::current_exe, Ok)?;
        let paths = ra_executor::ExecServerRuntimeOptions::new(
            exe,
            config.codex_linux_sandbox_exe.clone(),
        )?;
        let prepared = if ignore_user_config {
            EnvironmentManager::prepare_from_env().await?
        } else {
            EnvironmentManager::prepare_from_codex_home(&config.codex_home).await?
        };
        Ok(Arc::new(
            prepared.build(Some(paths), config.http_client_factory())?,
        ))
    }

    pub(crate) fn build(
        config: &Config,
        host: &crate::host::CodingHost,
        runtime: &Arc<ProductHookRuntime>,
        discovery: Arc<ThreadCapabilityDiscovery>,
    ) -> Arc<Self> {
        Arc::new(Self {
            runtime: Arc::downgrade(runtime),
            discovery,
            config: Arc::new(config.clone()),
            mcp: host.mcp_runtime().cloned(),
            steps: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn manager(&self) -> Arc<EnvironmentManager> {
        Arc::clone(&self.discovery.manager)
    }

    pub(crate) fn default_environments(&self) -> Vec<TurnEnvironmentParams> {
        default_thread_environments(&self.discovery.manager, &self.config.cwd)
    }

    pub(crate) fn mcp_runtime(&self) -> Option<Arc<dyn ra_protocol::server::McpRuntimeControl>> {
        self.mcp
            .clone()
            .map(|runtime| runtime as Arc<dyn ra_protocol::server::McpRuntimeControl>)
    }

    /// The executor hooks of a spawned agent whose hooks are `runtime`: the same environments,
    /// discovery cache and configuration, with steps of its own, captured and found by
    /// the agent's own turns.
    pub(crate) fn for_runtime(
        &self,
        runtime: &Arc<ProductHookRuntime>,
        mcp: Option<Arc<crate::mcp::CodingMcpRuntime>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            runtime: Arc::downgrade(runtime),
            discovery: Arc::clone(&self.discovery),
            config: Arc::clone(&self.config),
            mcp,
            steps: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn close(&self) {
        self.steps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    pub(crate) fn finish_turn(&self, turn: &str) {
        self.steps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(id, _), _| id != turn);
    }
}

#[async_trait]
impl StepExecutionObserver for ThreadExecutorHooks {
    async fn capture(&self, run: &RunContext, cancel: &CancelScope) -> Result<()> {
        let Some(settings) = run.app_context::<CodingThreadSettings>() else {
            return Err(Error::config("executor step has no product settings"));
        };
        let snapshot = cancel
            .run(self.discovery.snapshot(
                &self.config,
                &settings.environments,
                &settings.selected_capability_roots,
                settings.discovery_permissions(),
            ))
            .await?;
        let sources = if let Some(snapshot) = snapshot {
            let infos = match &self.mcp {
                Some(mcp) => cancel.run(mcp.hook_tool_infos(run)).await??,
                None => Vec::new(),
            };
            crate::plugins::executor_plugin_hook_sources(
                &snapshot,
                &self.config.plugins,
                |server, tool| {
                    infos.iter().find(|info| {
                        info.server_name() == server
                            && info.tool().name == tool
                            && (server != "codex_apps"
                                || app_policy::app_tool_enabled(
                                    &self.config.config_layer_stack,
                                    info,
                                ))
                    })
                },
            )
        } else {
            Vec::new()
        };
        cancel.ensure_not_cancelled()?;
        let Some(runtime) = self.runtime.upgrade() else {
            return Ok(());
        };
        let turn = runtime.turn_id(run);
        let mut steps = self.steps.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (turn, run.run_id().to_string());
        steps.insert(key, Arc::new(ExecutingStep { sources }));
        Ok(())
    }
}

impl ExecutorHookSourceProvider for ThreadExecutorHooks {
    fn executor_hook_sources(&self, run: &RunContext) -> Vec<ExecutorPluginHookSource> {
        let Some(runtime) = self.runtime.upgrade() else {
            return Vec::new();
        };
        self.steps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(runtime.turn_id(run), run.run_id().to_string()))
            .map(|step| step.sources.clone())
            .unwrap_or_default()
    }
}
