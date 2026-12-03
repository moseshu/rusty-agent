// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Invalidates discovered skills when watched skill roots change on disk.
//!
//! The source sends `skills/changed` straight to the app-server client. Here the watcher bumps a
//! generation that the protocol server forwards as the same notification, because the watcher
//! lives with the product services rather than with the connection.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ra_executor::EnvironmentManager;
use ra_file_watcher::{
    FileWatcher, FileWatcherSubscriber, Receiver, ThrottledWatchReceiver, WatchPath,
    WatchRegistration,
};
use ra_paths::AbsolutePathBuf;
use ra_protocol::server::protocol::TurnEnvironmentParams;
use tokio::sync::watch;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::warn;

use crate::config::Config;
use crate::plugins::PluginsManager;
use crate::skills::{HostSkillsLoadInput, HostSkillsService, system_cache_root_dir};

/// How long changes coalesce before one `skills/changed` notification.
pub(crate) const WATCHER_THROTTLE_INTERVAL: Duration = Duration::from_secs(10);

pub(crate) struct SkillsWatcher {
    subscriber: FileWatcherSubscriber,
    runtime_extra_roots_registration: Mutex<WatchRegistration>,
    // The source also cancels on app-server shutdown; here the owning services' drop does.
    _shutdown_drop_guard: DropGuard,
}

impl SkillsWatcher {
    /// Starts watching; each throttled batch outside the system skills cache clears the skill
    /// cache and advances `changes`.
    pub(crate) fn new(
        skills_service: Arc<HostSkillsService>,
        codex_home: &AbsolutePathBuf,
        changes: watch::Sender<u64>,
        throttle_interval: Duration,
    ) -> Arc<Self> {
        let file_watcher = match FileWatcher::new() {
            Ok(file_watcher) => Arc::new(file_watcher),
            Err(err) => {
                warn!("failed to initialize skills file watcher: {err}");
                Arc::new(FileWatcher::noop())
            }
        };
        let (subscriber, rx) = file_watcher.add_subscriber();
        let shutdown_token = CancellationToken::new();
        let shutdown_drop_guard = shutdown_token.clone().drop_guard();
        let system_skills_root = system_cache_root_dir(codex_home);
        Self::spawn_event_loop(
            rx,
            skills_service,
            system_skills_root,
            changes,
            throttle_interval,
            shutdown_token.child_token(),
        );
        Arc::new(Self {
            subscriber,
            runtime_extra_roots_registration: Mutex::new(WatchRegistration::default()),
            _shutdown_drop_guard: shutdown_drop_guard,
        })
    }

    /// Replaces the watched runtime extra roots set by `skills/extraRoots/set`.
    pub(crate) fn register_runtime_extra_roots(&self, extra_roots: &[AbsolutePathBuf]) {
        let roots = extra_roots
            .iter()
            .map(|root| WatchPath {
                path: root.clone().into_path_buf(),
                recursive: true,
            })
            .collect();
        let registration = self.subscriber.register_paths(roots);
        let mut guard = self
            .runtime_extra_roots_registration
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = registration;
    }

    /// Watches a loaded thread's skill roots in its first environment while the returned
    /// registration lives. Remote and unknown environments are not watched.
    pub(crate) async fn register_thread_config(
        &self,
        config: &Config,
        skills_service: &HostSkillsService,
        plugins_manager: &PluginsManager,
        environment_manager: &EnvironmentManager,
        environments: &[TurnEnvironmentParams],
    ) -> WatchRegistration {
        let Some(environment_selection) = environments.first() else {
            return WatchRegistration::default();
        };
        let Some(environment) =
            environment_manager.get_environment(&environment_selection.environment_id)
        else {
            warn!(
                "failed to register skills watcher for unknown environment `{}`",
                environment_selection.environment_id
            );
            return WatchRegistration::default();
        };
        if environment.is_remote() {
            return WatchRegistration::default();
        }

        let plugins_input = config.plugins_config_input();
        let plugin_outcome = plugins_manager.plugins_for_config(&plugins_input).await;
        let skills_input = HostSkillsLoadInput::new(
            config.cwd.clone(),
            plugin_outcome.effective_plugin_skill_roots(),
            config.config_layer_stack.clone(),
        );
        let roots = skills_service
            .watchable_skill_root_paths(&skills_input, environment.get_filesystem())
            .await
            .into_iter()
            .map(|path| WatchPath {
                path: path.into_path_buf(),
                recursive: true,
            })
            .collect();
        self.subscriber.register_paths(roots)
    }

    fn spawn_event_loop(
        rx: Receiver,
        skills_service: Arc<HostSkillsService>,
        system_skills_root: AbsolutePathBuf,
        changes: watch::Sender<u64>,
        throttle_interval: Duration,
        shutdown_token: CancellationToken,
    ) {
        let mut rx = ThrottledWatchReceiver::new(rx, throttle_interval);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            warn!("skills watcher listener skipped: no Tokio runtime available");
            return;
        };
        handle.spawn(async move {
            loop {
                let event = tokio::select! {
                    () = shutdown_token.cancelled() => break,
                    event = rx.recv() => event,
                };
                let Some(event) = event else {
                    break;
                };
                // The legacy user-skills root contains `.system` and is watched recursively.
                if event
                    .paths
                    .iter()
                    .all(|path| path.starts_with(system_skills_root.as_path()))
                {
                    continue;
                }
                skills_service.clear_cache();
                changes.send_modify(|generation| *generation = generation.wrapping_add(1));
            }
        });
    }
}
