// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! The interface file keeps its upstream private fields, so these cases build it from the
//! `agents/openai.yaml` shape it is deserialized from.
use pretty_assertions::assert_eq;
use ra_paths::AbsolutePathBuf;
use serde_json::{Value, json};

use ra_skills::SkillInterface;
use ra_skills::SkillInterfaceAssetPolicy;
use ra_skills::SkillInterfaceFile;
use ra_skills::resolve_skill_interface;

fn absolute_path(path: &str) -> AbsolutePathBuf {
    AbsolutePathBuf::try_from(
        std::env::current_dir()
            .expect("current directory")
            .join(path),
    )
    .expect("absolute path")
}

fn interface_file(value: Value) -> SkillInterfaceFile {
    serde_json::from_value(value).expect("interface file")
}

#[test]
fn resolves_local_interface_fields_and_assets() {
    let skill_dir = absolute_path("skill");
    let interface = interface_file(json!({
        "display_name": "  Demo   skill  ",
        "short_description": "  Short   description  ",
        "icon_small": "./assets/icon.svg",
        "icon_large": "assets/icon-large.png",
        "brand_color": " #123ABC ",
        "default_prompt": "  Run   the demo  ",
    }));

    assert_eq!(
        resolve_skill_interface(
            Some(interface),
            &skill_dir,
            SkillInterfaceAssetPolicy::LocalOnly,
        ),
        Some(SkillInterface {
            display_name: Some("Demo skill".to_string()),
            short_description: Some("Short description".to_string()),
            icon_small: Some(skill_dir.join("assets/icon.svg")),
            icon_large: Some(skill_dir.join("assets/icon-large.png")),
            brand_color: Some("#123ABC".to_string()),
            default_prompt: Some("Run the demo".to_string()),
        })
    );
}

#[test]
fn rejects_invalid_local_interface_fields() {
    let skill_dir = absolute_path("skill");
    let interface = interface_file(json!({
        "icon_small": "../outside.svg",
        "icon_large": "icon.png",
        "brand_color": "blue",
        "default_prompt": "x".repeat(1025),
    }));

    assert_eq!(
        resolve_skill_interface(
            Some(interface),
            &skill_dir,
            SkillInterfaceAssetPolicy::LocalOnly,
        ),
        None
    );
}

#[test]
fn rejects_absolute_asset_paths() {
    let skill_dir = absolute_path("skill");
    let interface = interface_file(json!({
        "icon_small": absolute_path("outside.svg").as_path(),
    }));

    assert_eq!(
        resolve_skill_interface(
            Some(interface),
            &skill_dir,
            SkillInterfaceAssetPolicy::LocalOnly,
        ),
        None
    );
}

#[test]
fn drops_invalid_fields_without_discarding_valid_interface_fields() {
    let skill_dir = absolute_path("skill");
    let interface = interface_file(json!({
        "display_name": "Demo skill",
        "icon_small": "assets/icon.svg",
        "icon_large": "icon.png",
        "brand_color": "blue",
        "default_prompt": "x".repeat(1025),
    }));

    assert_eq!(
        resolve_skill_interface(
            Some(interface),
            &skill_dir,
            SkillInterfaceAssetPolicy::LocalOnly,
        ),
        Some(SkillInterface {
            display_name: Some("Demo skill".to_string()),
            short_description: None,
            icon_small: Some(skill_dir.join("assets/icon.svg")),
            icon_large: None,
            brand_color: None,
            default_prompt: None,
        })
    );
}

#[test]
fn resolves_plugin_shared_assets() {
    let plugin_root = absolute_path("plugin");
    let skill_dir = plugin_root.join("skills/demo");
    let interface = interface_file(json!({ "icon_small": "../../assets/icon.svg" }));

    assert_eq!(
        resolve_skill_interface(
            Some(interface),
            &skill_dir,
            SkillInterfaceAssetPolicy::PluginShared {
                plugin_root: &plugin_root,
            },
        ),
        Some(SkillInterface {
            display_name: None,
            short_description: None,
            icon_small: Some(plugin_root.join("assets/icon.svg")),
            icon_large: None,
            brand_color: None,
            default_prompt: None,
        })
    );
}

#[test]
fn rejects_plugin_assets_outside_shared_assets_root() {
    let plugin_root = absolute_path("plugin");
    let skill_dir = plugin_root.join("skills/demo");
    let interface = interface_file(json!({ "icon_small": "../../other/icon.svg" }));

    assert_eq!(
        resolve_skill_interface(
            Some(interface),
            &skill_dir,
            SkillInterfaceAssetPolicy::PluginShared {
                plugin_root: &plugin_root,
            },
        ),
        None
    );
}
