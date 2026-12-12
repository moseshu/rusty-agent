// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Host skill loading through the shared service: real roots are scanned, snapshots are cached
//! per working directory, and only a forced reload sees skills added afterwards.

use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Mutex};

use it_skills::PathBufExt;
use ra_config::{
    CONFIG_TOML_FILE, ConfigLayerEntry, ConfigLayerSource, ConfigLayerStack, ConfigRequirementsToml,
};
use ra_exec::filesystem::LOCAL_FS;
use ra_paths::AbsolutePathBuf;
use ra_plugin::PluginSkillRoot;
use ra_skills::{
    HostSkillsLoadInput, HostSkillsService, LoadedSkillRoot, SkillRootSnapshotCache,
    SkillRootSnapshots,
};
use tempfile::TempDir;

#[derive(Default)]
struct TestPluginSkillSnapshotCache {
    snapshots: Mutex<HashMap<PluginSkillRoot, LoadedSkillRoot>>,
}

impl SkillRootSnapshotCache<PluginSkillRoot> for TestPluginSkillSnapshotCache {
    fn get(&self, root: &PluginSkillRoot) -> Option<LoadedSkillRoot> {
        self.snapshots.lock().unwrap().get(root).cloned()
    }

    fn insert(&self, root: PluginSkillRoot, snapshot: LoadedSkillRoot) {
        self.snapshots.lock().unwrap().insert(root, snapshot);
    }
}

fn test_plugin_skill_snapshots() -> SkillRootSnapshots<PluginSkillRoot> {
    SkillRootSnapshots::new(Arc::new(TestPluginSkillSnapshotCache::default()))
}

fn write_user_skill(codex_home: &TempDir, dir: &str, name: &str, description: &str) {
    let skill_dir = codex_home.path().join("skills").join(dir);
    fs::create_dir_all(&skill_dir).unwrap();
    let content = format!("---\nname: {name}\ndescription: {description}\n---\n\n# Body\n");
    fs::write(skill_dir.join("SKILL.md"), content).unwrap();
}

fn user_config_layer(codex_home: &TempDir, config_toml: &str) -> ConfigLayerEntry {
    let config_path =
        AbsolutePathBuf::from_absolute_path_checked(codex_home.path().join(CONFIG_TOML_FILE))
            .expect("user config path should be absolute");
    ConfigLayerEntry::new(
        ConfigLayerSource::User {
            file: config_path,
            profile: None,
        },
        toml::from_str(config_toml).expect("user layer toml"),
    )
}

fn config_stack(codex_home: &TempDir, user_config_toml: &str) -> ConfigLayerStack {
    ConfigLayerStack::new(
        vec![user_config_layer(codex_home, user_config_toml)],
        Default::default(),
        ConfigRequirementsToml::default(),
    )
    .expect("valid config layer stack")
}

#[tokio::test]
async fn skills_for_cwd_uses_cached_result_until_force_reload() {
    let codex_home = tempfile::tempdir().expect("tempdir");
    let cwd = tempfile::tempdir().expect("tempdir");
    let config_layer_stack = config_stack(&codex_home, "");
    let skills_service = HostSkillsService::new(
        codex_home.path().abs(),
        /*bundled_skills_enabled*/ true,
    );
    let base_input =
        HostSkillsLoadInput::new(cwd.path().abs(), Vec::new(), config_layer_stack.clone());
    let config_input = base_input
        .clone()
        .with_plugin_skill_snapshots(Some(test_plugin_skill_snapshots()));
    let request = skills_service.for_request();
    let (config_snapshot, snapshot_a) = tokio::join!(
        skills_service.snapshot_for_config(&config_input, Some(Arc::clone(&LOCAL_FS))),
        request.snapshot_for_cwd(
            &base_input,
            /*force_reload*/ false,
            Some(Arc::clone(&LOCAL_FS)),
        )
    );
    assert!(std::ptr::eq(
        config_snapshot.outcome(),
        snapshot_a.outcome()
    ));
    let outcome_a = snapshot_a.outcome();
    assert!(
        outcome_a
            .skills
            .iter()
            .all(|skill| skill.name != "late-skill")
    );

    write_user_skill(&codex_home, "late", "late-skill", "added after cache");

    let snapshot_b = skills_service
        .for_request()
        .snapshot_for_cwd(
            &base_input,
            /*force_reload*/ false,
            Some(Arc::clone(&LOCAL_FS)),
        )
        .await;
    let outcome_b = snapshot_b.outcome();
    assert!(
        outcome_b
            .skills
            .iter()
            .all(|skill| skill.name != "late-skill")
    );

    let snapshot_reloaded = skills_service
        .for_request()
        .snapshot_for_cwd(
            &base_input,
            /*force_reload*/ true,
            Some(Arc::clone(&LOCAL_FS)),
        )
        .await;
    let outcome_reloaded = snapshot_reloaded.outcome();
    assert!(
        outcome_reloaded
            .skills
            .iter()
            .any(|skill| skill.name == "late-skill")
    );
}
