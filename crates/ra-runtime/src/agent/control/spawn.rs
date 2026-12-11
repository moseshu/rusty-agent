//! How a host assembles each spawned agent.
//!
//! Codex starts every spawned agent as a thread of its own: the thread manager builds a new
//! session for it, and that session owns its own services — in particular its own unified-exec
//! process manager — and plans its own tools for a sub-agent session source. Without a factory a
//! spawned agent here runs the declaration it was resolved to, sharing every tool instance, and
//! whatever those tools hold, with the agent that spawned it. A host whose tools own per-thread
//! resources gives the tree a [`SpawnedAgentFactory`] with
//! [`AgentControl::with_spawned_agent_factory`](super::AgentControl::with_spawned_agent_factory),
//! which prepares each spawned agent the way the host prepares a thread.

use std::sync::Arc;

use crate::runner::RunConfig;
use async_trait::async_trait;
use ra_core::{
    agent::{
        AgentId, AgentSpec,
        control::{AgentPath, SpawnAgentRequest},
    },
    capability::Capability,
    error::Result,
    session::{SessionId, rollout::RolloutRecorder},
    state::RunId,
    tool::Tool,
};

/// Prepares each agent a tree spawns, as Codex's thread manager prepares each spawned thread.
#[async_trait]
pub trait SpawnedAgentFactory: Send + Sync {
    /// Whether the host resolves this agent type using the caller's declaration as its base.
    fn owns_agent_type(&self, _agent_type: &AgentId) -> bool {
        false
    }

    /// Resolves host-specific spawn settings before allocating the child.
    /// Returning `None` uses the runtime's ordinary model and effort overrides.
    async fn configure_spawn(
        &self,
        _request: &SpawnAgentRequest,
        _agent: &AgentSpec,
        _parent: &RunConfig,
    ) -> Result<Option<RunConfig>> {
        Ok(None)
    }

    /// Prepares the agent about to be spawned at [`SpawnedAgentRequest::path`].
    ///
    /// Called once per spawn, after the agent's path is reserved and before its rollout is created
    /// or it is added to the tree. An error refuses the spawn, and the model is told why. The spawn
    /// may be cancelled while this is pending; whatever the factory set up and has not yet handed
    /// back in the [`PreparedSpawnedAgent`] it must not leave behind needing to be released.
    ///
    /// # Errors
    ///
    /// Whatever keeps the host from preparing the agent.
    async fn prepare(&self, request: SpawnedAgentRequest<'_>) -> Result<PreparedSpawnedAgent>;
}

/// What a spawn asks a [`SpawnedAgentFactory`] to prepare.
#[derive(Debug, Clone, Copy)]
pub struct SpawnedAgentRequest<'a> {
    path: &'a AgentPath,
    agent: &'a Arc<AgentSpec>,
    agent_type: Option<&'a AgentId>,
    session_id: &'a SessionId,
    parent_session_id: Option<&'a SessionId>,
    forked: bool,
    config: &'a RunConfig,
}

impl<'a> SpawnedAgentRequest<'a> {
    pub(super) const fn new(
        path: &'a AgentPath,
        agent: &'a Arc<AgentSpec>,
        agent_type: Option<&'a AgentId>,
        session_id: &'a SessionId,
        parent_session_id: Option<&'a SessionId>,
        forked: bool,
        config: &'a RunConfig,
    ) -> Self {
        Self {
            path,
            agent,
            agent_type,
            session_id,
            parent_session_id,
            forked,
            config,
        }
    }

    /// The session the agent will be: Codex's spawned thread id, which its rollout, its hooks and
    /// [`LiveAgent::session_id`](ra_core::agent::control::LiveAgent::session_id) name.
    #[must_use]
    pub const fn session_id(&self) -> &SessionId {
        self.session_id
    }

    /// The session of the agent that spawns it, when the tree knows it: the tree's root session
    /// for an agent spawned by the root.
    #[must_use]
    pub const fn parent_session_id(&self) -> Option<&SessionId> {
        self.parent_session_id
    }

    /// Whether the agent starts on a copy of its spawner's history, as Codex's spawned thread does
    /// when it is forked rather than started fresh.
    #[must_use]
    pub const fn forked(&self) -> bool {
        self.forked
    }

    /// Where the agent will live in the tree.
    #[must_use]
    pub const fn path(&self) -> &AgentPath {
        self.path
    }

    /// The declaration the spawn resolved: the registered agent named by `agent_type`, or the
    /// agent running the caller's current turn.
    #[must_use]
    pub const fn agent(&self) -> &Arc<AgentSpec> {
        self.agent
    }

    /// The agent type the caller asked for, if any.
    #[must_use]
    pub const fn agent_type(&self) -> Option<&AgentId> {
        self.agent_type
    }

    /// The run configuration the spawned session inherits before the host installs its services.
    #[must_use]
    pub const fn config(&self) -> &RunConfig {
        self.config
    }
}

/// A spawned agent as its host prepared it.
pub struct PreparedSpawnedAgent {
    agent: Arc<AgentSpec>,
    resources: Option<Arc<dyn SpawnedAgentResources>>,
    capabilities: Option<PreparedCapabilities>,
    prompt_cache_key_override: Option<String>,
    run_config: Option<RunConfigAdjustment>,
}

type RunConfigAdjustment = Arc<dyn Fn(RunConfig) -> RunConfig + Send + Sync>;

struct PreparedCapabilities {
    capabilities: Vec<Arc<dyn Capability>>,
    tools: Vec<Arc<dyn Tool>>,
}

impl PreparedSpawnedAgent {
    /// The agent will run `agent`, holding nothing the tree has to release.
    #[must_use]
    pub const fn new(agent: Arc<AgentSpec>) -> Self {
        Self {
            agent,
            resources: None,
            capabilities: None,
            prompt_cache_key_override: None,
            run_config: None,
        }
    }

    /// Adjusts the run configuration the agent's runs use, after the inherited settings and the
    /// other choices made here are applied: Codex's spawned session builds its own services, so a
    /// host replaces, for instance, the hooks and the per-session state its configuration carries.
    #[must_use]
    pub fn with_run_config(
        mut self,
        adjust: impl Fn(RunConfig) -> RunConfig + Send + Sync + 'static,
    ) -> Self {
        self.run_config = Some(Arc::new(adjust));
        self
    }

    /// Gives the agent resources of its own, released once the agent is closed or the tree shuts
    /// down — after its last run has ended, as Codex's session shutdown releases a thread's
    /// processes.
    #[must_use]
    pub fn with_resources(mut self, resources: Arc<dyn SpawnedAgentResources>) -> Self {
        self.resources = Some(resources);
        self
    }

    /// Selects this spawned agent's cache route instead of inheriting the parent's route.
    ///
    /// Codex ephemeral forks reuse the source route for the fork itself, while their descendants
    /// route by the fork's own session identity. Other run configuration stays inherited.
    #[must_use]
    pub fn with_prompt_cache_key_override(mut self, key: impl Into<String>) -> Self {
        self.prompt_cache_key_override = Some(key.into());
        self
    }

    /// Replaces the parent's prepared capability surface with this spawned agent's own, while
    /// retaining the other inherited run settings. Empty collections explicitly withdraw it.
    /// Without this call, the surface is inherited only by a child running the exact declaration
    /// supplied with the parent's run configuration, with the surface's tools installed. A handoff
    /// or a new declaration with the same agent ID does not transfer that ownership.
    ///
    /// The agent must already contain the static instructions and exact shared tools. Runtime
    /// assembly skips that static channel, checks bound declarations and replaces handlers at
    /// their original positions, as in [`RunConfig::with_prepared_capabilities`].
    #[must_use]
    pub fn with_prepared_capabilities(
        mut self,
        capabilities: impl IntoIterator<Item = Arc<dyn Capability>>,
        tools: impl IntoIterator<Item = Arc<dyn Tool>>,
    ) -> Self {
        self.capabilities = Some(PreparedCapabilities {
            capabilities: capabilities.into_iter().collect(),
            tools: tools.into_iter().collect(),
        });
        self
    }

    /// Without an explicit choice, the child keeps the parent's prepared surface only when it runs
    /// the declaration that surface was installed on. A different agent, such as one named by
    /// `agent_type`, plans its own tools as a Codex sub-agent does, so the surface is withdrawn.
    pub(super) fn configure_run(
        &self,
        config: RunConfig,
        initial_agent: Option<&Arc<AgentSpec>>,
    ) -> RunConfig {
        let config = if let Some(key) = &self.prompt_cache_key_override {
            config.with_prompt_cache_key_override(key)
        } else {
            config
        };
        let config = match &self.capabilities {
            Some(prepared) => config.with_prepared_capabilities(
                prepared.capabilities.iter().cloned(),
                prepared.tools.iter().cloned(),
            ),
            None => config.inherited_by(&self.agent, initial_agent),
        };
        match &self.run_config {
            Some(adjust) => adjust(config),
            None => config,
        }
    }

    pub(super) fn into_parts(self) -> (Arc<AgentSpec>, Option<Arc<dyn SpawnedAgentResources>>) {
        (self.agent, self.resources)
    }
}

impl std::fmt::Debug for PreparedSpawnedAgent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreparedSpawnedAgent")
            .field("agent", &self.agent.id())
            .field("has_resources", &self.resources.is_some())
            .field("has_prepared_capabilities", &self.capabilities.is_some())
            .field("prompt_cache_key_override", &self.prompt_cache_key_override)
            .field("adjusts_run_config", &self.run_config.is_some())
            .finish()
    }
}

/// What one spawned agent holds apart from the rest of the tree.
#[async_trait]
pub trait SpawnedAgentResources: Send + Sync {
    /// Releases the resources once the agent's runs have stopped. Called at most once.
    async fn shutdown(&self);

    /// The agent's rollout has been created, with the recorder its runs record through. Called at
    /// most once, before the agent's first run; not called for a tree without a rollout store.
    fn rollout_created(&self, _recorder: &Arc<dyn RolloutRecorder>) {}

    /// A run of the agent has ended — completed, failed or cancelled — so what was kept for that
    /// run can go. A run paused for approval has not ended; it is reported once it does.
    fn run_ended(&self, _run_id: &RunId) {}
}
