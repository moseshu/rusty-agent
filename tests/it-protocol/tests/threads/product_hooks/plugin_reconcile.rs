// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Bundle sync, change reports, and persisted trust through the loaded-thread protocol.

use super::*;
use ra_coding::plugins::{
    InstalledPluginBundle, InstalledPluginDiscoverability, InstalledPluginScope,
    InstalledPluginSource, PluginId, PluginServices, store::PluginStore,
};
use ra_protocol::{
    frame::JsonRpcErrorObject,
    server::{PluginConfigQueue, PluginManagement, protocol::PluginManagementRequest},
};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Catalog {
    snapshot: Mutex<Vec<InstalledPluginBundle>>,
    bundles: Mutex<std::collections::HashMap<String, Vec<u8>>>,
    downloads: AtomicUsize,
    reads: AtomicUsize,
}

#[async_trait]
impl InstalledPluginSource for Catalog {
    async fn installed_plugins(&self) -> std::io::Result<Vec<InstalledPluginBundle>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.snapshot.lock().unwrap().clone())
    }

    async fn download_bundle(
        &self,
        plugin: &InstalledPluginBundle,
        _: usize,
    ) -> std::io::Result<Vec<u8>> {
        self.downloads.fetch_add(1, Ordering::SeqCst);
        self.bundles
            .lock()
            .unwrap()
            .get(plugin.id())
            .cloned()
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "fixture has no bundle")
            })
    }
}

fn bundle(name: &str, files: &[(&str, &str)]) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".codex-plugin")).unwrap();
    std::fs::write(
        dir.path().join(".codex-plugin/plugin.json"),
        json!({"name":name}).to_string(),
    )
    .unwrap();
    for (path, content) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    ra_coding::plugins::materialize::test_api::pack(dir.path(), 1024 * 1024).unwrap()
}

fn release(
    name: &str,
    scope: InstalledPluginScope,
    version: &str,
    enabled: bool,
) -> InstalledPluginBundle {
    InstalledPluginBundle::new(
        format!("catalog-{name}"),
        name.to_owned(),
        version.to_owned(),
        enabled,
        scope,
    )
    .with_discoverability(InstalledPluginDiscoverability::Listed)
}

async fn setup(home: &HooksHome, catalog: Arc<Catalog>) -> (Server, Arc<PluginServices>) {
    let builder = home.config_builder().harness_overrides(ConfigOverrides {
        bypass_hook_trust: Some(false),
        ..ConfigOverrides::default()
    });
    refresh::server_with_plugins_and_source(home, builder, Some(catalog)).await
}

fn change(id: &str, mcp: bool, apps: bool, hooks: bool, skills: bool) -> Value {
    json!({"id":id,"hasMcps":mcp,"hasApps":apps,"hasHooks":hooks,"hasSkills":skills})
}

async fn reconcile(server: &Server, connection: &mut Connection) -> Value {
    server
        .call(
            connection,
            "plugin/reconcile",
            json!({"reason":"integration test"}),
        )
        .await
}

fn report(changes: Vec<Value>, failures: &[&str]) -> Value {
    json!({
        "changedPlugins": changes,
        "failedRemotePluginIds": failures,
        "failedMaterializationRemotePluginIds": failures,
    })
}

#[tokio::test]
async fn reconcile_reports_workspace_install_version_enablement_and_removal() {
    let home = HooksHome::new();
    home.write_hooks("[features]\nplugins = true\ncodex_hooks = true");
    let hook_log = home.path("hooks.log");
    let hooks = json!({"hooks":{"UserPromptSubmit":[{"hooks":[
        {"type":"command","command":logging(&hook_log)}
    ]}]}})
    .to_string();
    let fixture = refresh::write_reload_probe_server(&home);
    let mcp = json!({"mcpServers":{"example":{"command":"python3","args":[fixture]}}}).to_string();
    let full = bundle(
        "linear",
        &[
            ("hooks/hooks.json", &hooks),
            (".mcp.json", &mcp),
            (
                "skills/example/SKILL.md",
                "---\nname: example\ndescription: Example skill.\n---\n",
            ),
        ],
    );
    let apps = bundle(
        "linear",
        &[(
            ".app.json",
            r#"{"apps":{"example":{"id":"connector_example"}}}"#,
        )],
    );
    let catalog = Arc::new(Catalog::default());
    let (server, services) = setup(&home, catalog.clone()).await;
    let mut client = server.connect(1).await;
    let thread = start_thread(&server, &mut client).await;

    let id = "linear@workspace-directory";
    let original = change(id, true, false, true, true);
    let update = change(id, true, true, true, true);
    let mut executions = 0;
    let mut downloads = 0;
    for (version, enabled, bytes, expected, downloaded, failure) in [
        ("1.0.0", true, &full, vec![original.clone()], 1, true),
        ("1.0.0", true, &full, vec![], 0, false),
        ("1.0.0", false, &full, vec![original.clone()], 0, false),
        ("1.0.0", true, &full, vec![original.clone()], 0, false),
        ("1.1.0", true, &apps, vec![update.clone()], 1, false),
        ("2.0.0", true, &full, vec![update], 1, false),
    ] {
        catalog
            .bundles
            .lock()
            .unwrap()
            .insert("catalog-linear".into(), bytes.clone());
        let mut snapshot = vec![release(
            "linear",
            InstalledPluginScope::Workspace,
            version,
            enabled,
        )];
        let failures = if failure {
            snapshot.extend([
                release("missing", InstalledPluginScope::Workspace, "1.0.0", true),
                // The ignored Global scope can contain an invalid name or repeat a Workspace ID.
                release("../invalid", InstalledPluginScope::Global, "1.0.0", true),
                release("linear", InstalledPluginScope::Global, "1.0.0", true),
            ]);
            downloads += 1;
            vec!["catalog-missing"]
        } else {
            vec![]
        };
        *catalog.snapshot.lock().unwrap() = snapshot;
        assert_eq!(
            reconcile(&server, &mut client).await,
            report(expected, &failures)
        );
        downloads += downloaded;
        assert_eq!(catalog.downloads.load(Ordering::SeqCst), downloads);
        let config = services.config_manager.load_latest_config().await.unwrap();
        assert_eq!(
            ra_coding::plugins::manager_test_api::configured_plugin_state(
                &services.plugins,
                &config.plugins_config_input(),
                id,
            ),
            (true, enabled),
        );

        home.script.answer("done");
        server.run_turn(&mut client, &thread, "next turn").await;
        let visible = enabled && version != "1.1.0";
        if visible {
            executions += 1;
        }
        assert_eq!(logged(&hook_log).len(), executions);
        let request = home.script.last_request();
        assert_eq!(
            request
                .system_instructions()
                .unwrap_or_default()
                .contains("Example skill."),
            visible,
        );
        assert_eq!(
            request
                .tools()
                .iter()
                .any(|tool| tool.namespace() == Some("mcp__example")
                    && tool.name() == "reload_probe"),
            visible,
        );
    }

    *catalog.snapshot.lock().unwrap() = vec![release(
        "../invalid",
        InstalledPluginScope::Workspace,
        "2.0.0",
        true,
    )];
    let error = server
        .call_error(&mut client, "plugin/reconcile", json!({}))
        .await;
    assert_eq!(error["code"], -32603);
    assert!(
        home.path("plugins/cache/workspace-directory/linear/2.0.0")
            .is_dir()
    );

    catalog.snapshot.lock().unwrap().clear();
    assert_eq!(
        reconcile(&server, &mut client).await,
        report(vec![original], &[])
    );
    home.script.answer("removed");
    server.run_turn(&mut client, &thread, "after removal").await;
    assert_eq!(logged(&hook_log).len(), executions);
    assert!(
        !home
            .path("plugins/cache/workspace-directory/linear")
            .exists()
    );

    home.write_hooks("[features]\nplugins = false");
    let reads = catalog.reads.load(Ordering::SeqCst);
    assert_eq!(reconcile(&server, &mut client).await, report(vec![], &[]));
    assert_eq!(catalog.reads.load(Ordering::SeqCst), reads);
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn reconcile_ignores_global_bundles_on_the_api_key_target(#[case] remote_plugin: bool) {
    let home = HooksHome::new();
    home.write_hooks(&format!(
        "[features]\nplugins = true\nremote_plugin = {remote_plugin}"
    ));
    let catalog = Arc::new(Catalog::default());
    *catalog.snapshot.lock().unwrap() = vec![release(
        "linear",
        InstalledPluginScope::Global,
        "1.0.0",
        true,
    )];
    catalog
        .bundles
        .lock()
        .unwrap()
        .insert("catalog-linear".into(), bundle("linear", &[]));
    let (server, _) = setup(&home, catalog.clone()).await;
    let mut client = server.connect(1).await;

    assert_eq!(reconcile(&server, &mut client).await, report(vec![], &[]));
    assert_eq!(catalog.reads.load(Ordering::SeqCst), 1);
    assert_eq!(catalog.downloads.load(Ordering::SeqCst), 0);
    assert!(
        !home
            .path("plugins/cache/openai-curated-remote/linear")
            .exists()
    );
}

#[tokio::test]
async fn reconcile_removes_a_cached_global_bundle_once_even_if_it_is_still_listed() {
    let home = HooksHome::new();
    home.write_hooks("[features]\nplugins = true");
    let catalog = Arc::new(Catalog::default());
    *catalog.snapshot.lock().unwrap() = vec![release(
        "linear",
        InstalledPluginScope::Global,
        "1.0.0",
        true,
    )];
    let store = PluginStore::try_new(home.home.path().to_path_buf()).unwrap();
    let id = PluginId::parse("linear@openai-curated-remote").unwrap();
    let cached = store.plugin_root(&id, "1.0.0");
    std::fs::create_dir_all(cached.join(".codex-plugin")).unwrap();
    std::fs::write(
        cached.join(".codex-plugin/plugin.json"),
        r#"{"name":"linear"}"#,
    )
    .unwrap();
    std::fs::write(
        cached.join(".app.json"),
        r#"{"apps":{"example":{"id":"connector_example"}}}"#,
    )
    .unwrap();
    assert!(store.is_installed(&id));

    let (server, _) = setup(&home, catalog.clone()).await;
    let mut client = server.connect(1).await;
    assert_eq!(
        reconcile(&server, &mut client).await,
        report(vec![change(&id.as_key(), false, true, false, false)], &[]),
    );
    assert!(!store.plugin_base_root(&id).exists());
    assert_eq!(reconcile(&server, &mut client).await, report(vec![], &[]));
    assert_eq!(catalog.reads.load(Ordering::SeqCst), 2);
    assert_eq!(catalog.downloads.load(Ordering::SeqCst), 0);
}

#[rstest::rstest]
#[case("plugin/installed")]
#[case("plugin/list")]
#[tokio::test]
async fn catalog_sync_refreshes_threads_while_hook_trust_waits_for_config_queue(
    #[case] method: &str,
) {
    let home = HooksHome::new();
    let key = "linear@workspace-directory:hooks/hooks.json:user_prompt_submit:0:0";
    home.write_hooks(&format!(
        "[features]\nplugins = true\ncodex_hooks = true\n[hooks.state.'{key}']\nenabled = false\n[hooks.state.other]\nenabled = false\ntrusted_hash = 'keep'"
    ));
    let catalog = Arc::new(Catalog::default());
    *catalog.snapshot.lock().unwrap() = vec![release(
        "linear",
        InstalledPluginScope::Workspace,
        "1.0.0",
        true,
    )];
    let fixture = refresh::write_reload_probe_server(&home);
    let mcp = json!({"mcpServers":{"example":{"command":"python3","args":[fixture]}}}).to_string();
    catalog.bundles.lock().unwrap().insert("catalog-linear".into(), bundle("linear", &[
        ("hooks/hooks.json", r#"{"hooks":{"UserPromptSubmit":[{"hooks":[{"type":"command","command":"true"}]}]}}"#),
        (".mcp.json", &mcp),
        ("skills/example/SKILL.md", "---\nname: example\ndescription: Example skill.\n---\n"),
    ]));
    let (app, services) =
        refresh::app_with_plugins_and_source(&home, home.config_builder(), Some(catalog.clone()))
            .await;
    let gate = Arc::new(ConfigReadGate {
        inner: services.protocol_adapter(),
        entered: Default::default(),
        release: Default::default(),
    });
    let server = Server::run(app.with_plugin_management(gate.clone()), home.store.clone());
    let mut changes = services.subscribe();
    let mut client = server.connect(1).await;
    let mut reader = server.connect(2).await;
    let thread = start_thread(&server, &mut client).await;
    let pending_read = server.request(&mut reader, "config/read", json!({})).await;
    timeout(PATIENCE, gate.entered.notified()).await.unwrap();
    server.call(&mut client, method, json!({})).await;
    timeout(PATIENCE, changes.changed())
        .await
        .expect("background sync must publish the source refresh while the config queue is busy")
        .unwrap();
    home.script.answer("done");
    server
        .run_turn(&mut client, &thread, "use the new bundle")
        .await;
    let request = home.script.last_request();
    assert!(
        request
            .system_instructions()
            .unwrap_or_default()
            .contains("Example skill.")
    );
    assert!(
        request.tools().iter().any(|tool| {
            tool.namespace() == Some("mcp__example") && tool.name() == "reload_probe"
        })
    );
    let config_path = home.path("config.toml");
    assert!(
        !std::fs::read_to_string(&config_path)
            .unwrap()
            .contains("trusted_content_hash")
    );
    gate.release.notify_one();
    assert!(reader.answer(pending_read).await.is_ok());
    timeout(PATIENCE, async {
        while !std::fs::read_to_string(&config_path)
            .unwrap()
            .contains("trusted_content_hash")
        {
            changes.changed().await.unwrap();
        }
    })
    .await
    .expect("trust is written after the config queue becomes available");
    assert_eq!(reconcile(&server, &mut client).await, report(vec![], &[]));
    assert_eq!(catalog.downloads.load(Ordering::SeqCst), 1);
    let hooks = server.call(&mut client, "hooks/list", json!({})).await;
    let config = services.config_manager.load_latest_config().await.unwrap();
    let hook_sources = services
        .plugins
        .plugin_hooks_for_layer_stack(&config.config_layer_stack, &config.plugins_config_input())
        .await;
    assert_eq!(hook_sources.hook_sources.len(), 1);
    let hook = &hooks["data"][0]["hooks"][0];
    assert_eq!(hook["key"], key, "{hooks}");
    assert_eq!(hook["trustStatus"], "trusted", "{hooks}");
    assert_eq!(hook["enabled"], false, "{hooks}");
    assert!(hook["currentHash"].as_str().unwrap().contains("/sha256:"));
    let config = std::fs::read_to_string(home.path("config.toml")).unwrap();
    assert!(config.contains("trusted_hash = 'keep'"));
    assert!(config.contains("trusted_content_hash"));

    catalog.snapshot.lock().unwrap()[0] =
        release("linear", InstalledPluginScope::Workspace, "2.0.0", true);
    let mut changes = services.subscribe();
    server.call(&mut client, method, json!({})).await;
    timeout(PATIENCE, changes.changed()).await.unwrap().unwrap();
    assert_eq!(reconcile(&server, &mut client).await, report(vec![], &[]));
    let cache = home.path("plugins/cache/workspace-directory/linear");
    assert!(cache.join("2.0.0").is_dir());
    assert!(!cache.join("1.0.0").exists());
    assert_eq!(catalog.downloads.load(Ordering::SeqCst), 2);

    catalog.snapshot.lock().unwrap().clear();
    let mut changes = services.subscribe();
    server.call(&mut client, method, json!({})).await;
    timeout(PATIENCE, changes.changed()).await.unwrap().unwrap();
    assert_eq!(reconcile(&server, &mut client).await, report(vec![], &[]));
    assert!(!cache.exists());
}

#[tokio::test]
async fn installed_sync_does_not_retry_a_failed_hook_trust_write_without_materialization() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let home = HooksHome::new();
    home.write_hooks("[features]\nplugins = true\ncodex_hooks = true");
    let config_target = tempfile::tempdir().unwrap();
    let target = config_target.path().join("config.toml");
    std::fs::rename(home.path("config.toml"), &target).unwrap();
    symlink(&target, home.path("config.toml")).unwrap();

    let log = home.path("untrusted.log");
    let hooks = json!({"hooks":{"UserPromptSubmit":[{"hooks":[
        {"type":"command","command":logging(&log)}
    ]}]}})
    .to_string();
    let catalog = Arc::new(Catalog::default());
    *catalog.snapshot.lock().unwrap() = vec![release(
        "linear",
        InstalledPluginScope::Workspace,
        "1.0.0",
        true,
    )];
    catalog.bundles.lock().unwrap().insert(
        "catalog-linear".into(),
        bundle("linear", &[("hooks/hooks.json", &hooks)]),
    );
    let (server, _) = setup(&home, catalog.clone()).await;
    let mut client = server.connect(1).await;
    let thread = start_thread(&server, &mut client).await;
    let permissions = std::fs::metadata(config_target.path())
        .unwrap()
        .permissions();
    let mut readonly = permissions.clone();
    readonly.set_mode(permissions.mode() & !0o222);
    std::fs::set_permissions(config_target.path(), readonly).unwrap();
    let error = server
        .call_error(&mut client, "plugin/reconcile", json!({}))
        .await;
    std::fs::set_permissions(config_target.path(), permissions).unwrap();
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("failed to trust materialized plugin hooks"),
        "{error}"
    );
    assert_eq!(reconcile(&server, &mut client).await, report(vec![], &[]));
    assert_eq!(catalog.downloads.load(Ordering::SeqCst), 1);

    let hooks = server.call(&mut client, "hooks/list", json!({})).await;
    assert_eq!(
        hooks["data"][0]["hooks"][0]["trustStatus"], "untrusted",
        "{hooks}"
    );
    home.script.answer("done");
    server
        .run_turn(&mut client, &thread, "untrusted hooks")
        .await;
    assert!(!log.exists());
}

#[tokio::test]
async fn plugin_list_without_a_catalog_does_not_start_installed_sync() {
    let home = HooksHome::new();
    home.write_hooks("[features]\nplugins = true");
    let catalog = Arc::new(Catalog::default());
    *catalog.snapshot.lock().unwrap() = vec![release(
        "linear",
        InstalledPluginScope::Workspace,
        "1.0.0",
        true,
    )];
    catalog
        .bundles
        .lock()
        .unwrap()
        .insert("catalog-linear".into(), bundle("linear", &[]));
    let (server, _) = setup(&home, catalog.clone()).await;
    let mut client = server.connect(1).await;
    let listed = server
        .call(&mut client, "plugin/list", json!({"marketplaceKinds":[]}))
        .await;
    assert_eq!(listed["marketplaces"], json!([]));
    // The list response is sent after any background permit would have been acquired.
    assert_eq!(
        reconcile(&server, &mut client).await,
        report(
            vec![change(
                "linear@workspace-directory",
                false,
                false,
                false,
                false
            )],
            &[]
        )
    );
    assert_eq!(catalog.reads.load(Ordering::SeqCst), 1);
}

struct ConfigReadGate {
    inner: Arc<dyn PluginManagement>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl PluginManagement for ConfigReadGate {
    async fn handle(&self, request: PluginManagementRequest) -> Result<Value, JsonRpcErrorObject> {
        if matches!(request, PluginManagementRequest::ConfigRead(_)) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.handle(request).await
    }

    async fn handle_with_config_queue(
        &self,
        request: PluginManagementRequest,
        queue: PluginConfigQueue,
    ) -> Result<Value, JsonRpcErrorObject> {
        self.inner.handle_with_config_queue(request, queue).await
    }

    fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.subscribe()
    }
}

#[derive(Default)]
struct ReloadGate {
    armed: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl ra_config::ThreadConfigLoader for ReloadGate {
    fn load(
        &self,
        _: ra_config::ThreadConfigContext,
    ) -> ra_config::ThreadConfigLoaderFuture<'_, Vec<ra_config::ThreadConfigSource>> {
        Box::pin(async {
            if self.armed.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(Vec::new())
        })
    }
}

#[tokio::test]
async fn reconcile_releases_bundle_gate_before_config_queue_finishes_trusting_hooks() {
    let home = HooksHome::new();
    home.write_hooks("[features]\nplugins = true\ncodex_hooks = true");
    let catalog = Arc::new(Catalog::default());
    *catalog.snapshot.lock().unwrap() = vec![release(
        "linear",
        InstalledPluginScope::Workspace,
        "1.0.0",
        true,
    )];
    catalog.bundles.lock().unwrap().insert("catalog-linear".into(), bundle("linear", &[
        ("hooks/hooks.json", r#"{"hooks":{"UserPromptSubmit":[{"hooks":[{"type":"command","command":"true"}]}]}}"#),
    ]));
    let gate = Arc::new(ReloadGate::default());
    let builder = home.config_builder().thread_config_loader(gate.clone());
    let (server, _) = refresh::server_with_plugins_and_source(&home, builder, Some(catalog)).await;
    let mut first = server.connect(1).await;
    let mut second = server.connect(2).await;
    start_thread(&server, &mut first).await;

    gate.armed.store(true, Ordering::SeqCst);
    let first_request = server
        .request(&mut first, "plugin/reconcile", json!({}))
        .await;
    timeout(PATIENCE, gate.entered.notified()).await.unwrap();
    let config_read = server.request(&mut second, "config/read", json!({})).await;
    let second_report = timeout(PATIENCE, reconcile(&server, &mut second)).await;
    let read_while_trusting = timeout(Duration::from_millis(100), second.answer(config_read)).await;
    gate.release.notify_one();

    assert_eq!(
        second_report.expect("another sync can run while trust waits"),
        report(vec![], &[])
    );
    assert!(
        read_while_trusting.is_err(),
        "config reads wait for the exclusive trust write"
    );
    assert_eq!(
        first.response(first_request).await,
        report(
            vec![change(
                "linear@workspace-directory",
                false,
                false,
                true,
                false
            )],
            &[]
        )
    );
    assert!(second.answer(config_read).await.is_ok());
}

#[tokio::test]
async fn changed_workspace_bundle_content_requires_fresh_hook_trust() {
    let home = HooksHome::new();
    home.write_hooks("[features]\nplugins = true\ncodex_hooks = true");
    let log = home.path("verified.log");
    let hooks = json!({"hooks":{"UserPromptSubmit":[{"hooks":[
        {"type":"command","command":logging(&log)}
    ]}]}})
    .to_string();
    let catalog = Arc::new(Catalog::default());
    *catalog.snapshot.lock().unwrap() = vec![release(
        "linear",
        InstalledPluginScope::Workspace,
        "1.0.0",
        true,
    )];
    catalog.bundles.lock().unwrap().insert(
        "catalog-linear".into(),
        bundle(
            "linear",
            &[("hooks/hooks.json", &hooks), ("content.txt", "original")],
        ),
    );
    let (server, _) = setup(&home, catalog.clone()).await;
    let mut client = server.connect(1).await;
    let thread = start_thread(&server, &mut client).await;
    reconcile(&server, &mut client).await;
    home.script.answer("trusted");
    server.run_turn(&mut client, &thread, "trusted").await;
    assert_eq!(logged(&log).len(), 1);

    std::fs::write(
        home.path("plugins/cache/workspace-directory/linear/1.0.0/content.txt"),
        "changed",
    )
    .unwrap();
    assert_eq!(reconcile(&server, &mut client).await, report(vec![], &[]));
    let listed = server.call(&mut client, "hooks/list", json!({})).await;
    assert_eq!(
        listed["data"][0]["hooks"][0]["trustStatus"], "modified",
        "{listed}"
    );
    home.script.answer("modified");
    server.run_turn(&mut client, &thread, "modified").await;
    assert_eq!(logged(&log).len(), 1);
}
