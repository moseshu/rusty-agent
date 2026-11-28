// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! The MCP catalog contributions owned by a thread's selected executors.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use ra_config::{Feature, McpServerConfig, McpServerDisabledReason, McpServerTransportConfig};
use ra_executor::LOCAL_ENVIRONMENT_ID;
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
        PluginRuntimeConfig, apply_configured_plugin_mcp_server_policies,
        manifest::parse_plugin_manifest_uri, model::PluginManifestMcpServers,
    },
    thread_environments::{ThreadCapabilityDiscovery, environment_path},
};

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct ExecutorMcpSelection {
    environments: Vec<TurnEnvironmentParams>,
    roots: Vec<SelectedCapabilityRoot>,
    permissions: PermissionProfile,
}

impl ExecutorMcpSelection {
    pub(crate) fn new(
        environments: &[TurnEnvironmentParams],
        roots: &[SelectedCapabilityRoot],
        permissions: PermissionProfile,
    ) -> Self {
        let roots = roots
            .iter()
            .filter(|root| {
                let CapabilityRootLocation::Environment { environment_id, .. } = &root.location;
                environment_id != LOCAL_ENVIRONMENT_ID
                    && environments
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

pub(crate) struct ThreadMcpDiscovery {
    capabilities: Arc<ThreadCapabilityDiscovery>,
}

impl ThreadMcpDiscovery {
    pub(crate) fn new(capabilities: Arc<ThreadCapabilityDiscovery>) -> Self {
        Self { capabilities }
    }

    pub(crate) async fn project(
        &self,
        config: &Config,
        plugin_config: &PluginRuntimeConfig,
        catalog: ResolvedMcpCatalog,
        selection: &ExecutorMcpSelection,
    ) -> ResolvedMcpCatalog {
        let mut builder = catalog.to_builder();
        if !self.capabilities.isolated {
            self.register_plugins(config, plugin_config, selection, &mut builder)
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
        for selected in &selection.environments {
            let environment_id = &selected.environment_id;
            if environment_id == LOCAL_ENVIRONMENT_ID || self.capabilities.isolated {
                continue;
            }
            let (Some(environment), Ok(cwd)) = (
                self.capabilities.manager.get_environment(environment_id),
                environment_path(&selected.cwd),
            ) else {
                continue;
            };
            let servers = match environment.discover_http_mcp_servers(cwd).await {
                Ok(servers) => servers,
                Err(error) => {
                    tracing::warn!(%environment_id, %error, "failed to discover executor-local MCP servers");
                    continue;
                }
            };
            for (name, mut server) in servers {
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

    async fn register_plugins(
        &self,
        config: &Config,
        plugin_config: &PluginRuntimeConfig,
        selection: &ExecutorMcpSelection,
        builder: &mut McpCatalogBuilder,
    ) {
        if !plugin_config.features.enabled(Feature::Plugins) {
            return;
        }
        let roots: Vec<_> = selection
            .roots
            .iter()
            .filter(|root| {
                plugin_config.plugins.allows_plugin(&root.id)
                    && plugin_config
                        .plugins
                        .plugins
                        .get(&root.id)
                        .and_then(|plugin| plugin.enabled)
                        != Some(false)
            })
            .cloned()
            .collect();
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
            let root = &entry.selected_root;
            let discovery = match &entry.result {
                Ok(discovery) => discovery,
                Err(error) => {
                    tracing::warn!(root_id = %root.id, %error, "failed to discover selected executor plugin");
                    continue;
                }
            };
            for warning in &discovery.warnings {
                tracing::warn!(root_id = %root.id, %warning, "executor capability discovery warning");
            }
            if let Some(error) = &discovery.error {
                tracing::warn!(root_id = %root.id, %error, "executor capability discovery failed");
                continue;
            }
            let Some(files) = &discovery.plugin else {
                continue;
            };
            let Ok(manifest) = parse_plugin_manifest_uri(
                &discovery.path,
                &files.manifest.path,
                &files.manifest.contents,
            ) else {
                tracing::warn!(root_id = %root.id, "ignoring invalid executor plugin manifest");
                continue;
            };
            let Some(contents) =
                plugin_mcp_config_contents(&root.id, manifest.paths.mcp_servers.as_ref(), files)
            else {
                continue;
            };
            let CapabilityRootLocation::Environment { environment_id, .. } = &root.location;
            let Ok(parsed) =
                parse_executor_plugin_mcp_config(&discovery.path, contents, environment_id)
            else {
                tracing::warn!(root_id = %root.id, "ignoring invalid executor plugin MCP config");
                continue;
            };
            for error in parsed.errors {
                tracing::warn!(root_id = %root.id, server = error.name, "ignoring invalid executor plugin MCP server");
            }
            let mut servers = parsed.servers.into_iter().collect();
            apply_plugin_policy(plugin_config, &root.id, &mut servers);
            let attribution =
                McpPluginAttribution::new(root.id.clone(), manifest.display_name().to_owned());
            for (name, server) in servers {
                if matches!(
                    &server.transport,
                    McpServerTransportConfig::StreamableHttp { .. }
                ) {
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
