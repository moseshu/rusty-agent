// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Connection readiness captured with each thread's MCP projection.
//!
//! Rusty notifies the thread when a deferred startup finishes.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use futures::future::{BoxFuture, FutureExt, Shared};
use ra_executor::{Environment, EnvironmentManager, ExecServerError};
use ra_protocol::server::protocol::TurnEnvironmentParams;
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;

use super::{ExecutorMcpSelection, ThreadMcpDiscovery};

#[derive(Clone, Copy)]
pub(crate) enum StartupRetry {
    Reuse,
    AfterSelectionUpdate,
    OnNewTurn,
}

impl StartupRetry {
    fn should_restart(self, error: &ExecServerError) -> bool {
        match self {
            Self::Reuse => false,
            Self::AfterSelectionUpdate => true,
            Self::OnNewTurn => error.is_retryable_preparation_error(),
        }
    }
}

type StartupResult = Result<(), Arc<ExecServerError>>;
type StartupAttempt = Shared<BoxFuture<'static, StartupResult>>;

#[derive(Default)]
pub(crate) struct ExecutorStartups {
    attempts: Mutex<HashMap<String, ExecutorStartup>>,
}

struct ExecutorStartup {
    environment: Arc<Environment>,
    attempt: StartupAttempt,
    task: Option<AbortOnDropHandle<()>>,
}

impl ExecutorStartups {
    pub(crate) async fn resolve(
        &self,
        manager: &EnvironmentManager,
        environments: &[TurnEnvironmentParams],
        deferred: bool,
        retry: StartupRetry,
    ) {
        let attempts = {
            let mut attempts = self.attempts.lock().unwrap_or_else(PoisonError::into_inner);
            environments
                .iter()
                .filter_map(|selection| {
                    let id = &selection.environment_id;
                    let environment = manager.get_environment(id)?;
                    if environment.has_connected_once() {
                        return None;
                    }
                    let initial = || {
                        let restart = environment.readiness_result().is_some_and(|result| {
                            result.is_err_and(|error| retry.should_restart(&error))
                        });
                        ExecutorStartup::new(id.clone(), Arc::clone(&environment), restart)
                    };
                    let startup = attempts.entry(id.clone()).or_insert_with(&initial);
                    if !Arc::ptr_eq(&startup.environment, &environment) {
                        *startup = initial();
                    } else if let Some(Err(error)) = startup.attempt.peek()
                        && retry.should_restart(error)
                    {
                        *startup = ExecutorStartup::new(id.clone(), environment, true);
                    }
                    if deferred {
                        if startup.task.is_none() && startup.attempt.peek().is_none() {
                            let attempt = startup.attempt.clone();
                            startup.task = Some(AbortOnDropHandle::new(tokio::spawn(async move {
                                let _ = attempt.await;
                            })));
                        }
                        None
                    } else {
                        Some(startup.attempt.clone())
                    }
                })
                .collect::<Vec<_>>()
        };
        futures::future::join_all(attempts).await;
    }
}

impl ExecutorStartup {
    fn new(id: String, environment: Arc<Environment>, retry: bool) -> Self {
        let executor = Arc::clone(&environment);
        let attempt = async move {
            let result = if retry {
                executor.retry_initial_connection().await
            } else {
                executor.wait_for_initial_connection().await
            };
            result.map_err(|error| {
                tracing::warn!(%id, %error, "selected executor failed to start");
                Arc::new(error)
            })
        }
        .boxed()
        .shared();
        Self {
            environment,
            attempt,
            task: None,
        }
    }
}

#[derive(Default)]
pub(crate) struct ExecutorMcpReadiness {
    bindings: HashMap<String, ExecutorBinding>,
}

struct ExecutorBinding {
    connection: watch::Receiver<bool>,
    ready: bool,
}

impl ExecutorMcpReadiness {
    pub(crate) fn capture(
        discovery: &ThreadMcpDiscovery,
        selection: &ExecutorMcpSelection,
    ) -> Self {
        let mut bindings = HashMap::new();
        if !discovery.capabilities.isolated {
            for selected in &selection.environments {
                let id = &selected.environment_id;
                let Some(environment) = discovery.capabilities.manager.get_environment(id) else {
                    continue;
                };
                let Some(connection) = environment.subscribe_initial_connection() else {
                    continue;
                };
                let ready = *connection.borrow();
                bindings.insert(id.clone(), ExecutorBinding { connection, ready });
            }
        }
        Self { bindings }
    }

    pub(super) fn is_ready(&self, environment_id: &str) -> bool {
        environment_id == ra_executor::LOCAL_ENVIRONMENT_ID
            || self
                .bindings
                .get(environment_id)
                .is_some_and(|binding| binding.ready)
    }

    pub(crate) fn changed(&self) -> bool {
        self.bindings
            .values()
            .any(|binding| !binding.ready && *binding.connection.borrow())
    }

    pub(crate) fn sync_watchers(
        &self,
        deferred: bool,
        watchers: &mut HashMap<String, AbortOnDropHandle<()>>,
        changes: &watch::Sender<()>,
    ) {
        if !deferred {
            watchers.clear();
            return;
        }
        watchers.retain(|id, _| self.bindings.get(id).is_some_and(|binding| !binding.ready));
        for (id, binding) in &self.bindings {
            if binding.ready {
                continue;
            }
            watchers.entry(id.clone()).or_insert_with(|| {
                AbortOnDropHandle::new(tokio::spawn(watch_executor(
                    binding.connection.clone(),
                    changes.clone(),
                )))
            });
        }
    }
}

async fn watch_executor(mut connection: watch::Receiver<bool>, changes: watch::Sender<()>) {
    if connection.wait_for(|ready| *ready).await.is_ok() {
        changes.send_replace(());
    }
}
