//! The coding product's Host skill discovery builder.
//!
//! Discovery itself lives in `ra-skills` and takes the configuration crate's rules. This builder
//! keeps the product's historical API, whose config rules are the native-path
//! [`SkillConfigRules`]; they convert into the shared rules when added.

use std::path::Path;

use ra_core::error::Result;
use ra_tools::skills_ns::catalog::SkillCatalog;

use super::{PluginSkillRoot, SkillConfigRules, SkillProduct};

/// Explicit Host skill discovery: the project root, selected plugin roots, ordered enablement
/// rules, an optional allowlist and a product restriction.
///
/// Discovery reads skill metadata only. Selecting a plugin root does not install, trust, execute,
/// or authorize its scripts, MCP servers, or hooks.
#[derive(Clone, Debug)]
pub struct SkillDiscoveryConfig {
    // The two options the historical builder sets in `const` context live here, since a `const fn`
    // cannot consume the shared configuration; `to_shared` applies them.
    project_skills: bool,
    restriction_product: Option<SkillProduct>,
    shared: ra_skills::SkillDiscoveryConfig,
}

impl Default for SkillDiscoveryConfig {
    fn default() -> Self {
        Self {
            project_skills: true,
            restriction_product: None,
            shared: ra_skills::SkillDiscoveryConfig::default(),
        }
    }
}

impl SkillDiscoveryConfig {
    /// Discovers project skills and accepts every discovered name unless an allowlist is set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Disables the project root, retaining explicitly selected plugin roots.
    #[must_use]
    pub const fn without_project_skills(mut self) -> Self {
        self.project_skills = false;
        self
    }

    /// Adds a plugin root after the project root. The first canonical skill path wins.
    #[must_use]
    pub fn with_plugin_root(mut self, root: PluginSkillRoot) -> Self {
        self.shared = self.shared.with_plugin_root(root);
        self
    }

    /// Applies ordered name/path enablement rules after discovery, qualification and path
    /// deduplication. Disabled skills remain in the catalog with `enabled = false` and are omitted
    /// from prompts. A path selector matches only the identical canonical `SKILL.md` path.
    #[must_use]
    pub fn with_config_rules(mut self, rules: SkillConfigRules) -> Self {
        self.shared = self.shared.with_config_rules(rules.into());
        self
    }

    /// Selects complete, case-sensitive names after plugin namespace qualification and config
    /// rules. An explicitly empty collection selects none; allowlisted skills retain their
    /// rule-based enablement.
    #[must_use]
    pub fn with_allowlist(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.shared = self.shared.with_allowlist(names);
        self
    }

    /// Selects an upstream product for skills with `policy.products` restrictions.
    #[must_use]
    pub const fn with_restriction_product(mut self, product: SkillProduct) -> Self {
        self.restriction_product = Some(product);
        self
    }

    /// The shared discovery configuration this builder produces.
    #[must_use]
    pub fn to_shared(&self) -> ra_skills::SkillDiscoveryConfig {
        let mut shared = self.shared.clone();
        if !self.project_skills {
            shared = shared.without_project_skills();
        }
        if let Some(product) = self.restriction_product {
            shared = shared.with_restriction_product(product);
        }
        shared
    }

    /// Discovers metadata without retaining instruction bodies or changing any permission grants.
    /// Missing roots are empty; malformed skills and traversal errors are returned as warnings.
    pub async fn discover(&self, workspace_root: impl AsRef<Path>) -> Result<SkillCatalog> {
        self.to_shared().discover(workspace_root).await
    }
}
