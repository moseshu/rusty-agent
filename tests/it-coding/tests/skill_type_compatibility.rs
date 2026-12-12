//! The skill modules that moved out of the coding product keep their old public paths: each old
//! name is the shared type (the Host service, the discovery builder and the native-path config rules
//! are product types over the shared ones), every function keeps its signature, and the upstream enums can still be
//! matched exhaustively there.

#![allow(
    clippy::type_complexity,
    reason = "Each check spells out the exact signature the old path must keep."
)]

use ra_coding::skills;
use ra_paths::{AbsolutePathBuf, PathUri};
use ra_protocol::server::protocol::UserInput;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

type OldSnapshotCache = Arc<dyn skills::SkillRootSnapshotCache<()>>;
type NewSnapshotCache = Arc<dyn ra_skills::SkillRootSnapshotCache<()>>;
type OldRootLoader = Arc<dyn skills::SkillRootLoader<()>>;
type NewRootLoader = Arc<dyn ra_skills::SkillRootLoader<()>>;

#[test]
fn existing_skill_paths_export_the_shared_types() {
    let _: fn(skills::SkillConfigRules) -> ra_config::SkillConfigRules = Into::into;
    let _: fn(
        skills::SkillDiscoveryConfig,
        skills::SkillConfigRules,
    ) -> skills::SkillDiscoveryConfig = skills::SkillDiscoveryConfig::with_config_rules;
    let _: fn(Vec<skills::SkillConfig>) -> skills::SkillConfigRules =
        skills::SkillConfigRules::from_configs;
    let _: fn(skills::PluginSkillRoot) -> ra_skills::SelectedPluginSkillRoot = |value| value;
    let _: fn(&skills::SkillDiscoveryConfig) -> ra_skills::SkillDiscoveryConfig =
        skills::SkillDiscoveryConfig::to_shared;
    // The old builder took its rules by concrete type, so a defaulted argument still infers.
    let _ = skills::SkillDiscoveryConfig::new().with_config_rules(Default::default());
    let _: fn(skills::SkillLoadOutcome) -> ra_skills::SkillLoadOutcome = |value| value;
    let _: fn(skills::HostSkillsLoadInput) -> ra_skills::HostSkillsLoadInput = |value| value;
    let _: fn(skills::HostSkillsRequest) -> ra_skills::HostSkillsRequest = |value| value;
    let _: fn(&skills::HostSkillsService) -> &ra_skills::HostSkillsService =
        skills::HostSkillsService::shared;
    let _: fn(skills::HostSkillsSnapshot) -> ra_skills::HostSkillsSnapshot = |value| value;
    let _: fn(skills::SkillInterfaceFile) -> ra_skills::SkillInterfaceFile = |value| value;
    let _: fn(skills::LoadedSkillRoot) -> ra_skills::LoadedSkillRoot = |value| value;
    let _: fn(skills::LoadedSkills) -> ra_skills::LoadedSkills = |value| value;
    let _: fn(skills::SkillError) -> ra_skills::SkillError = |value| value;
    let _: fn(skills::SkillRootLoadRequest<()>) -> ra_skills::SkillRootLoadRequest<()> =
        |value| value;
    let _: fn(OldSnapshotCache) -> NewSnapshotCache = |value| value;
    let _: fn(OldRootLoader) -> NewRootLoader = |value| value;
    let _: fn(&dyn skills::ImplicitSkillLookup) -> &dyn ra_skills::ImplicitSkillLookup =
        |value| value;
    let _: fn(&dyn skills::ExplicitSkillLookup) -> &dyn ra_skills::ExplicitSkillLookup =
        |value| value;
    let _: fn(skills::SkillRootSnapshots<()>) -> ra_skills::SkillRootSnapshots<()> = |value| value;
    let _: fn(skills::ToolMentions<'static>) -> ra_skills::ToolMentions<'static> = |value| value;
    let _: fn(skills::ParsedSkillMetadata) -> ra_skills::ParsedSkillMetadata = |value| value;
    let _: fn(skills::EnvironmentSkillMetadata) -> ra_skills::EnvironmentSkillMetadata =
        |value| value;
    let _: fn(skills::SkillDependencies) -> ra_skills::SkillDependencies = |value| value;
    let _: fn(skills::SkillInterface) -> ra_skills::SkillInterface = |value| value;
    let _: fn(skills::SkillMetadata) -> ra_skills::SkillMetadata = |value| value;
    let _: fn(skills::SkillPolicy) -> ra_skills::SkillPolicy = |value| value;
    let _: fn(skills::SkillToolDependency) -> ra_skills::SkillToolDependency = |value| value;
    let _: fn(skills::ParsedSkillFrontmatter) -> ra_skills::ParsedSkillFrontmatter = |value| value;
    let _: fn(skills::SystemSkillsError) -> ra_skills::SystemSkillsError = |value| value;
    let _: ra_plugin::Product = skills::SkillProduct::Codex;
    let _: ra_plugin::Product = ra_protocol::server::protocol::Product::Codex;
    let _: ra_plugin::SkillDiscoveryMode = skills::SkillDiscoveryMode::Recursive;

    let _: fn(&str) -> &str = skills::normalize_skill_path;
    let _: fn(&str) -> Option<&str> = skills::app_id_from_path;
    let _: fn(&str) -> Option<&str> = skills::plugin_config_name_from_path;
    let _: fn(&str) -> skills::ToolMentionKind = skills::tool_kind_for_path;
    let _: fn(&str) -> skills::ToolMentions<'_> = skills::extract_tool_mentions;
    let _: fn(&str, char) -> skills::ToolMentions<'_> = skills::extract_tool_mentions_with_sigil;
    let _: fn(&str) -> Result<skills::ParsedSkillMetadata, serde_yaml::Error> =
        skills::parse_skill_metadata;
    let _: fn(
        &[skills::SkillMetadata],
        &HashSet<PathUri>,
    ) -> (HashMap<String, usize>, HashMap<String, usize>) = skills::build_skill_name_counts;
    let _: fn(
        &str,
        fn() -> String,
    ) -> Result<skills::ParsedSkillFrontmatter, skills::SkillParseError> =
        skills::parse_skill_frontmatter_metadata;
    let _: fn(
        Option<skills::SkillInterfaceFile>,
        &AbsolutePathBuf,
        skills::SkillInterfaceAssetPolicy<'_>,
    ) -> Option<skills::SkillInterface> = skills::resolve_skill_interface;
    let _: fn(&AbsolutePathBuf) -> AbsolutePathBuf = skills::system_cache_root_dir;
    let _: fn(&AbsolutePathBuf) -> Result<(), skills::SystemSkillsError> =
        skills::install_system_skills;
    let _: fn(AbsolutePathBuf, bool) -> skills::HostSkillsService = skills::HostSkillsService::new;
    let _: fn(AbsolutePathBuf, bool, Option<skills::SkillProduct>) -> skills::HostSkillsService =
        skills::HostSkillsService::new_with_restriction_product;
    let _: fn(
        &[UserInput],
        &skills::SkillLoadOutcome,
        &HashMap<String, usize>,
    ) -> Vec<skills::SkillMetadata> = skills::collect_explicit_skill_mentions;
}

#[test]
fn legacy_skill_enum_matches_remain_exhaustive() {
    let kind = |kind: skills::ToolMentionKind| match kind {
        skills::ToolMentionKind::App => "app",
        skills::ToolMentionKind::Mcp => "mcp",
        skills::ToolMentionKind::Plugin => "plugin",
        skills::ToolMentionKind::Skill => "skill",
        skills::ToolMentionKind::Other => "other",
    };
    assert_eq!(kind(skills::tool_kind_for_path("skill://demo")), "skill");

    let parse_error = |error: &skills::SkillParseError| match error {
        skills::SkillParseError::MissingFrontmatter => "frontmatter",
        skills::SkillParseError::InvalidYaml(_) => "yaml",
        skills::SkillParseError::MissingField(_) => "missing",
        skills::SkillParseError::InvalidField { .. } => "invalid",
    };
    let error = skills::parse_skill_frontmatter_metadata("no frontmatter", String::new)
        .expect_err("text without frontmatter is rejected");
    assert_eq!(parse_error(&error), "frontmatter");

    let policy = |policy: skills::SkillInterfaceAssetPolicy<'_>| match policy {
        skills::SkillInterfaceAssetPolicy::LocalOnly => None,
        skills::SkillInterfaceAssetPolicy::PluginShared { plugin_root } => {
            Some(plugin_root.clone())
        }
    };
    assert_eq!(policy(skills::SkillInterfaceAssetPolicy::LocalOnly), None);

    let system_error = |error: skills::SystemSkillsError| match error {
        skills::SystemSkillsError::Io { action, .. } => action,
    };
    let _ = system_error;
}

fn installed_system_skills(home: &AbsolutePathBuf) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(skills::system_cache_root_dir(home)) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().join("SKILL.md").is_file())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn absolute(path: &std::path::Path) -> AbsolutePathBuf {
    AbsolutePathBuf::from_absolute_path_checked(path).expect("temporary directories are absolute")
}

/// The old constructors still install the product's bundled samples into an empty home, as Codex's
/// do; the shared service only does so when a host injects an installer.
#[test]
fn legacy_constructors_install_bundled_skills() {
    for construct in [
        skills::HostSkillsService::new as fn(AbsolutePathBuf, bool) -> skills::HostSkillsService,
        |home, enabled| {
            skills::HostSkillsService::new_with_restriction_product(home, enabled, None)
        },
    ] {
        let home = tempfile::tempdir().unwrap();
        let home = absolute(home.path());
        let _service = construct(home.clone(), true);
        assert!(
            !installed_system_skills(&home).is_empty(),
            "an enabled legacy service installs the bundled samples"
        );

        let disabled = tempfile::tempdir().unwrap();
        let disabled = absolute(disabled.path());
        let _service = construct(disabled.clone(), false);
        assert!(installed_system_skills(&disabled).is_empty());
    }

    let shared = tempfile::tempdir().unwrap();
    let shared = absolute(shared.path());
    let _service = ra_skills::HostSkillsService::new(shared.clone(), true);
    assert!(installed_system_skills(&shared).is_empty());
}

/// The coding product's native path rules keep their meaning when Host discovery applies them as
/// configuration rules: names match exactly, canonical paths become the same path URI, and a
/// relative path or one that normalization would change, which nothing discovered can equal, is
/// dropped.
#[test]
fn legacy_skill_config_rules_convert_to_configuration_rules() {
    let root = tempfile::tempdir().unwrap();
    let document = root.path().join("SKILL.md");
    std::fs::write(&document, "").unwrap();
    let document = document.canonicalize().unwrap();
    let mut legacy = skills::SkillConfigRules::from_configs([
        skills::SkillConfig {
            path: None,
            name: Some("demo".to_string()),
            enabled: false,
        },
        skills::SkillConfig {
            path: Some(document.clone()),
            name: None,
            enabled: true,
        },
    ]);
    for path in [
        std::path::PathBuf::from("relative/SKILL.md"),
        root.path().join("missing/../SKILL.md"),
    ] {
        legacy.entries.push(skills::SkillConfigRule {
            selector: skills::SkillConfigRuleSelector::Path(path),
            enabled: false,
        });
    }

    let converted: ra_config::SkillConfigRules = legacy.into();
    let expected_path = PathUri::from_abs_path(&absolute(&document));
    assert_eq!(
        converted.entries,
        vec![
            ra_config::SkillConfigRule {
                selector: ra_config::SkillConfigRuleSelector::Name("demo".to_string()),
                enabled: false,
            },
            ra_config::SkillConfigRule {
                selector: ra_config::SkillConfigRuleSelector::Path(expected_path),
                enabled: true,
            },
        ]
    );
}

/// The historical builder set these two options in `const` context.
const fn legacy_const_options(
    config: skills::SkillDiscoveryConfig,
) -> skills::SkillDiscoveryConfig {
    config
        .without_project_skills()
        .with_restriction_product(skills::SkillProduct::Codex)
}

#[tokio::test]
async fn legacy_const_options_reach_discovery() {
    let workspace = tempfile::tempdir().unwrap();
    let workspace = workspace.path().canonicalize().unwrap();
    write_skill(&workspace, ".rusty-agent/skills/demo", "demo");

    let all = skills::SkillDiscoveryConfig::new()
        .discover(&workspace)
        .await
        .unwrap();
    assert_eq!(all.entries.len(), 1);
    let configured = legacy_const_options(skills::SkillDiscoveryConfig::new());
    assert!(
        configured
            .discover(&workspace)
            .await
            .unwrap()
            .entries
            .is_empty(),
        "the project root is no longer discovered"
    );
    let _: ra_skills::SkillDiscoveryConfig = configured.to_shared();
}

fn write_skill(
    root: &std::path::Path,
    relative: impl AsRef<std::path::Path>,
    name: &str,
) -> std::path::PathBuf {
    let path = root.join(relative).join("SKILL.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        format!("---\nname: {name}\ndescription: Help with {name}.\n---\nBody"),
    )
    .unwrap();
    path.canonicalize().unwrap()
}

async fn demo_enabled(workspace: &std::path::Path, selector: std::path::PathBuf) -> bool {
    let rules = skills::SkillConfigRules {
        entries: vec![skills::SkillConfigRule {
            selector: skills::SkillConfigRuleSelector::Path(selector),
            enabled: false,
        }],
    };
    let catalog = skills::SkillDiscoveryConfig::new()
        .with_config_rules(rules)
        .discover(workspace)
        .await
        .unwrap();
    catalog
        .entries
        .iter()
        .find(|entry| entry.name == "demo")
        .expect("the demo skill is discovered")
        .enabled
}

/// A path selector disables only the identical discovered path, as the product's discovery did
/// before it applied configuration rules: a selector that only normalizes to that path, such as one
/// through a missing directory and `..`, matches nothing.
#[tokio::test]
async fn legacy_path_rules_match_discovered_paths_exactly() {
    let workspace = tempfile::tempdir().unwrap();
    let workspace = workspace.path().canonicalize().unwrap();
    let document = write_skill(&workspace, ".rusty-agent/skills/demo", "demo");
    let skills_dir = document.parent().unwrap().parent().unwrap();
    // Path::join would remove the parent component from a Windows verbatim path.
    let separator = std::path::MAIN_SEPARATOR_STR;
    let mut indirect = skills_dir.as_os_str().to_os_string();
    indirect.push(separator);
    indirect.push(["nonexistent", "..", "demo", "SKILL.md"].join(separator));
    let indirect = std::path::PathBuf::from(indirect);
    assert_ne!(indirect, document);

    assert!(
        demo_enabled(&workspace, indirect).await,
        "a non-identical path matches nothing"
    );
    // `canonicalize` spells Windows paths in the `\\?\` namespace, as discovery does; the same
    // file without it was never the identical path.
    #[cfg(windows)]
    {
        let plain = document
            .to_str()
            .and_then(ra_paths::normalize_windows_device_path)
            .map(std::path::PathBuf::from)
            .expect("canonical Windows paths use the verbatim namespace");
        assert!(
            demo_enabled(&workspace, plain).await,
            "a non-canonical spelling matches nothing"
        );
    }
    assert!(
        !demo_enabled(&workspace, document).await,
        "the identical path disables the skill"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn legacy_path_rule_preserves_non_unicode_windows_path() {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    let workspace = tempfile::tempdir().unwrap();
    let workspace = workspace.path().canonicalize().unwrap();
    let directory = workspace.join(".rusty-agent").join("skills");
    let document = write_skill(&directory, OsString::from_wide(&[0xD800]), "demo");
    assert!(document.to_str().is_none());
    assert!(!demo_enabled(&workspace, document).await);
}
