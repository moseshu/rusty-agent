// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Reconciles an authoritative installed-plugin snapshot and trusts new listed workspace hooks.

use super::loader::{
    PRODUCT_TARGET_CURATED_MARKETPLACE, load_plugin_apps_from_manifest, load_plugin_hooks,
    load_plugin_mcp_servers_from_manifest_with_format, marketplace_is_eligible_for_target,
    plugin_skill_roots,
};
use super::manifest::PluginManifestFormat;
use super::plugin_bundle_archive::unpack_plugin_bundle_tar_gz;
use super::store::PluginStore;
use super::{PluginId, PluginServices};
use anyhow::{Context, Result, ensure};
use ra_paths::AbsolutePathBuf;
use ra_protocol::server::PluginConfigQueue;
use ra_protocol::server::protocol::{
    ConfigBatchWriteParams, ConfigEdit, MergeStrategy, PluginReconcileChangedPlugin,
    PluginReconcileResponse,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::sync::{Arc, Mutex as StdMutex, OnceLock, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

pub(crate) const WORKSPACE_MARKETPLACE: &str = "workspace-directory";
pub(crate) const GLOBAL_MARKETPLACE: &str = "openai-curated-remote";
const MAX_COMPRESSED_BYTES: usize = 100 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
const WAIT_TIMEOUT: Duration = Duration::from_mins(2);

/// Catalog scope determines the cache namespace and the hook trust policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InstalledPluginScope {
    /// Workspace-directory bundle.
    Workspace,
    /// Global curated bundle.
    ///
    /// The current API-key product target ignores these rows and removes existing Global
    /// bundles from the cache during a successful synchronization.
    Global,
}

impl InstalledPluginScope {
    fn marketplace_name(self) -> &'static str {
        match self {
            Self::Workspace => WORKSPACE_MARKETPLACE,
            Self::Global => GLOBAL_MARKETPLACE,
        }
    }
}

/// How a workspace bundle is shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InstalledPluginDiscoverability {
    /// Visible in the workspace directory.
    Listed,
    /// Shared privately.
    Private,
    /// Available through an unlisted share.
    Unlisted,
}

/// One row of an authoritative installed-plugin snapshot supplied by the host.
#[derive(Debug, Clone)]
pub struct InstalledPluginBundle {
    id: String,
    name: String,
    version: String,
    enabled: bool,
    scope: InstalledPluginScope,
    discoverability: Option<InstalledPluginDiscoverability>,
}

impl InstalledPluginBundle {
    /// Creates an installed release with no discoverability metadata.
    #[must_use]
    pub fn new(
        id: String,
        name: String,
        version: String,
        enabled: bool,
        scope: InstalledPluginScope,
    ) -> Self {
        Self {
            id,
            name,
            version,
            enabled,
            scope,
            discoverability: None,
        }
    }

    /// Records catalog-owned workspace discovery metadata.
    #[must_use]
    pub const fn with_discoverability(
        mut self,
        discoverability: InstalledPluginDiscoverability,
    ) -> Self {
        self.discoverability = Some(discoverability);
        self
    }

    /// Stable catalog identity used in failure reports.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Plugin manifest name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Release version used as its cache version.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Whether this installed plugin is enabled.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    /// Cache namespace of this release.
    #[must_use]
    pub const fn scope(&self) -> InstalledPluginScope {
        self.scope
    }

    /// Discovery policy reported by the workspace catalog.
    #[must_use]
    pub const fn discoverability(&self) -> Option<InstalledPluginDiscoverability> {
        self.discoverability
    }
}

/// Trusted host transport for installed-plugin metadata and bundle bytes.
///
/// The host owns admission and the transport's authentication. Keep this source fixed for the
/// lifetime of the services. Its snapshot must be authoritative across both managed namespaces.
/// The API-key product target ignores Global rows before validating the snapshot.
/// Clients of the app server cannot supply bundle locations or claim workspace trust.
#[async_trait::async_trait]
pub trait InstalledPluginSource: Send + Sync {
    /// Fetches the complete installed snapshot, including disabled releases.
    async fn installed_plugins(&self) -> std::io::Result<Vec<InstalledPluginBundle>>;

    /// Fetches the tar.gz for this release. Bound transport reads by `max_bytes`.
    async fn download_bundle(
        &self,
        plugin: &InstalledPluginBundle,
        max_bytes: usize,
    ) -> std::io::Result<Vec<u8>>;
}

pub(super) struct InstalledPluginSync {
    source: Arc<dyn InstalledPluginSource>,
    gate: Arc<Semaphore>,
    previous: Mutex<Option<HashMap<String, bool>>>,
}

impl InstalledPluginSync {
    pub(super) fn new(home: &AbsolutePathBuf, source: Arc<dyn InstalledPluginSource>) -> Self {
        static GATES: OnceLock<StdMutex<HashMap<AbsolutePathBuf, Weak<Semaphore>>>> =
            OnceLock::new();
        let home = home.canonicalize().unwrap_or_else(|_| home.clone());
        let mut gates = GATES
            .get_or_init(StdMutex::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        gates.retain(|_, gate| gate.strong_count() > 0);
        let gate = gates.get(&home).and_then(Weak::upgrade).unwrap_or_else(|| {
            let gate = Arc::new(Semaphore::new(1));
            gates.insert(home, Arc::downgrade(&gate));
            gate
        });
        Self {
            source,
            gate,
            previous: Mutex::default(),
        }
    }
}

#[derive(Default)]
struct InstalledBundleChanges {
    response: PluginReconcileResponse,
    refresh: bool,
    materialized: BTreeMap<String, AbsolutePathBuf>,
}

impl PluginServices {
    pub(super) fn start_installed_bundle_sync(self: &Arc<Self>, queue: Option<PluginConfigQueue>) {
        let Some(sync) = &self.installed_plugin_sync else {
            return;
        };
        let Ok(permit) = Arc::clone(&sync.gate).try_acquire_owned() else {
            return;
        };
        let services = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(error) =
                Box::pin(services.sync_and_refresh_installed_bundles(permit, queue, true)).await
            {
                tracing::warn!(%error, "installed plugin bundle sync failed");
            }
        });
    }

    pub(super) async fn reconcile_installed_bundles(
        self: &Arc<Self>,
        queue: Option<PluginConfigQueue>,
    ) -> Result<PluginReconcileResponse> {
        let Some(sync) = &self.installed_plugin_sync else {
            return Ok(PluginReconcileResponse::default());
        };
        let permit = tokio::time::timeout(WAIT_TIMEOUT, Arc::clone(&sync.gate).acquire_owned())
            .await
            .context("timed out waiting for another installed plugin cache mutation; retry")??;
        let services = Arc::clone(self);
        tokio::spawn(async move {
            Box::pin(services.sync_and_refresh_installed_bundles(permit, queue, false)).await
        })
        .await
        .context("installed plugin sync task failed")?
    }

    async fn sync_and_refresh_installed_bundles(
        self: Arc<Self>,
        permit: OwnedSemaphorePermit,
        queue: Option<PluginConfigQueue>,
        background: bool,
    ) -> Result<PluginReconcileResponse> {
        let changes = Box::pin(self.sync_installed_bundles()).await;
        drop(permit);
        let InstalledBundleChanges {
            response,
            refresh,
            materialized,
        } = changes?;
        if refresh && background {
            // Loaded threads reconcile this source change independently of the config queue.
            self.invalidate();
        }
        let trust = if materialized.is_empty() {
            Ok(())
        } else {
            let services = Arc::clone(&self);
            let work = async move {
                Box::pin(services.trust_materialized_workspace_hooks(materialized)).await
            };
            match queue {
                Some(queue) => queue
                    .run(work)
                    .await
                    .map_err(|error| anyhow::anyhow!("{}", error.message()))
                    .and_then(std::convert::identity),
                None => work.await,
            }
        };
        if refresh && !background {
            self.refresh_plugin_sources().await;
        }
        trust.context("failed to trust materialized plugin hooks")?;
        Ok(response)
    }

    async fn sync_installed_bundles(&self) -> Result<InstalledBundleChanges> {
        let config = self.config_manager.load_latest_config().await?;
        if !config.plugins_config_input().plugins_enabled {
            return Ok(InstalledBundleChanges::default());
        }
        let sync = self
            .installed_plugin_sync
            .as_ref()
            .context("sync requires an installed plugin source")?;
        let mut previous = sync.previous.lock().await;
        let mut rows = sync.source.installed_plugins().await?;
        // Apply the target policy before validating catalog names. The stale scan still
        // includes caches for all managed marketplaces.
        rows.retain(|plugin| {
            marketplace_is_eligible_for_target(
                plugin.scope.marketplace_name(),
                PRODUCT_TARGET_CURATED_MARKETPLACE,
            )
        });
        let plugins = validate_snapshot(rows)?;
        let store = PluginStore::try_new(self.config_manager.home().to_path_buf())?;
        let mut active = HashMap::new();
        let mut materialized = BTreeMap::new();
        let mut failed = BTreeSet::new();
        let mut failed_materialization = BTreeSet::new();
        let mut changes = BTreeMap::new();
        for (key, (id, plugin)) in &plugins {
            let cached = store.active_plugin_version(id);
            let enabled_changed = previous.as_ref().is_some_and(|previous| {
                previous.get(key).copied().unwrap_or_default() != plugin.enabled
            });
            if cached.as_deref() == Some(plugin.version.trim()) {
                if let Err(error) = write_cached_identity(&store, id, &plugin.id).await {
                    tracing::warn!(id = %plugin.id, %error, "failed to persist cached plugin identity");
                    failed.insert(plugin.id.clone());
                }
                if enabled_changed {
                    changes.insert(key.clone(), capabilities(&store, id).await);
                }
            } else {
                let mut affected = capabilities(&store, id).await;
                match materialize(sync.source.as_ref(), &store, id, plugin).await {
                    Ok(()) => {
                        combine(&mut affected, &capabilities(&store, id).await);
                        changes.insert(key.clone(), affected);
                        if plugin.scope == InstalledPluginScope::Workspace
                            && plugin.discoverability
                                == Some(InstalledPluginDiscoverability::Listed)
                        {
                            materialized
                                .insert(key.clone(), store.plugin_root(id, plugin.version.trim()));
                        }
                    }
                    Err(error) => {
                        tracing::warn!(id = %plugin.id, %error, "failed to materialize installed plugin bundle");
                        failed.insert(plugin.id.clone());
                        failed_materialization.insert(plugin.id.clone());
                        if cached.is_some() && enabled_changed {
                            changes.insert(key.clone(), affected);
                        }
                    }
                }
            }
            if store.is_installed(id) {
                active.insert(key.clone(), plugin.enabled);
            }
        }
        let mut stale = cached_managed_bundles(&store);
        if let Some(previous) = previous.as_ref() {
            stale.extend(previous.keys().cloned());
        }
        for key in stale {
            if plugins.contains_key(&key) {
                continue;
            }
            let id = PluginId::parse(&key)?;
            if store.is_installed(&id) {
                changes.insert(key, capabilities(&store, &id).await);
            }
            if let Err(error) = store.uninstall(&id) {
                tracing::warn!(plugin = %id.as_key(), %error, "failed to remove stale installed plugin bundle");
            }
        }
        let refresh = previous.as_ref() != Some(&active) || !changes.is_empty();
        if refresh {
            self.plugins.publish_installed_bundles(active.clone());
        }
        *previous = Some(active);

        Ok(InstalledBundleChanges {
            response: PluginReconcileResponse {
                changed_plugins: changes.into_values().collect(),
                failed_remote_plugin_ids: failed.into_iter().collect(),
                failed_materialization_remote_plugin_ids: failed_materialization
                    .into_iter()
                    .collect(),
            },
            refresh,
            materialized,
        })
    }

    async fn trust_materialized_workspace_hooks(
        &self,
        materialized: BTreeMap<String, AbsolutePathBuf>,
    ) -> Result<()> {
        let _write = self.writes.lock().await;
        let config = self.config_manager.load_latest_config().await?;
        let plugins = self
            .plugins
            .plugins_for_config(&config.plugins_config_input())
            .await;
        let mut hooks_config = config.hooks_config(&plugins);
        hooks_config.feature_enabled = true;
        let hooks =
            tokio::task::spawn_blocking(move || crate::hooks::list_hooks(hooks_config)).await?;
        if !hooks.warnings.is_empty() {
            tracing::warn!(warnings = ?hooks.warnings, "hook discovery reported warnings while trusting installed plugins");
        }
        let edits = hooks
            .hooks
            .into_iter()
            .filter(|hook| {
                hook.plugin_id
                    .as_ref()
                    .and_then(|id| materialized.get(id))
                    .is_some_and(|root| hook.source_path.as_path().starts_with(root.as_path()))
            })
            .map(|hook| {
                let hook_key = hook.key.replace('\\', "\\\\").replace('"', "\\\"");
                ConfigEdit {
                    key_path: format!(r#"hooks.state."{hook_key}".trusted_hash"#),
                    value: serde_json::json!(hook.current_hash),
                    merge_strategy: MergeStrategy::Replace,
                }
            })
            .collect::<Vec<_>>();
        if !edits.is_empty() {
            self.batch_write_config_locked(ConfigBatchWriteParams {
                edits,
                file_path: None,
                expected_version: None,
                reload_user_config: true,
            })
            .await
            .context("failed to write hook trust")?;
        }
        Ok(())
    }
}

fn validate_snapshot(
    rows: Vec<InstalledPluginBundle>,
) -> Result<BTreeMap<String, (PluginId, InstalledPluginBundle)>> {
    let mut plugins = BTreeMap::new();
    let mut ids = BTreeSet::new();
    for plugin in rows {
        let id = PluginId::new(
            plugin.name.clone(),
            plugin.scope.marketplace_name().to_owned(),
        )?;
        ensure!(
            !plugin.id.trim().is_empty() && ids.insert(plugin.id.trim().to_owned()),
            "invalid or duplicate catalog plugin ID"
        );
        ensure!(
            !plugins.contains_key(&id.as_key()),
            "duplicate installed plugin cache key"
        );
        plugins.insert(id.as_key(), (id, plugin));
    }
    Ok(plugins)
}

fn cached_managed_bundles(store: &PluginStore) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for marketplace in [WORKSPACE_MARKETPLACE, GLOBAL_MARKETPLACE] {
        let Ok(entries) = std::fs::read_dir(store.root().as_path().join(marketplace)) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string()
                && let Ok(id) = PluginId::new(name, marketplace.to_owned())
            {
                ids.insert(id.as_key());
            }
        }
    }
    ids
}

async fn materialize(
    source: &dyn InstalledPluginSource,
    store: &PluginStore,
    id: &PluginId,
    plugin: &InstalledPluginBundle,
) -> Result<()> {
    let version = plugin.version.trim().to_owned();
    super::installed::validate_plugin_version_segment(&version).map_err(anyhow::Error::msg)?;
    let bytes = source.download_bundle(plugin, MAX_COMPRESSED_BYTES).await?;
    ensure!(
        bytes.len() <= MAX_COMPRESSED_BYTES,
        "compressed plugin bundle exceeds its byte limit"
    );
    let store = store.clone();
    let id = id.clone();
    let catalog_id = plugin.id.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let staging = tempfile::tempdir()?;
        unpack_plugin_bundle_tar_gz(&bytes, staging.path(), MAX_EXTRACTED_BYTES)?;
        ensure!(
            super::manifest::load_plugin_manifest(staging.path()).is_some(),
            "installed bundle is missing a valid plugin manifest at its root"
        );
        let root = AbsolutePathBuf::from_absolute_path(staging.path())?;
        store.install_with_version(root, id.clone(), version)?;
        persist_identity(&store, &id, &catalog_id)
    })
    .await
    .context("plugin bundle installation task failed")?
}

async fn write_cached_identity(
    store: &PluginStore,
    plugin: &PluginId,
    catalog_id: &str,
) -> Result<()> {
    let store = store.clone();
    let plugin = plugin.clone();
    let catalog_id = catalog_id.to_owned();
    tokio::task::spawn_blocking(move || persist_identity(&store, &plugin, &catalog_id)).await?
}

fn persist_identity(store: &PluginStore, plugin: &PluginId, catalog_id: &str) -> Result<()> {
    let base = store.plugin_base_root(plugin);
    let path = base.as_path().join(".codex-remote-plugin-install.json");
    let mut contents = serde_json::to_vec_pretty(&serde_json::json!({
        "schema_version": 1,
        "remote_plugin_id": catalog_id.trim(),
    }))?;
    contents.push(b'\n');
    if std::fs::read(&path).is_ok_and(|current| current == contents) {
        return Ok(());
    }
    let mut file = tempfile::NamedTempFile::new_in(base.as_path())?;
    file.write_all(&contents)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

async fn capabilities(store: &PluginStore, id: &PluginId) -> PluginReconcileChangedPlugin {
    let mut change = PluginReconcileChangedPlugin {
        id: id.as_key(),
        ..Default::default()
    };
    let Some(root) = store.active_plugin_root(id) else {
        return change;
    };
    let Some(loaded) = store.manifest_cache.load(root.as_path()) else {
        return change;
    };
    let paths = &loaded.manifest.paths;
    change.has_skills = !plugin_skill_roots(&root, paths, loaded.format).is_empty();
    change.has_mcps = !load_plugin_mcp_servers_from_manifest_with_format(
        root.as_path(),
        paths,
        None,
        None,
        loaded.format,
    )
    .await
    .is_empty();
    change.has_apps = !load_plugin_apps_from_manifest(root.as_path(), paths)
        .await
        .is_empty();
    if loaded.format == PluginManifestFormat::Legacy {
        let (sources, _) = load_plugin_hooks(&root, id, &store.plugin_data_root(id), paths);
        change.has_hooks = !crate::hooks::plugin_hook_declarations(&sources).is_empty();
    }
    change
}

fn combine(old: &mut PluginReconcileChangedPlugin, new: &PluginReconcileChangedPlugin) {
    old.has_mcps |= new.has_mcps;
    old.has_apps |= new.has_apps;
    old.has_hooks |= new.has_hooks;
    old.has_skills |= new.has_skills;
}
