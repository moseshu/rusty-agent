// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Foreign-authority containment for descriptors built from the product manifest parser.

use ra_coding::plugins::PluginResourceLocator;
use ra_coding::plugins::ResolvedPlugin;
use ra_coding::plugins::ResolvedPluginError;
use ra_paths::PathUri;

#[test]
fn foreign_resources_keep_authority_and_reject_nearby_roots() {
    let root = PathUri::parse("file://executor-a/plugins/demo").expect("root URI");
    let manifest_path = root
        .join(".codex-plugin/plugin.json")
        .expect("manifest URI");
    let text = r#"{"name":"demo","skills":["./skills"],"extensions":{"com.openai":{"onboardingSkill":"skills/setup/SKILL.md"}},"interface":{"logoDark":"./assets/dark.svg"}}"#;
    let manifest =
        ra_coding::plugins::manifest::parse_plugin_manifest_uri(&root, &manifest_path, text)
            .expect("URI manifest");
    let plugin = ResolvedPlugin::from_environment(
        "opaque-selection-id".into(),
        "executor-42".into(),
        root.clone(),
        manifest_path.clone(),
        manifest.clone(),
    )
    .expect("bound descriptor");
    assert_eq!(plugin.selected_root_id(), "opaque-selection-id");
    assert_eq!(
        plugin.location(),
        &ra_coding::plugins::ResolvedPluginLocation::Environment {
            environment_id: "executor-42".into(),
            root: root.clone()
        }
    );
    assert_eq!(
        plugin.manifest().paths.onboarding_skill,
        Some(PluginResourceLocator::Environment {
            environment_id: "executor-42".into(),
            path: root.join("skills/setup/SKILL.md").expect("onboarding URI")
        })
    );
    assert_eq!(
        plugin
            .manifest()
            .interface
            .as_ref()
            .expect("interface")
            .logo_dark,
        Some(PluginResourceLocator::Environment {
            environment_id: "executor-42".into(),
            path: root.join("assets/dark.svg").expect("logo URI")
        })
    );
    for outside in [
        "file://executor-b/plugins/demo/skills",
        "file://executor-a/plugins/demo-sibling/skills",
    ] {
        let mut invalid = manifest.clone();
        let path = PathUri::parse(outside).expect("foreign URI");
        invalid.paths.skills = vec![path.clone()];
        assert_eq!(
            ResolvedPlugin::from_environment(
                "opaque-selection-id".into(),
                "executor-42".into(),
                root.clone(),
                manifest_path.clone(),
                invalid
            )
            .expect_err("outside resource"),
            ResolvedPluginError::ResourceOutsideRoot {
                root: root.clone(),
                path
            }
        );
    }
    let outside_manifest = root
        .parent()
        .expect("parent URI")
        .join("other.json")
        .expect("outside manifest URI");
    assert_eq!(
        ResolvedPlugin::from_environment(
            "opaque-selection-id".into(),
            "executor-42".into(),
            root.clone(),
            outside_manifest.clone(),
            manifest
        )
        .expect_err("outside manifest"),
        ResolvedPluginError::ResourceOutsideRoot {
            root,
            path: outside_manifest
        }
    );
}
