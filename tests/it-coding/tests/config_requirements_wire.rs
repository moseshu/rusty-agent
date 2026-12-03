// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! `configRequirements/read` projections and managed provider requirements through the public
//! configuration RPCs, ported from the source's `config_requirements_in_app_browser.rs`,
//! `config_requirements_browser_use_tests.rs`, `config_requirements_application.rs` and
//! `config_model_provider_requirements_tests.rs`.
//!
//! The source's `chatgptBaseUrl` field is account machinery and has no counterpart here, and its
//! thread-start step of the provider case lives with the thread tests.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/wire_client.rs"]
mod wire_client;

use serde_json::{Value, json};
use std::path::Path;
use tempfile::TempDir;
use wire_client::Client;

const ALLOW: &str = "[in_app_browser]\nallow_external_browser_settings_import = true";
const DENY: &str = "[in_app_browser]\nallow_external_browser_settings_import = false";
const NO_REQUIREMENTS: fn() -> Value =
    || json!({"requirements": null, "supportsIndependentSpeedModes": true});

fn write(home: &Path, name: &str, contents: &str) {
    std::fs::write(home.join(name), contents).unwrap();
}

async fn read_requirements(home: &Path) -> Value {
    let mut client = Client::start(home).await;
    client.result("configRequirements/read", Value::Null).await
}

#[tokio::test]
async fn config_requirements_read_preserves_import_policy() {
    for (contents, expected_table) in [
        ("", None),
        ("[in_app_browser]", None),
        ("allow_remote_control = true", None),
        ("allow_remote_control = true\n[in_app_browser]", Some(None)),
        (ALLOW, Some(Some(true))),
        (DENY, Some(Some(false))),
    ] {
        let home = TempDir::new().unwrap();
        write(home.path(), "requirements.toml", contents);
        // An ordinary user setting cannot override managed policy.
        write(home.path(), "config.toml", ALLOW);
        let wire = read_requirements(home.path()).await;
        let expected_wire = expected_table
            .map(|value| json!({ "allowExternalBrowserSettingsImport": value }))
            .unwrap_or(Value::Null);
        if let Some(requirements) = wire["requirements"].as_object() {
            assert_eq!(
                requirements.get("inAppBrowser"),
                Some(&expected_wire),
                "{contents}"
            );
        } else {
            assert_eq!(wire, NO_REQUIREMENTS(), "{contents}");
            assert_eq!(expected_table, None, "{contents}");
        }
    }
}

#[tokio::test]
async fn import_policy_is_separate_from_browser_feature_and_agent_policy() {
    let home = TempDir::new().unwrap();
    write(
        home.path(),
        "requirements.toml",
        &format!(
            "[features]\nin_app_browser = true\nbrowser_use = false\n\
             [browser_use]\ndisable_auto_review = true\n{DENY}"
        ),
    );
    write(home.path(), "config.toml", ALLOW);
    let wire = read_requirements(home.path()).await;
    let requirements = &wire["requirements"];
    assert_eq!(
        (
            &requirements["inAppBrowser"],
            &requirements["browserUse"],
            &requirements["featureRequirements"],
        ),
        (
            &json!({"allowExternalBrowserSettingsImport": false}),
            &json!({
                "extension": null,
                "allowWebmcp": null,
                "allowHistoryAccess": null,
                "disableAutoReview": true,
                "allowGlobalPersistentApproval": null,
                "defaultOriginPolicy": null,
                "origins": null,
            }),
            &json!({"browser_use": false, "in_app_browser": true}),
        ),
    );
}

#[tokio::test]
async fn config_requirements_read_rejects_invalid_import_policy() {
    let home = TempDir::new().unwrap();
    let mut client = Client::start(home.path()).await;
    write(
        home.path(),
        "requirements.toml",
        "[in_app_browser]\nallow_external_browser_settings_import = \"false\"",
    );
    let error = client.error("configRequirements/read", Value::Null).await;
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("allow_external_browser_settings_import"),
        "{error}"
    );
}

#[tokio::test]
async fn config_requirements_read_preserves_webmcp_policy() {
    for (contents, expected_browser_use) in [
        ("", None),
        ("[browser_use]", None),
        (
            "[browser_use]\nallow_history_access = true",
            Some((Some(true), None)),
        ),
        (
            "[browser_use]\nallow_webmcp = true",
            Some((None, Some(true))),
        ),
        (
            "[browser_use]\nallow_webmcp = false",
            Some((None, Some(false))),
        ),
    ] {
        let home = TempDir::new().unwrap();
        write(home.path(), "requirements.toml", contents);
        write(
            home.path(),
            "config.toml",
            "[browser_use]\nallow_webmcp = true",
        );
        let wire = read_requirements(home.path()).await;
        if let Some((allow_history_access, allow_webmcp)) = expected_browser_use {
            assert_eq!(
                wire["requirements"]["browserUse"],
                json!({
                    "allowWebmcp": allow_webmcp,
                    "allowHistoryAccess": allow_history_access,
                    "extension": null,
                    "disableAutoReview": null,
                    "allowGlobalPersistentApproval": null,
                    "defaultOriginPolicy": null,
                    "origins": null,
                }),
                "{contents}",
            );
        } else {
            assert_eq!(wire, NO_REQUIREMENTS(), "{contents}");
        }
    }
}

#[tokio::test]
async fn application_network_defaults_and_null_base_url_are_exposed() {
    for (contents, application) in [
        ("", Value::Null),
        ("[application]", json!({"network": null})),
        (
            "[application.network]",
            json!({"network": {"enabled": true, "domains": {}}}),
        ),
        (
            "[application.network]\nenabled = false",
            json!({"network": {"enabled": false, "domains": {}}}),
        ),
    ] {
        let home = TempDir::new().unwrap();
        write(
            home.path(),
            "requirements.toml",
            &format!("allow_remote_control = false\n{contents}"),
        );
        let wire = read_requirements(home.path()).await;
        let requirements = wire["requirements"]
            .as_object()
            .expect("requirements object");
        assert_eq!(
            requirements.get("application"),
            Some(&application),
            "{contents}"
        );
    }
    let home = TempDir::new().unwrap();
    assert_eq!(read_requirements(home.path()).await, NO_REQUIREMENTS());
}

#[tokio::test]
async fn provider_requirements_are_effective_and_read_only() {
    let home = TempDir::new().unwrap();
    let requirements = r#"
model_provider = "gateway"
[model_providers.gateway]
name = "Managed gateway"
base_url = "https://gateway.example.test/v1"
requires_openai_auth = true
"#;
    write(home.path(), "requirements.toml", requirements);
    write(
        home.path(),
        "config.toml",
        r#"
model_provider = "openai"
[model_providers.gateway]
name = "Local override"
base_url = "https://local.example.test"
env_key = "LOCAL_KEY"
[model_providers.gateway.http_headers]
X-Local = "no"
"#,
    );
    let mut client = Client::start(home.path()).await;

    let wire = client.result("configRequirements/read", Value::Null).await;
    let managed = &wire["requirements"];
    assert_eq!(managed["modelProvider"], "gateway", "{wire}");
    let expected_providers = managed["modelProviders"].clone();
    assert_eq!(
        expected_providers["gateway"]["base_url"], "https://gateway.example.test/v1",
        "{wire}"
    );
    assert_eq!(expected_providers["gateway"]["name"], "Managed gateway");

    let read = client
        .result("config/read", json!({"includeLayers": false}))
        .await;
    assert_eq!(read["config"]["model_provider"], "gateway", "{read}");
    assert_eq!(
        read["config"]["model_providers"], expected_providers,
        "{read}"
    );
    assert!(
        !read["origins"]
            .as_object()
            .unwrap()
            .keys()
            .any(|key| key == "model_provider" || key.starts_with("model_providers.gateway.")),
        "{read}"
    );

    for (key, value) in [
        ("model_provider", json!("openai")),
        (
            "model_providers.gateway.base_url",
            json!("https://other.example.test"),
        ),
        ("model_providers", json!({})),
    ] {
        let error = client
            .error(
                "config/value/write",
                json!({"keyPath": key, "value": value, "mergeStrategy": "replace"}),
            )
            .await;
        assert_eq!(
            error["data"],
            json!({"config_write_error_code": "configRequirementReadonly"}),
            "{key}: {error}"
        );
    }

    client
        .result(
            "config/value/write",
            json!({
                "keyPath": "model_providers.other",
                "value": {"name": "Other provider"},
                "mergeStrategy": "replace",
            }),
        )
        .await;
}

#[tokio::test]
async fn dotted_managed_provider_id_hides_exact_origins() {
    let home = TempDir::new().unwrap();
    write(
        home.path(),
        "requirements.toml",
        "[model_providers.\"corp.gateway\"]\nname = 'Managed gateway'\nbase_url = 'https://managed.example.test'\n",
    );
    write(
        home.path(),
        "config.toml",
        "[model_providers.\"corp.gateway\"]\nname = 'Local gateway'\nbase_url = 'https://local.example.test'\n[model_providers.corp]\nname = 'Other provider'\n",
    );
    let mut client = Client::start(home.path()).await;
    let read = client
        .result("config/read", json!({"includeLayers": false}))
        .await;
    assert_eq!(
        read["config"]["model_providers"]["corp.gateway"]["name"], "Managed gateway",
        "{read}"
    );
    let origins = read["origins"].as_object().unwrap();
    assert!(
        !origins.contains_key("model_providers.corp.gateway.name"),
        "{read}"
    );
    assert!(origins.contains_key("model_providers.corp.name"), "{read}");
}
