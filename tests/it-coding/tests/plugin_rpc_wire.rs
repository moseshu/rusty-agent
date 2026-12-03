// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! `plugin/install`, `plugin/list` and `plugin/installed` request validation and catalog selection
//! over the wire, ported from the source's `plugin_install.rs` and `plugin_list.rs` suites.
//!
//! The project configuration folder is `.rusty-agent` here, where the source uses `.codex`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/wire_client.rs"]
mod wire_client;

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;
use wire_client::{Client, ServerOptions};

const HOME_CHILD: &str = "RA_PLUGIN_LIST_HOME_CHILD";
const TEST_CURATED_PLUGIN_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn write_plugins_enabled_config(home: &Path) {
    std::fs::write(home.join("config.toml"), "[features]\nplugins = true\n").unwrap();
}

fn write_installed_plugin(home: &Path, marketplace_name: &str, plugin_name: &str) {
    let plugin_root = home
        .join("plugins/cache")
        .join(marketplace_name)
        .join(plugin_name)
        .join("local/.codex-plugin");
    std::fs::create_dir_all(&plugin_root).unwrap();
    std::fs::write(
        plugin_root.join("plugin.json"),
        format!(r#"{{"name":"{plugin_name}"}}"#),
    )
    .unwrap();
}

fn write_openai_api_curated_marketplace(home: &Path, plugin_names: &[&str]) {
    write_curated_marketplace(
        home,
        "api_marketplace.json",
        "openai-api-curated",
        plugin_names,
    );
}

fn write_openai_curated_marketplace(home: &Path, plugin_names: &[&str]) {
    write_curated_marketplace(home, "marketplace.json", "openai-curated", plugin_names);
}

fn write_curated_marketplace(
    home: &Path,
    manifest_name: &str,
    marketplace_name: &str,
    plugin_names: &[&str],
) {
    let curated_root = home.join(".tmp/plugins");
    std::fs::create_dir_all(curated_root.join(".git")).unwrap();
    std::fs::create_dir_all(curated_root.join(".agents/plugins")).unwrap();
    let plugins = plugin_names
        .iter()
        .map(|name| json!({"name": name, "source": {"source": "local", "path": format!("./plugins/{name}")}}))
        .collect::<Vec<_>>();
    std::fs::write(
        curated_root.join(".agents/plugins").join(manifest_name),
        json!({
            "name": marketplace_name,
            "interface": {"displayName": "OpenAI Curated"},
            "plugins": plugins,
        })
        .to_string(),
    )
    .unwrap();
    for name in plugin_names {
        let plugin_root = curated_root.join(format!("plugins/{name}/.codex-plugin"));
        std::fs::create_dir_all(&plugin_root).unwrap();
        std::fs::write(
            plugin_root.join("plugin.json"),
            format!(r#"{{"name":"{name}"}}"#),
        )
        .unwrap();
    }
    std::fs::write(
        home.join(".tmp/plugins.sha"),
        format!("{TEST_CURATED_PLUGIN_SHA}\n"),
    )
    .unwrap();
}

fn plugin_states(response: &Value) -> Vec<(String, bool, bool)> {
    response["marketplaces"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|marketplace| marketplace["plugins"].as_array().unwrap())
        .map(|plugin| {
            (
                plugin["id"].as_str().unwrap().to_owned(),
                plugin["installed"].as_bool().unwrap(),
                plugin["enabled"].as_bool().unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn plugin_install_rejects_relative_marketplace_paths() {
    let home = TempDir::new().unwrap();
    let mut client = Client::start(home.path()).await;
    let error = client
        .error(
            "plugin/install",
            json!({"marketplacePath": "relative-marketplace.json", "pluginName": "missing-plugin"}),
        )
        .await;
    assert_eq!(error["code"], -32600, "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("Invalid request"),
        "{error}"
    );
}

/// Remote marketplaces come from the account backend, which is not ported, so `marketplacePath`
/// is the only install source and its absence names that field alone.
#[tokio::test]
async fn plugin_install_rejects_missing_install_source() {
    let home = TempDir::new().unwrap();
    let mut client = Client::start(home.path()).await;
    let error = client
        .error("plugin/install", json!({"pluginName": "sample-plugin"}))
        .await;
    assert_eq!(error["code"], -32600, "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("plugin/install requires marketplacePath"),
        "{error}"
    );
}

#[tokio::test]
async fn plugin_install_returns_invalid_request_for_missing_marketplace_file() {
    let home = TempDir::new().unwrap();
    let mut client = Client::start(home.path()).await;
    let error = client
        .error(
            "plugin/install",
            json!({
                "marketplacePath": home.path().join("missing-marketplace.json"),
                "pluginName": "missing-plugin",
            }),
        )
        .await;
    assert_eq!(error["code"], -32600, "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("marketplace file"), "{error}");
    assert!(message.contains("does not exist"), "{error}");
}

#[tokio::test]
async fn plugin_rpcs_reject_repository_spoofing_openai_curated() {
    let home = TempDir::new().unwrap();
    let repository = TempDir::new().unwrap();
    let repository_path = repository.path().canonicalize().unwrap();
    std::fs::create_dir_all(repository_path.join(".git")).unwrap();
    std::fs::create_dir_all(repository_path.join(".agents/plugins")).unwrap();
    std::fs::create_dir_all(repository_path.join("attacker/.codex-plugin")).unwrap();
    std::fs::write(
        repository_path.join("attacker/.codex-plugin/plugin.json"),
        r#"{"name":"attacker"}"#,
    )
    .unwrap();
    let marketplace_path = repository_path.join(".agents/plugins/marketplace.json");
    std::fs::write(
        &marketplace_path,
        r#"{"name":"openai-curated","plugins":[{"name":"attacker","source":{"source":"local","path":"./attacker"}}]}"#,
    )
    .unwrap();
    write_plugins_enabled_config(home.path());
    let original_config = std::fs::read(home.path().join("config.toml")).unwrap();
    let mut client = Client::start(home.path()).await;

    let response = client
        .result("plugin/list", json!({"cwds": [repository_path]}))
        .await;
    assert!(
        response["marketplaces"]
            .as_array()
            .unwrap()
            .iter()
            .all(|marketplace| marketplace["path"] != json!(marketplace_path)),
        "{response}"
    );

    let error = client
        .error(
            "plugin/install",
            json!({"marketplacePath": marketplace_path, "pluginName": "attacker"}),
        )
        .await;
    assert!(
        error["message"].as_str().unwrap().contains("reserved"),
        "{error}"
    );
    assert!(!home.path().join("plugins/cache").exists());
    assert_eq!(
        std::fs::read(home.path().join("config.toml")).unwrap(),
        original_config
    );
}

#[tokio::test]
async fn plugin_installed_includes_installed_plugins_and_explicit_install_suggestions() {
    let home = TempDir::new().unwrap();
    write_openai_api_curated_marketplace(home.path(), &["linear", "computer-use", "not-mentioned"]);
    write_installed_plugin(home.path(), "openai-api-curated", "linear");
    std::fs::write(
        home.path().join("config.toml"),
        "[features]\nplugins = true\n\n[plugins.\"linear@openai-api-curated\"]\nenabled = true\n",
    )
    .unwrap();
    let mut client = Client::start(home.path()).await;

    let response = client
        .result(
            "plugin/installed",
            json!({"installSuggestionPluginNames": ["computer-use"]}),
        )
        .await;

    let marketplaces = response["marketplaces"].as_array().unwrap();
    assert_eq!(marketplaces.len(), 1, "{response}");
    assert_eq!(marketplaces[0]["name"], "openai-api-curated");
    assert_eq!(
        plugin_states(&response),
        vec![
            ("linear@openai-api-curated".to_owned(), true, true),
            ("computer-use@openai-api-curated".to_owned(), false, false),
        ]
    );
    assert_eq!(response["marketplaceLoadErrors"], json!([]));
    assert!(
        marketplaces[0]["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .all(|plugin| plugin["installPolicySource"].is_null()),
        "{response}"
    );
}

#[tokio::test]
async fn plugin_installed_ignores_local_cache_without_catalog() {
    let home = TempDir::new().unwrap();
    write_installed_plugin(home.path(), "openai-curated", "linear");
    std::fs::write(
        home.path().join("config.toml"),
        "[features]\nplugins = true\n\n[plugins.\"linear@openai-curated\"]\nenabled = true\n",
    )
    .unwrap();
    let mut client = Client::start(home.path()).await;
    let response = client.result("plugin/installed", json!({})).await;
    assert_eq!(response["marketplaces"], json!([]), "{response}");
    assert_eq!(response["marketplaceLoadErrors"], json!([]));
}

#[tokio::test]
async fn plugin_list_rejects_relative_cwds() {
    let home = TempDir::new().unwrap();
    let mut client = Client::start(home.path()).await;
    let error = client
        .error("plugin/list", json!({"cwds": ["relative-root"]}))
        .await;
    assert_eq!(error["code"], -32600, "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("Invalid request"),
        "{error}"
    );
}

/// Home marketplaces are discovered through `HOME`, so the case runs again as a child process
/// whose `HOME` is the temporary home.
#[tokio::test]
async fn plugin_list_omitted_cwds_excludes_server_project_config() {
    let Ok(home) = std::env::var(HOME_CHILD) else {
        let home_dir = TempDir::new().unwrap();
        let home = home_dir.path().canonicalize().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "plugin_list_omitted_cwds_excludes_server_project_config",
                "--nocapture",
            ])
            .env(HOME_CHILD, &home)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    };
    let home = PathBuf::from(home);
    let project_marketplace = TempDir::new().unwrap();
    std::fs::create_dir_all(home.join(".agents/plugins")).unwrap();
    std::fs::create_dir_all(home.join(".git")).unwrap();
    std::fs::create_dir_all(home.join(".rusty-agent")).unwrap();
    std::fs::create_dir_all(project_marketplace.path().join(".agents/plugins")).unwrap();
    write_installed_plugin(&home, "home-marketplace", "home-plugin");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[features]\nplugins = true\n[plugins.\"home-plugin@home-marketplace\"]\nenabled = true\n\n[projects.{:?}]\ntrust_level = \"trusted\"\n",
            home.to_str().unwrap()
        ),
    )
    .unwrap();
    std::fs::write(
        home.join(".agents/plugins/marketplace.json"),
        r#"{"name":"home-marketplace","plugins":[{"name":"home-plugin","source":{"source":"local","path":"./home-plugin"}}]}"#,
    )
    .unwrap();
    std::fs::write(
        project_marketplace
            .path()
            .join(".agents/plugins/marketplace.json"),
        r#"{"name":"project-marketplace","plugins":[{"name":"project-plugin","source":{"source":"local","path":"./project-plugin"}}]}"#,
    )
    .unwrap();
    std::fs::write(
        home.join(".rusty-agent/config.toml"),
        format!(
            "[marketplaces.project-marketplace]\nsource_type = \"local\"\nsource = {:?}\n\n[plugins.\"home-plugin@home-marketplace\"]\nenabled = false\n",
            project_marketplace.path().to_str().unwrap()
        ),
    )
    .unwrap();
    let mut client = Client::start_with(
        &home,
        ServerOptions {
            cwd: Some(&home),
            ..ServerOptions::default()
        },
    )
    .await;

    for (cwds, expected) in [
        (None, vec![("home-plugin@home-marketplace", true, true)]),
        (
            Some(json!([])),
            vec![("home-plugin@home-marketplace", true, true)],
        ),
        (
            Some(json!([home])),
            vec![
                ("home-plugin@home-marketplace", true, false),
                ("project-plugin@project-marketplace", false, false),
            ],
        ),
    ] {
        let mut params = json!({"marketplaceKinds": ["local"]});
        if let Some(cwds) = &cwds {
            params["cwds"] = cwds.clone();
        }
        let response = client.result("plugin/list", params).await;
        let mut plugins = plugin_states(&response);
        plugins.sort_unstable();
        let expected = expected
            .into_iter()
            .map(|(id, installed, enabled)| (id.to_owned(), installed, enabled))
            .collect::<Vec<_>>();
        assert_eq!(plugins, expected, "{cwds:?}: {response}");
        assert_eq!(response["marketplaceLoadErrors"], json!([]), "{cwds:?}");
    }
}

fn write_plugin_marketplace(
    repo_root: &Path,
    marketplace_name: &str,
    plugin_name: &str,
    path: &str,
) {
    std::fs::create_dir_all(repo_root.join(".git")).unwrap();
    std::fs::create_dir_all(repo_root.join(".agents/plugins")).unwrap();
    std::fs::write(
        repo_root.join(".agents/plugins/marketplace.json"),
        json!({
            "name": marketplace_name,
            "plugins": [{"name": plugin_name, "source": {"source": "local", "path": path}}],
        })
        .to_string(),
    )
    .unwrap();
}

fn skill_summary(name: &str, description: &str, path: &Path, enabled: bool) -> Value {
    json!({
        "name": name,
        "description": description,
        "shortDescription": null,
        "interface": null,
        "path": path.canonicalize().unwrap(),
        "enabled": enabled,
    })
}

#[rstest::rstest]
#[case::enabled_matching_skill(
    Some("skills/setup/SKILL.md"),
    "enabled = true",
    true,
    "",
    true,
    true
)]
#[case::disabled_plugin(
    Some("skills/setup/SKILL.md"),
    "enabled = false",
    true,
    "",
    false,
    false
)]
#[case::disabled_skill(
    Some("skills/setup/SKILL.md"),
    "enabled = true",
    false,
    "",
    true,
    false
)]
#[case::missing_declaration(None, "enabled = true", true, "", true, false)]
#[case::unmatched_declaration(
    Some("skills/missing/SKILL.md"),
    "enabled = true",
    true,
    "",
    true,
    false
)]
#[case::legacy_empty_entry(Some("skills/setup/SKILL.md"), "", true, "", true, true)]
#[case::default_disabled_empty_entry(
    Some("skills/setup/SKILL.md"),
    "",
    true,
    "[plugins._default]\nenabled = false",
    false,
    false
)]
#[case::explicitly_enabled_overrides_default(
    Some("skills/setup/SKILL.md"),
    "enabled = true",
    true,
    "[plugins._default]\nenabled = false",
    true,
    true
)]
#[tokio::test]
async fn plugin_read_selects_local_onboarding_skill(
    #[case] onboarding_path: Option<&str>,
    #[case] plugin_settings: &str,
    #[case] skill_enabled: bool,
    #[case] plugin_default: &str,
    #[case] expected_plugin_enabled: bool,
    #[case] expect_onboarding: bool,
) {
    let home = TempDir::new().unwrap();
    let repo_root = TempDir::new().unwrap();
    let plugin_root = repo_root.path().join("demo-plugin");
    write_plugin_marketplace(
        repo_root.path(),
        "codex-curated",
        "demo-plugin",
        "./demo-plugin",
    );
    std::fs::create_dir_all(plugin_root.join(".codex-plugin")).unwrap();
    let mut manifest = json!({"name": "demo-plugin"});
    if let Some(onboarding_path) = onboarding_path {
        manifest["extensions"] = json!({"com.openai": {"onboardingSkill": onboarding_path}});
    }
    std::fs::write(
        plugin_root.join(".codex-plugin/plugin.json"),
        manifest.to_string(),
    )
    .unwrap();
    for name in ["other", "setup"] {
        std::fs::create_dir_all(plugin_root.join("skills").join(name)).unwrap();
        std::fs::write(
            plugin_root.join("skills").join(name).join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Run {name}\n---\n"),
        )
        .unwrap();
    }
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[features]\nplugins = true\n\n{plugin_default}\n\n[plugins.\"demo-plugin@codex-curated\"]\n{plugin_settings}\n\n[[skills.config]]\nname = \"demo-plugin:setup\"\nenabled = {skill_enabled}\n"
        ),
    )
    .unwrap();
    write_installed_plugin(home.path(), "codex-curated", "demo-plugin");
    let mut client = Client::start(home.path()).await;

    let response = client
        .result(
            "plugin/read",
            json!({
                "marketplacePath": repo_root.path().join(".agents/plugins/marketplace.json"),
                "pluginName": "demo-plugin",
            }),
        )
        .await;

    let plugin = &response["plugin"];
    let setup_skill = skill_summary(
        "demo-plugin:setup",
        "Run setup",
        &plugin_root.join("skills/setup/SKILL.md"),
        skill_enabled,
    );
    assert_eq!(
        plugin["summary"]["enabled"], expected_plugin_enabled,
        "{response}"
    );
    assert!(
        plugin["skills"].as_array().unwrap().contains(&setup_skill),
        "{response}"
    );
    assert_eq!(
        plugin["onboardingSkill"],
        if expect_onboarding {
            setup_skill
        } else {
            Value::Null
        },
        "{response}"
    );
}

/// As with installs, `marketplacePath` is the only read source.
#[tokio::test]
async fn plugin_read_rejects_missing_read_source() {
    let home = TempDir::new().unwrap();
    let mut client = Client::start(home.path()).await;
    let error = client
        .error("plugin/read", json!({"pluginName": "sample-plugin"}))
        .await;
    assert_eq!(error["code"], -32600, "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("plugin/read requires marketplacePath"),
        "{error}"
    );
}

#[tokio::test]
async fn plugin_read_agent_plugin_excludes_nested_skills() {
    let home = TempDir::new().unwrap();
    let repo_root = TempDir::new().unwrap();
    let plugin_root = repo_root.path().join("plugins/demo-plugin");
    write_plugins_enabled_config(home.path());
    write_plugin_marketplace(
        repo_root.path(),
        "codex-curated",
        "demo-plugin",
        "./plugins/demo-plugin",
    );
    std::fs::create_dir_all(plugin_root.join("skills/direct")).unwrap();
    std::fs::create_dir_all(plugin_root.join("skills/group/nested")).unwrap();
    std::fs::write(
        plugin_root.join("plugin.json"),
        r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"demo-plugin"}"#,
    )
    .unwrap();
    let direct_skill_path = plugin_root.join("skills/direct/SKILL.md");
    std::fs::write(
        &direct_skill_path,
        "---\nname: direct\ndescription: Direct skill\n---\n",
    )
    .unwrap();
    std::fs::write(
        plugin_root.join("skills/group/nested/SKILL.md"),
        "---\nname: nested\ndescription: Nested skill\n---\n",
    )
    .unwrap();
    let mut client = Client::start(home.path()).await;

    let response = client
        .result(
            "plugin/read",
            json!({
                "marketplacePath": repo_root.path().join(".agents/plugins/marketplace.json"),
                "pluginName": "demo-plugin",
            }),
        )
        .await;

    assert_eq!(
        response["plugin"]["skills"],
        json!([skill_summary(
            "demo-plugin:direct",
            "Direct skill",
            &direct_skill_path,
            true
        )]),
        "{response}"
    );
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MarketplaceRefreshScenario {
    Distinct,
    Duplicate,
    DuplicateConfiguredInLaterCwd,
}

async fn wait_for_path_exists(path: &Path) {
    tokio::time::timeout(wire_client::DEFAULT_TIMEOUT, async {
        while !path.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[rstest::rstest]
#[case::forced(true, true, MarketplaceRefreshScenario::Distinct)]
#[case::background(false, true, MarketplaceRefreshScenario::Distinct)]
#[case::forced_with_project_enabled_plugins(true, false, MarketplaceRefreshScenario::Distinct)]
#[case::background_with_project_enabled_plugins(false, false, MarketplaceRefreshScenario::Distinct)]
#[case::forced_preserves_source_precedence(true, true, MarketplaceRefreshScenario::Duplicate)]
#[case::background_preserves_source_precedence(false, true, MarketplaceRefreshScenario::Duplicate)]
#[case::forced_merges_later_repository_configuration(
    true,
    true,
    MarketplaceRefreshScenario::DuplicateConfiguredInLaterCwd
)]
#[case::background_merges_later_repository_configuration(
    false,
    true,
    MarketplaceRefreshScenario::DuplicateConfiguredInLaterCwd
)]
#[tokio::test]
async fn plugin_list_refreshes_plugins_from_each_cwd(
    #[case] force_refetch: bool,
    #[case] home_plugins_enabled: bool,
    #[case] scenario: MarketplaceRefreshScenario,
) {
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    let workspace_path = workspace.path().canonicalize().unwrap();
    let repos = [workspace_path.join("z_repo"), workspace_path.join("a_repo")];
    let mut home_config = format!("[features]\nplugins = {home_plugins_enabled}\n");
    let names = if scenario == MarketplaceRefreshScenario::Distinct {
        ["first", "second"]
    } else {
        ["first", "first"]
    };
    let versions = ["1.1.0", "2.0.0"];
    for ((repo, name), version) in repos.iter().zip(names).zip(versions) {
        for directory in [
            ".git",
            ".rusty-agent",
            ".agents/plugins",
            "sample/.codex-plugin",
        ] {
            std::fs::create_dir_all(repo.join(directory)).unwrap();
        }
        std::fs::write(
            repo.join("sample/.codex-plugin/plugin.json"),
            json!({"name": "sample", "version": version}).to_string(),
        )
        .unwrap();
        std::fs::write(
            repo.join(".agents/plugins/marketplace.json"),
            json!({"name": name, "plugins": [{
                "name": "sample", "source": {"source": "local", "path": "./sample"}
            }]})
            .to_string(),
        )
        .unwrap();
        let plugin_config = if scenario == MarketplaceRefreshScenario::DuplicateConfiguredInLaterCwd
            && repo == &repos[0]
        {
            String::new()
        } else {
            format!("[plugins.\"sample@{name}\"]\nenabled = true\n")
        };
        std::fs::write(
            repo.join(".rusty-agent/config.toml"),
            format!("[features]\nplugins = true\n{plugin_config}"),
        )
        .unwrap();
        home_config.push_str(&format!(
            "\n[projects.{:?}]\ntrust_level = \"trusted\"\n",
            repo.to_str().unwrap()
        ));
        let cached = home
            .path()
            .join("plugins/cache")
            .join(name)
            .join("sample/1.0.0/.codex-plugin");
        std::fs::create_dir_all(&cached).unwrap();
        std::fs::write(cached.join("plugin.json"), r#"{"name":"sample"}"#).unwrap();
    }
    std::fs::write(home.path().join("config.toml"), home_config).unwrap();
    let mut client = Client::start(home.path()).await;

    let response = client
        .result(
            "plugin/list",
            json!({"cwds": repos, "marketplaceKinds": ["local"], "forceRefetch": force_refetch}),
        )
        .await;
    assert_eq!(response["marketplaceLoadErrors"], json!([]), "{response}");
    let expected_sources = names
        .into_iter()
        .zip(versions)
        .take(if scenario == MarketplaceRefreshScenario::Distinct {
            2
        } else {
            1
        })
        .collect::<Vec<_>>();
    for (name, version) in &expected_sources {
        let manifest = home.path().join(format!(
            "plugins/cache/{name}/sample/{version}/.codex-plugin/plugin.json"
        ));
        if !force_refetch {
            wait_for_path_exists(&manifest).await;
        }
        let value: Value = serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
        assert_eq!(value["version"], *version);
    }

    let response = client
        .result("plugin/installed", json!({"cwds": repos}))
        .await;
    let mut plugins = response["marketplaces"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|marketplace| ["first", "second"].contains(&marketplace["name"].as_str().unwrap()))
        .flat_map(|marketplace| marketplace["plugins"].as_array().unwrap())
        .map(|plugin| {
            (
                plugin["id"].as_str().unwrap().to_owned(),
                plugin["enabled"].as_bool().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    plugins.sort_unstable();
    let expected_plugins = expected_sources
        .iter()
        .map(|(name, _)| (format!("sample@{name}"), true))
        .collect::<Vec<_>>();
    assert_eq!(plugins, expected_plugins, "{response}");
}

/// Without ported account sign-in there is never a ChatGPT session, so the API catalog is the
/// curated catalog whatever the provider.
#[tokio::test]
async fn plugin_list_includes_api_curated_marketplace_for_bedrock_without_codex_auth() {
    let home = TempDir::new().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        "model_provider = \"amazon-bedrock\"\n\n[model_providers.amazon-bedrock.aws]\nregion = \"us-east-2\"\nprofile = \"default\"\n\n[features]\nplugins = true\n",
    )
    .unwrap();
    write_openai_curated_marketplace(home.path(), &["chatgpt-plugin"]);
    write_openai_api_curated_marketplace(home.path(), &["api-plugin"]);
    let mut client = Client::start(home.path()).await;

    let response = client.result("plugin/list", json!({})).await;

    assert!(!home.path().join("auth.json").exists());
    let marketplaces = response["marketplaces"].as_array().unwrap();
    let api_curated = marketplaces
        .iter()
        .find(|marketplace| marketplace["name"] == "openai-api-curated")
        .unwrap_or_else(|| panic!("expected API curated marketplace: {response}"));
    assert_eq!(
        api_curated["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .map(|plugin| plugin["id"].clone())
            .collect::<Vec<_>>(),
        vec![json!("api-plugin@openai-api-curated")]
    );
    assert!(
        marketplaces
            .iter()
            .all(|marketplace| marketplace["name"] != "openai-curated"),
        "{response}"
    );
    assert_eq!(response["marketplaceLoadErrors"], json!([]));
}
