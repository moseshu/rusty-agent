// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! `skills/list` and `skills/extraRoots/set` over the wire, ported from the source's
//! `app-server/tests/suite/v2/skills_list.rs`.
//!
//! The project configuration folder is `.rusty-agent` here where the source uses `.codex`, and a
//! disabled default environment is selected through `environments.toml` rather than the
//! process-wide `CODEX_EXEC_SERVER_URL`, which a test cannot set safely.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/wire_client.rs"]
mod wire_client;

use ra_coding::plugins::{PluginId, store::PluginStore};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use wire_client::{Client, ServerOptions, absolute};

fn write_skill(home: &Path, name: &str) {
    let skill_dir = home.join("skills").join(name);
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {name} description\n---\n\n# Body\n"),
    )
    .unwrap();
}

fn write_skill_file(dir: &Path, name: &str, description: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n\n# Body\n"),
    )
    .unwrap();
}

fn write_cached_local_plugin_with_skill(home: &Path, marketplace_name: &str) {
    let plugin_root = home.join(format!(
        "plugins/cache/{marketplace_name}/google-calendar/local"
    ));
    std::fs::create_dir_all(plugin_root.join(".codex-plugin")).unwrap();
    std::fs::write(
        plugin_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"google-calendar"}"#,
    )
    .unwrap();
    write_skill_file(
        &plugin_root.join("skills/meeting-prep"),
        "meeting-prep",
        "Prepare for meetings",
    );
}

fn trust_project(home: &Path, cwd: &Path) -> String {
    let _ = home;
    format!(
        "[projects.{:?}]\ntrust_level = \"trusted\"\n",
        cwd.to_str().unwrap()
    )
}

fn project_config(cwd: &Path, contents: &str) {
    std::fs::create_dir_all(cwd.join(".git")).unwrap();
    std::fs::create_dir_all(cwd.join(".rusty-agent")).unwrap();
    std::fs::write(cwd.join(".rusty-agent/config.toml"), contents).unwrap();
}

async fn list(client: &mut Client, cwds: &[&Path], force_reload: bool) -> Vec<Value> {
    let result = client
        .result(
            "skills/list",
            json!({"cwds": cwds, "forceReload": force_reload}),
        )
        .await;
    result["data"].as_array().unwrap().clone()
}

fn names(entry: &Value) -> Vec<String> {
    entry["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|skill| skill["name"].as_str().unwrap().to_owned())
        .collect()
}

fn system_skill_paths(entry: &Value) -> Vec<String> {
    entry["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|skill| skill["scope"] == "system")
        .map(|skill| skill["path"].as_str().unwrap().to_owned())
        .collect()
}

fn no_errors(entry: &Value) {
    assert_eq!(entry["errors"], json!([]), "{entry}");
}

/// A server with bundled skills disabled neither lists nor removes the system skill cache that
/// another server with them enabled installed and keeps using.
#[tokio::test]
async fn skills_list_disabled_bundled_skills_preserves_shared_system_skill_cache() {
    let home = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    let mut enabled = Client::start_with(
        home.path(),
        ServerOptions {
            bundled_skills: true,
            ..ServerOptions::default()
        },
    )
    .await;
    let data = list(&mut enabled, &[cwd.path()], true).await;
    assert_eq!(data.len(), 1);
    no_errors(&data[0]);
    let system_paths = system_skill_paths(&data[0]);
    assert!(
        !system_paths.is_empty(),
        "expected the enabled server to materialize bundled system skills"
    );

    std::fs::write(
        home.path().join("config.toml"),
        "[skills.bundled]\nenabled = false\n",
    )
    .unwrap();
    let mut disabled = Client::start(home.path()).await;
    let data = list(&mut disabled, &[cwd.path()], true).await;
    assert_eq!(data.len(), 1);
    no_errors(&data[0]);
    assert!(system_skill_paths(&data[0]).is_empty(), "{}", data[0]);
    assert!(
        system_paths.iter().all(|path| Path::new(path).is_file()),
        "a disabled server must not remove the cache shared by other processes"
    );

    std::fs::remove_file(home.path().join("config.toml")).unwrap();
    let data = list(&mut enabled, &[cwd.path()], true).await;
    no_errors(&data[0]);
    assert_eq!(system_skill_paths(&data[0]), system_paths);
}

#[tokio::test]
async fn skills_list_uses_each_cwds_bundled_skills_configuration() {
    let home = TempDir::new().unwrap();
    let disabled_cwd = TempDir::new().unwrap();
    let enabled_cwd = TempDir::new().unwrap();
    let mut config = String::new();
    for (cwd, enabled) in [(disabled_cwd.path(), false), (enabled_cwd.path(), true)] {
        project_config(cwd, &format!("[skills.bundled]\nenabled = {enabled}\n"));
        config.push_str(&trust_project(home.path(), cwd));
    }
    std::fs::write(home.path().join("config.toml"), config).unwrap();

    let mut client = Client::start_with(
        home.path(),
        ServerOptions {
            bundled_skills: true,
            ..ServerOptions::default()
        },
    )
    .await;
    let data = list(
        &mut client,
        &[disabled_cwd.path(), enabled_cwd.path()],
        true,
    )
    .await;

    assert_eq!(data.len(), 2);
    for (entry, (cwd, enabled)) in data
        .iter()
        .zip([(disabled_cwd.path(), false), (enabled_cwd.path(), true)])
    {
        assert_eq!(entry["cwd"], json!(cwd));
        no_errors(entry);
        assert_eq!(!system_skill_paths(entry).is_empty(), enabled, "{entry}");
    }
}

#[tokio::test]
async fn skills_list_runtime_enable_refreshes_shared_system_skill_cache() {
    let home = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    let stale_skill_path = home
        .path()
        .join("skills/.system/stale-system-skill/SKILL.md");
    write_skill_file(
        stale_skill_path.parent().unwrap(),
        "stale-system-skill",
        "stale system skill",
    );
    std::fs::write(
        home.path().join("config.toml"),
        "[skills.bundled]\nenabled = false\n",
    )
    .unwrap();

    let mut client = Client::start(home.path()).await;
    let data = list(&mut client, &[cwd.path()], true).await;
    no_errors(&data[0]);
    assert!(system_skill_paths(&data[0]).is_empty());
    assert!(stale_skill_path.is_file());

    client
        .result(
            "config/batchWrite",
            json!({
                "edits": [{"keyPath":"skills.bundled.enabled","value":true,"mergeStrategy":"replace"}],
                "reloadUserConfig": true,
            }),
        )
        .await;

    let data = list(&mut client, &[cwd.path()], true).await;
    no_errors(&data[0]);
    assert!(!system_skill_paths(&data[0]).is_empty(), "{}", data[0]);
    assert!(!names(&data[0]).contains(&"stale-system-skill".to_owned()));
    assert!(!stale_skill_path.exists());
}

/// Without a default execution environment only host roots are listed.
#[tokio::test]
async fn skills_list_skips_cwd_roots_when_environment_disabled() {
    let home = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    write_skill(home.path(), "home-skill");
    write_skill_file(
        &cwd.path().join(".rusty-agent/skills/repo-skill"),
        "repo-skill",
        "from repo root",
    );
    std::fs::write(
        home.path().join("environments.toml"),
        "default = \"none\"\n",
    )
    .unwrap();

    let mut client = Client::start(home.path()).await;
    let data = list(&mut client, &[cwd.path()], true).await;

    assert_eq!(data.len(), 1);
    assert_eq!(data[0]["cwd"], json!(cwd.path()));
    no_errors(&data[0]);
    let names = names(&data[0]);
    assert!(names.contains(&"home-skill".to_owned()), "{names:?}");
    assert!(!names.contains(&"repo-skill".to_owned()), "{names:?}");
}

/// The same project skill is listed when the default environment is available.
#[tokio::test]
async fn skills_list_reads_cwd_roots_through_the_default_environment() {
    let home = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    write_skill_file(
        &cwd.path().join(".rusty-agent/skills/repo-skill"),
        "repo-skill",
        "from repo root",
    );
    std::fs::create_dir_all(cwd.path().join(".git")).unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        trust_project(home.path(), cwd.path()),
    )
    .unwrap();

    let mut client = Client::start(home.path()).await;
    let data = list(&mut client, &[cwd.path()], true).await;

    no_errors(&data[0]);
    assert!(
        names(&data[0]).contains(&"repo-skill".to_owned()),
        "{}",
        data[0]
    );
}

/// A relative cwd resolves against the server's working directory and is echoed as sent.
#[tokio::test]
async fn skills_list_accepts_relative_cwds() {
    let home = TempDir::new().unwrap();
    let relative_cwd = PathBuf::from("relative-cwd");

    let mut client = Client::start(home.path()).await;
    let data = list(&mut client, &[relative_cwd.as_path()], true).await;

    assert_eq!(data.len(), 1);
    assert_eq!(data[0]["cwd"], json!(relative_cwd));
    no_errors(&data[0]);
}

#[rstest::rstest]
#[case::plugins_disabled_by_default(false)]
#[case::plugins_enabled_by_default(true)]
#[tokio::test]
async fn skills_list_preserves_requested_cwd_order(#[case] home_plugins_enabled: bool) {
    let home = TempDir::new().unwrap();
    let cwds = [
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    ];
    write_skill(home.path(), "shared-skill");
    write_cached_local_plugin_with_skill(home.path(), "debug");
    let mut config = format!(
        "[features]\nplugins = {home_plugins_enabled}\n\n\
         [plugins.\"google-calendar@debug\"]\nenabled = false\n"
    );
    for ((cwd, plugins_enabled, plugin_enabled), name) in [
        (cwds[0].path(), true, true),
        (cwds[1].path(), false, true),
        (cwds[2].path(), true, false),
    ]
    .into_iter()
    .zip([
        "first-project-skill",
        "second-project-skill",
        "third-project-skill",
    ]) {
        project_config(
            cwd,
            &format!(
                "[features]\nplugins = {plugins_enabled}\n\
                 [plugins.\"google-calendar@debug\"]\nenabled = {plugin_enabled}\n"
            ),
        );
        config.push_str(&trust_project(home.path(), cwd));
        write_skill_file(&cwd.join(".agents/skills").join(name), name, name);
    }
    std::fs::write(home.path().join("config.toml"), config).unwrap();

    let mut client = Client::start(home.path()).await;
    let paths = cwds.iter().map(TempDir::path).collect::<Vec<_>>();
    for force_reload in [false, false, true] {
        let data = list(&mut client, &paths, force_reload).await;
        assert_eq!(
            data.iter()
                .map(|entry| entry["cwd"].clone())
                .collect::<Vec<_>>(),
            paths.iter().map(|path| json!(path)).collect::<Vec<_>>(),
        );
        for (entry, (project_skill, plugin_enabled)) in data.iter().zip([
            ("first-project-skill", true),
            ("second-project-skill", false),
            ("third-project-skill", false),
        ]) {
            no_errors(entry);
            let names = names(entry);
            assert!(names.contains(&"shared-skill".to_owned()), "{names:?}");
            let mut expected = vec![project_skill.to_owned()];
            if plugin_enabled {
                expected.push("google-calendar:meeting-prep".to_owned());
            }
            assert_eq!(
                names
                    .into_iter()
                    .filter(|name| name.ends_with("-project-skill")
                        || name.starts_with("google-calendar:"))
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }
}

/// Another process installing a different plugin version is seen without `forceReload`.
#[tokio::test]
async fn skills_list_refreshes_externally_updated_plugin_versions() {
    let home = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    std::fs::create_dir_all(cwd.path().join(".git")).unwrap();
    let source = TempDir::new().unwrap();
    std::fs::create_dir_all(source.path().join(".codex-plugin")).unwrap();
    std::fs::create_dir_all(source.path().join("skills")).unwrap();
    std::fs::write(
        source.path().join(".codex-plugin/plugin.json"),
        r#"{"name":"sample"}"#,
    )
    .unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        "[features]\nplugins = true\n\n[plugins.\"sample@test\"]\nenabled = true\n",
    )
    .unwrap();
    let plugin_id = PluginId::parse("sample@test").unwrap();
    let store = PluginStore::new(home.path().to_path_buf());
    let mut client = Client::start(home.path()).await;

    // Mutate the shared store from outside the server, without its cache invalidation.
    for version in ["1.0.0", "2.0.0", "0.9.0"] {
        let body = format!("---\nname: search\ndescription: version {version}\n---\n");
        std::fs::write(source.path().join("skills/SKILL.md"), &body).unwrap();
        let installed = store
            .install_with_version(
                absolute(source.path()),
                plugin_id.clone(),
                version.to_owned(),
            )
            .unwrap();
        let expected_path =
            std::fs::canonicalize(installed.installed_path.join("skills/SKILL.md")).unwrap();
        // Exercise both invalidation and the following warm read for the same cwd.
        for _ in 0..2 {
            let data = list(&mut client, &[cwd.path()], false).await;
            let skills = data[0]["skills"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|skill| skill["name"] == "sample:search")
                .map(|skill| {
                    let path = skill["path"].as_str().unwrap().to_owned();
                    (
                        PathBuf::from(&path),
                        skill["description"].as_str().unwrap().to_owned(),
                        std::fs::read_to_string(&path).unwrap(),
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(
                skills,
                vec![(
                    expected_path.clone(),
                    format!("version {version}"),
                    body.clone()
                )]
            );
        }
    }
}

/// `forceReload` rereads plugin manifests, so a plugin whose skill path changed lists its new
/// skills, and later unforced reads for other cwds see them too.
#[tokio::test]
async fn skills_list_force_reload_refreshes_cached_plugin_roots() {
    let home = TempDir::new().unwrap();
    let first_cwd = TempDir::new().unwrap();
    let second_cwd = TempDir::new().unwrap();
    write_cached_local_plugin_with_skill(home.path(), "debug");
    std::fs::write(
        home.path().join("config.toml"),
        "[features]\nplugins = true\n\n[plugins.\"google-calendar@debug\"]\nenabled = true\n",
    )
    .unwrap();
    for cwd in [first_cwd.path(), second_cwd.path()] {
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
    }

    let mut client = Client::start(home.path()).await;
    for (cwd, force_reload, expected_skill) in [
        (first_cwd.path(), false, "google-calendar:meeting-prep"),
        (first_cwd.path(), true, "google-calendar:refreshed-skill"),
        (second_cwd.path(), false, "google-calendar:refreshed-skill"),
    ] {
        if force_reload {
            let plugin_root = home
                .path()
                .join("plugins/cache/debug/google-calendar/local");
            std::fs::write(
                plugin_root.join(".codex-plugin/plugin.json"),
                r#"{"name":"google-calendar","skills":"./replacement-skills"}"#,
            )
            .unwrap();
            write_skill_file(
                &plugin_root.join("replacement-skills/refreshed-skill"),
                "refreshed-skill",
                "refreshed skill",
            );
        }
        let data = list(&mut client, &[cwd], force_reload).await;
        assert_eq!(
            names(&data[0])
                .into_iter()
                .filter(|name| name.starts_with("google-calendar:"))
                .collect::<Vec<_>>(),
            vec![expected_skill]
        );
    }
}

/// Writes of session defaults reload the user configuration but keep the skill cache; only
/// `forceReload` rescans.
#[tokio::test]
async fn skills_list_uses_cached_result_after_session_default_writes_until_force_reload() {
    let home = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    std::fs::create_dir_all(cwd.path().join(".git")).unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        trust_project(home.path(), cwd.path()),
    )
    .unwrap();
    let mut client = Client::start(home.path()).await;

    // Seed the cwd cache before the cwd-local skill exists.
    let data = list(&mut client, &[cwd.path()], false).await;
    assert!(!names(&data[0]).contains(&"late-extra-skill".to_owned()));

    write_skill_file(
        &cwd.path().join(".rusty-agent/skills/late-extra-skill"),
        "late-extra-skill",
        "late skill",
    );
    for edits in [
        json!([{"keyPath":"plan_mode_reasoning_effort","value":"high","mergeStrategy":"replace"}]),
        json!([{"keyPath":"service_tier","value":"fast","mergeStrategy":"replace"}]),
        json!([{"keyPath":"personality","value":"friendly","mergeStrategy":"replace"}]),
        json!([
            {"keyPath":"model","value":"gpt-5.4","mergeStrategy":"replace"},
            {"keyPath":"model_reasoning_effort","value":"high","mergeStrategy":"replace"},
        ]),
    ] {
        client
            .result(
                "config/batchWrite",
                json!({"edits": edits, "reloadUserConfig": true}),
            )
            .await;
    }

    let data = list(&mut client, &[cwd.path()], false).await;
    assert!(
        !names(&data[0]).contains(&"late-extra-skill".to_owned()),
        "{}",
        data[0]
    );
    let data = list(&mut client, &[cwd.path()], true).await;
    assert!(
        names(&data[0]).contains(&"late-extra-skill".to_owned()),
        "{}",
        data[0]
    );
}

/// Runtime extra roots apply to the whole process until replaced, and are not persisted.
#[tokio::test]
async fn skills_extra_roots_set_updates_process_runtime_roots() {
    let home = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    let extra_root = TempDir::new().unwrap();
    let extra_skills_root = extra_root.path().join("skills");
    write_skill_file(
        &extra_skills_root.join("runtime-skill"),
        "runtime-skill",
        "runtime skill",
    );

    let mut client = Client::start(home.path()).await;
    let runtime_skill = || "runtime-skill".to_owned();
    for (roots, listed) in [
        (vec![extra_skills_root.clone()], true),
        (vec![extra_root.path().join("missing-skills")], false),
        (Vec::new(), false),
    ] {
        client
            .result("skills/extraRoots/set", json!({"extraRoots": roots}))
            .await;
        client.notification("skills/changed").await;
        let data = list(&mut client, &[cwd.path()], false).await;
        no_errors(&data[0]);
        assert_eq!(
            names(&data[0]).contains(&runtime_skill()),
            listed,
            "{}",
            data[0]
        );
    }

    client
        .result(
            "skills/extraRoots/set",
            json!({"extraRoots": [extra_skills_root]}),
        )
        .await;
    drop(client);
    let mut client = Client::start(home.path()).await;
    let data = list(&mut client, &[cwd.path()], false).await;
    no_errors(&data[0]);
    assert!(!names(&data[0]).contains(&runtime_skill()));
}
