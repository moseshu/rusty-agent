// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Shared plugin package models, identifiers, skill roots, hook declarations and loaded metadata.
//!
//! This crate ports the account-independent parts of Codex's `plugin`, `core-plugin-common` and
//! `utils/plugins` crates. It can inspect manifest paths and read names for discovery. Package
//! loading, installation and activation belong to the plugin service.
//!
//! **Stability**: Evolving. The product facade re-exports these same types.

mod bundled_hooks;
mod contributions;
mod executor_hook_source;
mod identity;
pub mod installed;
mod load_outcome;
pub mod manifest;
pub mod mention_syntax;
pub mod plugin_namespace;
mod product;
mod provider;
mod skill_roots;

pub use bundled_hooks::is_allowlisted_bundled_cleanup_hook;
pub use contributions::{
    AppConnectorId, AppDeclaration, PluginCapabilitySummary, PluginHookSource,
    app_connector_ids_from_declarations,
};
pub use executor_hook_source::ExecutorPluginHookSource;
pub use identity::{PluginId, PluginIdError, validate_plugin_segment};
pub use load_outcome::{LoadedPlugin, PluginLoadOutcome, prompt_safe_plugin_description};
pub use plugin_namespace::{
    AGENT_PLUGIN_MANIFEST_RELATIVE_PATH, AGENT_PLUGIN_SCHEMA_PREFIX, AGENT_PLUGIN_SCHEMA_URI,
    AgentPluginSchemaStatus, SUPPORTED_AGENT_PLUGIN_SCHEMA_URIS, agent_plugin_schema_status,
    find_plugin_manifest_path, plugin_namespace_for_root_uri,
};
pub use product::Product;
pub use provider::{
    PluginResourceLocator, ResolvedPlugin, ResolvedPluginError, ResolvedPluginLocation,
};
pub use ra_executor_protocol::DISCOVERABLE_PLUGIN_MANIFEST_PATHS;
pub use skill_roots::{PluginIdentity, PluginSkillRoot, SkillDiscoveryMode};

use ra_paths::AbsolutePathBuf;

/// Directory containing private plugin metadata.
const PLUGIN_METADATA_DIR: &str = ".codex-plugin";
/// Directory containing commands converted into skills during plugin installation.
const MIGRATED_COMMAND_SKILLS_DIR: &str = "migrated-command-skills";

/// Returns the install-time command migration output directory for a plugin.
#[must_use]
pub fn migrated_command_skills_root(plugin_root: &AbsolutePathBuf) -> AbsolutePathBuf {
    plugin_root
        .join(PLUGIN_METADATA_DIR)
        .join(MIGRATED_COMMAND_SKILLS_DIR)
}
