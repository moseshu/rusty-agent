// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! The methods that load threads and read them: the parts of Codex's `ThreadRequestProcessor`
//! (`request_processors/thread_processor.rs`, `request_processors/thread_lifecycle.rs`) for
//! `thread/start`, `thread/resume`, `thread/fork`, `thread/read` and `thread/loaded/list`.
//!
//! # Loading
//!
//! A thread is prepared by the host's [`ThreadFactory`], given the settings the request carries,
//! given its history and the recorder of its rollout, built and loaded (see
//! [`super::thread_factory`]). The calling connection is subscribed to it and its listener
//! started, as Codex attaches the creating client.
//!
//! - `thread/start` creates the thread's rollout in the server's store — unless it is ephemeral —
//!   and every connection is sent `thread/started`.
//! - `thread/resume` of a thread that is not loaded reopens its rollout, rebuilds its history and
//!   loads it on that history, restoring the model and effort the store recorded and the approval
//!   policy, reviewer and named permissions its last settings snapshot recorded, unless the
//!   request sets them — a thread loaded with a settings adapter records its settings when it is
//!   loaded, written with its next turn; every connection is sent `thread/status/changed`. `thread/resume` of a
//!   loaded thread attaches the connection to it instead: the answer is composed by the thread's
//!   listener, between two of its events (see [`super::thread_listener`]). Overrides that differ
//!   from a loaded thread's settings reload it first when nobody else is subscribed to it and it is
//!   idle, and are otherwise ignored, as Codex ignores them.
//! - `thread/fork` copies the source's records — cut after `lastTurnId` or before `beforeTurnId`,
//!   and with a turn still running ended as interrupted — into a new thread, restoring the source's
//!   approval policy, reviewer and named permissions unless the request sets them, and every
//!   connection is sent `thread/started`. An ephemeral fork keeps the copy in memory only.
//!
//! # Reading
//!
//! `thread/read` describes a thread from what the store holds of it, overlaid with the live
//! thread's settings when it is loaded, and from the live thread alone when the store holds none
//! of it yet. Its turns are rebuilt from its rollout, as `thread/turns/list` rebuilds them; a
//! loaded thread's rollout is flushed first. `thread/loaded/list` pages the ids of the loaded
//! threads in order.
//!
//! # Differences from Codex
//!
//! - Codex's own configuration, its project trust, instruction files, MCP servers, environments,
//!   goals and token usage replay are not ported; the members that set them are refused (see
//!   [`super::protocol::ThreadStartParams::unsupported_field`]).
//! - Deferred dynamic tools are refused until they are carried; see [`super::dynamic_tool_calls`]
//!   for the rest.
//! - Threads are named by `UUIDv7` ids, as Codex names them; `thread/loaded/list` takes any loaded
//!   id as a cursor rather than refusing one that is not a UUID, since a host may load threads
//!   under ids of its own.
//! - A new thread's rollout path is not reported until a read finds the rollout: the recorder a
//!   store hands back does not say where it will write.
//! - Resuming by `path` and with `history` are refused; Codex reserves both for its cloud.
//! - An archived thread is refused with a pointer to `thread/unarchive` rather than to Codex's
//!   command-line `codex unarchive`.

use std::{sync::Arc, time::Duration};

use ra_core::{
    error::SessionErrorKind,
    event::{EventTimestamp, HostEventBody},
    item::{MessageRole, RunItemKind},
    session::{SessionId, rollout::RolloutRecorder},
};
use ra_runtime::thread::{AgentThread, AgentThreadBuilder};
use ra_session::{
    ForkSnapshot, ForkThreadParams, ForkedThread, ResumedThread, RolloutSessionMeta,
    rollout::{RolloutPayload, RolloutRecord, reconstruct_history},
    store::{
        CreateThreadParams, LoadThreadHistoryParams, ReadThreadParams, ResumeThreadParams,
        StoredThread, StoredThreadHistory, ThreadMetadataPatch, ThreadStore,
        UpdateThreadMetadataParams,
    },
};
use serde_json::{Map, Value, json};

use super::{
    SessionSource,
    dynamic_tool_calls::{
        DynamicToolCalls, dynamic_tools_from_records, recorded_dynamic_tools,
        register_dynamic_tools,
    },
    dynamic_tools::validate_dynamic_tools,
    outgoing::{ConnectionRequestId, ServerNotification, now_unix_timestamp_ms},
    permission_requests::attach_server_requests,
    protocol::{
        ApprovalsReviewer, AskForApproval, DynamicToolSpec, THREAD_STARTED_METHOD, Thread,
        ThreadForkParams, ThreadForkResponse, ThreadHistoryMode, ThreadLoadedListParams,
        ThreadLoadedListResponse, ThreadPolicyFields, ThreadPolicyOverrides, ThreadReadParams,
        ThreadReadResponse, ThreadResumeParams, ThreadResumeResponse, ThreadSettingsRecord,
        ThreadStartParams, ThreadStartResponse, ThreadStartedNotification, ThreadStatus, Turn,
        TurnStatus,
    },
    settings_adapter::{ThreadSettingsAdapter, settings_snapshot},
    thread_factory::{ThreadFactory, ThreadFactoryRequest, ThreadOrigin, check_approval_requests},
    thread_history::{HistorySources, ThreadHistoryBuilder},
    thread_listener::{ListenerTaskContext, ensure_listener_task_running},
    thread_manager::{LoadedThread, LoadedThreadInfo},
    thread_processor::{
        ThreadRequestProcessor, normalize_thread_turns_status, response,
        set_thread_status_and_interrupt_stale_turns, turns_page,
    },
    thread_state::{PendingThreadResumeRequest, ThreadListenerCommand},
    thread_status::resolve_thread_status,
    tool_items::ThreadToolItems,
    turn_processor::{
        SettingsTarget, TurnMethodResult, check_approvals_reviewer, prepare_overrides,
        thread_settings_overrides, unsupported,
    },
    user_input_requests::install_user_input,
};
use crate::frame::JsonRpcErrorObject;

/// The version of the program that creates a thread, recorded as Codex records its CLI version.
const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long `thread/resume` waits for a loaded thread's close — before reloading an idle thread
/// with new settings, or finishing a close that started earlier — by default: Codex's
/// `wait_for_thread_shutdown`.
pub(super) const THREAD_CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// What a resume asking for other settings did with the loaded thread.
enum OverrideReload {
    /// The thread is kept and rejoined as it is.
    Kept,
    /// The thread was closed and is resumed from the store with the settings asked for.
    Reloaded,
    /// The thread's close started and has not finished: it takes no further turn.
    CloseUnfinished(String),
}

/// The host event family a thread's settings snapshots are recorded under (see
/// [`AgentThread::persist_settings_snapshot`]).
const THREAD_SETTINGS_APPLIED_FAMILY: &str = "threadSettingsApplied";

/// What the loading methods work with besides the processor.
pub(crate) struct ThreadMethodContext<'a> {
    pub(crate) history: &'a HistorySources,
    pub(crate) factory: Option<Arc<dyn ThreadFactory>>,
    pub(crate) listener: ListenerTaskContext,
    pub(crate) session_source: SessionSource,
    pub(crate) client_mcp_extensions: super::ClientMcpExtensions,
}

impl ThreadMethodContext<'_> {
    /// Whether the loading connection opted user-created threads into full-access forms.
    fn standard_form_input(&self) -> bool {
        self.client_mcp_extensions
            .contains(super::OPENAI_STANDARD_FORM_INPUT_EXTENSION_ID)
    }
}

impl ThreadRequestProcessor {
    /// `thread/start`: Codex's `thread_start`.
    #[allow(clippy::too_many_lines)] // Codex's `thread_start_task`, step for step.
    pub(crate) async fn thread_start(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadStartParams,
        context: &ThreadMethodContext<'_>,
    ) -> TurnMethodResult {
        const METHOD: &str = "thread/start";
        let _thread_list_state = self.thread_list_state.lock().await;
        if let Some(field) = params.unsupported_field() {
            return Err(unsupported(METHOD, field));
        }
        check_approvals_reviewer(METHOD, params.policy.approvals_reviewer)?;
        let dynamic_tools = params.dynamic_tools().unwrap_or_default().to_vec();
        if !dynamic_tools.is_empty() {
            validate_dynamic_tools(&dynamic_tools).map_err(JsonRpcErrorObject::invalid_request)?;
        }
        if params.history_mode == Some(ThreadHistoryMode::Paginated) {
            return Err(JsonRpcErrorObject::invalid_request(
                "paginated threads require thread/turns/list and thread/items/list support",
            ));
        }
        check_sandbox_and_permissions(&params.policy)?;
        let ephemeral = params.ephemeral.unwrap_or(false);
        let factory = require_factory(context, METHOD)?;
        let store = if ephemeral {
            None
        } else {
            Some(
                context
                    .history
                    .store()
                    .ok_or_else(|| unsupported_yet(METHOD))?,
            )
        };

        let thread_id = new_thread_id();
        let mut selection_policy = to_policy_overrides(&params.policy);
        selection_policy.environments = params.environments.clone();
        selection_policy.selected_capability_roots = params.selected_capability_roots.clone();
        let prepared = factory
            .prepare_thread(
                &ThreadFactoryRequest::new(thread_id.clone(), ThreadOrigin::Start)
                    .with_session_context(context.session_source.clone(), None, ephemeral, None)
                    .with_client_mcp_extensions(context.client_mcp_extensions.clone())
                    .with_policy(selection_policy.clone())
                    .with_initial_model(params.model.clone()),
            )
            .await
            .map_err(|error| factory_error("creating", &error))?;
        let super::thread_factory::PreparedParts {
            builder,
            adapter,
            terminals,
            product,
            policy_applied,
            ..
        } = prepared.into_parts();
        let policy = if policy_applied {
            ThreadPolicyOverrides::new()
        } else {
            selection_policy
        };
        let builder = Box::pin(apply_settings(
            METHOD,
            builder,
            adapter.as_deref(),
            params.model,
            None,
            &policy,
            params.service_tier,
        ))
        .await?;
        let (builder, dynamic_tool_calls) = register_dynamic_tools(builder, &dynamic_tools)
            .map_err(|error| {
                JsonRpcErrorObject::internal_error(format!("error creating thread: {error}"))
            })?;
        let source = match params.session_start_source {
            Some(super::protocol::ThreadStartSource::Clear) => {
                ra_core::hook::SessionStartSource::Clear
            }
            _ => ra_core::hook::SessionStartSource::Startup,
        };
        let builder = install_user_input(builder, &self.outgoing).with_session_start_source(source);
        attach_server_requests(
            &builder,
            adapter.as_deref(),
            &self.outgoing,
            context.standard_form_input() && params.thread_source.as_deref() == Some("user"),
        );
        let builder = match &store {
            Some(store) => {
                let meta = new_session_meta(
                    &thread_id,
                    &builder,
                    adapter.as_deref(),
                    params.thread_source.as_deref(),
                    &dynamic_tools,
                    &context.session_source,
                    params
                        .selected_capability_roots
                        .as_deref()
                        .unwrap_or_default(),
                );
                let recorder = store
                    .create_thread_with(&CreateThreadParams::new(meta))
                    .await
                    .map_err(|error| {
                        JsonRpcErrorObject::internal_error(format!(
                            "error creating thread: {error}"
                        ))
                    })?;
                install_agent_store(&builder, store, &thread_id)?;
                builder.with_rollout_recorder(recorder)
            }
            None => builder,
        };
        let info = LoadedThreadInfo {
            ephemeral,
            created_at: now_unix_seconds(),
            thread_source: params.thread_source,
            source: Some(context.session_source.api_value()),
            ..LoadedThreadInfo::default()
        };
        let loaded = self.load(
            builder.build(),
            info,
            adapter,
            terminals,
            product,
            dynamic_tool_calls,
        );
        self.attach(&request_id, &loaded, &context.listener).await;
        self.thread_watch.upsert_thread_silently(loaded.thread_id());

        let mut thread = build_thread_from_loaded(&loaded);
        thread.status = resolve_thread_status(
            self.thread_watch
                .loaded_status_for_thread(loaded.thread_id()),
            false,
        );
        let settings = thread_settings_record(&loaded, false);
        self.outgoing
            .send_serialized_response(
                request_id,
                ThreadStartResponse::new(thread.clone(), settings),
            )
            .await;
        self.send_thread_started(thread).await;
        Ok(None)
    }

    /// `thread/resume`: Codex's `thread_resume`.
    #[allow(clippy::too_many_lines)] // Codex's `thread_resume_inner`, step for step.
    pub(crate) async fn thread_resume(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadResumeParams,
        context: &ThreadMethodContext<'_>,
    ) -> TurnMethodResult {
        const METHOD: &str = "thread/resume";
        let _thread_list_state = self.thread_list_state.lock().await;
        if let Some(field) = params.unsupported_field() {
            return Err(unsupported(METHOD, field));
        }
        check_approvals_reviewer(METHOD, params.policy.approvals_reviewer)?;
        let thread_id = SessionId::new(&params.thread_id);
        self.refuse_closing(&thread_id).await?;
        check_sandbox_and_permissions(&params.policy)?;

        if let Some(loaded) = self.thread_manager.get_thread(&thread_id)
            && loaded.close_started()
        {
            // A thread whose close started — an idle unload that could not finish it — is shut
            // down and takes no input: its close is finished first, and the thread is resumed from
            // the store, rather than handed back as it is. The wait is bounded as the reload's is,
            // since it holds the lock every thread's start, resume and removal take; the close
            // goes on in its own task, and a later resume waits for it again.
            let Ok(close) = tokio::time::timeout(self.close_timeout(), loaded.close()).await else {
                return Err(JsonRpcErrorObject::invalid_request(format!(
                    "thread {thread_id} is closing and could not be closed yet: its shutdown \
                     timed out; retry thread/resume"
                )));
            };
            if !close.is_complete() {
                return Err(JsonRpcErrorObject::invalid_request(format!(
                    "thread {thread_id} is closing and could not be closed yet: {}; retry \
                     thread/resume",
                    close.failures.join("; ")
                )));
            }
            if self.thread_manager.remove_thread_if_matches(&loaded) {
                self.finalize_thread_teardown(&thread_id).await;
            }
        }
        if let Some(loaded) = self.thread_manager.get_thread(&thread_id) {
            let stored = read_stored_thread_for_resume(context.history.store(), &thread_id).await?;
            match self.reload_for_overrides(&loaded, &params).await {
                OverrideReload::Kept => {
                    return self
                        .resume_running_thread(request_id, &params, loaded, &stored, context)
                        .await;
                }
                OverrideReload::Reloaded => {}
                OverrideReload::CloseUnfinished(reason) => {
                    return Err(JsonRpcErrorObject::invalid_request(format!(
                        "thread {thread_id} is closing and could not be closed yet: {reason}; \
                         retry thread/resume"
                    )));
                }
            }
        }

        let factory = require_factory(context, METHOD)?;
        let store = context
            .history
            .store()
            .ok_or_else(|| no_rollout_found(&thread_id))?;
        let stored = read_stored_thread_for_resume(Some(Arc::clone(&store)), &thread_id).await?;
        let resumed =
            ResumedThread::resume(store.as_ref(), &ResumeThreadParams::new(thread_id.clone()))
                .await
                .map_err(|error| resume_error(&thread_id, &error))?;
        let (recorder, history, reconstruction) = resumed.into_parts();
        let records = history.into_records();
        if let Err(error) = self.refuse_closing(&thread_id).await {
            discard(&recorder).await;
            return Err(error);
        }

        let mut factory_request =
            ThreadFactoryRequest::new(thread_id.clone(), ThreadOrigin::Resume)
                .with_session_context(
                    SessionSource::from_metadata(stored.source()),
                    stored.thread_spawn().cloned(),
                    false,
                    None,
                )
                .with_rollout_context(
                    recorded_multi_agent_version(&thread_id, &records),
                    has_sampled_history(&records),
                )
                .with_client_mcp_extensions(context.client_mcp_extensions.clone())
                .with_policy(restore_persisted_policy(
                    to_policy_overrides(&params.policy),
                    &records,
                    true,
                ))
                .with_initial_model(
                    params
                        .model
                        .clone()
                        .or_else(|| stored.model().map(str::to_owned)),
                );
        if let Some(spawn) = stored.thread_spawn() {
            factory_request =
                factory_request.with_parent_transcript(parent_transcript_lookup(&store, spawn));
        }
        let prepared = match factory.prepare_thread(&factory_request).await {
            Ok(prepared) => prepared,
            Err(error) => {
                discard(&recorder).await;
                return Err(factory_error("resuming", &error));
            }
        };
        let super::thread_factory::PreparedParts {
            builder,
            adapter,
            terminals,
            product,
            policy_applied,
            ..
        } = prepared.into_parts();
        let (model, effort) = if params.model.is_some() {
            (params.model.clone(), None)
        } else {
            persisted_model_and_effort(&builder, &stored)
        };
        let policy = if policy_applied {
            ThreadPolicyOverrides::new()
        } else {
            restore_persisted_policy(
                to_policy_overrides(&params.policy),
                &records,
                adapter.is_some(),
            )
        };
        let builder = match Box::pin(apply_settings(
            METHOD,
            builder,
            adapter.as_deref(),
            model,
            effort,
            &policy,
            params.service_tier.clone(),
        ))
        .await
        {
            Ok(builder) => builder,
            Err(error) => {
                discard(&recorder).await;
                return Err(error);
            }
        };
        // Codex's sessions take the dynamic tools their history records when given none, and a
        // resume gives none.
        let (builder, dynamic_tool_calls) =
            match register_dynamic_tools(builder, &dynamic_tools_from_records(&records)) {
                Ok(registered) => registered,
                Err(error) => {
                    discard(&recorder).await;
                    return Err(JsonRpcErrorObject::internal_error(format!(
                        "error resuming thread: {error}"
                    )));
                }
            };
        let builder = install_user_input(builder, &self.outgoing);
        attach_server_requests(
            &builder,
            adapter.as_deref(),
            &self.outgoing,
            context.standard_form_input() && stored.thread_source() == Some("user"),
        );
        if let Err(error) = install_agent_store(&builder, &store, &thread_id) {
            discard(&recorder).await;
            return Err(error);
        }
        let builder = builder
            .with_history(reconstruction.history().to_vec())
            .with_reported_tokens(reconstruction.reported_tokens())
            .with_rollout_recorder(recorder);
        let info = LoadedThreadInfo {
            ephemeral: false,
            created_at: stored.created_at().map_or_else(now_unix_seconds, seconds),
            forked_from_id: stored.forked_from_id().cloned(),
            thread_source: stored.thread_source().map(str::to_owned),
            source: Some(session_source(&stored)),
            preview: stored.preview().to_owned(),
        };
        let loaded = self.load(
            builder.build(),
            info,
            adapter,
            terminals,
            product,
            dynamic_tool_calls,
        );
        self.attach(&request_id, &loaded, &context.listener).await;
        self.thread_watch.upsert_thread(loaded.thread_id()).await;

        let mut thread = thread_from_stored(&stored);
        apply_live_thread_settings(&mut thread, &loaded);
        let tool_items = context.history.tool_items();
        let turns = turns_from_records(&records, tool_items.as_deref());
        let status = self
            .thread_watch
            .loaded_status_for_thread(loaded.thread_id());
        let page = match &params.initial_turns_page {
            Some(page_params) => {
                let mut page_turns = turns.clone();
                normalize_thread_turns_status(&mut page_turns, status.clone(), false);
                Some(turns_page(page_turns, page_params)?)
            }
            None => None,
        };
        if !params.exclude_turns {
            thread.turns = turns;
        }
        set_thread_status_and_interrupt_stale_turns(&mut thread, status, false);
        let settings = thread_settings_record(&loaded, true);
        response(ThreadResumeResponse::new(thread, page, settings))
    }

    /// `thread/fork`: Codex's `thread_fork`.
    #[allow(clippy::too_many_lines)] // Codex's `thread_fork_inner`, step for step.
    pub(crate) async fn thread_fork(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadForkParams,
        context: &ThreadMethodContext<'_>,
    ) -> TurnMethodResult {
        const METHOD: &str = "thread/fork";
        let _thread_list_state = self.thread_list_state.lock().await;
        if let Some(field) = params.unsupported_field() {
            return Err(unsupported(METHOD, field));
        }
        check_approvals_reviewer(METHOD, params.policy.approvals_reviewer)?;
        check_sandbox_and_permissions(&params.policy)?;
        let source_id = SessionId::new(&params.thread_id);
        if let Some(source) = self.thread_manager.get_thread(&source_id)
            && let Err(error) = source.flush_rollout().await
        {
            tracing::warn!(%source_id, %error, "failed to flush a thread before forking it");
        }
        let store = context
            .history
            .store()
            .ok_or_else(|| no_rollout_found(&source_id))?;
        let source = read_stored_thread_for_resume(Some(Arc::clone(&store)), &source_id).await?;
        if params.last_turn_id.is_some() && params.before_turn_id.is_some() {
            return Err(JsonRpcErrorObject::invalid_request(
                "`beforeTurnId` cannot be combined with `lastTurnId`",
            ));
        }
        let factory = require_factory(context, METHOD)?;
        let records = store
            .load_history(&LoadThreadHistoryParams::new(source_id.clone()).including_archived())
            .await
            .map_err(|error| store_read_error(&source_id, &error))?
            .into_records();
        let tool_items = context.history.tool_items();
        // Settings belong to the source thread, independently of the history cutoff, and so do the
        // dynamic tools its session metadata records.
        let persisted_policy =
            restore_persisted_policy(to_policy_overrides(&params.policy), &records, true);
        let dynamic_tools = dynamic_tools_from_records(&records);
        let source_version = recorded_multi_agent_version(&source_id, &records);
        let source_has_sampled_history = has_sampled_history(&records);
        let records = match (&params.last_turn_id, &params.before_turn_id) {
            (Some(last_turn_id), None) => {
                truncate_records_after_turn_id(records, last_turn_id, tool_items.as_deref())?
            }
            (None, Some(before_turn_id)) => {
                truncate_records_before_turn_id(records, before_turn_id, tool_items.as_deref())?
            }
            _ => records,
        };

        let thread_id = new_thread_id();
        let prepared = factory
            .prepare_thread(
                &ThreadFactoryRequest::new(
                    thread_id.clone(),
                    ThreadOrigin::Fork {
                        source: source_id.clone(),
                    },
                )
                .with_session_context(
                    context.session_source.clone(),
                    None,
                    params.ephemeral,
                    Some(source.thread_spawn().map_or_else(
                        || source_id.clone(),
                        |spawn| spawn.root_session_id().clone(),
                    )),
                )
                .with_rollout_context(source_version.clone(), source_has_sampled_history)
                .with_client_mcp_extensions(context.client_mcp_extensions.clone())
                .with_policy(persisted_policy.clone())
                .with_initial_model(params.model.clone()),
            )
            .await
            .map_err(|error| factory_error("forking", &error))?;
        let super::thread_factory::PreparedParts {
            builder,
            adapter,
            terminals,
            product,
            policy_applied,
            multi_agent_version,
        } = prepared.into_parts();
        let policy = if policy_applied {
            ThreadPolicyOverrides::new()
        } else if adapter.is_some() {
            persisted_policy.clone()
        } else {
            to_policy_overrides(&params.policy)
        };
        let builder = Box::pin(apply_settings(
            METHOD,
            builder,
            adapter.as_deref(),
            params.model.clone(),
            None,
            &policy,
            params.service_tier.clone(),
        ))
        .await?;
        let (builder, dynamic_tool_calls) = register_dynamic_tools(builder, &dynamic_tools)
            .map_err(|error| {
                JsonRpcErrorObject::internal_error(format!("error forking thread: {error}"))
            })?;
        let builder = install_user_input(builder, &self.outgoing);
        attach_server_requests(
            &builder,
            adapter.as_deref(),
            &self.outgoing,
            context.standard_form_input() && params.thread_source.as_deref() == Some("user"),
        );
        let snapshot = ForkThreadParams::new(ForkSnapshot::Interrupted);
        let (builder, fork_records) = if params.ephemeral {
            let fork_records = snapshot
                .snapshot_records(records)
                .map_err(|error| fork_error(&source_id, &error))?;
            let reconstruction = reconstruct_history(&fork_records)
                .map_err(|error| fork_error(&source_id, &error))?;
            (
                builder
                    .with_history(reconstruction.history().to_vec())
                    .with_reported_tokens(reconstruction.reported_tokens()),
                fork_records,
            )
        } else {
            let mut meta = new_session_meta(
                &thread_id,
                &builder,
                adapter.as_deref(),
                params.thread_source.as_deref(),
                &dynamic_tools,
                &context.session_source,
                persisted_policy
                    .selected_capability_roots
                    .as_deref()
                    .unwrap_or_default(),
            );
            if let Some(version) = multi_agent_version.or(source_version) {
                meta = meta.with_multi_agent_version(version);
            }
            let forked = ForkedThread::fork_from_history(
                store.as_ref(),
                StoredThreadHistory::new(source_id.clone(), records),
                &snapshot.with_session_meta(meta),
            )
            .await
            .map_err(|error| fork_error(&source_id, &error))?;
            let (recorder, reconstruction) = forked.into_parts();
            if let Err(error) = install_agent_store(&builder, &store, &thread_id) {
                discard(&recorder).await;
                return Err(error);
            }
            (
                builder
                    .with_history(reconstruction.history().to_vec())
                    .with_reported_tokens(reconstruction.reported_tokens())
                    .with_rollout_recorder(recorder),
                Vec::new(),
            )
        };
        let builder = builder.with_session_start_source(ra_core::hook::SessionStartSource::Fork);
        let source_name = source
            .name()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        if !params.ephemeral
            && let Some(name) = &source_name
            && let Err(error) = store
                .update_thread_metadata(&UpdateThreadMetadataParams::new(
                    thread_id.clone(),
                    ThreadMetadataPatch::new().with_name(Some(name.clone())),
                ))
                .await
        {
            return Err(JsonRpcErrorObject::internal_error(format!(
                "failed to inherit source thread name: {error}"
            )));
        }

        let info = LoadedThreadInfo {
            ephemeral: params.ephemeral,
            created_at: now_unix_seconds(),
            forked_from_id: Some(source_id.clone()),
            thread_source: params.thread_source.clone(),
            source: Some(context.session_source.api_value()),
            preview: if params.ephemeral {
                preview_from_records(&fork_records)
            } else {
                String::new()
            },
        };
        let loaded = self.load(
            builder.build(),
            info,
            adapter,
            terminals,
            product,
            dynamic_tool_calls,
        );
        self.attach(&request_id, &loaded, &context.listener).await;

        let mut thread = if params.ephemeral {
            let mut thread = build_thread_from_loaded(&loaded);
            if !params.exclude_turns {
                thread.turns = turns_from_records(&fork_records, tool_items.as_deref());
            }
            thread
        } else {
            let stored = store
                .read_thread(&ReadThreadParams::new(thread_id.clone()).including_archived())
                .await
                .map_err(|error| store_read_error(&thread_id, &error))?;
            let mut thread = thread_from_stored(&stored);
            if !params.exclude_turns {
                let records = store
                    .load_history(&LoadThreadHistoryParams::new(thread_id.clone()))
                    .await
                    .map_err(|error| store_read_error(&thread_id, &error))?
                    .into_records();
                thread.turns = turns_from_records(&records, tool_items.as_deref());
            }
            thread
        };
        if let Some(name) = source_name {
            set_thread_name_from_title(&mut thread, name);
        }
        apply_live_thread_settings(&mut thread, &loaded);
        thread.thread_source.clone_from(&params.thread_source);
        self.thread_watch.upsert_thread_silently(loaded.thread_id());
        set_thread_status_and_interrupt_stale_turns(
            &mut thread,
            self.thread_watch
                .loaded_status_for_thread(loaded.thread_id()),
            false,
        );
        let settings = thread_settings_record(&loaded, false);
        self.outgoing
            .send_serialized_response(
                request_id,
                ThreadForkResponse::new(thread.clone(), settings),
            )
            .await;
        self.send_thread_started(thread).await;
        Ok(None)
    }

    /// `thread/read`: Codex's `thread_read`.
    pub(crate) async fn thread_read(
        &self,
        params: ThreadReadParams,
        history: &HistorySources,
    ) -> TurnMethodResult {
        let thread = self.read_thread_view(params, history).await?;
        let read_state =
            super::thread_management::read_state_snapshots(history, std::slice::from_ref(&thread))
                .await
                .and_then(|mut states| states.remove(&thread.id));
        response(ThreadReadResponse::new(thread, read_state))
    }

    /// Reads the same thread view for snapshots and explicit receipt edits.
    pub(super) async fn read_thread_view(
        &self,
        params: ThreadReadParams,
        history: &HistorySources,
    ) -> Result<Thread, JsonRpcErrorObject> {
        let thread_id = SessionId::new(&params.thread_id);
        let loaded = self.thread_manager.get_thread(&thread_id);
        if params.include_turns
            && let Some(loaded) = &loaded
        {
            if loaded.info.ephemeral {
                return Err(JsonRpcErrorObject::invalid_request(
                    "ephemeral threads do not support includeTurns",
                ));
            }
            if let Err(error) = loaded.flush_rollout().await {
                tracing::warn!(%thread_id, %error, "failed to flush a thread before reading it");
            }
        }
        let store = history.store();
        let persisted = match &store {
            Some(store) => match store
                .read_thread(&ReadThreadParams::new(thread_id.clone()).including_archived())
                .await
            {
                Ok(stored) => Some(stored),
                Err(error) if is_not_found(&error) => None,
                Err(error) => {
                    return Err(JsonRpcErrorObject::internal_error(format!(
                        "failed to read thread: {error}"
                    )));
                }
            },
            None => None,
        };
        let mut thread = match (&persisted, &loaded) {
            (Some(stored), loaded) => {
                let mut thread = thread_from_stored(stored);
                if let Some(loaded) = loaded {
                    apply_live_thread_settings(&mut thread, loaded);
                }
                thread
            }
            (None, Some(loaded)) if !params.include_turns => build_thread_from_loaded(loaded),
            (None, Some(_)) => {
                return Err(JsonRpcErrorObject::invalid_request(format!(
                    "thread {thread_id} is not materialized yet; includeTurns is unavailable before first user message"
                )));
            }
            (None, None) => {
                return Err(JsonRpcErrorObject::invalid_request(format!(
                    "thread not loaded: {thread_id}"
                )));
            }
        };
        if params.include_turns
            && let Some(store) = &store
        {
            let records = store
                .load_history(&LoadThreadHistoryParams::new(thread_id.clone()).including_archived())
                .await
                .map_err(|error| {
                    JsonRpcErrorObject::internal_error(format!(
                        "failed to load thread history for thread {thread_id}: {error}"
                    ))
                })?
                .into_records();
            let tool_items = history.tool_items();
            thread.turns = turns_from_records(&records, tool_items.as_deref());
        }
        let has_live_in_progress_turn = loaded.as_ref().is_some_and(|loaded| loaded.is_running());
        set_thread_status_and_interrupt_stale_turns(
            &mut thread,
            self.thread_watch.loaded_status_for_thread(&thread_id),
            has_live_in_progress_turn,
        );
        Ok(thread)
    }

    /// `thread/loaded/list`: Codex's `thread_loaded_list`.
    pub(crate) fn thread_loaded_list(&self, params: &ThreadLoadedListParams) -> TurnMethodResult {
        let mut data: Vec<String> = self
            .thread_manager
            .list_thread_ids()
            .into_iter()
            .map(|thread_id| thread_id.as_str().to_owned())
            .collect();
        if data.is_empty() {
            return response(ThreadLoadedListResponse::new(data, None));
        }
        data.sort();
        let total = data.len();
        let start = params
            .cursor
            .as_ref()
            .map_or(0, |cursor| match data.binary_search(cursor) {
                Ok(index) => index + 1,
                Err(index) => index,
            });
        let effective_limit = params
            .limit
            .map_or(total, |limit| usize::try_from(limit).unwrap_or(usize::MAX))
            .max(1);
        let end = start.saturating_add(effective_limit).min(total);
        let page = data[start.min(end)..end].to_vec();
        let next_cursor = page.last().filter(|_| end < total).cloned();
        response(ThreadLoadedListResponse::new(page, next_cursor))
    }

    /// Answers `thread/resume` of a loaded thread through its listener: Codex's
    /// `resume_running_thread`.
    async fn resume_running_thread(
        &self,
        request_id: ConnectionRequestId,
        params: &ThreadResumeParams,
        loaded: LoadedThread,
        stored: &StoredThread,
        context: &ThreadMethodContext<'_>,
    ) -> TurnMethodResult {
        let thread_id = loaded.thread_id().clone();
        let needs_history = !params.exclude_turns || params.initial_turns_page.is_some();
        let history_turns = if needs_history {
            let store = context
                .history
                .store()
                .ok_or_else(|| no_rollout_found(&thread_id))?;
            let records = store
                .load_history(&LoadThreadHistoryParams::new(thread_id.clone()).including_archived())
                .await
                .map_err(|error| store_read_error(&thread_id, &error))?
                .into_records();
            let tool_items = context.history.tool_items();
            turns_from_records(&records, tool_items.as_deref())
        } else {
            Vec::new()
        };
        ensure_listener_task_running(&context.listener, &loaded).await?;
        let mut thread_summary = thread_from_stored(stored);
        apply_live_thread_settings(&mut thread_summary, &loaded);
        let command_tx = self
            .outgoing
            .thread_state()
            .thread_state(&thread_id)
            .lock()
            .await
            .listener_command_tx();
        let Some(command_tx) = command_tx else {
            return Err(JsonRpcErrorObject::internal_error(format!(
                "failed to enqueue running thread resume for thread {thread_id}: thread listener is not running"
            )));
        };
        let (completion_tx, completion_rx) = tokio::sync::oneshot::channel();
        let command = ThreadListenerCommand::SendThreadResumeResponse {
            request: Box::new(PendingThreadResumeRequest {
                request_id,
                thread_summary,
                history_turns,
                include_turns: !params.exclude_turns,
                initial_turns_page: params.initial_turns_page.clone(),
                settings: thread_settings_record(&loaded, true),
            }),
            completion_tx,
        };
        if command_tx.send(command).is_err() {
            return Err(JsonRpcErrorObject::internal_error(format!(
                "failed to enqueue running thread resume for thread {thread_id}: thread listener command channel is closed"
            )));
        }
        let _ = completion_rx.await;
        Ok(None)
    }

    /// Unloads a loaded thread whose settings differ from those `thread/resume` asks for, so it
    /// can be loaded again with them, when nobody is subscribed to it and it is idle: the reload
    /// path of Codex's `resume_running_thread`. Returns whether it was unloaded; otherwise the
    /// differences are logged and ignored.
    async fn reload_for_overrides(
        &self,
        loaded: &LoadedThread,
        params: &ThreadResumeParams,
    ) -> OverrideReload {
        let mismatches = collect_resume_override_mismatches(params, loaded);
        if mismatches.is_empty() {
            return OverrideReload::Kept;
        }
        let thread_id = loaded.thread_id();
        let has_subscribers = !self
            .outgoing
            .thread_state()
            .subscribed_connection_ids(thread_id)
            .is_empty();
        let idle = self.thread_watch.loaded_status_for_thread(thread_id) == ThreadStatus::Idle;
        if !has_subscribers && idle && !loaded.is_running() {
            match tokio::time::timeout(self.close_timeout(), loaded.close()).await {
                Ok(close) if close.is_complete() => {
                    self.thread_manager.remove_thread_if_matches(loaded);
                    self.finalize_thread_teardown(thread_id).await;
                    return OverrideReload::Reloaded;
                }
                // Codex warns and rejoins the thread here. This thread's close has already shut
                // it down, so it would take no further turn: the resume fails instead, and the
                // next one finishes the close before resuming from the store.
                Ok(close) => {
                    tracing::warn!(%thread_id, "thread shutdown failed");
                    return OverrideReload::CloseUnfinished(close.failures.join("; "));
                }
                Err(_) => {
                    tracing::warn!(%thread_id, "thread shutdown timed out");
                    return OverrideReload::CloseUnfinished("its shutdown timed out".to_owned());
                }
            }
        }
        tracing::warn!(
            "thread/resume overrides ignored for loaded thread {thread_id}: {}",
            mismatches.join("; ")
        );
        OverrideReload::Kept
    }

    /// Refuses a thread being unloaded: Codex's check of its pending unloads.
    async fn refuse_closing(&self, thread_id: &SessionId) -> Result<(), JsonRpcErrorObject> {
        if self.pending_thread_unloads.lock().await.is_held(thread_id) {
            return Err(JsonRpcErrorObject::invalid_request(format!(
                "thread {thread_id} is closing; retry thread/resume after the thread is closed"
            )));
        }
        Ok(())
    }

    fn load(
        &self,
        thread: AgentThread,
        info: LoadedThreadInfo,
        adapter: Option<Arc<dyn ThreadSettingsAdapter>>,
        terminals: Option<Arc<dyn super::ThreadBackgroundTerminals>>,
        product: Option<Arc<dyn super::ThreadProductRuntime>>,
        dynamic_tool_calls: Arc<DynamicToolCalls>,
    ) -> LoadedThread {
        // Bound before the thread is reachable, so nothing can start a turn on it first.
        if let Some(product) = &product {
            product.bind_thread(super::ThreadProductBinding::new(
                thread.thread_id().clone(),
                thread.event_sender(),
                thread.downgrade(),
            ));
        }
        let loaded = self.thread_manager.add_thread(
            thread,
            info,
            adapter,
            terminals,
            product,
            dynamic_tool_calls,
        );
        // The product settings the thread was loaded with, for a later resume or fork to restore,
        // as Codex records the settings each turn runs with.
        if loaded.adapter.is_some() {
            let snapshot = settings_snapshot(&loaded.thread, loaded.adapter.as_deref());
            if let Err(error) = loaded.record_settings_snapshot(snapshot) {
                tracing::warn!(thread_id = %loaded.thread_id(), %error, "failed to record thread settings");
            }
        }
        loaded
    }

    /// Subscribes the calling connection to a thread just loaded and starts its listener: Codex's
    /// `ensure_conversation_listener`, whose failures are logged rather than failing the request.
    async fn attach(
        &self,
        request_id: &ConnectionRequestId,
        loaded: &LoadedThread,
        listener: &ListenerTaskContext,
    ) {
        let thread_state = self.outgoing.thread_state();
        // The thread's state exists before its listener watches it, subscribers or not.
        let _ = thread_state.thread_state(loaded.thread_id());
        if !thread_state.try_add_connection_to_thread(loaded.thread_id(), request_id.connection_id)
        {
            tracing::debug!(
                thread_id = %loaded.thread_id(),
                "skipping the subscription of a closed connection"
            );
        }
        if let Err(error) = ensure_listener_task_running(listener, loaded).await {
            tracing::warn!(
                thread_id = %loaded.thread_id(),
                "failed to attach listener for thread: {}",
                error.message()
            );
        }
    }

    async fn send_thread_started(&self, thread: Thread) {
        match serde_json::to_value(ThreadStartedNotification::new(thread)) {
            Ok(params) => {
                self.outgoing
                    .send_server_notification(ServerNotification::new(
                        THREAD_STARTED_METHOD,
                        params,
                    ))
                    .await;
            }
            // The notification is a plain record, so this does not happen.
            Err(error) => tracing::error!("failed to serialize {THREAD_STARTED_METHOD}: {error}"),
        }
    }
}

/// A new thread's id: a `UUIDv7`, as Codex's thread ids are.
fn new_thread_id() -> SessionId {
    SessionId::new(uuid::Uuid::now_v7().to_string())
}

fn now_unix_seconds() -> i64 {
    now_unix_timestamp_ms() / 1000
}

fn seconds(timestamp: EventTimestamp) -> i64 {
    i64::try_from(timestamp.as_millis() / 1000).unwrap_or(i64::MAX)
}

/// Codex's `unsupported_thread_store_operation`.
fn unsupported_yet(operation: &str) -> JsonRpcErrorObject {
    JsonRpcErrorObject::method_not_found(format!("{operation} is not supported yet"))
}

fn require_factory(
    context: &ThreadMethodContext<'_>,
    method: &str,
) -> Result<Arc<dyn ThreadFactory>, JsonRpcErrorObject> {
    context
        .factory
        .clone()
        .ok_or_else(|| unsupported_yet(method))
}

fn check_sandbox_and_permissions(policy: &ThreadPolicyFields) -> Result<(), JsonRpcErrorObject> {
    if policy.sandbox.is_some() && policy.permissions.is_some() {
        return Err(JsonRpcErrorObject::invalid_request(
            "`permissions` cannot be combined with `sandbox`",
        ));
    }
    Ok(())
}

/// Keeps a product's typed client validation error across the framework factory boundary.
/// Other construction failures retain the server's existing internal-error response.
fn factory_error(operation: &str, error: &ra_core::error::Error) -> JsonRpcErrorObject {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if let Some(request) = current.downcast_ref::<JsonRpcErrorObject>() {
            return request.clone();
        }
        source = current.source();
    }
    JsonRpcErrorObject::internal_error(format!("error {operation} thread: {error}"))
}

fn to_policy_overrides(policy: &ThreadPolicyFields) -> ThreadPolicyOverrides {
    ThreadPolicyOverrides {
        environments: None,
        selected_capability_roots: None,
        approval_policy: policy.approval_policy,
        approvals_reviewer: policy.approvals_reviewer,
        sandbox_policy: policy.sandbox.map(super::protocol::SandboxMode::to_policy),
        permissions: policy.permissions.clone(),
        persisted_permissions: None,
        persisted_permission_profile: None,
    }
}

/// Lowers the settings a request carries onto the thread's configuration before it is built, as
/// Codex builds its configuration with the request's overrides.
#[allow(
    clippy::option_option,
    reason = "Codex distinguishes omitted, null and supplied service tiers"
)]
async fn apply_settings(
    method: &str,
    builder: AgentThreadBuilder,
    adapter: Option<&dyn ThreadSettingsAdapter>,
    model: Option<String>,
    effort: Option<String>,
    policy: &ThreadPolicyOverrides,
    service_tier: Option<Option<String>>,
) -> Result<AgentThreadBuilder, JsonRpcErrorObject> {
    let overrides = Box::pin(prepare_overrides(
        method,
        &SettingsTarget {
            models: &builder,
            adapter,
        },
        builder.config().clone(),
        model,
        effort,
        policy,
        None,
        service_tier,
    ))
    .await?;
    let builder = builder.with_settings(&overrides);
    check_approval_requests(&builder, adapter).map_err(|error| {
        let operation = match method {
            "thread/start" => "creating",
            "thread/resume" => "resuming",
            "thread/fork" => "forking",
            _ => "loading",
        };
        JsonRpcErrorObject::internal_error(format!("error {operation} thread: {error}"))
    })?;
    Ok(builder)
}

/// The model and effort a stored thread last ran with, for a resume that sets no model: Codex's
/// `merge_persisted_resume_metadata`. A recorded model the host no longer resolves, or an effort
/// a run here does not take, is left to the host's default.
fn persisted_model_and_effort(
    builder: &AgentThreadBuilder,
    stored: &StoredThread,
) -> (Option<String>, Option<String>) {
    let model = stored
        .model()
        .filter(|model| builder.resolve_model(Some(model)).is_ok())
        .map(str::to_owned);
    let effort = stored
        .effort()
        .filter(|effort| {
            thread_settings_overrides("thread/resume", None, Some((*effort).to_owned())).is_ok()
        })
        .map(str::to_owned);
    (model, effort)
}

/// Fills in what the request leaves unset of the approval policy, reviewer and named permissions
/// from the thread's last recorded settings snapshot: Codex's `latest_persisted_resume_settings`
/// as its resume and fork apply it. Only a thread loaded with a settings adapter has them.
fn restore_persisted_policy(
    mut policy: ThreadPolicyOverrides,
    records: &[RolloutRecord],
    has_adapter: bool,
) -> ThreadPolicyOverrides {
    if has_adapter && policy.selected_capability_roots.is_none() {
        policy.selected_capability_roots = records
            .iter()
            .find_map(|record| match record.payload().ok()? {
                RolloutPayload::SessionMeta(meta) => Some(meta),
                _ => None,
            })
            .filter(|meta| !meta.selected_capability_roots().is_empty())
            .and_then(|meta| {
                serde_json::from_value(Value::Array(meta.selected_capability_roots().to_vec())).ok()
            });
    }
    restore_policy_from_snapshot(
        policy,
        latest_settings_snapshot(records).as_ref(),
        has_adapter,
    )
}

fn restore_policy_from_snapshot(
    mut policy: ThreadPolicyOverrides,
    snapshot: Option<&Map<String, Value>>,
    has_adapter: bool,
) -> ThreadPolicyOverrides {
    if !has_adapter {
        return policy;
    }
    let Some(snapshot) = snapshot else {
        return policy;
    };
    if policy.approval_policy.is_none() {
        policy.approval_policy = snapshot
            .get("approvalPolicy")
            .and_then(|value| serde_json::from_value::<AskForApproval>(value.clone()).ok());
    }
    if policy.approvals_reviewer.is_none() {
        // A thread recorded under `auto_review` before it was refused resumes with its client
        // reviewing, as Codex's configuration falls back from a reviewer its requirements
        // disallow rather than failing to load.
        policy.approvals_reviewer = snapshot
            .get("approvalsReviewer")
            .and_then(|value| serde_json::from_value::<ApprovalsReviewer>(value.clone()).ok())
            .filter(|reviewer| *reviewer != ApprovalsReviewer::AutoReview);
    }
    // Codex restores the recorded profile as `persisted_permission_profile_id`: one the current
    // configuration no longer defines falls back to its default rather than failing the load.
    if policy.sandbox_policy.is_none() && policy.permissions.is_none() {
        policy.persisted_permissions = snapshot
            .get("activePermissionProfile")
            .and_then(|profile| profile.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        // A thread that ran with no named profile restores the unnamed profile it recorded.
        if policy.persisted_permissions.is_none() {
            policy.persisted_permission_profile = snapshot
                .get("permissionProfile")
                .filter(|profile| !profile.is_null())
                .cloned();
        }
    }
    policy
}

/// The last settings snapshot a thread recorded.
fn latest_settings_snapshot(records: &[RolloutRecord]) -> Option<Map<String, Value>> {
    records
        .iter()
        .rev()
        .find_map(|record| match record.payload() {
            Ok(RolloutPayload::Event(event)) => match event.body() {
                HostEventBody::Unknown { family, data }
                    if family == THREAD_SETTINGS_APPLIED_FAMILY =>
                {
                    data.as_object().cloned()
                }
                _ => None,
            },
            _ => None,
        })
}

/// The differences between a loaded thread's settings and those `thread/resume` asks for:
/// Codex's `collect_resume_override_mismatches`, for the settings a thread here has.
fn collect_resume_override_mismatches(
    params: &ThreadResumeParams,
    loaded: &LoadedThread,
) -> Vec<String> {
    let snapshot = settings_snapshot(&loaded.thread, loaded.adapter.as_deref());
    let mut mismatches = Vec::new();
    let mut compare = |name: &str, key: &str, requested: Option<Value>| {
        if let Some(requested) = requested {
            let active = snapshot.get(key).cloned().unwrap_or(Value::Null);
            if requested != active {
                mismatches.push(format!("{name} requested={requested} active={active}"));
            }
        }
    };
    compare("model", "model", params.model.clone().map(Value::String));
    compare(
        "service_tier",
        "serviceTier",
        params
            .service_tier
            .clone()
            .map(|tier| tier.map_or(Value::Null, Value::String)),
    );
    compare(
        "approval_policy",
        "approvalPolicy",
        params
            .policy
            .approval_policy
            .and_then(|policy| serde_json::to_value(policy).ok()),
    );
    compare(
        "approvals_reviewer",
        "approvalsReviewer",
        params
            .policy
            .approvals_reviewer
            .and_then(|reviewer| serde_json::to_value(reviewer).ok()),
    );
    compare(
        "sandbox",
        "sandboxPolicy",
        params
            .policy
            .sandbox
            .and_then(|mode| serde_json::to_value(mode.to_policy()).ok()),
    );
    if let Some(permissions) = &params.policy.permissions {
        let active = snapshot
            .get("activePermissionProfile")
            .and_then(|profile| profile.get("id"))
            .and_then(Value::as_str);
        if active != Some(permissions.as_str()) {
            mismatches.push(format!(
                "permissions requested={permissions} active={}",
                active.unwrap_or("none")
            ));
        }
    }
    mismatches
}

/// A stored thread for resuming or forking, refused if the store holds none or it is archived:
/// Codex's `read_stored_thread_for_resume`.
async fn read_stored_thread_for_resume(
    store: Option<Arc<dyn ThreadStore>>,
    thread_id: &SessionId,
) -> Result<StoredThread, JsonRpcErrorObject> {
    let store = store.ok_or_else(|| no_rollout_found(thread_id))?;
    let stored = store
        .read_thread(&ReadThreadParams::new(thread_id.clone()).including_archived())
        .await
        .map_err(|error| store_read_error(thread_id, &error))?;
    if stored.archived_at().is_some() {
        return Err(JsonRpcErrorObject::invalid_request(format!(
            "session {thread_id} is archived. Unarchive it with thread/unarchive first."
        )));
    }
    Ok(stored)
}

pub(super) fn is_not_found(error: &ra_core::error::Error) -> bool {
    matches!(
        error,
        ra_core::error::Error::Session {
            kind: SessionErrorKind::NotFound,
            ..
        }
    )
}

fn no_rollout_found(thread_id: &SessionId) -> JsonRpcErrorObject {
    JsonRpcErrorObject::invalid_request(format!("no rollout found for thread id {thread_id}"))
}

/// Codex's `thread_store_resume_read_error`.
fn store_read_error(thread_id: &SessionId, error: &ra_core::error::Error) -> JsonRpcErrorObject {
    if is_not_found(error) {
        no_rollout_found(thread_id)
    } else {
        JsonRpcErrorObject::internal_error(format!("failed to read thread: {error}"))
    }
}

fn resume_error(thread_id: &SessionId, error: &ra_core::error::Error) -> JsonRpcErrorObject {
    if is_not_found(error) {
        no_rollout_found(thread_id)
    } else {
        JsonRpcErrorObject::internal_error(format!("error resuming thread: {error}"))
    }
}

fn fork_error(source_id: &SessionId, error: &ra_core::error::Error) -> JsonRpcErrorObject {
    if is_not_found(error) {
        no_rollout_found(source_id)
    } else {
        JsonRpcErrorObject::internal_error(format!("error forking thread: {error}"))
    }
}

/// Lets a reopened writer go after a resume failed, as Codex discards a session that did not
/// start.
async fn discard(recorder: &Arc<dyn RolloutRecorder>) {
    if let Err(error) = recorder.discard().await {
        tracing::warn!(%error, "failed to discard a thread after resume failed");
    }
}

/// The session metadata a thread created by the server records.
fn new_session_meta(
    thread_id: &SessionId,
    builder: &AgentThreadBuilder,
    adapter: Option<&dyn ThreadSettingsAdapter>,
    thread_source: Option<&str>,
    dynamic_tools: &[DynamicToolSpec],
    session_source: &SessionSource,
    selected_capability_roots: &[super::protocol::SelectedCapabilityRoot],
) -> RolloutSessionMeta {
    let mut meta = RolloutSessionMeta::new(thread_id.clone())
        .with_cli_version(CLI_VERSION)
        .with_source(session_source.metadata_value())
        .with_selected_capability_roots(
            selected_capability_roots
                .iter()
                .map(|root| json!(root))
                .collect(),
        );
    if let Some(tools) = recorded_dynamic_tools(dynamic_tools) {
        meta = meta.with_dynamic_tools(tools);
    }
    if let Ok(resolved) = builder.resolve_model(builder.config().model()) {
        meta = meta.with_model_provider(resolved.selector().provider().as_str());
    }
    if let Some(cwd) = adapter
        .map(|adapter| adapter.describe(builder.config()))
        .and_then(|described| {
            described
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
    {
        meta = meta.with_cwd(cwd);
    }
    if let Some(source) = thread_source {
        meta = meta.with_thread_source(source);
    }
    meta
}

/// The turns `records` hold, with all their items.
fn turns_from_records(
    records: &[RolloutRecord],
    tool_items: Option<&dyn ThreadToolItems>,
) -> Vec<Turn> {
    let mut builder = ThreadHistoryBuilder::new();
    for record in records {
        builder.handle_record(record, tool_items);
    }
    builder.finish()
}

/// The run a record starts, if it starts one.
fn run_started(record: &RolloutRecord) -> Option<String> {
    match record.payload() {
        Ok(RolloutPayload::RunStarted(started)) => Some(started.run_id().as_str().to_owned()),
        _ => None,
    }
}

/// Codex prefers the newest present value in metadata for this session, then turn context.
fn recorded_multi_agent_version(
    session_id: &SessionId,
    records: &[RolloutRecord],
) -> Option<String> {
    records
        .iter()
        .rev()
        .filter(|record| record.type_name() == "session_meta")
        .find_map(|record| match record.payload().ok()? {
            RolloutPayload::SessionMeta(meta) if meta.session_id() == session_id => {
                meta.multi_agent_version().map(str::to_owned)
            }
            _ => None,
        })
        .or_else(|| {
            records
                .iter()
                .rev()
                .filter(|record| record.type_name() == "turn_context")
                .find_map(|record| match record.payload().ok()? {
                    RolloutPayload::TurnContext(context) => {
                        context.multi_agent_version().map(str::to_owned)
                    }
                    _ => None,
                })
        })
}

/// An input hook can leave run boundaries and messages even when sampling never starts.
/// Older rollouts without a turn context can still establish sampling through model output.
fn has_sampled_history(records: &[RolloutRecord]) -> bool {
    records.iter().any(|record| match record.type_name() {
        "turn_context" => true,
        "item" => {
            let Ok(RolloutPayload::Item(item)) = record.payload() else {
                return false;
            };
            match item.kind() {
                RunItemKind::Message(message) => message.role() == MessageRole::Assistant,
                RunItemKind::Reasoning(_)
                | RunItemKind::ToolCall(_)
                | RunItemKind::HostedToolCall(_)
                | RunItemKind::ToolSearchCall(_)
                | RunItemKind::ToolSearchOutput(_)
                | RunItemKind::HandoffCall(_)
                | RunItemKind::McpListTools(_)
                | RunItemKind::McpCall(_)
                | RunItemKind::McpApprovalRequest(_)
                | RunItemKind::ProviderCompaction(_) => true,
                _ => false,
            }
        }
        _ => false,
    })
}

/// The records up to the end of the turn `last_turn_id`: Codex's `truncate_rollout_after_turn_id`.
///
/// A turn is a run here, and a run continued after approval starts again under its id, so the cut
/// falls before the first start of another run after it, rather than before the next start of any
/// turn.
fn truncate_records_after_turn_id(
    mut records: Vec<RolloutRecord>,
    last_turn_id: &str,
    tool_items: Option<&dyn ThreadToolItems>,
) -> Result<Vec<RolloutRecord>, JsonRpcErrorObject> {
    let turns = turns_from_records(&records, tool_items);
    let turn = turns
        .iter()
        .find(|turn| turn.id() == last_turn_id)
        .ok_or_else(|| {
            JsonRpcErrorObject::invalid_request(format!(
                "lastTurnId '{last_turn_id}' was not found in the source thread"
            ))
        })?;
    let target_start_index = records
        .iter()
        .position(|record| run_started(record).as_deref() == Some(last_turn_id))
        .ok_or_else(|| {
            JsonRpcErrorObject::invalid_request(format!(
                "lastTurnId '{last_turn_id}' is not a persisted canonical turn in the source thread"
            ))
        })?;
    if turn.status() == TurnStatus::InProgress {
        return Err(JsonRpcErrorObject::invalid_request(format!(
            "lastTurnId '{last_turn_id}' identifies an in-progress turn"
        )));
    }
    let cut_index = records
        .iter()
        .enumerate()
        .skip(target_start_index.saturating_add(1))
        .find_map(|(index, record)| {
            run_started(record)
                .is_some_and(|run_id| run_id != last_turn_id)
                .then_some(index)
        })
        .unwrap_or(records.len());
    records.truncate(cut_index);
    Ok(records)
}

/// The records before the turn `before_turn_id`: Codex's `truncate_rollout_before_turn_id`.
fn truncate_records_before_turn_id(
    mut records: Vec<RolloutRecord>,
    before_turn_id: &str,
    tool_items: Option<&dyn ThreadToolItems>,
) -> Result<Vec<RolloutRecord>, JsonRpcErrorObject> {
    let Some(cut_index) = records
        .iter()
        .position(|record| run_started(record).as_deref() == Some(before_turn_id))
    else {
        if turns_from_records(&records, tool_items)
            .iter()
            .any(|turn| turn.id() == before_turn_id)
        {
            return Err(JsonRpcErrorObject::invalid_request(format!(
                "beforeTurnId '{before_turn_id}' is not a persisted canonical turn in the source thread"
            )));
        }
        return Err(JsonRpcErrorObject::invalid_request(format!(
            "beforeTurnId '{before_turn_id}' was not found in the source thread"
        )));
    };
    records.truncate(cut_index);
    Ok(records)
}

/// The first user message `records` hold: Codex's `preview_from_rollout_items`.
fn preview_from_records(records: &[RolloutRecord]) -> String {
    turns_from_records(records, None)
        .iter()
        .flat_map(Turn::items)
        .find_map(|item| match item {
            super::protocol::ThreadItem::UserMessage { content, .. } => {
                content.iter().find_map(|input| match input {
                    super::protocol::UserInput::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// Names the thread by `title` unless it is empty or only repeats the preview: Codex's
/// `set_thread_name_from_title`.
fn set_thread_name_from_title(thread: &mut Thread, title: String) {
    if title.trim().is_empty() || thread.preview.trim() == title.trim() {
        return;
    }
    thread.name = Some(title);
}

/// Where a stored thread's session came from: Codex's `SessionSource`, for what is recorded here.
fn session_source(stored: &StoredThread) -> Value {
    match stored.thread_spawn() {
        Some(spawn) => json!({"subAgent": {"thread_spawn": {
            "parent_thread_id": spawn.parent_session_id().as_str(),
            "depth": spawn.depth(),
            "agent_path": spawn.agent_path(),
            "agent_nickname": null,
            "agent_role": spawn.agent_type().map(ra_core::agent::AgentId::as_str),
        }}}),
        None => SessionSource::from_metadata(stored.source()).api_value(),
    }
}

/// The thread as the store describes it: Codex's `thread_from_stored_thread`.
pub(super) fn thread_from_stored(stored: &StoredThread) -> Thread {
    let id = stored.session_id().as_str().to_owned();
    let created_at = stored.created_at().map_or(0, seconds);
    let mut thread = Thread {
        session_id: stored.thread_spawn().map_or_else(
            || id.clone(),
            |spawn| spawn.root_session_id().as_str().to_owned(),
        ),
        id,
        environments: None,
        extra: None,
        forked_from_id: stored.forked_from_id().map(|id| id.as_str().to_owned()),
        parent_thread_id: stored.parent_session_id().map(|id| id.as_str().to_owned()),
        preview: stored.preview().to_owned(),
        ephemeral: false,
        section: None,
        section_entered_at: None,
        project_id: None,
        history_mode: ThreadHistoryMode::Legacy,
        model_provider: stored.model_provider().unwrap_or_default().to_owned(),
        model: stored.model().map(str::to_owned),
        reasoning_effort: stored.effort().map(str::to_owned),
        created_at,
        updated_at: stored.updated_at().map_or(created_at, seconds),
        recency_at: None,
        status: ThreadStatus::NotLoaded,
        path: stored.rollout_path().map(std::path::Path::to_path_buf),
        cwd: stored.cwd().map(std::path::PathBuf::from),
        cli_version: stored.cli_version().unwrap_or_default().to_owned(),
        originator: stored.originator().map(str::to_owned),
        source: session_source(stored),
        can_accept_direct_input: None,
        thread_source: stored.thread_source().map(str::to_owned),
        agent_nickname: None,
        agent_role: stored
            .thread_spawn()
            .and_then(|spawn| spawn.agent_type())
            .map(|role| role.as_str().to_owned()),
        git_info: stored.git_info().map(|git| {
            json!({
                "sha": git.commit_hash, "branch": git.branch, "originUrl": git.repository_url,
            })
        }),
        name: None,
        daybreak_enabled: None,
        turns: Vec::new(),
    };
    if let Some(name) = stored.name() {
        set_thread_name_from_title(&mut thread, name.to_owned());
    }
    thread
}

/// The model, provider and effort a loaded thread runs with.
fn live_model(loaded: &LoadedThread) -> (Option<String>, Option<String>, Option<String>) {
    let config = loaded.run_config();
    let resolved = loaded.resolve_model(config.model()).ok();
    (
        resolved
            .as_ref()
            .and_then(|resolved| resolved.selector().model().map(str::to_owned)),
        resolved
            .as_ref()
            .map(|resolved| resolved.selector().provider().as_str().to_owned()),
        config
            .model_settings()
            .effort()
            .map(|effort| effort.label().to_owned()),
    )
}

/// Overlays a loaded thread's live settings: Codex's `apply_live_thread_settings`, with the
/// direct-input capability and, for a thread the store recorded no provider of, the provider.
pub(super) fn apply_live_thread_settings(thread: &mut Thread, loaded: &LoadedThread) {
    let (model, provider, effort) = live_model(loaded);
    thread.model = model;
    thread.reasoning_effort = effort;
    if thread.model_provider.is_empty()
        && let Some(provider) = provider
    {
        thread.model_provider = provider;
    }
    thread.ephemeral = loaded.info.ephemeral;
    thread.can_accept_direct_input = Some(true);
}

/// A loaded thread the store holds nothing of yet: Codex's `build_thread_from_snapshot`.
pub(super) fn build_thread_from_loaded(loaded: &LoadedThread) -> Thread {
    let (model, provider, effort) = live_model(loaded);
    let cwd = loaded
        .adapter
        .as_ref()
        .map(|adapter| adapter.describe(&loaded.run_config()))
        .and_then(|described| {
            described
                .get("cwd")
                .and_then(Value::as_str)
                .map(std::path::PathBuf::from)
        });
    let id = loaded.thread_id().as_str().to_owned();
    Thread {
        session_id: id.clone(),
        id,
        environments: None,
        extra: None,
        forked_from_id: loaded
            .info
            .forked_from_id
            .as_ref()
            .map(|id| id.as_str().to_owned()),
        parent_thread_id: None,
        preview: loaded.info.preview.clone(),
        ephemeral: loaded.info.ephemeral,
        section: None,
        section_entered_at: None,
        project_id: None,
        history_mode: ThreadHistoryMode::Legacy,
        model_provider: provider.unwrap_or_default(),
        model,
        reasoning_effort: effort,
        created_at: loaded.info.created_at,
        updated_at: loaded.info.created_at,
        recency_at: None,
        status: ThreadStatus::NotLoaded,
        path: None,
        cwd,
        cli_version: CLI_VERSION.to_owned(),
        originator: None,
        source: loaded
            .info
            .source
            .clone()
            .unwrap_or_else(|| Value::String("unknown".to_owned())),
        can_accept_direct_input: Some(true),
        thread_source: loaded.info.thread_source.clone(),
        agent_nickname: None,
        agent_role: None,
        git_info: None,
        name: None,
        daybreak_enabled: None,
        turns: Vec::new(),
    }
}

/// A loaded thread's effective settings, as `thread/start`, `thread/resume` and `thread/fork`
/// answer with them: the thread's model settings and its host adapter's product fields, under
/// Codex's response names (see [`super::protocol::ThreadStartResponse`]).
fn thread_settings_record(
    loaded: &LoadedThread,
    with_collaboration_mode: bool,
) -> ThreadSettingsRecord {
    let snapshot = settings_snapshot(&loaded.thread, loaded.adapter.as_deref());
    let get = |key: &str| snapshot.get(key).cloned();
    let mut record = Map::new();
    record.insert("model".into(), get("model").unwrap_or(Value::Null));
    record.insert(
        "modelProvider".into(),
        get("modelProvider").unwrap_or(Value::Null),
    );
    record.insert(
        "serviceTier".into(),
        get("serviceTier").unwrap_or(Value::Null),
    );
    record.insert(
        "disabledPluginIds".into(),
        get("disabledPluginIds").unwrap_or_else(|| json!([])),
    );
    for key in ["cwd", "approvalPolicy", "approvalsReviewer"] {
        if let Some(value) = get(key) {
            record.insert(key.into(), value);
        }
    }
    record.insert("runtimeWorkspaceRoots".into(), json!([]));
    record.insert("instructionSources".into(), json!([]));
    if let Some(sandbox) = get("sandboxPolicy") {
        record.insert("sandbox".into(), sandbox);
    }
    if let Some(profile) = get("activePermissionProfile") {
        record.insert("activePermissionProfile".into(), profile);
    }
    record.insert(
        "reasoningEffort".into(),
        get("effort").unwrap_or(Value::Null),
    );
    if with_collaboration_mode && let Some(mode) = get("collaborationMode") {
        record.insert("collaborationMode".into(), mode);
    }
    record.insert(
        "multiAgentMode".into(),
        get("multiAgentMode").unwrap_or_else(|| json!("explicitRequestOnly")),
    );
    record
}

/// Reads the rollout path of the thread `spawn` was spawned from, archived or not, each time it is
/// asked, as Codex's `SubagentStop` reads its parent thread from the store; a parent the store
/// cannot read is reported as having no path.
fn parent_transcript_lookup(
    store: &Arc<dyn ThreadStore>,
    spawn: &ra_core::session::rollout::RolloutThreadSpawn,
) -> super::thread_factory::ThreadTranscriptLookup {
    let store = Arc::clone(store);
    let parent = spawn.parent_session_id().clone();
    super::thread_factory::ThreadTranscriptLookup::new(move || {
        let store = Arc::clone(&store);
        let parent = parent.clone();
        Box::pin(async move {
            match store
                .read_thread(&ReadThreadParams::new(parent.clone()).including_archived())
                .await
            {
                Ok(thread) => thread.rollout_path().map(std::path::Path::to_path_buf),
                Err(error) => {
                    tracing::warn!(
                        parent_thread_id = %parent,
                        %error,
                        "failed to resolve parent transcript path for subagent hook"
                    );
                    None
                }
            }
        })
    })
}

/// Records the agents the thread spawns into `store`, as Codex's thread manager records every
/// spawned thread, with the thread itself as their tree's root. An ephemeral thread is never given
/// a store, and its agents record nothing, as Codex's spawned threads inherit `ephemeral`.
fn install_agent_store(
    builder: &ra_runtime::thread::AgentThreadBuilder,
    store: &Arc<dyn ThreadStore>,
    thread_id: &SessionId,
) -> Result<(), JsonRpcErrorObject> {
    let Some(control) = builder.agent_control() else {
        return Ok(());
    };
    let store: Arc<dyn ra_core::session::rollout::RolloutThreadStore> = Arc::clone(store) as _;
    control
        .clone()
        .with_rollout_store(store, thread_id.clone())
        .map(drop)
        .map_err(|error| {
            JsonRpcErrorObject::internal_error(format!("error creating thread: {error}"))
        })
}
