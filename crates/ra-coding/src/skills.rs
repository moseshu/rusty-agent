//! Explicit Host discovery and model-aware configuration for skill catalogs.

mod access;
mod config;
mod discovery;
mod windows;
pub use config::{SkillConfig, SkillConfigRule, SkillConfigRuleSelector, SkillConfigRules};
pub use discovery::SkillDiscoveryConfig;
/// The Host selector keeps its historical name here; `ra-skills` names it apart from the plugin
/// skill root record in `ra-plugin`.
pub use ra_skills::SelectedPluginSkillRoot as PluginSkillRoot;
pub use ra_skills::{SkillDiscoveryMode, SkillProduct};

use std::{num::NonZeroUsize, sync::Arc};

use ra_context::window::ContextWindowConfig;
use ra_core::{
    capability::{Capability, CapabilityFamily},
    context::RunContext,
    error::Result,
    tool::Tool,
};
use ra_tools::capability::SkillsNsCapability;

/// Product configuration for the upstream skill catalogs and their shared metadata budget.
///
/// The resolved run model selects a window from the Codex catalog table, independently of the
/// Agents SDK compaction capacities. Lookup uses the longest model prefix, then retries a single
/// provider namespace. Named models without a match use the upstream 272,000-token window; only
/// binding contexts without a model name fall back to 8,000 characters. An explicit token limit
/// takes precedence over the model window.
/// Optional usage instructions are omitted by default.
#[derive(Debug, Clone, Default)]
pub struct SkillCatalogPromptConfig {
    context_windows: ContextWindowConfig,
    max_context_tokens: Option<NonZeroUsize>,
    include_skills_usage_instructions: bool,
    exclude_instructions: bool,
    required_skills: Vec<(String, Vec<String>)>,
}

impl SkillCatalogPromptConfig {
    pub(crate) fn has_requirements(&self) -> bool {
        !self.required_skills.is_empty()
    }
    /// Requires exact skill names from a selected environment before inference.
    /// Requirements are scoped by the main resource's environment binding, including Cloud
    /// resources. They do not select or read skills. Replaces this environment's previous list.
    /// Selection order is retained; an empty list removes the environment requirement.
    #[must_use]
    pub fn with_required_skills(
        mut self,
        environment_id: impl Into<String>,
        skill_names: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        ra_tools::skills_ns::set_required_skills(
            &mut self.required_skills,
            environment_id.into(),
            skill_names.into_iter().map(Into::into).collect(),
        );
        self
    }
    /// Uses the Codex catalog context-window table with upstream catalog defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Layers explicit host model-window overrides over the Codex catalog table.
    ///
    /// Only the explicit entries of `context_windows` are used; its SDK compaction defaults and
    /// threshold ratio do not affect skill catalogs. Override names retain the configuration's
    /// normalization: trim, lowercase, remove an `openai/` prefix, and ignore dots and hyphens.
    #[must_use]
    pub fn with_context_windows(mut self, context_windows: ContextWindowConfig) -> Self {
        self.context_windows = context_windows;
        self
    }

    /// Overrides the proportional metadata budget, with the upstream 10,000-token cap.
    #[must_use]
    pub fn with_max_context_tokens(mut self, max_context_tokens: NonZeroUsize) -> Self {
        self.max_context_tokens = Some(max_context_tokens);
        self
    }

    /// Includes the optional upstream How to use skills wording.
    #[must_use]
    pub fn with_usage_instructions(mut self) -> Self {
        self.include_skills_usage_instructions = true;
        self
    }

    /// Codex's `skills.include_instructions`, on by default. When off, no catalog is listed and
    /// explicit skill mentions still resolve.
    #[must_use]
    pub const fn with_include_instructions(mut self, include: bool) -> Self {
        self.exclude_instructions = !include;
        self
    }

    fn context_window(&self, model: &str) -> u64 {
        let key = override_lookup_key(model);
        self.context_windows
            .context_windows()
            .iter()
            .find_map(|(name, window)| (override_lookup_key(name) == key).then_some(*window))
            .unwrap_or_else(|| windows::context_window(model))
    }
}

/// Model lookup against supplied descriptors for the external integration-test workspace.
#[cfg(feature = "test-api")]
#[doc(hidden)]
#[must_use]
pub fn model_context_window_for_candidates(model: &str, candidates: &[(&str, u64)]) -> u64 {
    windows::context_window_from_candidates(model, candidates)
}

/// Native skill policy paths for the external integration-test workspace.
#[cfg(feature = "test-api")]
#[doc(hidden)]
pub mod access_test_api {
    use crate::permissions::{
        FileSystemPermissions, FileSystemSandboxEntry, FileSystemSandboxPolicyContext,
    };
    use std::{
        io,
        path::{Path, PathBuf},
    };

    /// Runs the ported helper without requiring the path to exist.
    pub fn canonicalize_preserving_symlinks(path: &Path) -> io::Result<PathBuf> {
        ra_paths::canonicalize_preserving_symlinks(path)
    }

    /// Normalizes a policy root through its first existing ancestor.
    #[must_use]
    pub fn normalize_effective_path(path: &Path) -> PathBuf {
        super::access::normalize_effective_path(path)
    }

    /// Resolves policy entries using the same path helpers as descriptor reads.
    pub fn effective_read_entries(
        policy: &FileSystemPermissions,
        context: &FileSystemSandboxPolicyContext<'_>,
    ) -> io::Result<Vec<FileSystemSandboxEntry>> {
        super::access::effective_read_entries(policy, context)
    }
}

// Keep the validated host overrides' existing normalization without consulting the SDK defaults.
fn override_lookup_key(model: &str) -> String {
    let normalized = model.trim().to_lowercase();
    normalized
        .strip_prefix("openai/")
        .unwrap_or(&normalized)
        .chars()
        .filter(|character| !matches!(character, '.' | '-'))
        .collect()
}

#[derive(Clone)]
pub(crate) struct SkillCatalogCapability {
    inner: SkillsNsCapability,
    config: SkillCatalogPromptConfig,
}

impl SkillCatalogCapability {
    pub(crate) const fn new(inner: SkillsNsCapability, config: SkillCatalogPromptConfig) -> Self {
        Self { inner, config }
    }

    /// Applies the product configuration for a run of `model`.
    fn configured(&self, model: Option<&str>) -> Result<SkillsNsCapability> {
        let window = model
            .map(|model| self.config.context_window(model))
            .map(|window| i64::try_from(window).unwrap_or(i64::MAX));
        let mut capability = self.inner.clone().with_catalog_context_window(window);
        capability =
            capability.with_executor_access_policy(Arc::new(access::CodingSkillAccessPolicy))?;
        if let Some(limit) = self.config.max_context_tokens {
            capability = capability.with_catalog_max_context_tokens(limit);
        }
        if self.config.include_skills_usage_instructions {
            capability = capability.with_skills_usage_instructions();
        }
        if self.config.exclude_instructions {
            capability = capability.without_catalog_instructions();
        }
        for (environment_id, names) in &self.config.required_skills {
            capability = capability.with_required_skills(environment_id, names.iter().cloned());
        }
        Ok(capability)
    }

    /// The catalog message to record before the next turn's prompt, if the catalog changed.
    pub(crate) async fn turn_start_update(
        &self,
        model: Option<&str>,
        history: &[ra_core::item::ModelInputItem],
    ) -> Result<Option<ra_core::item::Message>> {
        let run_id = ra_core::state::RunId::new(format!("turn-start-{}", uuid::Uuid::now_v7()));
        Ok(self
            .configured(model)?
            .catalog_history_update(&run_id, history)
            .await)
    }
}

impl Capability for SkillCatalogCapability {
    fn kind(&self) -> CapabilityFamily {
        self.inner.kind()
    }

    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.inner.tools()
    }

    fn bind(&self, context: &RunContext) -> Result<Option<Arc<dyn Capability>>> {
        self.configured(context.resolved_model_name())?
            .bind(context)
    }
}

/// How the product selects skill tools; Host catalogs use existing filesystem tools.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkillToolSurface {
    Merged,
    Namespace,
    Host,
}

mod service;
mod system;
mod watcher;
pub use ra_skills::{
    EnvironmentSkillMetadata, ExplicitSkillLookup, HostSkillsLoadInput, HostSkillsRequest,
    HostSkillsSnapshot, ImplicitSkillLookup, LoadedSkillRoot, LoadedSkills, ParsedSkillFrontmatter,
    ParsedSkillMetadata, SkillDependencies, SkillError, SkillInterface, SkillInterfaceAssetPolicy,
    SkillInterfaceFile, SkillLoadFuture, SkillLoadOutcome, SkillMetadata, SkillParseError,
    SkillPolicy, SkillRootLoadRequest, SkillRootLoader, SkillRootSnapshotCache, SkillRootSnapshots,
    SkillSelectionInput, SkillToolDependency, SystemSkillsError, SystemSkillsInstaller,
    ToolMentionKind, ToolMentions, app_id_from_path, build_skill_name_counts,
    extract_tool_mentions, extract_tool_mentions_with_sigil, normalize_skill_path,
    parse_skill_frontmatter_metadata, parse_skill_metadata, plugin_config_name_from_path,
    resolve_skill_interface, system_cache_root_dir, tool_kind_for_path,
};
pub use system::install_system_skills;

pub use service::HostSkillsService;
pub(crate) use watcher::{
    SkillsWatcher, WATCHER_THROTTLE_INTERVAL as SKILLS_WATCHER_THROTTLE_INTERVAL,
};

/// Collect explicitly mentioned skills from structured and text mentions.
///
/// Projects protocol inputs onto [`SkillSelectionInput`] and applies
/// [`ra_skills::collect_explicit_skill_mentions`]; inputs other than text and skill selections
/// take no part, as in Codex.
#[allow(clippy::implicit_hasher, reason = "Retain the source signature.")]
#[must_use]
pub fn collect_explicit_skill_mentions(
    inputs: &[ra_protocol::server::protocol::UserInput],
    loaded_skills: &impl ExplicitSkillLookup,
    connector_slug_counts: &std::collections::HashMap<String, usize>,
) -> Vec<SkillMetadata> {
    use ra_protocol::server::protocol::UserInput;
    let inputs = inputs
        .iter()
        .filter_map(|input| match input {
            UserInput::Text { text, .. } => Some(SkillSelectionInput::Text(text)),
            UserInput::Skill { name, path, .. } => Some(SkillSelectionInput::Skill { name, path }),
            _ => None,
        })
        .collect::<Vec<_>>();
    ra_skills::collect_explicit_skill_mentions(&inputs, loaded_skills, connector_slug_counts)
}
