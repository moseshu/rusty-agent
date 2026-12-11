// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
use std::collections::{HashMap, HashSet};

use ra_paths::AbsolutePathBuf;
use ra_plugin::{
    LoadedPlugin, PluginIdentity, PluginLoadOutcome, PluginSkillRoot, SkillDiscoveryMode,
};

fn test_path(name: &str) -> AbsolutePathBuf {
    AbsolutePathBuf::from_absolute_path_checked(std::env::temp_dir().join(name))
        .expect("absolute temp path")
}

fn loaded_plugin(config_name: &str, skill_roots: Vec<AbsolutePathBuf>) -> LoadedPlugin<()> {
    LoadedPlugin {
        config_name: config_name.to_string(),
        manifest_name: None,
        plugin_namespace: config_name
            .split_once('@')
            .map(|(name, _)| name.to_string()),
        manifest_description: None,
        root: test_path(config_name),
        enabled: true,
        skill_roots,
        skill_discovery_mode: SkillDiscoveryMode::Recursive,
        disabled_skill_paths: HashSet::new(),
        has_enabled_skills: true,
        mcp_servers: HashMap::new(),
        apps: Vec::new(),
        hook_sources: Vec::new(),
        hook_load_warnings: Vec::new(),
        error: None,
    }
}

#[test]
fn effective_plugin_skill_roots_preserves_first_plugin_for_shared_root() {
    let shared_root = test_path("shared-skills");
    let outcome = PluginLoadOutcome::from_plugins(vec![
        loaded_plugin("zeta@test", vec![shared_root.clone()]),
        loaded_plugin("alpha@test", vec![shared_root.clone()]),
    ]);

    assert_eq!(
        outcome.effective_plugin_skill_roots(),
        vec![PluginSkillRoot {
            path: shared_root,
            plugin_identity: PluginIdentity {
                plugin_id: "zeta@test".to_string(),
            },
            plugin_namespace: "zeta".to_string(),
            plugin_root: test_path("zeta@test"),
            discovery_mode: SkillDiscoveryMode::Recursive,
        }]
    );
}
