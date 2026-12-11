//! Compatibility exports for Host manifest discovery and plugin namespaces.

pub use ra_plugin::{
    AGENT_PLUGIN_MANIFEST_RELATIVE_PATH, AGENT_PLUGIN_SCHEMA_PREFIX, AGENT_PLUGIN_SCHEMA_URI,
    AgentPluginSchemaStatus, DISCOVERABLE_PLUGIN_MANIFEST_PATHS,
    SUPPORTED_AGENT_PLUGIN_SCHEMA_URIS, agent_plugin_schema_status, find_plugin_manifest_path,
    migrated_command_skills_root, plugin_namespace_for_root_uri,
};
