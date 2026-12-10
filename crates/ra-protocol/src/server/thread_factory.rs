//! How the server builds the threads `thread/start`, `thread/resume` and `thread/fork` load: the
//! host's part of Codex's `ThreadManager::start_thread` and its resume and fork variants
//! (`core/src/thread_manager.rs`).
//!
//! Codex's server builds every session itself, from configuration it loads: the model, the tools,
//! the instructions. A thread here runs an agent and models only its host has, so the host hands
//! the server a [`ThreadFactory`], and the server asks it for each thread it loads. The factory
//! prepares the thread — its agent, model resolver, run configuration and services, with the
//! settings adapter and background terminals it is loaded with — and the server does the rest, as
//! Codex's thread manager does: it applies the settings the request and the thread's history
//! carry, gives the thread its history and the recorder of its rollout, and builds it.
//!
//! A factory is asked once per thread loaded, with the thread's id and why it is loaded; one that
//! fails leaves nothing loaded, and the request fails with its error. After applying the final
//! settings, the server also refuses statically declared tools whose effective permissions require
//! approval without a corresponding request. Run-bound capability tools follow the normal
//! per-call approval path.

use std::{collections::BTreeSet, sync::Arc};

use async_trait::async_trait;
use ra_core::{
    permission::PermissionDecision,
    session::{SessionId, rollout::RolloutThreadSpawn},
    tool::{Tool, ToolApprovalPolicy, ToolAvailability},
};
use ra_runtime::thread::AgentThreadBuilder;

use super::{
    SessionSource, ThreadProductRuntime, background_terminals::ThreadBackgroundTerminals,
    settings_adapter::ThreadSettingsAdapter,
};

/// Why a thread is being loaded.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadOrigin {
    /// A new thread, for `thread/start`.
    Start,
    /// A stored thread loaded again, for `thread/resume`.
    Resume,
    /// A new thread on a copy of another's history, for `thread/fork`.
    Fork {
        /// The thread it was forked from.
        source: SessionId,
    },
}

/// Reads, when called, where the transcript of the thread a spawned thread was spawned from is
/// kept: Codex reads the parent thread's rollout path from its store each time a spawned thread's
/// `SubagentStop` needs it, so a parent archived meanwhile is still found.
#[derive(Clone)]
pub struct ThreadTranscriptLookup(
    Arc<dyn Fn() -> futures::future::BoxFuture<'static, Option<std::path::PathBuf>> + Send + Sync>,
);

impl ThreadTranscriptLookup {
    pub(crate) fn new(
        lookup: impl Fn() -> futures::future::BoxFuture<'static, Option<std::path::PathBuf>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self(Arc::new(lookup))
    }

    /// The transcript's path, if the store holds the thread and keeps it locally.
    pub async fn path(&self) -> Option<std::path::PathBuf> {
        (self.0)().await
    }
}

impl std::fmt::Debug for ThreadTranscriptLookup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ThreadTranscriptLookup")
    }
}

impl PartialEq for ThreadTranscriptLookup {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ThreadTranscriptLookup {}

/// The thread a factory is asked to prepare.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadFactoryRequest {
    thread_id: SessionId,
    origin: ThreadOrigin,
    session_source: SessionSource,
    thread_spawn: Option<RolloutThreadSpawn>,
    ephemeral: bool,
    initial_model: Option<String>,
    recorded_multi_agent_version: Option<String>,
    has_sampled_history: bool,
    policy: super::protocol::ThreadPolicyOverrides,
    fork_session_id: Option<SessionId>,
    parent_transcript: Option<ThreadTranscriptLookup>,
    client_mcp_extensions: super::ClientMcpExtensions,
}

impl ThreadFactoryRequest {
    pub(crate) fn new(thread_id: SessionId, origin: ThreadOrigin) -> Self {
        Self {
            thread_id,
            origin,
            session_source: SessionSource::Unknown,
            thread_spawn: None,
            ephemeral: false,
            initial_model: None,
            recorded_multi_agent_version: None,
            has_sampled_history: false,
            policy: super::protocol::ThreadPolicyOverrides::new(),
            fork_session_id: None,
            parent_transcript: None,
            client_mcp_extensions: super::ClientMcpExtensions::default(),
        }
    }

    pub(crate) fn with_client_mcp_extensions(
        mut self,
        extensions: super::ClientMcpExtensions,
    ) -> Self {
        self.client_mcp_extensions = extensions;
        self
    }

    /// The MCP extensions of the connection loading the thread. As in Codex, they stay bound to
    /// the loaded thread; a later connection that resumes it does not change them.
    #[must_use]
    pub const fn client_mcp_extensions(&self) -> &super::ClientMcpExtensions {
        &self.client_mcp_extensions
    }

    pub(crate) fn with_parent_transcript(mut self, lookup: ThreadTranscriptLookup) -> Self {
        self.parent_transcript = Some(lookup);
        self
    }

    /// For a spawned thread loaded on its own, where its parent thread's transcript is found.
    #[must_use]
    pub const fn parent_transcript(&self) -> Option<&ThreadTranscriptLookup> {
        self.parent_transcript.as_ref()
    }

    pub(crate) fn with_session_context(
        mut self,
        source: SessionSource,
        spawn: Option<RolloutThreadSpawn>,
        ephemeral: bool,
        fork_session_id: Option<SessionId>,
    ) -> Self {
        self.session_source = source;
        self.thread_spawn = spawn;
        self.ephemeral = ephemeral;
        self.fork_session_id = fork_session_id;
        self
    }

    pub(crate) fn with_initial_model(mut self, model: Option<String>) -> Self {
        self.initial_model = model;
        self
    }

    /// Model requested for thread creation, or the recorded model during a cold resume.
    #[must_use]
    pub fn initial_model(&self) -> Option<&str> {
        self.initial_model.as_deref()
    }

    pub(crate) fn with_rollout_context(
        mut self,
        version: Option<String>,
        has_sampled_history: bool,
    ) -> Self {
        self.recorded_multi_agent_version = version;
        self.has_sampled_history = has_sampled_history;
        self
    }

    /// The version recorded by the resumed thread or the fork source, before any cutoff.
    #[must_use]
    pub fn recorded_multi_agent_version(&self) -> Option<&str> {
        self.recorded_multi_agent_version.as_deref()
    }

    /// Whether the resumed thread or the fork source recorded a sampling context or model output.
    #[must_use]
    pub const fn has_sampled_history(&self) -> bool {
        self.has_sampled_history
    }

    pub(crate) fn with_policy(mut self, policy: super::protocol::ThreadPolicyOverrides) -> Self {
        self.policy = policy;
        self
    }

    /// Request overrides and persisted fallback permissions, available before configuration
    /// loading so the factory validates the effective policy rather than an unused default.
    #[must_use]
    pub const fn policy(&self) -> &super::protocol::ThreadPolicyOverrides {
        &self.policy
    }

    /// The server-selected source, restored from metadata when resuming a stored thread.
    #[must_use]
    pub const fn session_source(&self) -> &SessionSource {
        &self.session_source
    }

    /// The current thread's spawn ancestry, including its root cache-session identity.
    #[must_use]
    pub const fn thread_spawn(&self) -> Option<&RolloutThreadSpawn> {
        self.thread_spawn.as_ref()
    }

    /// Whether this thread is loaded without a persistent rollout of its own.
    #[must_use]
    pub const fn ephemeral(&self) -> bool {
        self.ephemeral
    }

    /// Codex session identity of the fork source: its spawn root, or its own thread ID.
    #[must_use]
    pub const fn fork_session_id(&self) -> Option<&SessionId> {
        self.fork_session_id.as_ref()
    }

    /// The thread's id, which its builder must carry.
    #[must_use]
    pub const fn thread_id(&self) -> &SessionId {
        &self.thread_id
    }

    /// Why it is loaded.
    #[must_use]
    pub const fn origin(&self) -> &ThreadOrigin {
        &self.origin
    }
}

/// A thread a factory prepared, not yet built.
///
/// The server gives the builder the thread's history and rollout recorder before building it,
/// replacing any the factory set.
#[must_use]
pub struct PreparedThread {
    builder: AgentThreadBuilder,
    adapter: Option<Arc<dyn ThreadSettingsAdapter>>,
    terminals: Option<Arc<dyn ThreadBackgroundTerminals>>,
    product: Option<Arc<dyn ThreadProductRuntime>>,
    policy_applied: bool,
    multi_agent_version: Option<String>,
}

impl std::fmt::Debug for PreparedThread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedThread")
            .field("thread_id", self.builder.thread_id())
            .field("has_adapter", &self.adapter.is_some())
            .field("has_terminals", &self.terminals.is_some())
            .field("has_product_runtime", &self.product.is_some())
            .field("policy_applied", &self.policy_applied)
            .field("multi_agent_version", &self.multi_agent_version)
            .finish()
    }
}

impl PreparedThread {
    /// The thread `builder` builds, with no product settings and no background terminals.
    pub const fn new(builder: AgentThreadBuilder) -> Self {
        Self {
            builder,
            adapter: None,
            terminals: None,
            product: None,
            policy_applied: false,
            multi_agent_version: None,
        }
    }

    /// Applies product settings — approval and sandbox policy, named permissions — through
    /// `adapter`, which the thread is then loaded with. Without one, a request that sets them is
    /// refused.
    pub fn with_settings_adapter(mut self, adapter: Arc<dyn ThreadSettingsAdapter>) -> Self {
        self.adapter = Some(adapter);
        self
    }

    /// Records that the factory already resolved and applied the request's complete policy
    /// through its configuration loader, including requirements and persisted fallback state.
    /// The server still applies model settings and checks final tool approval requirements.
    pub const fn with_applied_policy(mut self) -> Self {
        self.policy_applied = true;
        self
    }

    /// Hands over the commands the thread's tools leave running, for
    /// `thread/backgroundTerminals/*` and for stopping them with the thread.
    pub fn with_background_terminals(
        mut self,
        terminals: Arc<dyn ThreadBackgroundTerminals>,
    ) -> Self {
        self.terminals = Some(terminals);
        self
    }

    /// Hands over the product's runtime for the thread, which the server binds once the thread is
    /// built and closes once it has shut down.
    pub fn with_product_runtime(mut self, product: Arc<dyn ThreadProductRuntime>) -> Self {
        self.product = Some(product);
        self
    }

    /// Records the product version resolved during preparation for the fork's session metadata.
    pub fn with_multi_agent_version(mut self, version: impl Into<String>) -> Self {
        self.multi_agent_version = Some(version.into());
        self
    }

    pub(crate) fn into_parts(self) -> PreparedParts {
        PreparedParts {
            builder: self.builder,
            adapter: self.adapter,
            terminals: self.terminals,
            product: self.product,
            policy_applied: self.policy_applied,
            multi_agent_version: self.multi_agent_version,
        }
    }
}

/// Checks statically declared tools against the final settings that start, resume or fork applied.
/// Fixed permissions precede a tool's approval fallback, as they do in runtime dispatch.
/// Capabilities are bound per run before their tools are read; their calls use the normal
/// approval path, which refuses a stopped call when its product provides no request.
pub(crate) fn check_approval_requests(
    builder: &AgentThreadBuilder,
    adapter: Option<&dyn ThreadSettingsAdapter>,
) -> ra_core::error::Result<()> {
    let unasked = declared_tools(builder)
        .into_iter()
        .filter(|tool| {
            let (tool, agent_id) = tool;
            let options = tool.options();
            options.approval() == ToolApprovalPolicy::Always
                && options.availability() != ToolAvailability::Disabled
                && builder.config().permission().evaluate(
                    options.action_classes(),
                    tool.origin(),
                    agent_id,
                    PermissionDecision::Ask,
                ) == PermissionDecision::Ask
                && !adapter.is_some_and(|adapter| adapter.requests_approval_for(tool.as_ref()))
        })
        .map(|(tool, _)| format!("`{}`", tool.origin().qualified_name()))
        .collect::<BTreeSet<_>>();
    if unasked.is_empty() {
        return Ok(());
    }
    Err(ra_core::error::Error::config(format!(
        "every call of tool {} needs approval, but the thread's host asks the client about none of them",
        unasked.into_iter().collect::<Vec<_>>().join(", ")
    )))
}

/// The tools a thread's runs can call as `builder` prepares it: its agent's, those of every agent
/// its handoffs reach. Run-bound capability tools are not available at this lifecycle stage.
fn declared_tools(builder: &AgentThreadBuilder) -> Vec<(Arc<dyn Tool>, ra_core::item::AgentId)> {
    let config = builder.config();
    let start = builder.agent().execution();
    let mut reached = BTreeSet::from([start.id().clone()]);
    let mut agents = vec![Arc::clone(start)];
    let mut tools = Vec::new();
    while let Some(agent) = agents.pop() {
        tools.extend(
            agent
                .tools()
                .iter()
                .cloned()
                .map(|tool| (tool, agent.id().clone())),
        );
        for handoff in agent.handoffs() {
            if reached.insert(handoff.target_agent().clone())
                && let Some(target) = config.agent_registry().get(handoff.target_agent())
            {
                agents.push(Arc::clone(target));
            }
        }
    }
    tools
}

/// A prepared thread taken apart.
pub(crate) struct PreparedParts {
    pub(crate) builder: AgentThreadBuilder,
    pub(crate) adapter: Option<Arc<dyn ThreadSettingsAdapter>>,
    pub(crate) terminals: Option<Arc<dyn ThreadBackgroundTerminals>>,
    pub(crate) product: Option<Arc<dyn ThreadProductRuntime>>,
    /// Whether the factory already applied the request's policy.
    pub(crate) policy_applied: bool,
    pub(crate) multi_agent_version: Option<String>,
}

/// Prepares the threads the server loads (see the module's documentation).
#[async_trait]
pub trait ThreadFactory: Send + Sync + 'static {
    /// Binds the factory's final configuration to its shared host services when installed.
    fn on_install(&self) {}

    /// An optional shared host MCP control port, installed alongside the factory.
    fn mcp_runtime(&self) -> Option<Arc<dyn super::McpRuntimeControl>> {
        None
    }

    /// Prepares the thread `request` describes. Its builder must be for
    /// [`ThreadFactoryRequest::thread_id`].
    ///
    /// # Errors
    ///
    /// Returns an error if the thread cannot be prepared; the request that asked for it fails with
    /// the error, and nothing is loaded. A product may retain a
    /// [`crate::frame::JsonRpcErrorObject`] as its error source to preserve a client-validation
    /// response; other failures use the server's internal construction-error response.
    async fn prepare_thread(
        &self,
        request: &ThreadFactoryRequest,
    ) -> ra_core::error::Result<PreparedThread>;
}
