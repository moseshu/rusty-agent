use ra_coding::{config::HookHandlerConfig, plugins, skills};
use ra_core::hook::HookEventName;
use std::path::{Path, PathBuf};

#[test]
fn existing_plugin_paths_export_the_shared_types() {
    let _: fn(&str) -> Result<ra_plugin::PluginId, ra_plugin::PluginIdError> =
        plugins::identity::PluginId::parse;
    let _: fn(&str) -> Result<plugins::PluginId, plugins::PluginIdError> =
        ra_plugin::PluginId::parse;
    let _: fn(&str, &str) -> Result<(), String> = plugins::identity::validate_plugin_segment;
    let _: fn(plugins::PluginIdentity) -> ra_plugin::PluginIdentity = |value| value;
    let _: fn(plugins::PluginSkillRoot) -> ra_plugin::PluginSkillRoot = |value| value;
    let _: fn(plugins::PluginHookSource) -> ra_plugin::PluginHookSource = |value| value;
    let _: fn(plugins::ExecutorPluginHookSource) -> ra_plugin::ExecutorPluginHookSource =
        |value| value;
    let _: fn(plugins::LoadedPlugin<()>) -> ra_plugin::LoadedPlugin<()> = |value| value;
    let _: fn(plugins::PluginLoadOutcome<()>) -> ra_plugin::PluginLoadOutcome<()> = |value| value;
    let _: ra_plugin::SkillDiscoveryMode = plugins::SkillDiscoveryMode::Recursive;
    let _: ra_plugin::SkillDiscoveryMode = skills::SkillDiscoveryMode::DirectChildren;
    let _: fn(plugins::model::PluginManifest<()>) -> ra_plugin::manifest::PluginManifest<()> =
        |value| value;
    let _: fn(plugins::PluginResourceLocator) -> ra_plugin::PluginResourceLocator = |value| value;
    let _: fn(plugins::ResolvedPlugin) -> ra_plugin::ResolvedPlugin = |value| value;
    let _: fn(plugins::ResolvedPluginError) -> ra_plugin::ResolvedPluginError = |value| value;
    let _: fn(plugins::ResolvedPluginLocation) -> ra_plugin::ResolvedPluginLocation = |value| value;
    let _: fn(&str, &str) -> std::cmp::Ordering = plugins::installed::compare_plugin_versions;
    let _: fn(&str) -> Result<(), String> = plugins::installed::validate_plugin_version_segment;
    let _: fn(&plugins::AbsolutePathBuf) -> Option<String> =
        plugins::installed::active_plugin_version;
    let _: &str = plugins::installed::DEFAULT_PLUGIN_VERSION;
    let _: &str = plugins::installed::PLUGINS_CACHE_DIR;
    let _: fn(&Path) -> Option<PathBuf> = plugins::discovery::find_plugin_manifest_path;
    let _: fn(&str) -> plugins::discovery::AgentPluginSchemaStatus =
        ra_plugin::agent_plugin_schema_status;
    let _: fn(&plugins::AbsolutePathBuf) -> plugins::AbsolutePathBuf =
        plugins::migrated_command_skills_root;
    assert_eq!(
        plugins::DISCOVERABLE_PLUGIN_MANIFEST_PATHS,
        plugins::discovery::DISCOVERABLE_PLUGIN_MANIFEST_PATHS
    );
    let _: fn(&str, HookEventName, Option<&str>, &HookHandlerConfig, Option<&str>) -> bool =
        plugins::is_allowlisted_bundled_cleanup_hook;
}

#[test]
fn legacy_plugin_enum_matches_remain_exhaustive() {
    use plugins::discovery::{AgentPluginSchemaStatus, agent_plugin_schema_status};
    use plugins::model::{PluginManifestHooks, PluginManifestMcpServers};

    let classify = |status: AgentPluginSchemaStatus| match status {
        AgentPluginSchemaStatus::Supported => Some(true),
        AgentPluginSchemaStatus::Unsupported => Some(false),
        AgentPluginSchemaStatus::Unrelated => None,
    };
    assert_eq!(classify(agent_plugin_schema_status("{}")), None);

    let hook_paths = |hooks: PluginManifestHooks<()>| match hooks {
        PluginManifestHooks::Paths(paths) => Some(paths.len()),
        PluginManifestHooks::Inline(_) => None,
    };
    assert_eq!(hook_paths(PluginManifestHooks::Paths(vec![()])), Some(1));

    let has_inline_mcp_config = |mcp: PluginManifestMcpServers<()>| match mcp {
        PluginManifestMcpServers::Path(()) => false,
        PluginManifestMcpServers::Object(_) => true,
    };
    assert!(!has_inline_mcp_config(PluginManifestMcpServers::Path(())));
}
