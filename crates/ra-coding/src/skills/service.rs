// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! The coding product's Host skills service.
//!
//! Codex's `HostSkillsService::new` installs the bundled sample skills it embeds. The shared
//! service in `ra-skills` ships no samples, so this product type keeps those constructors and
//! injects [`install_system_skills`]; loading, caching and invalidation are the shared service's.

use std::sync::Arc;

use ra_filesystem::ExecutorFileSystem;
use ra_paths::AbsolutePathBuf;
use ra_plugin::PluginSkillRoot;

use super::install_system_skills;
use crate::skills::{
    HostSkillsLoadInput, HostSkillsRequest, HostSkillsSnapshot, LoadedSkills, SkillLoadFuture,
    SkillProduct, SkillRootLoadRequest, SkillRootLoader,
};

/// Owns host skill discovery, immutable snapshots, cache invalidation and extra roots, installing
/// this product's bundled sample skills whenever bundled skills are enabled.
pub struct HostSkillsService {
    shared: ra_skills::HostSkillsService,
}

impl HostSkillsService {
    /// Creates the service restricted to skills available to Codex.
    #[must_use]
    pub fn new(codex_home: AbsolutePathBuf, bundled_skills_enabled: bool) -> Self {
        Self::new_with_restriction_product(
            codex_home,
            bundled_skills_enabled,
            Some(SkillProduct::Codex),
        )
    }

    /// Creates the service with an explicit product restriction, or none.
    #[must_use]
    pub fn new_with_restriction_product(
        codex_home: AbsolutePathBuf,
        bundled_skills_enabled: bool,
        restriction_product: Option<SkillProduct>,
    ) -> Self {
        Self {
            shared: ra_skills::HostSkillsService::new_with_system_skills(
                codex_home,
                bundled_skills_enabled,
                restriction_product,
                Some(install_system_skills),
            ),
        }
    }

    /// The shared service this product service configures.
    #[must_use]
    pub const fn shared(&self) -> &ra_skills::HostSkillsService {
        &self.shared
    }

    /// Creates a request-local view without changing persistent plugin snapshots.
    pub fn for_request(&self) -> HostSkillsRequest<'_> {
        self.shared.for_request()
    }

    /// Replaces the process-wide extra skill roots and invalidates cached snapshots.
    pub fn set_extra_roots(&self, extra_roots: Vec<AbsolutePathBuf>) {
        self.shared.set_extra_roots(extra_roots);
    }

    /// Loads skills for an already-constructed configuration layer stack.
    pub async fn snapshot_for_config(
        &self,
        input: &HostSkillsLoadInput,
        fs: Option<Arc<dyn ExecutorFileSystem>>,
    ) -> HostSkillsSnapshot {
        self.shared.snapshot_for_config(input, fs).await
    }

    /// Returns filesystem roots whose changes should invalidate discovered host skills.
    pub async fn watchable_skill_root_paths(
        &self,
        input: &HostSkillsLoadInput,
        fs: Arc<dyn ExecutorFileSystem>,
    ) -> Vec<AbsolutePathBuf> {
        self.shared.watchable_skill_root_paths(input, fs).await
    }

    /// Drops every cached snapshot so the next load rescans its roots.
    pub fn clear_cache(&self) {
        self.shared.clear_cache();
    }
}

impl SkillRootLoader<PluginSkillRoot> for HostSkillsService {
    fn load_roots(
        &self,
        request: SkillRootLoadRequest<PluginSkillRoot>,
    ) -> SkillLoadFuture<'_, LoadedSkills> {
        self.shared.load_roots(request)
    }
}
