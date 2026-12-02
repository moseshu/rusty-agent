// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! `plugin/search` over local marketplaces, ported from the source's
//! `app-server/tests/suite/v2/plugin_search.rs`.
//!
//! The source's API-key case is the one that applies here: this product has no Codex backend
//! account, so the remote catalog, sharing and stitching cases are excluded with that account.
//! The cases run through the product handler; the experimental gate is covered by it-protocol.

use ra_coding::{
    plugins::{PluginConfigManager, PluginServices, startup_sync::curated_plugins_repo_path},
    skills::HostSkillsService,
};
use ra_config::{ConfigLoadOptions, LoaderOverrides, NoopThreadConfigLoader};
use ra_http::{HttpClientFactory, OutboundProxyPolicy};
use ra_paths::AbsolutePathBuf;
use ra_protocol::server::protocol::{
    PluginManagementRequest, PluginSearchParams, PluginSearchResponse, PluginSearchScope,
};
use serde_json::json;
use std::{path::Path, sync::Arc};
use tempfile::TempDir;
use wiremock::MockServer;

struct LocalPluginFixture<'a> {
    name: &'a str,
    display_name: &'a str,
    keywords: &'a [&'a str],
    description: &'a str,
}

fn absolute(path: &Path) -> AbsolutePathBuf {
    AbsolutePathBuf::from_absolute_path(path).unwrap()
}

fn services(home: &Path) -> Arc<PluginServices> {
    PluginServices::new(
        PluginConfigManager::new(
            ra_executor::LOCAL_FS.clone(),
            absolute(home),
            absolute(home),
            ConfigLoadOptions::from(LoaderOverrides::without_managed_config_for_tests()),
            Arc::new(NoopThreadConfigLoader),
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        ),
        Arc::new(HostSkillsService::new(absolute(home), false)),
    )
}

fn write_local_marketplace(
    root: &Path,
    marketplace_name: &str,
    manifest_name: &str,
    plugins: &[LocalPluginFixture<'_>],
) {
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir_all(root.join(".agents/plugins")).unwrap();
    let entries = plugins
        .iter()
        .map(|plugin| {
            json!({
                "name": plugin.name,
                "source": {"source": "local", "path": format!("./plugins/{}", plugin.name)},
            })
        })
        .collect::<Vec<_>>();
    std::fs::write(
        root.join(".agents/plugins").join(manifest_name),
        json!({"name": marketplace_name, "plugins": entries}).to_string(),
    )
    .unwrap();
    for plugin in plugins {
        let manifest = root.join("plugins").join(plugin.name).join(".codex-plugin");
        std::fs::create_dir_all(&manifest).unwrap();
        std::fs::write(
            manifest.join("plugin.json"),
            json!({
                "name": plugin.name,
                "keywords": plugin.keywords,
                "interface": {
                    "displayName": plugin.display_name,
                    "shortDescription": plugin.description,
                },
            })
            .to_string(),
        )
        .unwrap();
    }
}

fn write_search_config(home: &Path, server: &MockServer, remote_plugin: bool) {
    std::fs::write(
        home.join("config.toml"),
        format!(
            "chatgpt_base_url = \"{}/backend-api/\"\n\n[features]\nplugins = true\nremote_plugin = {remote_plugin}\n",
            server.uri()
        ),
    )
    .unwrap();
}

async fn search(
    services: &Arc<PluginServices>,
    params: PluginSearchParams,
) -> PluginSearchResponse {
    let value = services
        .protocol_adapter()
        .handle(PluginManagementRequest::PluginSearch(params))
        .await
        .unwrap();
    serde_json::from_value(value).unwrap()
}

fn params(
    search_term: &str,
    scope: Option<PluginSearchScope>,
    cwds: Option<Vec<AbsolutePathBuf>>,
) -> PluginSearchParams {
    PluginSearchParams {
        search_term: search_term.to_owned(),
        scope,
        cwds,
        cursor: None,
        limit: None,
    }
}

/// The source's `plugin_search_returns_local_matches_for_api_key_auth`: scope filtering, name,
/// keyword and non-ASCII matching, ranking across marketplaces, and no remote request.
#[tokio::test]
async fn plugin_search_returns_local_matches_for_api_key_auth() {
    for remote_plugin_enabled in [false, true] {
        let codex_home = TempDir::new().unwrap();
        let repo_root = TempDir::new().unwrap();
        let curated_root = curated_plugins_repo_path(codex_home.path());
        let bundled_alpha_root = codex_home
            .path()
            .join(".tmp/bundled-marketplaces/openai-bundled-alpha");
        let server = MockServer::start().await;
        write_local_marketplace(
            &curated_root,
            "openai-api-curated",
            "api_marketplace.json",
            &[LocalPluginFixture {
                name: "calendar-built-in",
                display_name: "Calendar Built In",
                keywords: &[],
                description: "Built-in calendar",
            }],
        );
        write_local_marketplace(
            repo_root.path(),
            "personal-tools",
            "marketplace.json",
            &[
                LocalPluginFixture {
                    name: "developer-tools",
                    display_name: "Developer Tools",
                    keywords: &["api-key"],
                    description: "Manage credentials",
                },
                LocalPluginFixture {
                    name: "japanese-notes",
                    display_name: "日本語メモ",
                    keywords: &[],
                    description: "Japanese notes",
                },
            ],
        );
        write_local_marketplace(
            &bundled_alpha_root,
            "openai-bundled-alpha",
            "marketplace.json",
            &[LocalPluginFixture {
                name: "alpha-calendar",
                display_name: "Alpha Calendar",
                keywords: &[],
                description: "Built-in alpha calendar",
            }],
        );
        write_search_config(codex_home.path(), &server, remote_plugin_enabled);
        let services = services(codex_home.path());

        for (scope, search_term, expected_names) in [
            (
                Some(PluginSearchScope::Global),
                "calendar",
                vec!["calendar-built-in", "alpha-calendar"],
            ),
            (
                Some(PluginSearchScope::Personal),
                "API key",
                vec!["developer-tools"],
            ),
            (
                Some(PluginSearchScope::Personal),
                "日本語",
                vec!["japanese-notes"],
            ),
            (Some(PluginSearchScope::Personal), "calendar", Vec::new()),
            (Some(PluginSearchScope::Workspace), "calendar", Vec::new()),
            (
                None,
                "calendar",
                vec!["calendar-built-in", "alpha-calendar"],
            ),
            (None, "!!!", Vec::new()),
        ] {
            let response = search(
                &services,
                params(
                    search_term,
                    scope,
                    Some(vec![
                        absolute(repo_root.path()),
                        absolute(&bundled_alpha_root),
                    ]),
                ),
            )
            .await;
            assert_eq!(
                response
                    .data
                    .iter()
                    .map(|result| result.plugin.name.as_str())
                    .collect::<Vec<_>>(),
                expected_names,
                "{scope:?} {search_term:?} remote_plugin={remote_plugin_enabled}"
            );
            assert_eq!(response.next_cursor, None);
        }

        assert!(server.received_requests().await.unwrap().is_empty());
    }
}

/// Source behavior the API-key case does not reach: an installed, enabled plugin still reports
/// `enabled: false` with its marketplace; a later page and a blank term are empty; and disabled
/// plugins search nothing.
#[tokio::test]
async fn plugin_search_reports_discovery_results_and_honors_paging_and_the_feature() {
    let codex_home = TempDir::new().unwrap();
    let repo_root = TempDir::new().unwrap();
    let server = MockServer::start().await;
    write_local_marketplace(
        repo_root.path(),
        "personal-tools",
        "marketplace.json",
        &[LocalPluginFixture {
            name: "developer-tools",
            display_name: "Developer Tools",
            keywords: &[],
            description: "Manage credentials",
        }],
    );
    write_search_config(codex_home.path(), &server, false);
    // The source's `write_installed_plugin`, enabled in configuration, so discovery's
    // `enabled: false` is visible against an installed and enabled plugin.
    let installed = codex_home
        .path()
        .join("plugins/cache/personal-tools/developer-tools/1.2.3/.codex-plugin");
    std::fs::create_dir_all(&installed).unwrap();
    std::fs::write(
        installed.join("plugin.json"),
        json!({"name": "developer-tools", "version": "1.2.3"}).to_string(),
    )
    .unwrap();
    let mut config = std::fs::read_to_string(codex_home.path().join("config.toml")).unwrap();
    config.push_str("\n[plugins.\"developer-tools@personal-tools\"]\nenabled = true\n");
    std::fs::write(codex_home.path().join("config.toml"), config).unwrap();
    let services = services(codex_home.path());
    let cwds = Some(vec![absolute(repo_root.path())]);

    let response = search(&services, params("developer", None, cwds.clone())).await;
    let [result] = response.data.as_slice() else {
        panic!("one result: {response:?}");
    };
    assert_eq!(result.plugin.id, "developer-tools@personal-tools");
    assert!(result.plugin.installed, "{result:?}");
    assert!(!result.plugin.enabled);
    assert_eq!(result.marketplace_name, "personal-tools");
    assert_eq!(
        result.marketplace_path,
        Some(absolute(
            &repo_root.path().join(".agents/plugins/marketplace.json")
        ))
    );

    let mut later_page = params("developer", None, cwds.clone());
    later_page.cursor = Some("next".to_owned());
    assert_eq!(search(&services, later_page).await.data, Vec::new());
    assert_eq!(
        search(&services, params("   ", None, cwds.clone()))
            .await
            .data,
        Vec::new()
    );

    std::fs::write(
        codex_home.path().join("config.toml"),
        "[features]\nplugins = false\n",
    )
    .unwrap();
    assert_eq!(
        search(&services, params("developer", None, cwds))
            .await
            .data,
        Vec::new()
    );
}
