// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! `config/read`, `config/value/write` and `config/batchWrite` projections over the wire, ported
//! from the source's `app-server/tests/suite/v2/config_rpc.rs`.
//!
//! The project configuration folder is `.rusty-agent` here where the source uses `.codex`, and
//! the legacy managed configuration file is selected through the loader overrides rather than
//! the source's `CODEX_APP_SERVER_MANAGED_CONFIG_PATH` environment variable.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/wire_client.rs"]
mod wire_client;

use ra_config::LoaderOverrides;
use serde_json::{Value, json};
use std::path::Path;
use tempfile::TempDir;
use wire_client::{Client, ServerOptions};

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn user_origin(home: &Path) -> Value {
    json!({"type": "user", "file": home.join("config.toml"), "profile": null})
}

async fn read(client: &mut Client, params: Value) -> Value {
    client.result("config/read", params).await
}

fn origin(read: &Value, key: &str) -> Value {
    read["origins"][key]["name"].clone()
}

#[tokio::test]
async fn config_read_disables_guardian_v2_when_managed_config_requires_guardian_v1() {
    let home = TempDir::new().unwrap();
    write(
        &home.path().join("config.toml"),
        "[features]\nguardianv2 = true\n",
    );
    write(
        &home.path().join("requirements.toml"),
        "allowed_approvals_reviewers = [\"auto_review\"]\n",
    );
    let mut client = Client::start(home.path()).await;
    let response = read(&mut client, json!({"includeLayers": false})).await;
    assert_eq!(
        response["config"]["features"]["guardianv2"],
        json!(false),
        "{response}"
    );
}

#[tokio::test]
async fn config_read_includes_tools() {
    let home = TempDir::new().unwrap();
    write(
        &home.path().join("config.toml"),
        "model = \"gpt-user\"\n\n[tools.web_search]\ncontext_size = \"low\"\nallowed_domains = [\"example.com\"]\n",
    );
    let mut client = Client::start(home.path()).await;
    let response = read(&mut client, json!({"includeLayers": true})).await;
    assert_eq!(
        response["config"]["tools"],
        json!({"web_search": {"context_size": "low", "allowed_domains": ["example.com"], "location": null}})
    );
    for key in [
        "tools.web_search.context_size",
        "tools.web_search.allowed_domains.0",
    ] {
        assert_eq!(origin(&response, key), user_origin(home.path()), "{key}");
    }
    assert_eq!(response["layers"][0]["name"], user_origin(home.path()));
}

#[tokio::test]
async fn config_read_includes_nested_web_search_tool_config() {
    let home = TempDir::new().unwrap();
    write(
        &home.path().join("config.toml"),
        r#"
web_search = "live"

[tools.web_search]
context_size = "high"
allowed_domains = ["example.com"]
location = { country = "US", city = "New York", timezone = "America/New_York" }
"#,
    );
    let mut client = Client::start(home.path()).await;
    let response = read(&mut client, json!({"includeLayers": false})).await;
    assert_eq!(
        response["config"]["tools"]["web_search"],
        json!({
            "context_size": "high",
            "allowed_domains": ["example.com"],
            "location": {
                "country": "US",
                "region": null,
                "city": "New York",
                "timezone": "America/New_York",
            },
        })
    );
}

#[tokio::test]
async fn config_read_ignores_bool_web_search_tool_config() {
    let home = TempDir::new().unwrap();
    write(
        &home.path().join("config.toml"),
        "[tools]\nweb_search = true\n",
    );
    let mut client = Client::start(home.path()).await;
    let response = read(&mut client, json!({"includeLayers": false})).await;
    assert!(
        response["config"]["tools"].is_object(),
        "tools present: {response}"
    );
    assert_eq!(response["config"]["tools"]["web_search"], Value::Null);
}

#[tokio::test]
async fn config_read_includes_browser_and_computer_use_config() {
    let home = TempDir::new().unwrap();
    write(
        &home.path().join("config.toml"),
        r#"
[browser_use]
allow_history_access = true

[browser_use.default_origin_policy]
access = "deny"
downloads = "allow"

[browser_use.origins."https://example.com"]
downloads = "deny"
uploads = "allow"

[computer_use]
default_app_access = "deny"

[computer_use.macos.bundle_ids]
"com.apple.Safari" = "allow"

[computer_use.windows.aumids]
"Microsoft.Paint_8wekyb3d8bbwe!App" = "deny"

[[computer_use.windows.exes]]
publisher_name = "CN=Google LLC"
product_name = "Google Chrome"
binary_name = "chrome.exe"
access = "allow"
"#,
    );
    write(
        &home.path().join("requirements.toml"),
        r#"
allow_browser_and_computer_use = false

[browser_use]
allow_history_access = false
allow_global_persistent_approval = false

[browser_use.default_origin_policy]
access = "allow"

[computer_use]
default_app_access = "allow"
"#,
    );
    let workspace = TempDir::new().unwrap();
    let project_config_dir = workspace.path().join(".rusty-agent");
    write(
        &project_config_dir.join("config.toml"),
        r#"
[browser_use.default_origin_policy]
uploads = "deny"
full_cdp_access = "allow"

[browser_use.origins."https://example.com"]
access = "allow"
full_cdp_access = "deny"

[computer_use.macos.bundle_ids]
"com.apple.TextEdit" = "allow"
"com.apple.Safari" = "deny"

[computer_use.windows.aumids]
"Microsoft.WindowsCalculator_8wekyb3d8bbwe!App" = "allow"

[[computer_use.windows.exes]]
publisher_name = "CN=Microsoft Corporation"
product_name = "Microsoft Visual Studio Code"
access = "deny"
"#,
    );
    let user_config = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
    write(
        &home.path().join("config.toml"),
        &format!(
            "{user_config}\n[projects.{:?}]\ntrust_level = \"trusted\"\n",
            workspace.path().to_str().unwrap()
        ),
    );
    let project_origin = json!({"type": "project", "dotCodexFolder": project_config_dir});

    let mut client = Client::start(home.path()).await;
    let response = read(
        &mut client,
        json!({"includeLayers": false, "cwd": workspace.path()}),
    )
    .await;
    let config = &response["config"];
    assert_eq!(
        config["browser_use"],
        json!({
            "allow_history_access": true,
            "default_origin_policy": {
                "access": "deny",
                "downloads": "allow",
                "uploads": "deny",
                "full_cdp_access": "allow",
            },
            "origins": {
                "https://example.com": {
                    "access": "allow",
                    "downloads": "deny",
                    "uploads": "allow",
                    "full_cdp_access": "deny",
                },
            },
        }),
        "{response}"
    );
    assert_eq!(
        config["computer_use"],
        json!({
            "default_app_access": "deny",
            "macos": {"bundle_ids": {"com.apple.Safari": "deny", "com.apple.TextEdit": "allow"}},
            "windows": {
                "aumids": {
                    "Microsoft.Paint_8wekyb3d8bbwe!App": "deny",
                    "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App": "allow",
                },
                "exes": [{
                    "publisher_name": "CN=Microsoft Corporation",
                    "product_name": "Microsoft Visual Studio Code",
                    "binary_name": null,
                    "access": "deny",
                }],
            },
        }),
        "{response}"
    );
    let user = {
        let mut user = user_origin(home.path());
        user["file"] = json!(home.path().join("config.toml"));
        user
    };
    assert_eq!(
        origin(&response, "browser_use.default_origin_policy.access"),
        user
    );
    assert_eq!(
        origin(
            &response,
            "browser_use.default_origin_policy.full_cdp_access"
        ),
        project_origin
    );
    assert_eq!(origin(&response, "browser_use.allow_history_access"), user);
    assert_eq!(
        origin(&response, "computer_use.windows.exes.0.access"),
        project_origin
    );

    let requirements = client.result("configRequirements/read", Value::Null).await;
    let requirements = &requirements["requirements"];
    assert_eq!(requirements["allowBrowserAndComputerUse"], json!(false));
    assert_eq!(
        requirements["browserUse"],
        json!({
            "extension": null,
            "allowWebmcp": null,
            "allowHistoryAccess": false,
            "disableAutoReview": null,
            "allowGlobalPersistentApproval": false,
            "defaultOriginPolicy": {
                "access": "allow",
                "downloads": null,
                "uploads": null,
                "fullCdpAccess": null,
                "autoReview": null,
                "persistentApproval": null,
                "accessApprovalLifetime": null,
            },
            "origins": null,
        })
    );
    assert_eq!(
        requirements["computerUse"]["defaultAppAccess"],
        json!("allow")
    );
}

#[tokio::test]
async fn config_read_includes_desktop_settings() {
    let home = TempDir::new().unwrap();
    write(
        &home.path().join("config.toml"),
        r#"
[desktop]
appearanceTheme = "dark"
selected-avatar-id = "codex"

[desktop.workspace]
collapsed = true
width = 320
"#,
    );
    let mut client = Client::start(home.path()).await;
    let response = read(&mut client, json!({"includeLayers": false})).await;
    let desktop = &response["config"]["desktop"];
    assert_eq!(desktop["appearanceTheme"], "dark");
    assert_eq!(desktop["selected-avatar-id"], "codex");
    assert_eq!(
        desktop["workspace"],
        json!({"collapsed": true, "width": 320})
    );
}

#[tokio::test]
async fn config_read_includes_system_layer_and_overrides() {
    let home = TempDir::new().unwrap();
    let user_dir = home.path().join("user");
    let system_dir = home.path().join("system");
    write(
        &home.path().join("config.toml"),
        &format!(
            r#"
model = "gpt-user"
approval_policy = "on-request"
sandbox_mode = "workspace-write"

[sandbox_workspace_write]
writable_roots = [{}]
network_access = true
"#,
            json!(user_dir)
        ),
    );
    let managed_path = home.path().join("managed_config.toml");
    write(
        &managed_path,
        &format!(
            r#"
model = "gpt-system"
approval_policy = "never"

[sandbox_workspace_write]
writable_roots = [{}]
"#,
            json!(system_dir)
        ),
    );
    let managed = json!({"type": "legacyManagedConfigTomlFromFile", "file": managed_path});
    let user = user_origin(home.path());

    let mut client = Client::start_with(
        home.path(),
        ServerOptions {
            loader_overrides: Some(LoaderOverrides {
                system_requirements_path: Some(home.path().join("requirements.toml")),
                ..LoaderOverrides::with_managed_config_path_for_tests(managed_path.clone())
            }),
            ..ServerOptions::default()
        },
    )
    .await;
    let response = read(&mut client, json!({"includeLayers": true})).await;
    let config = &response["config"];

    assert_eq!(config["model"], "gpt-system");
    assert_eq!(origin(&response, "model"), managed);
    assert_eq!(config["approval_policy"], "never");
    assert_eq!(origin(&response, "approval_policy"), managed);
    assert_eq!(config["sandbox_mode"], "workspace-write");
    assert_eq!(origin(&response, "sandbox_mode"), user);
    assert_eq!(
        config["sandbox_workspace_write"]["writable_roots"],
        json!([system_dir])
    );
    assert_eq!(
        origin(&response, "sandbox_workspace_write.writable_roots.0"),
        managed
    );
    assert_eq!(config["sandbox_workspace_write"]["network_access"], true);
    assert_eq!(
        origin(&response, "sandbox_workspace_write.network_access"),
        user
    );

    // A machine-level MDM layer may precede the file layers; the file order is what matters.
    let layers = response["layers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|layer| layer["name"].clone())
        .filter(|name| name["type"] != "legacyManagedConfigTomlFromMdm")
        .collect::<Vec<_>>();
    assert_eq!(layers[0], managed, "{layers:?}");
    assert_eq!(layers[1], user, "{layers:?}");
    assert!(
        layers[2..].iter().all(|name| name["type"] == "system"),
        "{layers:?}"
    );
}

#[tokio::test]
async fn config_value_write_updates_desktop_settings() {
    let home = TempDir::new().unwrap();
    write(&home.path().join("config.toml"), "");
    let mut client = Client::start(home.path()).await;
    let written = client
        .result(
            "config/value/write",
            json!({"keyPath": "desktop.appearanceTheme", "value": "dark", "mergeStrategy": "replace"}),
        )
        .await;
    assert_eq!(written["status"], "ok", "{written}");
    let response = read(&mut client, json!({"includeLayers": false})).await;
    assert_eq!(response["config"]["desktop"]["appearanceTheme"], "dark");
}

#[tokio::test]
async fn config_batch_write_round_trips_browser_and_computer_use_config() {
    let home = TempDir::new().unwrap();
    write(
        &home.path().join("config.toml"),
        r#"
model = "gpt-existing"

[browser_use.origins."https://stale.example"]
access = "deny"

[computer_use.macos.bundle_ids]
"com.example.Stale" = "deny"

[computer_use.windows.aumids]
"Stale.App_123!App" = "allow"

[[computer_use.windows.exes]]
publisher_name = "CN=Stale"
product_name = "Stale App"
binary_name = "stale.exe"
access = "deny"
"#,
    );
    let mut client = Client::start(home.path()).await;
    let edit = |key: &str, value: Value| json!({"keyPath": key, "value": value, "mergeStrategy": "replace"});
    let written = client
        .result(
            "config/batchWrite",
            json!({
                "edits": [
                    edit("browser_use.allow_history_access", json!(true)),
                    edit("browser_use.default_origin_policy", json!({
                        "access": "allow", "downloads": "deny", "uploads": "allow", "full_cdp_access": "deny",
                    })),
                    edit("browser_use.origins.\"https://example.com\"", json!({
                        "access": "deny", "downloads": "allow", "uploads": "deny", "full_cdp_access": "allow",
                    })),
                    edit("browser_use.origins.\"https://stale.example\"", Value::Null),
                    edit("computer_use.default_app_access", json!("deny")),
                    edit("computer_use.macos.bundle_ids.\"com.apple.Safari\"", json!("allow")),
                    edit("computer_use.macos.bundle_ids.\"com.example.Stale\"", Value::Null),
                    edit("computer_use.windows.aumids.\"Microsoft.Paint_8wekyb3d8bbwe!App\"", json!("deny")),
                    edit("computer_use.windows.aumids.\"Stale.App_123!App\"", Value::Null),
                    edit("computer_use.windows.exes", json!([
                        {"publisher_name": "CN=Google LLC", "product_name": "Google Chrome", "binary_name": "chrome.exe", "access": "allow"},
                        {"publisher_name": "CN=Microsoft Corporation", "product_name": "Microsoft Visual Studio Code", "access": "deny"},
                    ])),
                ],
                "reloadUserConfig": false,
            }),
        )
        .await;
    assert_eq!(written["status"], "ok", "{written}");
    assert_eq!(written["filePath"], json!(home.path().join("config.toml")));
    assert_eq!(written["overriddenMetadata"], Value::Null);

    let persisted: toml::Value =
        toml::from_str(&std::fs::read_to_string(home.path().join("config.toml")).unwrap()).unwrap();
    let expected_persisted: toml::Value = toml::from_str(
        r#"
model = "gpt-existing"

[browser_use]
allow_history_access = true

[browser_use.default_origin_policy]
access = "allow"
downloads = "deny"
uploads = "allow"
full_cdp_access = "deny"

[browser_use.origins."https://example.com"]
access = "deny"
downloads = "allow"
uploads = "deny"
full_cdp_access = "allow"

[computer_use]
default_app_access = "deny"

[computer_use.macos.bundle_ids]
"com.apple.Safari" = "allow"

[computer_use.windows.aumids]
"Microsoft.Paint_8wekyb3d8bbwe!App" = "deny"

[[computer_use.windows.exes]]
publisher_name = "CN=Google LLC"
product_name = "Google Chrome"
binary_name = "chrome.exe"
access = "allow"

[[computer_use.windows.exes]]
publisher_name = "CN=Microsoft Corporation"
product_name = "Microsoft Visual Studio Code"
access = "deny"
"#,
    )
    .unwrap();
    assert_eq!(persisted, expected_persisted);

    let response = read(&mut client, json!({"includeLayers": false})).await;
    assert_eq!(
        response["config"]["browser_use"],
        json!({
            "allow_history_access": true,
            "default_origin_policy": {"access": "allow", "downloads": "deny", "uploads": "allow", "full_cdp_access": "deny"},
            "origins": {"https://example.com": {"access": "deny", "downloads": "allow", "uploads": "deny", "full_cdp_access": "allow"}},
        })
    );
    assert_eq!(
        response["config"]["computer_use"],
        json!({
            "default_app_access": "deny",
            "macos": {"bundle_ids": {"com.apple.Safari": "allow"}},
            "windows": {
                "aumids": {"Microsoft.Paint_8wekyb3d8bbwe!App": "deny"},
                "exes": [
                    {"publisher_name": "CN=Google LLC", "product_name": "Google Chrome", "binary_name": "chrome.exe", "access": "allow"},
                    {"publisher_name": "CN=Microsoft Corporation", "product_name": "Microsoft Visual Studio Code", "binary_name": null, "access": "deny"},
                ],
            },
        })
    );
}

#[tokio::test]
async fn config_batch_write_updates_multiple_desktop_settings() {
    let home = TempDir::new().unwrap();
    write(&home.path().join("config.toml"), "");
    let mut client = Client::start(home.path()).await;
    let written = client
        .result(
            "config/batchWrite",
            json!({
                "filePath": home.path().join("config.toml"),
                "edits": [
                    {"keyPath": "desktop.selected-avatar-id", "value": "codex", "mergeStrategy": "replace"},
                    {"keyPath": "desktop.workspace", "value": {"collapsed": true, "width": 320}, "mergeStrategy": "replace"},
                ],
                "reloadUserConfig": false,
            }),
        )
        .await;
    assert_eq!(written["status"], "ok", "{written}");
    let response = read(&mut client, json!({"includeLayers": false})).await;
    let desktop = &response["config"]["desktop"];
    assert_eq!(desktop["selected-avatar-id"], "codex");
    assert_eq!(
        desktop["workspace"],
        json!({"collapsed": true, "width": 320})
    );
}
