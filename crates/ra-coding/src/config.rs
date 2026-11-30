//! Effective product configuration and compatibility exports from the shared schema owner.
#[cfg(feature = "test-api")]
#[doc(hidden)]
pub use amazon_bedrock::test_api as amazon_bedrock_test_api;
#[cfg(feature = "test-api")]
#[doc(hidden)]
pub use gateway_auth::test_api as gateway_auth_test_api;
#[cfg(feature = "test-api")]
#[doc(hidden)]
pub use ra_config::mcp_requirements_test_api;
pub use ra_config::{
    AppToolApproval, ConfigLayer, ConfigLayerMetadata, ConfigLayerSource, Constrained,
    ConstrainedWithSource, ConstraintError, ConstraintResult, DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
    EnvironmentMcpPolicy, HookEventsToml, HookHandlerConfig, HookStateToml, HooksFile, HooksToml,
    ManagedHooksRequirementsToml, MarketplaceConfig, MarketplaceSourceType, MatcherGroup,
    McpEmaRegistration, McpEnterpriseManagedAuthConfig, McpServerAuth, McpServerCommandMatcher,
    McpServerConfig, McpServerDisabledReason, McpServerEnvVar, McpServerIdentity,
    McpServerIdpOAuthConfig, McpServerOAuthConfig, McpServerRequirement, McpServerToolConfig,
    McpServerTransportConfig, McpServerValueMatcher, McpStartupReadiness, PluginConfig,
    PluginMcpRequirements, PluginMcpServerConfig, PluginsConfigToml, PluginsDefaultConfig,
    RawMcpServerConfig, RedactedString, RequirementSource, ScopedSkillsConfig,
    ShellEnvironmentPolicyFilterRepresentation, Sourced, ToolExposureSurface,
    build_cli_overrides_layer, format_config_layer_source, is_structured_feature_path,
    merge_toml_values, shell_environment_filter_entry, validate_mcp_server_requirement,
    version_for_toml,
};

pub use ra_config::{
    CONFIG_TOML_FILE, MarketplaceConfigUpdate, PluginConfigEdit, RemoveMarketplaceConfigOutcome,
    apply_user_plugin_config_edits, clear_user_plugin, record_user_marketplace,
    remove_user_marketplace, remove_user_marketplace_config, set_user_plugin_enabled,
};

mod agent_role_config;
mod amazon_bedrock;
mod auth_keyring;
pub mod catalog;
pub(crate) mod gateway_auth;
mod model_auth;
pub(crate) mod model_catalog_remote;
pub(crate) mod model_runtime;
mod otel;
mod product;
mod requirements;
mod resolved_permission_profile;
mod responses_retry;
#[cfg(feature = "test-api")]
#[doc(hidden)]
pub use responses_retry::test_api as responses_retry_test_api;
mod roles_discovery;
mod roles_loader;
mod support;
mod token_budget_startup;
pub use agent_role_config::{
    AgentRoleConfig, ResolvedAgentRoleFile, parse_agent_role_file_contents,
};
pub use catalog::{ModelInfo, ModelsResponse};
pub use product::*;

pub mod network;
mod permission_profile_snapshot;
pub mod providers;
mod windows_sandbox_config;
pub use permission_profile_snapshot::{PermissionProfileSnapshot, ProfileWorkspaceRoot};

pub use support::{
    BaseInstructionsProvenance, CyberAccessProgram, ExtraConfig, MultiAgentVersion, SqliteConfig,
};
pub use token_budget_startup::TokenBudgetStartupConfig;
