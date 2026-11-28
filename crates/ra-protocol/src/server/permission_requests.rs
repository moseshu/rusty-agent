//! The permission requests a thread's product makes of its client: the `RequestPermissions` arm of
//! Codex's `apply_bespoke_event_handling` and its `on_request_permissions_response`.
//!
//! Codex's permission profile belongs to its coding product, so the request is made by the product
//! rather than by a tool of the framework's. Every loaded thread hands its product a
//! [`ThreadServerRequests`] (see [`ThreadSettingsAdapter::attach_server_requests`]); a request made
//! through it is queued for the thread listener, which drops it if the call or its turn is gone,
//! keeps the thread waiting on approval, and sends `item/permissions/requestApproval`. A task of
//! its own then waits for the answer, reports the request resolved, stops waiting, and reads the
//! answer as Codex reads it (see [`super::answers`]). A grant naming a path that is not an absolute
//! local path fails the turn: the thread's connections are sent Codex's error and the turn is
//! interrupted, as Codex's handler does when it cannot localize a granted path.
//!
//! # Differences from Codex
//!
//! - Codex's session raises the request as an event that is kept out of its rollout; host events
//!   here are always recorded, so the request travels as an ephemeral listener command, as the
//!   questions of `request_user_input` do.
//! - A granted path is localized as an absolute native path, `~` naming the home directory;
//!   Codex's fallback to `file:` URIs is not ported.
//!
//! [`ThreadSettingsAdapter::attach_server_requests`]: super::ThreadSettingsAdapter::attach_server_requests

use std::{fmt, sync::Arc};

use ra_core::{item::Message, session::SessionId};
use ra_runtime::{
    runner::RunConfig,
    thread::{AgentThreadBuilder, ThreadEvent, WeakAgentThread},
};
use tokio::sync::{Mutex, mpsc, oneshot};

use super::{
    answers::{
        command_execution_approval_decision, mcp_elicitation_answer, request_permissions_response,
    },
    approvals::ReviewDecision,
    outgoing::{OutgoingMessageSender, ServerNotification, ThreadScopedOutgoingMessageSender},
    protocol::{
        AdditionalFileSystemPermissions, CommandExecutionRequestApprovalParams, ERROR_METHOD,
        ErrorNotification, FileSystemPath, McpServerElicitationRequestParams,
        McpServerElicitationRequestResponse, PermissionsRequestApprovalParams,
        PermissionsRequestApprovalResponse, ServerRequestPayload, TurnError, WARNING_METHOD,
        WarningNotification,
    },
    settings_adapter::ThreadSettingsAdapter,
    thread_manager::LoadedThread,
    thread_state::{ThreadListenerCommand, ThreadState},
    thread_status::ThreadWatchManager,
};

/// A loaded thread's way of asking its client: what Codex's session reaches its app server through.
#[derive(Clone)]
pub struct ThreadServerRequests {
    thread: WeakAgentThread,
    events: mpsc::UnboundedSender<ThreadEvent>,
    outgoing: Arc<OutgoingMessageSender>,
    thread_id: SessionId,
    /// The spawned agent of the thread's tree the requests are made for, when not the thread.
    spawned: Option<SessionId>,
    full_access_form_input: bool,
}

impl fmt::Debug for ThreadServerRequests {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ThreadServerRequests")
            .field("thread_id", &self.thread_id)
            .finish_non_exhaustive()
    }
}

impl ThreadServerRequests {
    pub(crate) fn new(
        outgoing: &Arc<OutgoingMessageSender>,
        thread_id: &SessionId,
        events: mpsc::UnboundedSender<ThreadEvent>,
        thread: WeakAgentThread,
    ) -> Self {
        Self {
            thread,
            events,
            outgoing: Arc::clone(outgoing),
            thread_id: thread_id.clone(),
            spawned: None,
            full_access_form_input: false,
        }
    }

    /// The requests of the spawned agent `session_id` of this thread's tree: Codex's spawned thread
    /// asks the client as a thread of its own. Its requests name the agent's thread and its running
    /// run, go to this thread's connections as the agent's own — as spawned approvals already do —
    /// and are withdrawn once that run ends.
    #[must_use]
    pub fn for_spawned_agent(&self, session_id: SessionId) -> Self {
        Self {
            spawned: Some(session_id),
            ..self.clone()
        }
    }

    /// Whether this user thread can prompt for standard form input under full access.
    #[must_use]
    pub fn full_access_form_input(&self) -> bool {
        self.spawned.is_none() && self.full_access_form_input
    }

    /// The thread the requests are made for.
    #[must_use]
    pub fn thread_id(&self) -> &str {
        self.spawned.as_ref().unwrap_or(&self.thread_id).as_str()
    }

    /// The running turn and the settings its next step runs with: what Codex's
    /// `active_turn_context_and_strict_auto_review` reads, so a decision made while the turn runs
    /// follows a mid-turn settings change. `None` while no turn runs. For a spawned agent, its
    /// running run, whatever the thread's own turn is doing.
    #[must_use]
    pub fn running_turn(&self) -> Option<(String, RunConfig)> {
        let thread = self.thread.upgrade()?;
        if let Some(session_id) = &self.spawned {
            let (run_id, config) = thread.agent_control()?.running_run(session_id)?;
            return Some((run_id.as_str().to_owned(), config));
        }
        let turn_id = thread.active_turn_id()?;
        let config = thread.turn_config(&turn_id)?;
        Some((turn_id, config))
    }

    /// Reads the active turn's policy or the owning thread's defaults between turns.
    #[must_use]
    pub fn mcp_elicitation_context(&self) -> Option<(Option<String>, RunConfig)> {
        if let Some((turn, config)) = self.running_turn() {
            return Some((Some(turn), config));
        }
        if self.spawned.is_some() {
            return None;
        }
        self.thread
            .upgrade()
            .map(|thread| (None, thread.run_config()))
    }

    /// Resolves the model slug for a captured turn configuration, including the agent default.
    #[must_use]
    pub fn resolved_model_name(&self, config: &RunConfig) -> Option<String> {
        let thread = self.thread.upgrade()?;
        thread.resolved_model_name(config)
    }

    /// Adds `messages` to the running turn's context, or records them in the thread's history
    /// without starting a turn: Codex's `inject_no_new_turn`.
    pub async fn inject_context(&self, messages: Vec<Message>) {
        if let Some(session_id) = &self.spawned {
            // The spawned agent's own context, as Codex injects into the session that asked.
            if let Some(control) = self
                .thread
                .upgrade()
                .and_then(|thread| thread.agent_control().cloned())
                && !control.inject_context(session_id, messages)
            {
                tracing::debug!(%session_id, "the spawned agent is gone; its context is dropped");
            }
            return;
        }
        if let Some(thread) = self.thread.upgrade() {
            thread.inject_context(messages).await;
        }
    }

    /// Asks the client for the permissions `params` request and waits for the grant: Codex's
    /// `RequestPermissions` event and its response handler.
    ///
    /// `None` means no grant will come: the call or its turn was gone before the request was sent,
    /// the request was withdrawn because its turn moved on, or the grant could not be localized and
    /// the turn was failed. A request the client could not answer is answered with nothing granted,
    /// for the turn.
    pub async fn request_permissions(
        &self,
        params: PermissionsRequestApprovalParams,
    ) -> Option<PermissionsRequestApprovalResponse> {
        if let Some(session_id) = &self.spawned {
            let run_id = ra_core::state::RunId::new(params.turn_id());
            let answer = self
                .ask_as_spawned_agent(
                    session_id,
                    &run_id,
                    ServerRequestPayload::PermissionsRequestApproval(params),
                )
                .await?;
            return request_permissions_response(answer)
                .filter(|response| localize_granted_paths(response).is_ok());
        }
        let state = self.outgoing.thread_state().thread_state(&self.thread_id);
        let commands = state.lock().await.listener_command_tx()?;
        let (sender, receiver) = oneshot::channel();
        commands
            .send(ThreadListenerCommand::RequestPermissions {
                params,
                response_tx: sender,
            })
            .ok()?;
        receiver.await.ok()
    }

    /// Asks the owning thread's client to answer a server-originated MCP request.
    /// Dropping the future withdraws the prompt and resolves its client request ID.
    pub async fn request_mcp_elicitation(
        &self,
        params: McpServerElicitationRequestParams,
    ) -> Option<McpServerElicitationRequestResponse> {
        if params.thread_id() != self.thread_id() {
            return None;
        }
        if let Some(session_id) = &self.spawned {
            let run_id = ra_core::state::RunId::new(params.turn_id()?);
            return self
                .ask_as_spawned_agent(
                    session_id,
                    &run_id,
                    ServerRequestPayload::McpServerElicitationRequest(params),
                )
                .await
                .map(mcp_elicitation_answer);
        }
        let state = self.outgoing.thread_state().thread_state(&self.thread_id);
        let commands = state.lock().await.listener_command_tx()?;
        let (response_tx, receiver) = oneshot::channel();
        commands
            .send(ThreadListenerCommand::RequestMcpElicitation {
                params,
                response_tx,
            })
            .ok()?;
        receiver.await.ok()
    }

    /// Asks the client about the network access `params` describes while its command runs, and
    /// waits for the decision: Codex's network `ExecApprovalRequest` event and its
    /// `on_command_execution_request_approval_response`.
    ///
    /// `None` means no decision will come: the request's turn was gone before it was sent, or the
    /// request was withdrawn. Codex's session reads a lost answer as `Abort`.
    pub async fn request_network_approval(
        &self,
        params: CommandExecutionRequestApprovalParams,
    ) -> Option<ReviewDecision> {
        if let Some(session_id) = &self.spawned {
            return self
                .request_spawned_network_approval(session_id, params)
                .await;
        }
        let state = self.outgoing.thread_state().thread_state(&self.thread_id);
        let commands = state.lock().await.listener_command_tx()?;
        let (sender, receiver) = oneshot::channel();
        commands
            .send(ThreadListenerCommand::RequestNetworkApproval {
                params,
                response_tx: sender,
            })
            .ok()?;
        receiver.await.ok()
    }

    /// The spawned agent's network approval, asked as its own request.
    async fn request_spawned_network_approval(
        &self,
        session_id: &SessionId,
        params: CommandExecutionRequestApprovalParams,
    ) -> Option<ReviewDecision> {
        let run_id = ra_core::state::RunId::new(params.turn_id());
        let answer = self
            .ask_as_spawned_agent(
                session_id,
                &run_id,
                ServerRequestPayload::CommandExecutionRequestApproval(params),
            )
            .await?;
        command_execution_approval_decision(answer)
    }

    /// Asks the client as the spawned agent `session_id`: over the thread's connections as the
    /// agent's own request, as spawned approvals are, and withdrawn once its run `run_id` ends, as
    /// Codex's spawned thread withdraws its requests when its turn ends. `None` once withdrawn.
    async fn ask_as_spawned_agent(
        &self,
        session_id: &SessionId,
        run_id: &ra_core::state::RunId,
        request: ServerRequestPayload,
    ) -> Option<super::outgoing::ClientAnswer> {
        let thread = self.thread.upgrade()?;
        let control = thread.agent_control()?.clone();
        let connections = self
            .outgoing
            .thread_state()
            .subscribed_connection_ids(&self.thread_id);
        let outgoing = ThreadScopedOutgoingMessageSender::new(
            Arc::clone(&self.outgoing),
            connections,
            self.thread_id.clone(),
        )
        .with_request_owner(session_id.clone());
        let session_id = session_id.clone();
        let run_id = run_id.clone();
        let is_elicitation = matches!(
            &request,
            ServerRequestPayload::McpServerElicitationRequest(_)
        );
        // The request belongs to a task of its own, not to the tool waiting for it: a tool that is
        // cancelled stops waiting, and the request is still withdrawn — and the client told it is
        // resolved — once the run that asked has ended.
        let (mut answered, answer) = oneshot::channel();
        tokio::spawn(async move {
            if is_elicitation && answered.is_closed() {
                return;
            }
            let (request_id, answer) = outgoing.send_request_to_current_connections(request).await;
            let waiting = outgoing.wait_for_answer(request_id.clone(), answer);
            tokio::pin!(waiting);
            let answer = tokio::select! {
                answer = &mut waiting => Some(answer),
                () = async {
                    if is_elicitation {
                        tokio::select! {
                            () = answered.closed() => {}
                            () = control.run_ended(&session_id, &run_id) => {}
                        }
                    } else {
                        control.run_ended(&session_id, &run_id).await;
                    }
                } => {
                    outgoing.abort_server_requests(&[request_id]);
                    // Completes with the withdrawal and tells the client it is resolved.
                    drop((&mut waiting).await);
                    None
                }
            };
            let _ = answered.send(answer);
        });
        answer.await.ok().flatten()
    }

    /// Tells the thread's connections `message` as Codex's `warning` notification: the delivery of
    /// a session's `Warning` event. It shares the turn event stream, so earlier events precede it
    /// and later events cannot overtake it; a thread without a listener has no connection to tell.
    pub async fn send_warning(&self, message: String) {
        let state = self.outgoing.thread_state().thread_state(&self.thread_id);
        if !state.lock().await.has_listener() {
            return;
        }
        let _ = self.events.send(ThreadEvent::Warning { message });
    }
}

/// Sends `message` to the thread's connections as Codex's `warning` notification.
pub(crate) async fn send_warning(
    outgoing: &ThreadScopedOutgoingMessageSender,
    thread_id: &str,
    message: String,
) {
    let warning = WarningNotification::new(Some(thread_id.to_owned()), message);
    match serde_json::to_value(warning) {
        Ok(params) => {
            outgoing
                .send_server_notification(ServerNotification::new(WARNING_METHOD, params))
                .await;
        }
        // The notification is a plain record, so this does not happen.
        Err(error) => tracing::error!("failed to serialize {WARNING_METHOD}: {error}"),
    }
}

/// Delivers a prompt in turn order and withdraws it if the MCP peer stops waiting.
pub(crate) async fn request_mcp_elicitation(
    params: McpServerElicitationRequestParams,
    mut response_tx: oneshot::Sender<McpServerElicitationRequestResponse>,
    outgoing: ThreadScopedOutgoingMessageSender,
    thread_watch: &Arc<ThreadWatchManager>,
    thread_id: &SessionId,
) {
    let permission_guard = thread_watch.note_permission_requested(thread_id).await;
    let (request_id, answer) = outgoing
        .send_request(ServerRequestPayload::McpServerElicitationRequest(params))
        .await;
    tokio::spawn(async move {
        let answer = tokio::select! {
            answer = answer => answer,
            () = response_tx.closed() => {
                outgoing.abort_server_requests(std::slice::from_ref(&request_id));
                outgoing.resolve_server_request(request_id).await;
                return;
            }
        };
        outgoing.resolve_server_request(request_id).await;
        drop(permission_guard);
        let _ = response_tx.send(mcp_elicitation_answer(answer));
    });
}

/// Sends a network approval in the listener's turn order, then waits for the answer in a task of
/// its own, as Codex's app server handles its command approval request.
pub(crate) async fn request_network_approval(
    params: CommandExecutionRequestApprovalParams,
    response_tx: oneshot::Sender<ReviewDecision>,
    outgoing: ThreadScopedOutgoingMessageSender,
    thread_watch: &Arc<ThreadWatchManager>,
    loaded: &LoadedThread,
) {
    let permission_guard = thread_watch
        .note_permission_requested(loaded.thread_id())
        .await;
    let (request_id, answer) = outgoing
        .send_request(ServerRequestPayload::CommandExecutionRequestApproval(
            params,
        ))
        .await;
    tokio::spawn(async move {
        let answer = outgoing.wait_for_answer(request_id, answer).await;
        drop(permission_guard);
        if let Some(decision) = command_execution_approval_decision(answer) {
            let _ = response_tx.send(decision);
        }
    });
}

/// Sends a permission request in the listener's turn order, then waits for the answer in a task of
/// its own, so the listener goes on handling interruption and connection changes, as Codex's
/// handler does.
pub(crate) async fn request_permissions(
    params: PermissionsRequestApprovalParams,
    response_tx: oneshot::Sender<PermissionsRequestApprovalResponse>,
    outgoing: ThreadScopedOutgoingMessageSender,
    thread_watch: &Arc<ThreadWatchManager>,
    loaded: LoadedThread,
    thread_state: Arc<Mutex<ThreadState>>,
) {
    let permission_guard = thread_watch
        .note_permission_requested(loaded.thread_id())
        .await;
    let turn_id = params.turn_id().to_owned();
    let (request_id, answer) = outgoing
        .send_request(ServerRequestPayload::PermissionsRequestApproval(params))
        .await;
    tokio::spawn(async move {
        let answer = outgoing.wait_for_answer(request_id, answer).await;
        drop(permission_guard);
        let Some(response) = request_permissions_response(answer) else {
            return;
        };
        if let Err(error) = localize_granted_paths(&response) {
            let error = TurnError::new(format!(
                "failed to localize granted filesystem paths: {error}"
            ));
            thread_state.lock().await.turn_summary.last_error = Some(error.clone());
            match serde_json::to_value(ErrorNotification::new(
                error,
                false,
                loaded.thread_id().as_str(),
                turn_id,
            )) {
                Ok(params) => {
                    outgoing
                        .send_server_notification(ServerNotification::new(ERROR_METHOD, params))
                        .await;
                }
                Err(error) => tracing::error!("failed to serialize {ERROR_METHOD}: {error}"),
            }
            if !loaded.thread.interrupt() {
                tracing::error!("failed to interrupt turn after invalid permission paths");
            }
            return;
        }
        let _ = response_tx.send(response);
    });
}

/// Checks that every path `response` grants is an absolute local path: Codex's conversion of a
/// granted profile into its core paths.
fn localize_granted_paths(response: &PermissionsRequestApprovalResponse) -> Result<(), String> {
    let Some(file_system) = response.permissions().file_system() else {
        return Ok(());
    };
    granted_path_strings(file_system).try_for_each(|path| {
        crate::absolute_path::from_absolute_path_checked(std::path::Path::new(path))
            .map(|_| ())
            .map_err(|error| format!("invalid native path `{path}`: {error}"))
    })
}

/// The path strings a granted file system profile names: its entries when it has them, its read
/// and write lists otherwise, as Codex reads it.
fn granted_path_strings(
    file_system: &AdditionalFileSystemPermissions,
) -> Box<dyn Iterator<Item = &str> + '_> {
    match file_system.entries() {
        Some(entries) => Box::new(entries.iter().filter_map(|entry| match entry.path() {
            FileSystemPath::Path { path, .. } => Some(path.as_str()),
            _ => None,
        })),
        None => Box::new(
            file_system
                .read()
                .into_iter()
                .flatten()
                .chain(file_system.write().into_iter().flatten())
                .map(String::as_str),
        ),
    }
}

/// Hands the product of the thread `builder` prepares, if it has one, the way to ask its client.
pub(crate) fn attach_server_requests(
    builder: &AgentThreadBuilder,
    adapter: Option<&dyn ThreadSettingsAdapter>,
    outgoing: &Arc<OutgoingMessageSender>,
    full_access_form_input: bool,
) {
    if let Some(adapter) = adapter {
        let mut requests = ThreadServerRequests::new(
            outgoing,
            builder.thread_id(),
            builder.event_sender(),
            builder.thread_handle(),
        );
        requests.full_access_form_input = full_access_form_input;
        adapter.attach_server_requests(builder.config(), requests);
    }
}
