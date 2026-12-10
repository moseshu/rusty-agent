// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! The MCP catalog contributions owned by a thread's selected executors.

mod readiness;

pub(crate) use readiness::{ExecutorMcpReadiness, ExecutorStartups, StartupRetry};

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use ra_config::{Feature, McpServerConfig, McpServerDisabledReason, McpServerTransportConfig};
use ra_executor::{ExecutorCapabilityDiscoverySnapshotEntry, LOCAL_ENVIRONMENT_ID};
use ra_filesystem::models::PermissionProfile;
use ra_mcp::{
    McpCatalogBuilder, McpEnvironmentAuthority, McpPluginAttribution, McpServerRegistration,
    McpServerSource, ResolvedMcpCatalog, plugin_config::parse_executor_plugin_mcp_config,
};
use ra_protocol::server::protocol::{
    CapabilityRootLocation, SelectedCapabilityRoot, TurnEnvironmentParams,
};

use crate::{
    config::Config,
    plugins::{
        ExecutorPluginProvider, PluginMcpProvider, PluginRuntimeConfig,
        apply_configured_plugin_mcp_server_policies, manifest::parse_plugin_manifest_uri,
        model::PluginManifestMcpServers,
    },
    thread_environments::{
        ThreadCapabilityDiscovery, capability_discovery_requires_sandbox, environment_path,
    },
};

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct ExecutorMcpSelection {
    environments: Vec<TurnEnvironmentParams>,
    roots: Vec<SelectedCapabilityRoot>,
    permissions: PermissionProfile,
}

impl ExecutorMcpSelection {
    pub(crate) fn environments(&self) -> &[TurnEnvironmentParams] {
        &self.environments
    }

    pub(crate) fn new(
        environments: &[TurnEnvironmentParams],
        roots: &[SelectedCapabilityRoot],
        permissions: PermissionProfile,
    ) -> Self {
        let roots = roots
            .iter()
            .filter(|root| {
                let CapabilityRootLocation::Environment { environment_id, .. } = &root.location;
                environments
                    .iter()
                    .any(|environment| &environment.environment_id == environment_id)
            })
            .cloned()
            .collect();
        Self {
            environments: environments.to_vec(),
            roots,
            permissions,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ExecutorMcpProjection {
    Refresh,
    Published,
}

type ExecutorDeclarations = HashMap<(String, String), Vec<(String, McpServerConfig)>>;

pub(crate) struct ThreadMcpDiscovery {
    executor_declarations: std::sync::Mutex<ExecutorDeclarations>,
    capabilities: Arc<ThreadCapabilityDiscovery>,
    direct_plugins: tokio::sync::Mutex<Vec<(SelectedCapabilityRoot, Option<DirectPluginMcp>)>>,
}

#[derive(Clone)]
struct DirectPluginMcp {
    display_name: String,
    servers: Vec<(String, McpServerConfig)>,
}

impl ThreadMcpDiscovery {
    pub(crate) fn new(capabilities: Arc<ThreadCapabilityDiscovery>) -> Self {
        Self {
            capabilities,
            executor_declarations: std::sync::Mutex::default(),
            direct_plugins: tokio::sync::Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn for_spawned_session(&self) -> Self {
        Self::new(Arc::clone(&self.capabilities))
    }

    pub(crate) async fn resolve_executors(
        &self,
        deferred: bool,
        selection: &ExecutorMcpSelection,
        retry: StartupRetry,
    ) {
        self.capabilities
            .resolve_executors(deferred, &selection.environments, retry)
            .await;
    }

    pub(crate) async fn project(
        &self,
        config: &Config,
        plugin_config: &PluginRuntimeConfig,
        catalog: ResolvedMcpCatalog,
        selection: &ExecutorMcpSelection,
        readiness: &ExecutorMcpReadiness,
        projection: ExecutorMcpProjection,
    ) -> ResolvedMcpCatalog {
        let mut builder = catalog.to_builder();
        if !self.capabilities.isolated {
            self.register_plugins(config, plugin_config, selection, readiness, &mut builder)
                .await;
        }
        let catalog = builder.build();
        let mut builder = catalog.to_builder();
        let mut registered = HashSet::new();
        let requirements = config
            .config_layer_stack
            .requirements()
            .mcp_servers
            .as_ref();
        let executor_declarations = match projection {
            ExecutorMcpProjection::Refresh => {
                self.refresh_executor_declarations(selection, readiness)
                    .await
            }
            ExecutorMcpProjection::Published => self
                .executor_declarations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        };
        for selected in &selection.environments {
            let environment_id = &selected.environment_id;
            let key = (environment_id.clone(), selected.cwd.as_str().to_owned());
            let Some(servers) = executor_declarations.get(&key) else {
                continue;
            };
            for (name, mut server) in servers.iter().cloned() {
                if name == "codex_apps"
                    || !server.is_local_environment()
                    || catalog.server(&name).is_some_and(|existing| {
                        existing.config().environment_id != *environment_id
                            || !matches!(
                                existing.source(),
                                McpServerSource::Plugin(_) | McpServerSource::SelectedPlugin(_)
                            )
                    })
                    || registered.contains(&name)
                {
                    continue;
                }
                if !matches!(&server.transport,
                    McpServerTransportConfig::StreamableHttp { env_http_headers, http_headers_helper: None, .. }
                        if env_http_headers.as_ref().is_none_or(HashMap::is_empty))
                {
                    tracing::warn!(%environment_id, server = name, "ignoring unsupported executor-local MCP transport or headers");
                    continue;
                }
                server.environment_id.clone_from(environment_id);
                if let Some(requirements) = requirements
                    && !requirements
                        .value
                        .get(&name)
                        .is_some_and(|requirement| server.matches_requirement(requirement))
                {
                    server.enabled = false;
                    server.disabled_reason = Some(McpServerDisabledReason::Requirements {
                        source: requirements.source.clone(),
                    });
                }
                registered.insert(name.clone());
                builder.register(McpServerRegistration::from_executor_config(name, server));
            }
        }
        // Thread-derived selections carry no owner MCP policy.
        builder.build_with_environment_authority(|id| {
            if id == LOCAL_ENVIRONMENT_ID
                || selection
                    .environments
                    .iter()
                    .any(|selected| selected.environment_id == id)
            {
                McpEnvironmentAuthority::Unrestricted
            } else {
                McpEnvironmentAuthority::SelectedPluginsOnly
            }
        })
    }

    async fn refresh_executor_declarations(
        &self,
        selection: &ExecutorMcpSelection,
        readiness: &ExecutorMcpReadiness,
    ) -> ExecutorDeclarations {
        let mut declarations = HashMap::new();
        for selected in &selection.environments {
            let environment_id = &selected.environment_id;
            if environment_id == LOCAL_ENVIRONMENT_ID || !readiness.is_ready(environment_id) {
                continue;
            }
            let (Some(environment), Ok(cwd)) = (
                self.capabilities.manager.get_environment(environment_id),
                environment_path(&selected.cwd),
            ) else {
                continue;
            };
            match environment.discover_http_mcp_servers(cwd).await {
                Ok(servers) => {
                    declarations.insert(
                        (environment_id.clone(), selected.cwd.as_str().to_owned()),
                        servers,
                    );
                }
                Err(error) => {
                    tracing::warn!(%environment_id, %error, "failed to discover executor-local MCP servers");
                }
            }
        }
        self.executor_declarations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_from(&declarations);
        declarations
    }

    async fn register_plugins(
        &self,
        config: &Config,
        plugin_config: &PluginRuntimeConfig,
        selection: &ExecutorMcpSelection,
        readiness: &ExecutorMcpReadiness,
        builder: &mut McpCatalogBuilder,
    ) {
        if !plugin_config.features.enabled(Feature::Plugins) {
            return;
        }
        let roots: Vec<_> = selection
            .roots
            .iter()
            .filter(|root| {
                let CapabilityRootLocation::Environment { environment_id, .. } = &root.location;
                readiness.is_ready(environment_id)
                    && plugin_config.plugins.allows_plugin(&root.id)
                    && plugin_config
                        .plugins
                        .plugins
                        .get(&root.id)
                        .and_then(|plugin| plugin.enabled)
                        != Some(false)
            })
            .cloned()
            .collect();
        if roots.is_empty() {
            return;
        }
        if !config
            .features
            .enabled(Feature::ExecutorCapabilityDiscovery)
            && !capability_discovery_requires_sandbox(
                &selection.environments,
                &selection.permissions,
            )
        {
            self.register_plugins_directly(plugin_config, &roots, builder)
                .await;
            return;
        }
        let snapshot = tokio::time::timeout(
            Duration::from_secs(10),
            self.capabilities.snapshot(
                config,
                &selection.environments,
                &roots,
                &selection.permissions,
            ),
        )
        .await;
        let snapshot = match snapshot {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return,
            Err(_) => {
                tracing::warn!("selected executor plugin discovery timed out");
                return;
            }
        };
        for (order, entry) in snapshot.roots().iter().enumerate() {
            register_discovered_plugin(plugin_config, builder, order, entry);
        }
    }

    // Codex can resolve explicitly selected packages without the optional capability scan.
    async fn register_plugins_directly(
        &self,
        config: &PluginRuntimeConfig,
        roots: &[SelectedCapabilityRoot],
        builder: &mut McpCatalogBuilder,
    ) {
        let provider = ExecutorPluginProvider::new(Arc::clone(&self.capabilities.manager));
        let mut cache = self.direct_plugins.lock().await;
        let mut seen = HashSet::new();
        for (order, root) in roots.iter().enumerate() {
            if !seen.insert(&root.id) {
                continue;
            }
            let metadata = if let Some((_, metadata)) =
                cache.iter().find(|(cached, _)| cached == root)
            {
                metadata.clone()
            } else {
                let resolved = match provider.resolve_bound(root).await {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        tracing::warn!(root_id = %root.id, %error, "failed to resolve selected executor plugin");
                        continue;
                    }
                };
                let metadata = if let Some(plugin) = resolved {
                    let servers = PluginMcpProvider.load(&plugin).await.unwrap_or_else(|error| {
                        tracing::warn!(root_id = %root.id, %error, "failed to load selected executor plugin MCP config");
                        Vec::new()
                    });
                    Some(DirectPluginMcp {
                        display_name: plugin.plugin().manifest().display_name().to_owned(),
                        servers,
                    })
                } else {
                    None
                };
                cache.push((root.clone(), metadata.clone()));
                metadata
            };
            if let Some(metadata) = metadata {
                register_plugin_servers(
                    config,
                    builder,
                    root,
                    &metadata.display_name,
                    order,
                    metadata.servers,
                );
            }
        }
    }
}

fn register_discovered_plugin(
    config: &PluginRuntimeConfig,
    builder: &mut McpCatalogBuilder,
    order: usize,
    entry: &ExecutorCapabilityDiscoverySnapshotEntry,
) {
    let root = &entry.selected_root;
    let discovery = match &entry.result {
        Ok(discovery) => discovery,
        Err(error) => {
            tracing::warn!(root_id = %root.id, %error, "failed to discover selected executor plugin");
            return;
        }
    };
    for warning in &discovery.warnings {
        tracing::warn!(root_id = %root.id, %warning, "executor capability discovery warning");
    }
    if let Some(error) = &discovery.error {
        tracing::warn!(root_id = %root.id, %error, "executor capability discovery failed");
        return;
    }
    let Some(files) = &discovery.plugin else {
        return;
    };
    let Ok(manifest) = parse_plugin_manifest_uri(
        &discovery.path,
        &files.manifest.path,
        &files.manifest.contents,
    ) else {
        tracing::warn!(root_id = %root.id, "ignoring invalid executor plugin manifest");
        return;
    };
    let Some(contents) =
        plugin_mcp_config_contents(&root.id, manifest.paths.mcp_servers.as_ref(), files)
    else {
        return;
    };
    let CapabilityRootLocation::Environment { environment_id, .. } = &root.location;
    let Ok(parsed) = parse_executor_plugin_mcp_config(&discovery.path, contents, environment_id)
    else {
        tracing::warn!(root_id = %root.id, "ignoring invalid executor plugin MCP config");
        return;
    };
    for error in parsed.errors {
        tracing::warn!(root_id = %root.id, server = error.name, "ignoring invalid executor plugin MCP server");
    }
    register_plugin_servers(
        config,
        builder,
        root,
        manifest.display_name(),
        order,
        parsed.servers,
    );
}

fn register_plugin_servers(
    config: &PluginRuntimeConfig,
    builder: &mut McpCatalogBuilder,
    root: &SelectedCapabilityRoot,
    display_name: &str,
    order: usize,
    servers: impl IntoIterator<Item = (String, McpServerConfig)>,
) {
    let CapabilityRootLocation::Environment { environment_id, .. } = &root.location;
    let mut servers = servers.into_iter().collect();
    apply_plugin_policy(config, &root.id, &mut servers);
    let attribution = McpPluginAttribution::new(root.id.clone(), display_name.to_owned());
    for (name, server) in servers {
        if environment_id == LOCAL_ENVIRONMENT_ID
            || matches!(
                &server.transport,
                McpServerTransportConfig::StreamableHttp { .. }
            )
        {
            builder.register(McpServerRegistration::from_selected_plugin(
                name,
                attribution.clone(),
                order,
                environment_id,
                server,
            ));
        }
    }
}

fn plugin_mcp_config_contents<'a>(
    root_id: &str,
    declared: Option<&'a PluginManifestMcpServers<ra_paths::PathUri>>,
    files: &'a ra_executor::DiscoveredPluginFiles,
) -> Option<&'a str> {
    match declared {
        Some(PluginManifestMcpServers::Object(contents)) => Some(contents),
        Some(PluginManifestMcpServers::Path(path)) => {
            let file = files.mcp_config.as_ref().filter(|file| file.path == *path);
            if file.is_none() {
                tracing::warn!(%root_id, %path, "executor capability bundle omitted declared MCP config");
            }
            file.map(|file| file.contents.as_str())
        }
        None => files.mcp_config.as_ref().map(|file| file.contents.as_str()),
    }
}

fn apply_plugin_policy(
    config: &PluginRuntimeConfig,
    plugin_id: &str,
    servers: &mut HashMap<String, McpServerConfig>,
) {
    if let Some(policy) = config.plugins.plugins.get(plugin_id) {
        apply_configured_plugin_mcp_server_policies(&policy.mcp_servers, servers);
    }
    config.apply_plugin_mcp_server_requirements(plugin_id, servers);
}
