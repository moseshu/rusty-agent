//! Thread-owned refresh, including idle publication and source-owner races.
#![cfg(unix)]
use ra_coding::{
    CodingHost,
    config::{ConfigBuilder, ConfigOverrides},
    plugins::{PluginConfigManager, PluginServices},
    skills::HostSkillsService,
    thread_hooks::CodingThreadHooks,
};
use ra_config::{
    ConfigLayerEntry, ConfigLayerSource, ConfigLoadOptions, Feature, LoaderOverrides,
    NoopThreadConfigLoader, OAuthCredentialsStoreMode,
};
use ra_core::session::SessionId;
use ra_paths::AbsolutePathBuf;
use ra_protocol::server::{ThreadProductRuntime, protocol::ConfigBatchWriteParams};
use std::{
    path::Path,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

fn absolute(path: &Path) -> AbsolutePathBuf {
    AbsolutePathBuf::from_absolute_path(path).unwrap()
}
struct Fixture {
    home: tempfile::TempDir,
    plugins: Arc<PluginServices>,
    hooks: CodingThreadHooks,
}
impl Fixture {
    async fn new(cli: Vec<(String, toml::Value)>) -> Self {
        Self::with_loader(cli, Arc::new(NoopThreadConfigLoader)).await
    }
    async fn with_loader(
        cli: Vec<(String, toml::Value)>,
        loader: Arc<dyn ra_config::ThreadConfigLoader>,
    ) -> Self {
        Self::with_initial(
            cli,
            loader,
            "[features]\ncodex_hooks = true\nplugins = true",
        )
        .await
    }
    async fn with_initial(
        cli: Vec<(String, toml::Value)>,
        loader: Arc<dyn ra_config::ThreadConfigLoader>,
        initial: &str,
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.toml"), initial).unwrap();
        let mut overrides = LoaderOverrides::without_managed_config_for_tests();
        overrides.system_requirements_path = Some(home.path().join("requirements.toml"));
        overrides.managed_config_path = Some(home.path().join("managed.toml"));
        let builder = ConfigBuilder::default()
            .codex_home(home.path().to_path_buf())
            .loader_overrides(overrides.clone())
            .cli_overrides(cli)
            .thread_config_loader(loader)
            .harness_overrides(ConfigOverrides {
                cwd: Some(home.path().to_path_buf()),
                bypass_hook_trust: Some(true),
                ..Default::default()
            });
        let config = builder.clone().build().await.unwrap();
        let plugins = PluginServices::new(
            PluginConfigManager::new(
                ra_executor::LOCAL_FS.clone(),
                absolute(home.path()),
                absolute(home.path()),
                ConfigLoadOptions::from(overrides),
                Arc::new(NoopThreadConfigLoader),
                config.http_client_factory().clone(),
            ),
            Arc::new(HostSkillsService::new(absolute(home.path()), false)),
        );
        let host = CodingHost::open(home.path())
            .unwrap()
            .with_plugin_skills(plugins.clone());
        let hooks =
            CodingThreadHooks::build_refreshing_for_test(builder, &host, SessionId::new("refresh"))
                .await
                .unwrap();
        Self {
            home,
            plugins,
            hooks,
        }
    }
    fn write(&self, text: &str) {
        std::fs::write(self.home.path().join("config.toml"), text).unwrap();
    }
    async fn reload(&self) {
        reload_user_config(&self.plugins).await;
    }
    async fn runtime_config(&self) -> ra_coding::plugins::PluginRuntimeConfig {
        self.hooks.runtime_config_for_test().await.unwrap()
    }
    async fn end(&self) {
        self.hooks
            .runtime()
            .current()
            .run_session_end(ra_coding::hooks::SessionEndRequest {
                session_id: SessionId::new("refresh"),
                turn_id: "end".into(),
                cwd: absolute(self.home.path()),
                transcript_path: None,
            })
            .await;
    }
}
async fn reload_user_config(plugins: &PluginServices) {
    plugins
        .batch_write_config(ConfigBatchWriteParams {
            edits: Vec::new(),
            file_path: None,
            expected_version: None,
            reload_user_config: true,
        })
        .await
        .unwrap();
}

fn section(event: &str, command: &str) -> String {
    format!(
        "[[hooks.{event}]]\n[[hooks.{event}.hooks]]\ntype = 'command'\ncommand = '''{command}'''\n"
    )
}
async fn wait_file(path: &Path) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn idle_reload_refreshes_user_hooks_and_preserves_feature_gate() {
    let fixture = Fixture::new(vec![]).await;
    let log = fixture.home.path().join("end.log");
    fixture.write(&format!(
        "[features]\ncodex_hooks = false\n{}",
        section(
            "SessionEnd",
            &format!("echo updated >> '{}'", log.display())
        )
    ));
    fixture.reload().await;
    fixture.end().await;
    assert_eq!(std::fs::read_to_string(&log).unwrap().trim(), "updated");
    fixture.write("[features]\ncodex_hooks = false");
    fixture.reload().await;
    assert!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .is_empty()
    );
    fixture.hooks.close().await;
}
#[tokio::test]
async fn reload_uses_the_thread_builder_cli_overrides() {
    let output = tempfile::tempdir().unwrap();
    let log = output.path().join("handlers.log");
    let cli: toml::Value = toml::from_str(&section(
        "SessionEnd",
        &format!("echo cli >> '{}'", log.display()),
    ))
    .unwrap();
    let fixture = Fixture::new(vec![(
        "hooks.SessionEnd".into(),
        cli["hooks"]["SessionEnd"].clone(),
    )])
    .await;
    fixture.write(&format!(
        "[features]\ncodex_hooks = false\n{}",
        section("SessionEnd", &format!("echo user >> '{}'", log.display()))
    ));
    fixture.reload().await;
    fixture.end().await;
    let contents = std::fs::read_to_string(log).unwrap();
    let mut lines: Vec<_> = contents.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["cli", "user"]);
    fixture.hooks.close().await;
}
#[tokio::test]
async fn turn_activation_keeps_loaded_config_until_explicit_reload() {
    let fixture = Fixture::new(vec![]).await;
    let before = fixture.hooks.runtime().current();
    fixture.write(&format!(
        "[features]\ncodex_hooks = true\n{}",
        section("SessionEnd", "true")
    ));
    fixture.hooks.activate_turn().await;
    assert!(Arc::ptr_eq(&before, &fixture.hooks.runtime().current()));
    fixture.plugins.invalidate();
    fixture.hooks.activate_turn().await;
    assert!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .is_empty()
    );
    fixture.reload().await;
    assert_eq!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .len(),
        1
    );
    fixture.hooks.close().await;
}
#[tokio::test]
async fn failed_reload_keeps_handlers_and_later_reload_recovers() {
    let loader = Arc::new(GatedLoader::default());
    let fixture = Fixture::with_loader(vec![], loader.clone()).await;
    let before = fixture.hooks.runtime().current();
    loader.reject.store(true, Ordering::SeqCst);
    fixture.reload().await;
    assert!(Arc::ptr_eq(&before, &fixture.hooks.runtime().current()));
    loader.reject.store(false, Ordering::SeqCst);
    fixture.write(&format!(
        "[features]\ncodex_hooks = true\n{}",
        section("SessionEnd", "true")
    ));
    fixture.reload().await;
    assert_eq!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .len(),
        1
    );
    fixture.hooks.close().await;
}

#[tokio::test]
async fn reload_updates_the_oauth_store_for_the_loaded_thread() {
    let fixture = Fixture::with_initial(
        vec![],
        Arc::new(NoopThreadConfigLoader),
        "mcp_oauth_credentials_store = 'file'",
    )
    .await;
    assert_eq!(
        fixture
            .runtime_config()
            .await
            .mcp_oauth_credentials_store_mode,
        OAuthCredentialsStoreMode::File
    );

    fixture.write("mcp_oauth_credentials_store = 'keyring'");
    fixture.reload().await;
    assert_eq!(
        fixture
            .runtime_config()
            .await
            .mcp_oauth_credentials_store_mode,
        OAuthCredentialsStoreMode::Keyring
    );
    fixture.hooks.close().await;
}

#[tokio::test]
async fn reload_resolves_mcp_settings_from_retained_session_layers() {
    let session_flags = |store: &str, enabled: bool| {
        ConfigLayerEntry::new(
            ConfigLayerSource::SessionFlags,
            toml::from_str(&format!(
                "mcp_oauth_credentials_store = '{store}'\n[mcp_servers.local]\nenabled = {enabled}"
            ))
            .unwrap(),
        )
    };
    let loader = Arc::new(ChangingLayers(Mutex::new(vec![session_flags(
        "file", false,
    )])));
    let fixture = Fixture::with_initial(
        vec![],
        loader.clone(),
        "[mcp_servers.local]\ncommand = 'true'",
    )
    .await;
    *loader.0.lock().unwrap() = vec![session_flags("keyring", true)];

    for promote_policy in [false, true] {
        if promote_policy {
            std::fs::write(
                fixture.home.path().join("requirements.toml"),
                "[features]\nmcp_tool_list_changed = true\n",
            )
            .unwrap();
        }
        fixture.reload().await;
        let config = fixture.runtime_config().await;
        assert_eq!(
            config.config_layer_stack.effective_config()["mcp_oauth_credentials_store"].as_str(),
            Some("file")
        );
        assert_eq!(
            config.mcp_oauth_credentials_store_mode,
            OAuthCredentialsStoreMode::File
        );
        assert!(!config.mcp_servers.get()["local"].enabled);
        assert_eq!(
            config.features.enabled(Feature::McpToolListChanged),
            promote_policy
        );
    }
    fixture.hooks.close().await;
}

#[tokio::test]
async fn changed_requirements_promote_managed_layers_and_preserve_session_overrides() {
    let fixture = Fixture::new(vec![(
        "plugins.session@test.enabled".into(),
        toml::Value::Boolean(false),
    )])
    .await;
    let before = fixture.runtime_config().await;
    assert!(before.plugins.allows_plugin("sample@test"));
    assert!(!before.features.enabled(Feature::McpToolListChanged));

    std::fs::write(
        fixture.home.path().join("managed.toml"),
        "[features]\nmcp_tool_list_changed = true\n[plugins._default]\nenabled = false\n",
    )
    .unwrap();
    std::fs::write(
        fixture.home.path().join("requirements.toml"),
        "[features]\ntool_call_mcp_elicitation = false\n[plugins.\"sample@test\".mcp_servers]\n",
    )
    .unwrap();
    fixture.reload().await;
    let config = fixture.runtime_config().await;
    assert_eq!(config.mcp_servers.get(), before.mcp_servers.get());
    assert!(config.features.enabled(Feature::McpToolListChanged));
    assert!(!config.features.enabled(Feature::ToolCallMcpElicitation));
    assert!(!config.plugins.allows_plugin("sample@test"));
    assert_eq!(
        config.config_layer_stack.effective_config()["plugins"]["session@test"]["enabled"]
            .as_bool(),
        Some(false)
    );
    assert!(config.config_layer_stack.requirements().plugins.is_some());
    fixture.hooks.close().await;
}

#[tokio::test]
async fn rejected_promotion_still_publishes_current_mcp_policy() {
    let project = tempfile::tempdir().unwrap();
    let loader = Arc::new(ChangingLayers(Mutex::new(vec![ConfigLayerEntry::new(
        ConfigLayerSource::Project {
            dot_codex_folder: absolute(project.path()),
        },
        toml::from_str("[plugins.\"sample@test\"]\nenabled = false").unwrap(),
    )])));
    let fixture = Fixture::with_initial(
        vec![],
        loader.clone(),
        "[mcp_servers.local]\ncommand = 'true'\n[plugins.\"sample@test\"]\nenabled = 'invalid'",
    )
    .await;
    let before = fixture.runtime_config().await;
    assert!(before.mcp_servers.get()["local"].enabled);
    assert_eq!(before.plugins.plugins["sample@test"].enabled, Some(false));
    assert!(before.config_layer_stack.requirements().plugins.is_none());

    // The old project layer covered the old user's invalid value. The rebuilt config
    // is valid, but promotion tests the new project layers with the retained user layer.
    loader.0.lock().unwrap().clear();
    fixture
        .write("[mcp_servers.local]\ncommand = 'true'\n[plugins.\"sample@test\"]\nenabled = true");
    std::fs::write(
        fixture.home.path().join("requirements.toml"),
        "[mcp_servers]\n[features]\nmcp_tool_list_changed = true\n[plugins.\"sample@test\".mcp_servers]\n",
    )
    .unwrap();
    fixture.reload().await;
    let config = fixture.runtime_config().await;
    assert_eq!(config.plugins.plugins["sample@test"].enabled, Some(false));
    assert_eq!(
        config.config_layer_stack.effective_user_config(),
        before.config_layer_stack.effective_user_config()
    );
    assert!(!config.mcp_servers.get()["local"].enabled);
    let requirements = config.config_layer_stack.requirements();
    assert!(requirements.mcp_servers.is_some());
    assert!(requirements.plugins.is_some());
    assert!(requirements.feature_requirements.is_some());
    assert!(config.features.enabled(Feature::McpToolListChanged));

    fixture.reload().await;
    let config = fixture.runtime_config().await;
    // A later valid reload can apply the new user settings under the published policy.
    assert_eq!(
        config.config_layer_stack.effective_user_config().unwrap()["plugins"]["sample@test"]
            ["enabled"]
            .as_bool(),
        Some(true)
    );
    assert!(!config.mcp_servers.get()["local"].enabled);
    fixture.hooks.close().await;
}
#[tokio::test]
async fn closing_stops_future_refreshes() {
    let fixture = Fixture::new(vec![]).await;
    fixture.hooks.close().await;
    let before = fixture.hooks.runtime().current();
    fixture.write("[features]\ncodex_hooks = true");
    fixture.plugins.invalidate();
    tokio::task::yield_now().await;
    assert!(Arc::ptr_eq(&before, &fixture.hooks.runtime().current()));
}
#[derive(Default)]
struct GatedLoader {
    armed: AtomicBool,
    reject: AtomicBool,
    invalidate_on_load: Mutex<Option<Weak<PluginServices>>>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    loads: AtomicUsize,
}
impl ra_config::ThreadConfigLoader for GatedLoader {
    fn load(
        &self,
        _: ra_config::ThreadConfigContext,
    ) -> ra_config::ThreadConfigLoaderFuture<'_, Vec<ra_config::ThreadConfigSource>> {
        Box::pin(async {
            self.loads.fetch_add(1, Ordering::SeqCst);
            if self.armed.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            if let Some(plugins) = self
                .invalidate_on_load
                .lock()
                .unwrap()
                .as_ref()
                .and_then(Weak::upgrade)
            {
                plugins.invalidate();
            }
            if self.reject.load(Ordering::SeqCst) {
                return Err(ra_config::ThreadConfigLoadError::new(
                    ra_config::ThreadConfigLoadErrorCode::Internal,
                    None,
                    "test loader rejected the refresh",
                ));
            }
            Ok(vec![])
        })
    }
}
#[tokio::test]
async fn invalidation_during_load_retries_with_the_latest_owner() {
    let loader = Arc::new(GatedLoader::default());
    let fixture = Fixture::with_loader(vec![], loader.clone()).await;
    let allow = "[features]\ncodex_hooks = true\nplugins = true\n[plugins.\"sample@test\"]";
    install_plugin(fixture.home.path(), "1.0.0", "true");
    fixture.write(allow);
    fixture.reload().await;
    assert_eq!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .len(),
        1
    );
    let initial_loads = loader.loads.load(Ordering::SeqCst);
    loader.armed.store(true, Ordering::SeqCst);
    let plugins = fixture.plugins.clone();
    let response = tokio::spawn(async move { reload_user_config(&plugins).await });
    tokio::time::timeout(Duration::from_secs(5), loader.entered.notified())
        .await
        .unwrap();
    fixture.write(&format!("{allow}\n[plugins._default]\nenabled = false"));
    fixture.plugins.invalidate();
    loader.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), response)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loader.loads.load(Ordering::SeqCst), initial_loads + 2);
    assert!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .is_empty()
    );
    fixture.hooks.activate_turn().await;
    assert!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .is_empty()
    );
    fixture.hooks.close().await;
}
#[tokio::test]
async fn stale_reload_stops_after_four_attempts_and_is_not_replayed_by_invalidation() {
    let loader = Arc::new(GatedLoader::default());
    let fixture = Fixture::with_loader(vec![], loader.clone()).await;
    let initial_loads = loader.loads.load(Ordering::SeqCst);
    fixture.write(&section("SessionEnd", "true"));
    *loader.invalidate_on_load.lock().unwrap() = Some(Arc::downgrade(&fixture.plugins));
    tokio::time::timeout(Duration::from_secs(5), fixture.reload())
        .await
        .expect("the reload returns while every attempt is stale");
    assert_eq!(loader.loads.load(Ordering::SeqCst), initial_loads + 4);
    assert!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .is_empty()
    );

    *loader.invalidate_on_load.lock().unwrap() = None;
    fixture.plugins.invalidate();
    fixture.hooks.activate_turn().await;
    assert_eq!(loader.loads.load(Ordering::SeqCst), initial_loads + 4);
    assert!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .is_empty()
    );

    fixture.reload().await;
    assert_eq!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .len(),
        1
    );
    fixture.hooks.close().await;
}

fn install_plugin(home: &Path, version: &str, command: &str) {
    let source = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(source.path().join(".codex-plugin")).unwrap();
    std::fs::create_dir_all(source.path().join("hooks")).unwrap();
    std::fs::write(
        source.path().join(".codex-plugin/plugin.json"),
        format!(r#"{{"name":"sample","version":"{version}"}}"#),
    )
    .unwrap();
    std::fs::write(source.path().join("hooks/hooks.json"), serde_json::json!({"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":command}]}]}}).to_string()).unwrap();
    ra_coding::plugins::store::PluginStore::new(home.to_path_buf())
        .install(
            absolute(source.path()),
            ra_coding::plugins::PluginId::parse("sample@test").unwrap(),
        )
        .unwrap();
}
#[tokio::test]
async fn activation_discovers_external_plugins_and_toggles_apply_on_reload() {
    let fixture = Fixture::new(vec![]).await;
    fixture.write(
        "[features]\ncodex_hooks = true\nplugins = true\n[plugins.\"sample@test\"]\nenabled = true",
    );
    install_plugin(fixture.home.path(), "1.0.0", "true");
    fixture.reload().await;
    assert_eq!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .len(),
        1
    );
    let before = fixture.hooks.runtime().current();
    let generation = fixture.plugins.generation();
    install_plugin(fixture.home.path(), "2.0.0", "echo changed");
    fixture.hooks.activate_turn().await;
    assert_eq!(fixture.plugins.generation(), generation);
    assert!(!Arc::ptr_eq(&before, &fixture.hooks.runtime().current()));
    assert!(
        fixture.hooks.runtime().current().preview_session_end()[0]
            .source_path
            .to_string_lossy()
            .contains("2.0.0")
    );
    fixture
        .plugins
        .set_enabled("sample@test".into(), false)
        .await
        .unwrap();
    fixture.hooks.activate_turn().await;
    assert_eq!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .len(),
        1
    );
    fixture.reload().await;
    assert!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .is_empty()
    );
    fixture
        .plugins
        .set_enabled("sample@test".into(), true)
        .await
        .unwrap();
    fixture.reload().await;
    assert_eq!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .len(),
        1
    );
    fixture.hooks.close().await;
}
#[tokio::test]
async fn reload_preserves_running_background_handlers() {
    let fixture = Fixture::new(vec![]).await;
    let gate = fixture.home.path().join("release");
    let ready = fixture.home.path().join("ready");
    let completed = fixture.home.path().join("completed");
    fixture.write(&format!(
        "[features]\ncodex_hooks = true\n{}async = true\n",
        section(
            "UserPromptSubmit",
            &format!(
                "cat >/dev/null; touch '{}'; while [ ! -f '{}' ]; do sleep 0.01; done; touch '{}'",
                ready.display(),
                gate.display(),
                completed.display()
            )
        )
    ));
    fixture.reload().await;
    fixture
        .hooks
        .runtime()
        .current()
        .run_user_prompt_submit(ra_coding::hooks::UserPromptSubmitRequest {
            session_id: SessionId::new("refresh"),
            turn_id: "turn".into(),
            subagent: None,
            cwd: absolute(fixture.home.path()),
            transcript_path: None,
            model: "test".into(),
            permission_mode: "default".into(),
            prompt: "hello".into(),
        })
        .await;
    wait_file(&ready).await;
    fixture.write("[features]\ncodex_hooks = true");
    fixture.reload().await;
    std::fs::write(gate, "go").unwrap();
    wait_file(&completed).await;
    fixture.hooks.close().await;
}

#[tokio::test]
async fn refresh_during_a_sync_dispatch_updates_the_next_dispatch() {
    let fixture = Fixture::new(vec![]).await;
    let ready = fixture.home.path().join("sync-ready");
    let release = fixture.home.path().join("sync-release");
    let log = fixture.home.path().join("new-handler.log");
    fixture.write(&format!(
        "[features]\ncodex_hooks = true\n{}",
        section(
            "SessionEnd",
            &format!(
                "touch '{}'; while [ ! -f '{}' ]; do sleep 0.01; done",
                ready.display(),
                release.display()
            )
        )
    ));
    fixture.reload().await;
    let runtime = fixture.hooks.runtime().clone();
    let cwd = absolute(fixture.home.path());
    let running = tokio::spawn(async move {
        runtime
            .current()
            .run_session_end(ra_coding::hooks::SessionEndRequest {
                session_id: SessionId::new("refresh"),
                turn_id: "active".into(),
                cwd,
                transcript_path: None,
            })
            .await
    });
    wait_file(&ready).await;
    fixture.write(&format!(
        "[features]\ncodex_hooks = true\n{}",
        section("SessionEnd", &format!("echo fresh >> '{}'", log.display()))
    ));
    fixture.reload().await;
    assert!(!running.is_finished(), "the old dispatch remains in flight");
    fixture.end().await;
    assert_eq!(std::fs::read_to_string(log).unwrap().trim(), "fresh");
    std::fs::write(release, "go").unwrap();
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    fixture.hooks.close().await;
}

#[tokio::test]
async fn a_disabled_session_does_not_enable_hooks_after_a_user_config_write() {
    let fixture = Fixture::with_initial(
        vec![],
        Arc::new(NoopThreadConfigLoader),
        "[features]\ncodex_hooks = false",
    )
    .await;
    fixture.write(&format!(
        "[features]\ncodex_hooks = true\n{}",
        section("SessionEnd", "true")
    ));
    fixture.reload().await;
    assert!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .is_empty()
    );
    fixture.hooks.close().await;
}

struct ChangingLayers(std::sync::Mutex<Vec<ra_config::ConfigLayerEntry>>);
impl ra_config::ThreadConfigLoader for ChangingLayers {
    fn load(
        &self,
        _: ra_config::ThreadConfigContext,
    ) -> ra_config::ThreadConfigLoaderFuture<'_, Vec<ra_config::ThreadConfigSource>> {
        Box::pin(async { Ok(vec![]) })
    }
    fn load_config_layers(
        &self,
        _: ra_config::ThreadConfigContext,
    ) -> ra_config::ThreadConfigLoaderFuture<'_, Vec<ra_config::ConfigLayerEntry>> {
        Box::pin(async { Ok(self.0.lock().unwrap().clone()) })
    }
}

#[tokio::test]
async fn user_refresh_preserves_project_and_managed_hook_layers() {
    let output = tempfile::tempdir().unwrap();
    let log = output.path().join("layers.log");
    let layers = |version: &str| {
        vec![
            ra_config::ConfigLayerEntry::new(
                ra_config::ConfigLayerSource::Project {
                    dot_codex_folder: absolute(&output.path().join(".rusty-agent")),
                },
                toml::from_str(&section(
                    "SessionEnd",
                    &format!("echo project-{version} >> '{}'", log.display()),
                ))
                .unwrap(),
            ),
            ra_config::ConfigLayerEntry::new(
                ra_config::ConfigLayerSource::LegacyManagedConfigTomlFromFile {
                    file: absolute(&output.path().join("managed.toml")),
                },
                toml::from_str(&section(
                    "SessionEnd",
                    &format!("echo managed-{version} >> '{}'", log.display()),
                ))
                .unwrap(),
            ),
        ]
    };
    let loader = Arc::new(ChangingLayers(std::sync::Mutex::new(layers("initial"))));
    let fixture = Fixture::with_loader(vec![], loader.clone()).await;
    *loader.0.lock().unwrap() = layers("changed");
    fixture.write(&section(
        "SessionEnd",
        &format!("echo user-new >> '{}'", log.display()),
    ));
    fixture.reload().await;
    fixture.end().await;
    let contents = std::fs::read_to_string(log).unwrap();
    let mut lines: Vec<_> = contents.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["managed-initial", "project-initial", "user-new"]);
    fixture.hooks.close().await;
}

#[tokio::test]
async fn experimental_enablement_waits_for_the_loaded_thread_refresh() {
    use ra_protocol::server::protocol::{
        ExperimentalFeatureEnablementSetParams, PluginManagementRequest,
    };

    let loader = Arc::new(GatedLoader::default());
    let fixture = Fixture::with_loader(vec![], loader.clone()).await;
    let control = fixture.plugins.protocol_adapter();
    let changes = fixture.plugins.subscribe();
    let generation = fixture.hooks.refresh_generation_for_test().await;
    let loads = loader.loads.load(Ordering::SeqCst);
    let no_op = PluginManagementRequest::ExperimentalFeatureEnablementSet(
        ExperimentalFeatureEnablementSetParams::default(),
    );
    assert_eq!(
        control.handle(no_op).await.unwrap(),
        serde_json::json!({"enablement": {}})
    );
    assert_eq!(
        fixture.hooks.refresh_generation_for_test().await,
        generation
    );
    assert_eq!(loader.loads.load(Ordering::SeqCst), loads);
    assert!(!changes.has_changed().unwrap());

    fixture.write(&format!(
        "[features]\ncodex_hooks = true\n{}",
        section("SessionEnd", "true")
    ));
    loader.armed.store(true, Ordering::SeqCst);
    let request = PluginManagementRequest::ExperimentalFeatureEnablementSet(
        ExperimentalFeatureEnablementSetParams {
            enablement: [("auth_elicitation".to_owned(), false)].into(),
        },
    );
    let mut response = tokio::spawn(async move { control.handle(request).await });
    tokio::time::timeout(Duration::from_secs(5), loader.entered.notified())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut response)
            .await
            .is_err()
    );
    loader.release.notify_one();
    let response = tokio::time::timeout(Duration::from_secs(5), response)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        response,
        serde_json::json!({"enablement": {"auth_elicitation": false}})
    );
    assert_eq!(
        fixture
            .hooks
            .runtime()
            .current()
            .preview_session_end()
            .len(),
        1
    );
    fixture.hooks.close().await;
}
