// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! `marketplace/remove` and `marketplace/upgrade` over the wire, ported from the source's
//! `marketplace_remove.rs` and `marketplace_upgrade.rs` suites.
//!
//! Git sources are local `file://` repositories here, where the source rewrites an alias URL
//! through `GIT_CONFIG_*` variables of the server process.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/wire_client.rs"]
mod wire_client;

use ra_coding::plugins::installed_marketplaces::marketplace_install_root;
use serde_json::json;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;
use wire_client::{Client, ServerOptions};

fn run_git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_marketplace_repo(repo: &Path, marketplace_name: &str, marker: &str) {
    let manifest_dir = repo.join(".agents/plugins");
    std::fs::create_dir_all(&manifest_dir).unwrap();
    std::fs::write(
        manifest_dir.join("marketplace.json"),
        format!(r#"{{"name":"{marketplace_name}","plugins":[]}}"#),
    )
    .unwrap();
    std::fs::write(repo.join("marker.txt"), marker).unwrap();
    run_git(repo, &["init"]);
    run_git(repo, &["config", "user.email", "codex-test@example.com"]);
    run_git(repo, &["config", "user.name", "Codex Test"]);
    run_git(repo, &["add", "."]);
    run_git(repo, &["commit", "-m", "initial"]);
}

fn commit_marker(repo: &Path, marker: &str) {
    std::fs::write(repo.join("marker.txt"), marker).unwrap();
    run_git(repo, &["add", "."]);
    run_git(repo, &["commit", "-m", "update"]);
}

fn git_url(repo: &Path) -> String {
    url::Url::from_directory_path(repo).unwrap().to_string()
}

/// The global RPC removes only user configuration; the server's own project layer keeps its
/// declaration of the same marketplace.
#[tokio::test]
async fn marketplace_remove_ignores_startup_project_config() {
    let home = TempDir::new().unwrap();
    let home_path = home.path().canonicalize().unwrap();
    std::fs::create_dir_all(home_path.join(".git")).unwrap();
    std::fs::create_dir_all(home_path.join(".rusty-agent")).unwrap();
    let project_config_path = home_path.join(".rusty-agent/config.toml");
    let project_config = "[marketplaces.debug]\nsource_type = \"git\"\nsource = \"https://github.com/owner/repo.git\"\n";
    std::fs::write(&project_config_path, project_config).unwrap();
    std::fs::write(
        home_path.join("config.toml"),
        format!(
            "[marketplaces.debug]\nsource_type = \"git\"\nsource = \"https://github.com/owner/repo.git\"\n\n[projects.{:?}]\ntrust_level = \"trusted\"\n",
            home_path.to_str().unwrap()
        ),
    )
    .unwrap();
    let installed_root = marketplace_install_root(&home_path).join("debug");
    std::fs::create_dir_all(installed_root.join(".agents/plugins")).unwrap();
    let snapshot_path = installed_root.join(".agents/plugins/marketplace.json");
    std::fs::write(&snapshot_path, r#"{"name":"debug","plugins":[]}"#).unwrap();

    let mut client = Client::start_with(
        &home_path,
        ServerOptions {
            cwd: Some(&home_path),
            ..ServerOptions::default()
        },
    )
    .await;
    let response = client
        .result("marketplace/remove", json!({"marketplaceName": "debug"}))
        .await;

    assert_eq!(response["marketplaceName"], "debug");
    assert!(!response["installedRoot"].is_null(), "{response}");
    assert_eq!(
        std::fs::read_to_string(project_config_path).unwrap(),
        project_config
    );
    assert!(!snapshot_path.exists());
}

#[tokio::test]
async fn marketplace_upgrade_named_marketplace_only() {
    let home = TempDir::new().unwrap();
    let debug_source = TempDir::new().unwrap();
    let tools_source = TempDir::new().unwrap();
    init_marketplace_repo(debug_source.path(), "debug", "debug old");
    init_marketplace_repo(tools_source.path(), "tools", "tools old");
    commit_marker(debug_source.path(), "debug new");
    commit_marker(tools_source.path(), "tools new");
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[marketplaces.debug]\nsource_type = \"git\"\nsource = {:?}\n\n[marketplaces.tools]\nsource_type = \"git\"\nsource = {:?}\n",
            git_url(debug_source.path()),
            git_url(tools_source.path()),
        ),
    )
    .unwrap();

    let mut client = Client::start(home.path()).await;
    let response = client
        .result("marketplace/upgrade", json!({"marketplaceName": "tools"}))
        .await;

    let tools_root = marketplace_install_root(home.path()).join("tools");
    assert_eq!(
        response,
        json!({
            "selectedMarketplaces": ["tools"],
            "upgradedRoots": [tools_root],
            "errors": [],
        })
    );
    assert_eq!(
        std::fs::read_to_string(tools_root.join("marker.txt")).unwrap(),
        "tools new"
    );
    assert!(!marketplace_install_root(home.path()).join("debug").exists());
}

#[tokio::test]
async fn marketplace_upgrade_rejects_unknown_or_non_git_marketplace() {
    let home = TempDir::new().unwrap();
    let local_source = TempDir::new().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[marketplaces.local-only]\nsource_type = \"local\"\nsource = {:?}\n",
            local_source.path().to_str().unwrap()
        ),
    )
    .unwrap();

    let mut client = Client::start(home.path()).await;
    for marketplace_name in ["missing", "local-only"] {
        let error = client
            .error(
                "marketplace/upgrade",
                json!({"marketplaceName": marketplace_name}),
            )
            .await;
        assert_eq!(error["code"], -32600, "{error}");
        assert_eq!(
            error["message"],
            format!("marketplace `{marketplace_name}` is not configured as a Git marketplace"),
        );
    }
}
