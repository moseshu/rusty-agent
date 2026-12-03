//! Product host assembly, workspace capability binding, and event routing.

use std::{collections::BTreeMap, fmt, io, path::Path, sync::Arc};

use ra_context::{
    budget::ToolResultBudget,
    compaction::CompactionCapability,
    eviction::ToolOutputReferenceTrimmer,
    window::{ContextWindowConfig, ContextWindowThresholdRatio},
};

/// Codex's `ModelInfo::auto_compact_token_limit` without a configured limit: nine tenths of the
/// model's context window. The thread compares it with the provider-reported total of its whole
/// history, as Codex does, so it sits above the framework default, which an item-only estimate
/// reaches with instructions and tool definitions left out.
const CODEX_AUTO_COMPACT_RATIO: ContextWindowThresholdRatio =
    ContextWindowThresholdRatio::from_basis_points(9_000);

/// Codex's `DEFAULT_STREAM_MAX_RETRIES`, which bounds its compaction request's retries.
const CODEX_COMPACTION_MAX_RETRIES: u32 = 5;

/// Retries a thread's compaction summary request the way Codex retries its compaction request.
///
/// Codex retries a failed compaction request with backoff up to the provider's retry limit, except
/// for the failures it treats as final, and waits as long as the server's `Retry-After` asks
/// (`d3147716e0`, after the pinned baseline, narrows the retried failures to those). The runner
/// refuses replays that could duplicate accepted output. This policy keeps the existing
/// compaction classification explicitly, and adopts the delay a provider asked for.
///
/// A summary stream that closed before its terminal response, or that could not be decoded, is
/// retried as well: Codex's compaction loop retries those failures, including `CodexErr::Stream`
/// ("stream closed before response.completed"). The framework classifies them as behavior
/// failures, which are not retryable unchanged, so the policy names them.
/// An explicit incomplete response stays terminal, including when its reason is missing or
/// unknown and the adapter classifies it as a behavior failure too.
fn compaction_retry() -> ModelRetrySettings {
    ModelRetrySettings::new()
        .with_max_retries(CODEX_COMPACTION_MAX_RETRIES)
        .with_policy(Arc::new(CompactionRetryPolicy))
}

#[derive(Debug)]
struct CompactionRetryPolicy;

#[async_trait::async_trait]
impl ModelRetryPolicy for CompactionRetryPolicy {
    async fn evaluate(&self, context: &RetryPolicyContext<'_>) -> RetryDecision {
        // Codex's compaction loop returns ResponseIncomplete without retrying it.
        if ra_model::openai::response_failure_event(context.error()) == Some("response.incomplete")
        {
            return RetryDecision::no_retry();
        }
        let stream_failure = matches!(
            context.error(),
            ra_core::error::Error::Provider {
                kind: ra_core::error::ProviderErrorKind::Behavior,
                ..
            }
        );
        if !context.error().is_retryable() && !stream_failure {
            return RetryDecision::no_retry();
        }
        let delay = context
            .provider_advice()
            .and_then(RetryAdvice::retry_after)
            .or_else(|| {
                context
                    .normalized()
                    .and_then(NormalizedProviderError::retry_after)
            });
        match delay {
            Some(delay) => RetryDecision::retry().with_delay(delay),
            None => RetryDecision::retry(),
        }
    }
}
use ra_core::{
    capability::Capability,
    event::{HostEventEmitter, HostEventSink, NoopHostEventSink},
    item::AgentId,
    model::{
        ModelRetryPolicy, ModelRetrySettings, NormalizedProviderError, RetryAdvice, RetryDecision,
        RetryPolicyContext,
    },
    skill::SkillCatalog,
    state::EventSeqAllocator,
    tool::{Tool, ToolNamespace, ToolServices},
    user_input::UserInputPort,
    web::WebAccess,
};

use ra_exec::{
    fs::{RootedFileSystem, Workspace},
    session::ProcessManager,
};
use ra_runtime::runner::RunConfig;
use ra_tools::agent_ns::COLLABORATION_NAMESPACE;
use ra_tools::capability::{
    ApplyPatchCapability, FilesystemCapability, SearchCapability, ShellCapability,
    SkillsCapability, SkillsNsCapability, TodoCapability, ViewImageCapability, WebCapability,
};

/// The host runtime context and capabilities for the coding agent.
///
/// `CodingHost` is the product's concrete implementation of the framework's application context
/// and tool services. It owns the workspace root capability and the host event sink, ensuring
/// clean separation between:
///
/// - **Model-Visible Channel**: [`ToolOutput`](ra_core::tool::ToolOutput) containing structured
///   [`ObservationMetadata`](ra_core::tool::ObservationMetadata) rendered into text for the model.
/// - **Host-Visible Channel**: [`HostEvent`](ra_core::event::HostEvent) emitted to UI, telemetry,
///   and rollout logs without leaking into model prompts.
#[derive(Clone)]
#[allow(clippy::struct_excessive_bools)] // Independent feature choices, not mutually exclusive states.
pub struct CodingHost {
    workspace: Workspace,
    mcp: Option<Arc<crate::mcp::CodingMcpRuntime>>,
    process_manager: Arc<ProcessManager>,
    event_sink: Arc<dyn HostEventSink>,
    exec_permission_approvals: bool,
    web: Option<Arc<dyn WebAccess>>,
    web_fallback: Option<Arc<dyn crate::web_search::WebSearchFallbackAdapter>>,
    web_search: Option<crate::web_search::CodingWebSearch>,
    /// Catalog result kinds for hosted search, installed with a thread's product configuration.
    web_search_models: Option<Arc<dyn crate::web_search::WebSearchModels>>,
    skills: Option<Arc<dyn SkillCatalog>>,
    skill_providers: Option<ra_tools::skills_ns::SkillProviders>,
    skill_roots: BTreeMap<String, Workspace>,
    skill_catalog_prompt: crate::skills::SkillCatalogPromptConfig,
    skill_discovery: Option<crate::skills::SkillDiscoveryConfig>,
    plugin_skills: Option<Arc<crate::plugins::PluginServices>>,
    thread_config: Option<Arc<crate::thread_config::ThreadConfigRefresh>>,
    user_input: Option<Arc<dyn UserInputPort>>,
    request_user_input: bool,
    collaboration: Option<Collaboration>,
    product_collaboration: Option<Arc<crate::multi_agent::ThreadCollaboration>>,
    read_only_role_restrictions: bool,
    /// Set on the host a spawned agent is assembled from.
    spawned_agent: bool,
    capabilities: Vec<Arc<dyn Capability>>,
}

/// Codex's default namespace for the collaboration tools.
pub(crate) fn default_collaboration_namespace() -> ra_core::error::Result<ToolNamespace> {
    ToolNamespace::new(COLLABORATION_NAMESPACE)
}

/// Where the collaboration tools are advertised.
#[derive(Clone)]
enum CollaborationNamespace {
    /// Codex's default, [`COLLABORATION_NAMESPACE`].
    Default,
    /// A namespace the host chose, or bare names with `None`.
    Chosen(Option<ToolNamespace>),
}

/// How the collaboration tools are offered: the host's counterpart of Codex's
/// `multi_agent_v2` configuration.
#[derive(Clone)]
struct Collaboration {
    /// Codex's `tool_namespace`.
    namespace: CollaborationNamespace,
    /// Whether spawned agents are offered the tools as well (see
    /// [`CodingHost::with_spawned_agent_collaboration`]).
    spawned_agents: bool,
}

impl fmt::Debug for CodingHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodingHost")
            .field("workspace", &self.workspace)
            .field("has_event_sink", &true)
            .finish_non_exhaustive()
    }
}

impl CodingHost {
    /// Opens the workspace root and creates a coding host with a default no-op event sink.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if `workspace_root` cannot be opened.
    pub fn open(workspace_root: impl AsRef<Path>) -> io::Result<Self> {
        let workspace = Workspace::open(workspace_root)?;
        Ok(Self {
            workspace,
            mcp: None,
            process_manager: Arc::new(ProcessManager::default()),
            event_sink: Arc::new(NoopHostEventSink),
            exec_permission_approvals: false,
            web: None,
            web_fallback: None,
            web_search: Some(crate::web_search::CodingWebSearch::default()),
            web_search_models: None,
            skills: None,
            skill_providers: None,
            skill_roots: BTreeMap::new(),
            skill_catalog_prompt: crate::skills::SkillCatalogPromptConfig::default(),
            skill_discovery: None,
            plugin_skills: None,
            thread_config: None,
            user_input: None,
            request_user_input: false,
            collaboration: None,
            product_collaboration: None,
            read_only_role_restrictions: false,
            spawned_agent: false,
            capabilities: Vec::new(),
        })
    }

    /// The same host with a process manager of its own, for a thread whose commands must not mix
    /// with another's: each Codex session has its own unified-exec process manager, so listing or
    /// stopping one thread's background terminals leaves the others' alone.
    #[must_use]
    pub fn with_new_process_manager(&self) -> Self {
        Self {
            process_manager: Arc::new(ProcessManager::default()),
            ..self.clone()
        }
    }

    /// Explicitly selects the `WebAccess` function-tool product extension.
    #[must_use]
    pub fn with_web_access(mut self, access: Arc<dyn WebAccess>) -> Self {
        self.web = Some(access);
        self.web_search = None;
        self.web_fallback = None;
        self
    }

    /// Installs a plain `WebAccess` fallback. It supports only Live mode without search options;
    /// Cached remains the default and therefore does not enable this backend automatically.
    /// Preserves existing native settings, or restores their defaults after `with_web_access`.
    #[must_use]
    pub fn with_web_access_fallback(self, access: Arc<dyn WebAccess>) -> Self {
        self.with_web_access_fallback_adapter(Arc::new(crate::web_search::UnrestrictedWebAccess(
            access,
        )))
    }

    /// Installs a product adapter that explicitly guarantees the effective search constraints.
    /// Native settings are preserved; selecting `with_web_search` later updates those settings
    /// without removing this adapter. Selecting `with_web_access` removes the adapter instead.
    #[must_use]
    pub fn with_web_access_fallback_adapter(
        mut self,
        adapter: Arc<dyn crate::web_search::WebSearchFallbackAdapter>,
    ) -> Self {
        self.web = None;
        self.web_fallback = Some(adapter);
        self.web_search
            .get_or_insert_with(crate::web_search::CodingWebSearch::default);
        self
    }

    pub(crate) fn has_web_fallback(&self) -> bool {
        self.web_fallback.is_some()
    }

    /// Selects native settings, preserving an installed fallback adapter. Suppresses the legacy
    /// standalone `WebAccess` extension when no fallback adapter is installed.
    #[must_use]
    pub fn with_web_search(mut self, config: crate::web_search::CodingWebSearch) -> Self {
        self.web_search = Some(config);
        self
    }

    /// Applies a thread's product search settings, leaving a host that selected the `WebAccess`
    /// extension without native search, and reads each turn's result kind from `models`.
    pub(crate) fn with_product_web_search(
        mut self,
        configure: impl FnOnce(
            &crate::web_search::CodingWebSearch,
        ) -> crate::web_search::CodingWebSearch,
        models: Option<Arc<dyn crate::web_search::WebSearchModels>>,
    ) -> Self {
        if let Some(config) = &self.web_search {
            self.web_search = Some(configure(config));
            self.web_search_models = models;
        }
        self
    }

    /// Native search settings with the per-turn model lookup a product configuration installed.
    pub(crate) fn turn_web_search(&self) -> Option<crate::web_search::TurnWebSearch> {
        self.web_search.clone().map(|config| {
            crate::web_search::TurnWebSearch::new(config, self.web_search_models.clone())
        })
    }

    /// Native Responses search configuration, absent when the `WebAccess` extension is selected.
    #[must_use]
    pub const fn web_search(&self) -> Option<&crate::web_search::CodingWebSearch> {
        self.web_search.as_ref()
    }

    /// Selects the merged `skill` compatibility extension.
    /// Configuring Host discovery or an available namespace source as well fails agent assembly.
    #[must_use]
    pub fn with_skill_catalog(mut self, catalog: Arc<dyn SkillCatalog>) -> Self {
        self.skills = Some(catalog);
        self
    }

    /// Selects the Codex `skills.list` / `skills.read` interface with independently granted skill
    /// roots. Map each executor `authority.id` to its root, which may be outside the coding
    /// workspace. The default result budget bounds pages before output projection.
    /// Executor discovery requires a provider and at least one granted root; a cloud provider
    /// needs no executor roots. Configuring the merged catalog and an available namespace source
    /// together fails assembly. With neither source available, no tools are installed.
    /// The available-skills catalog is resolved per run, before the first model call. This does
    /// not discover disk skills; metadata comes from the configured providers.
    /// Explicit dollar or linked mentions load selected main prompts into the run's user history.
    #[must_use]
    pub fn with_skill_providers(
        mut self,
        providers: ra_tools::skills_ns::SkillProviders,
        executor_roots: BTreeMap<String, Workspace>,
    ) -> Self {
        self.skill_providers = Some(providers);
        self.skill_roots = executor_roots;
        self
    }

    /// Enables Host skill metadata discovery per run. Project and explicitly selected plugin
    /// roots contribute file locators, independently of Executor/Cloud namespace providers.
    /// Discovery is disabled by default. The allowlist filters context, not file or execution
    /// permissions; this call grants no additional filesystem access or plugin trust.
    #[must_use]
    pub fn with_skill_discovery(mut self, config: crate::skills::SkillDiscoveryConfig) -> Self {
        self.skill_discovery = Some(config);
        self
    }

    /// Lists Host skills from explicitly selected plugin services on each run: the effective
    /// user, project, bundled and plugin skills for the workspace root, with configuration rules
    /// applied. Product threads use their loaded configuration and build a local MCP registry
    /// unless the host supplies one. Standalone runs use the latest service configuration.
    /// This replaces [`Self::with_skill_discovery`]; configuring both fails agent assembly.
    #[must_use]
    pub fn with_plugin_skills(mut self, services: Arc<crate::plugins::PluginServices>) -> Self {
        self.plugin_skills = Some(services);
        self
    }

    /// Configures the namespace catalog's model-window lookup, optional token override and usage
    /// instructions, and optional environment skill prerequisites. The window is resolved for
    /// each run, including its model override.
    /// This does not affect the independent merged catalog.
    #[must_use]
    pub fn with_skill_catalog_prompt(
        mut self,
        config: crate::skills::SkillCatalogPromptConfig,
    ) -> Self {
        self.skill_catalog_prompt = config;
        self
    }

    pub(crate) fn uses_skills_namespace(&self) -> bool {
        self.skill_providers.as_ref().is_some_and(|providers| {
            (providers.has_executor_provider() && !self.skill_roots.is_empty())
                || providers.has_cloud_provider()
        })
    }

    pub(crate) fn skill_tool_surface(&self) -> crate::skills::SkillToolSurface {
        if self.uses_skills_namespace() {
            crate::skills::SkillToolSurface::Namespace
        } else if self.skill_discovery.is_some()
            || self.plugin_skills.is_some()
            || self
                .skill_providers
                .as_ref()
                .is_some_and(ra_tools::skills_ns::SkillProviders::has_host_provider)
        {
            crate::skills::SkillToolSurface::Host
        } else {
            crate::skills::SkillToolSurface::Merged
        }
    }

    /// Adds an explicitly selected product capability. Roles and tiers select its tools together
    /// with its prompt and runtime behavior. Use `build_agent_with_control` for standalone runs
    /// and bind each request through the returned agent so its runtime contributions are installed.
    #[must_use]
    pub fn with_capability(mut self, capability: Arc<dyn Capability>) -> Self {
        self.capabilities.push(capability);
        self
    }

    /// The package services the host selected, if any.
    pub(crate) fn plugin_services(&self) -> Option<&Arc<crate::plugins::PluginServices>> {
        self.plugin_skills.as_ref()
    }

    pub(crate) fn bind_thread_config(
        &mut self,
        refresh: Arc<crate::thread_config::ThreadConfigRefresh>,
    ) {
        self.thread_config = Some(refresh);
    }

    pub(crate) fn plugin_input_contributor(
        &self,
    ) -> ra_core::error::Result<Option<Arc<dyn Capability>>> {
        self.plugin_skills
            .as_ref()
            .map(|services| {
                let cwd = ra_paths::AbsolutePathBuf::from_absolute_path(self.workspace.root())
                    .map_err(|error| {
                        ra_core::error::Error::config("workspace root must be absolute")
                            .with_source(error)
                    })?;
                Ok(Arc::new(
                    crate::plugins::input_contributor::PluginInputContributor::new(
                        Arc::clone(services),
                        cwd,
                        self.mcp.clone(),
                        self.thread_config.clone(),
                    )?,
                ) as Arc<dyn Capability>)
            })
            .transpose()
    }

    pub(crate) fn capabilities(&self) -> &[Arc<dyn Capability>] {
        &self.capabilities
    }

    /// Enables questions in Default mode and routes them to `port` for standalone runs.
    /// App-server threads replace this port with their own client connection.
    #[must_use]
    pub fn with_user_input(mut self, port: Arc<dyn UserInputPort>) -> Self {
        self.user_input = Some(port);
        self.request_user_input = true;
        self
    }

    pub(crate) const fn with_client_user_input(mut self) -> Self {
        self.request_user_input = true;
        self
    }

    pub(crate) const fn request_user_input_enabled(&self) -> bool {
        self.request_user_input
    }

    /// Selects the optional tool restrictions for read-only specialist and planner roles.
    ///
    /// Disabled by default: roles inherit the host's tools and sandbox, as in Codex. When enabled,
    /// these roles withhold `apply_patch` and the entire collaboration tool group, including
    /// messaging and follow-up tasks. Shell and web remain available. Commands follow the inherited
    /// sandbox, so this setting does not enforce filesystem read-only access.
    #[must_use]
    pub const fn with_read_only_role_restrictions(mut self, enabled: bool) -> Self {
        self.read_only_role_restrictions = enabled;
        self
    }

    pub(crate) const fn read_only_role_restrictions(&self) -> bool {
        self.read_only_role_restrictions
    }

    /// Configures collaboration with Codex's default `collaboration` namespace.
    ///
    /// Direct assembly and thread factories without product configuration use this as the
    /// host opt-in, subject to the selected profile. Product-configured threads select tools by
    /// collaboration version, including on the core profile. For those threads this method
    /// initializes the host namespace choice and supplies the host opt-in used to migrate
    /// legacy threads with no recorded version.
    ///
    /// The tools act on an agent tree. The thread factory gives each thread a tree of its own;
    /// a standalone caller builds the agent with
    /// [`build_agent_with_control`](crate::build_agent_with_control), which returns the tree to
    /// bind its runs to. Each spawned agent is assembled again from this host with a process
    /// manager of its own, as Codex starts each spawned agent as a session of its own.
    #[must_use]
    pub fn with_collaboration(mut self) -> Self {
        self.collaboration = Some(Collaboration {
            namespace: CollaborationNamespace::Default,
            spawned_agents: false,
        });
        self
    }

    /// Sets the namespace for collaboration tools, or uses bare names with `None`.
    ///
    /// Namespaces are an `OpenAI` Responses feature. Chat Completions and Anthropic adapters
    /// refuse a namespaced tool, so a host serving those providers selects bare names here.
    /// Call [`Self::with_collaboration`] first to initialize the host namespace choice. Without
    /// an explicit choice, product-configured threads use Codex's
    /// `features.multi_agent_v2.tool_namespace`; an explicit choice here takes precedence over that
    /// setting, because it states what the host's model adapters accept.
    #[must_use]
    pub fn with_collaboration_namespace(mut self, namespace: Option<ToolNamespace>) -> Self {
        if let Some(collaboration) = &mut self.collaboration {
            collaboration.namespace = CollaborationNamespace::Chosen(namespace);
        }
        self
    }

    /// Offers the collaboration tools to spawned agents too.
    ///
    /// Hosts that assemble agents directly or use a thread factory without product configuration
    /// state model support here. Product-configured threads ignore this setter: every child,
    /// including one spawned by a thread migrated from the former host assembly, is offered the
    /// tools only when its current model's catalog entry declares V2. This setter requires
    /// [`Self::with_collaboration`].
    #[must_use]
    pub fn with_spawned_agent_collaboration(mut self) -> Self {
        if let Some(collaboration) = &mut self.collaboration {
            collaboration.spawned_agents = true;
        }
        self
    }

    /// The host a spawned agent is assembled from: this host, with a process manager of its own.
    pub(crate) fn for_spawned_agent(&self) -> Self {
        Self {
            spawned_agent: true,
            ..self.with_new_process_manager()
        }
    }

    pub(crate) const fn is_spawned_agent(&self) -> bool {
        self.spawned_agent
    }

    pub(crate) fn with_product_collaboration(
        mut self,
        product: Arc<crate::multi_agent::ThreadCollaboration>,
    ) -> Self {
        self.product_collaboration = Some(product);
        self
    }

    pub(crate) fn product_collaboration(
        &self,
    ) -> Option<&Arc<crate::multi_agent::ThreadCollaboration>> {
        self.product_collaboration.as_ref()
    }

    pub(crate) const fn collaboration_enabled(&self) -> bool {
        self.product_collaboration.is_some() || self.collaboration.is_some()
    }

    /// Whether the agent assembled from this host is offered the collaboration tools.
    pub(crate) fn collaboration_offered(&self) -> bool {
        match &self.product_collaboration {
            Some(product) => product.can_offer_tools(),
            None => self
                .collaboration
                .as_ref()
                .is_some_and(|collaboration| !self.spawned_agent || collaboration.spawned_agents),
        }
    }

    /// The namespace the collaboration tools are advertised in, if any.
    ///
    /// An explicit [`Self::with_collaboration_namespace`] choice wins, because it states what the
    /// host's model adapters accept; otherwise a product thread takes Codex's
    /// `features.multi_agent_v2.tool_namespace`, and anything else Codex's default.
    pub(crate) fn collaboration_namespace(&self) -> ra_core::error::Result<Option<ToolNamespace>> {
        match self
            .collaboration
            .as_ref()
            .map(|collaboration| &collaboration.namespace)
        {
            Some(CollaborationNamespace::Chosen(namespace)) => Ok(namespace.clone()),
            Some(CollaborationNamespace::Default) | None => match &self.product_collaboration {
                Some(product) => product.tool_namespace().map(ToolNamespace::new).transpose(),
                None => default_collaboration_namespace().map(Some),
            },
        }
    }

    pub(crate) fn web_capability(&self) -> ra_core::error::Result<Option<Arc<dyn Capability>>> {
        if let (Some(adapter), Some(config)) = (&self.web_fallback, &self.web_search) {
            return Ok(Some(Arc::new(crate::web_search::FallbackCapability::new(
                config.clone(),
                Arc::clone(adapter),
            )?)));
        }
        if self.web_search.is_some() {
            return Ok(None);
        }
        self.web
            .clone()
            .map(|access| {
                WebCapability::new(access)
                    .map(|capability| Arc::new(capability) as Arc<dyn Capability>)
            })
            .transpose()
    }

    pub(crate) fn skills_capability(&self) -> ra_core::error::Result<Option<SkillsCapability>> {
        if self.skills.is_some()
            && (self.skill_tool_surface() != crate::skills::SkillToolSurface::Merged)
        {
            return Err(ra_core::error::Error::config(
                "configure either the merged skill catalog or skills namespace providers/Host discovery, not both",
            ));
        }
        self.skills.clone().map(SkillsCapability::new).transpose()
    }

    pub(crate) fn skills_ns_capability(
        &self,
        profile: crate::profile::CodingProfile,
    ) -> ra_core::error::Result<Option<crate::skills::SkillCatalogCapability>> {
        let budget = ToolResultBudget::default();
        let mut providers = self.skill_providers.clone().unwrap_or_default();
        if self.skill_discovery.is_some() && self.plugin_skills.is_some() {
            return Err(ra_core::error::Error::config(
                "configure either Host skill discovery or plugin skills, not both",
            ));
        }
        if let Some(services) = &self.plugin_skills {
            let cwd = ra_paths::AbsolutePathBuf::from_absolute_path(self.workspace.root())
                .map_err(|error| {
                    ra_core::error::Error::config("workspace root must be absolute")
                        .with_source(error)
                })?;
            providers = providers.with_host_provider(Arc::new(
                crate::plugins::PluginSkillProvider::new(Arc::clone(services), cwd)
                    .with_thread_config(self.thread_config.clone()),
            ));
        }
        if let Some(config) = &self.skill_discovery {
            providers = providers.with_host_provider(Arc::new(crate::skills::HostSkillProvider {
                config: config.clone(),
                workspace_root: self.workspace.root().to_path_buf(),
            }));
        }
        Some(providers)
            .filter(|providers| {
                self.uses_skills_namespace()
                    || providers.has_host_provider()
                    || self.skill_catalog_prompt.has_requirements()
            })
            .map(|providers| {
                let capability = if profile == crate::profile::CodingProfile::Core
                    && self.skill_catalog_prompt.has_requirements()
                {
                    SkillsNsCapability::host_catalog_with_requirements(
                        providers,
                        self.skill_roots.clone(),
                    )
                } else if profile == crate::profile::CodingProfile::Core
                    && providers.has_host_provider()
                {
                    SkillsNsCapability::host_catalog(providers)
                } else {
                    SkillsNsCapability::new(
                        providers,
                        self.skill_roots.clone(),
                        budget.max_bytes().min(
                            budget
                                .max_tokens()
                                .saturating_mul(ra_core::prompt::CHARS_PER_TOKEN),
                        ),
                    )
                };
                capability.map(|capability| {
                    let history = self.thread_config.as_ref().filter(|_| {
                        self.skill_tool_surface() == crate::skills::SkillToolSurface::Host
                    });
                    let capability = if history.is_some() {
                        capability.with_catalog_history()
                    } else {
                        capability
                    };
                    let capability = crate::skills::SkillCatalogCapability::new(
                        capability,
                        self.skill_catalog_prompt.clone(),
                    );
                    if let Some(refresh) = history {
                        // The thread records catalog changes before each turn's prompt.
                        refresh.set_turn_start_catalog(capability.clone());
                    }
                    capability
                })
            })
            .transpose()
    }

    /// Lets `exec_command` ask for permissions of its own: Codex's `exec_permission_approvals`
    /// feature, off by default as Codex's is. The tool then offers `with_additional_permissions`
    /// and `additional_permissions`, and a call that asks for them is checked as Codex checks it
    /// and asks before it runs in a sandbox widened by them.
    #[must_use]
    pub const fn with_exec_permission_approvals(mut self) -> Self {
        self.exec_permission_approvals = true;
        self
    }

    /// Installs an explicitly configured MCP runtime shared by this host's threads.
    #[must_use]
    pub fn with_mcp_runtime(mut self, runtime: Arc<crate::mcp::CodingMcpRuntime>) -> Self {
        self.mcp = Some(runtime);
        self
    }

    /// The runtime used by tool discovery and the app server's control port.
    #[must_use]
    pub fn mcp_runtime(&self) -> Option<&Arc<crate::mcp::CodingMcpRuntime>> {
        self.mcp.as_ref()
    }

    /// Sets the host event sink.
    #[must_use]
    pub fn with_event_sink(mut self, event_sink: Arc<dyn HostEventSink>) -> Self {
        self.event_sink = event_sink;
        self
    }

    /// The capability-scoped filesystem handle for the workspace root.
    #[must_use]
    pub fn workspace_fs(&self) -> &Arc<RootedFileSystem> {
        self.workspace.filesystem()
    }

    /// The canonical workspace root that command tools use as their initial directory.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        self.workspace.root()
    }

    /// The manager shared by the command-start and command-interaction tools.
    #[must_use]
    pub fn process_manager(&self) -> &Arc<ProcessManager> {
        &self.process_manager
    }

    /// The background terminals of the commands this host's tools run, for the app server to
    /// load with a thread.
    #[must_use]
    pub fn background_terminals(&self) -> crate::background_terminals::CodingBackgroundTerminals {
        crate::background_terminals::CodingBackgroundTerminals::new(Arc::clone(
            &self.process_manager,
        ))
    }

    /// The items this host's tool calls show in a thread's turns, for the app server to show them
    /// by.
    #[must_use]
    pub fn thread_tool_items(&self) -> crate::thread_items::CodingThreadToolItems {
        crate::thread_items::CodingThreadToolItems::new(self.workspace_root())
    }

    /// The host event sink for this host.
    #[must_use]
    pub fn event_sink(&self) -> &Arc<dyn HostEventSink> {
        &self.event_sink
    }

    /// Constructs [`ToolServices`] with event routing and the coding product's result budget.
    ///
    /// The result budget is a host policy, not a tool setting: all completed observations keep
    /// their full session form, while the runtime projects only an oversized model-facing excerpt.
    pub fn build_tool_services(&self) -> ToolServices {
        let services = ToolServices::new()
            .with_event_sink(Arc::clone(&self.event_sink))
            .with_output_projector(Arc::new(ToolResultBudget::default()));
        match &self.user_input {
            Some(port) => services.with_user_input(Arc::clone(port)),
            None => services,
        }
    }

    /// Constructs the coding product's run policy with unlimited turns, at most eight concurrent
    /// function tools, reference-aware tool-output eviction and model-window-driven compaction.
    ///
    /// This affects only future model requests. Complete observations stay in the session and the
    /// `RunState` reference ledger lets a resumed run apply the same policy without rebuilding
    /// retention facts from prose.
    ///
    /// Compaction is installed as a capability rather than as a bare context processor, which is
    /// what its own declaration says it is: it belongs to the `compaction` family, and installing
    /// it as a loose processor would leave that family absent from the installed set — so a later
    /// capability that declares a dependency on it would be refused beside the very thing that
    /// satisfies it.
    ///
    /// A tool call whose argument text is not JSON is answered with the tool's own argument error
    /// without asking for approval, as Codex's handlers parse their arguments before any approval.
    /// This is a product choice: the framework default asks first, as the reference SDK does.
    pub fn build_run_config(&self) -> RunConfig {
        Self::build_run_config_with_compaction(Arc::new(
            CompactionCapability::default().with_context_windows(
                ContextWindowConfig::default()
                    .with_compaction_threshold_ratio(CODEX_AUTO_COMPACT_RATIO),
            ),
        ))
    }

    pub(crate) fn build_run_config_with_compaction(compaction: Arc<dyn Capability>) -> RunConfig {
        RunConfig::new()
            .with_unparsed_arguments_reported_before_approval(true)
            .with_max_turns(None)
            .with_max_function_tool_concurrency(8)
            .with_context_filter(Arc::new(ToolOutputReferenceTrimmer::default()))
            .with_compaction_retry(compaction_retry())
            .with_capability(compaction)
    }

    /// Creates the workspace-confined editing capability.
    pub fn apply_patch_capability(&self) -> ra_core::error::Result<ApplyPatchCapability> {
        Ok(ApplyPatchCapability::for_workspace(&self.workspace)?
            .with_approval_resolver(Arc::new(crate::thread_settings::patch_approval)))
    }

    /// Creates the workspace-confined file-reading capability.
    pub fn filesystem_capability(&self) -> ra_core::error::Result<FilesystemCapability> {
        FilesystemCapability::for_workspace(&self.workspace)
    }

    /// Creates the workspace-confined structured-discovery capability.
    pub fn search_capability(&self) -> ra_core::error::Result<SearchCapability> {
        SearchCapability::for_workspace(&self.workspace)
    }

    /// Creates the workspace-confined image capability.
    pub fn view_image_capability(&self) -> ra_core::error::Result<ViewImageCapability> {
        ViewImageCapability::for_workspace(&self.workspace)
    }

    /// Creates the plan-board capability.
    ///
    /// The only one that takes nothing from this host: a plan reaches no workspace and no process,
    /// so there is nothing here for it to be confined to. It is a method anyway, beside the others,
    /// because where a coding agent's capabilities come from is one answer rather than "the host,
    /// except for this one".
    pub fn todo_capability(&self) -> ra_core::error::Result<TodoCapability> {
        TodoCapability::new()
    }

    /// The `request_permissions` tool, asking the client of the thread it runs in. Codex offers it
    /// only behind its `request_permissions_tool` feature, which is off by default; a host that
    /// wants it adds it to its agent.
    ///
    /// # Errors
    ///
    /// Returns a configuration error when the tool's identity or schema cannot be built.
    pub fn request_permissions_tool(&self) -> ra_core::error::Result<Arc<dyn ra_core::tool::Tool>> {
        Ok(Arc::new(
            ra_tools::request_permissions::RequestPermissionsTool::new(Arc::new(
                crate::request_permissions::CodingPermissionRequests,
            ))?,
        ))
    }

    /// Creates the workspace-rooted execution capability on this host's session manager.
    ///
    /// The manager is this host's rather than the capability's own, so the sessions an agent starts
    /// are the ones this host cancels and reports at closeout.
    pub fn shell_capability(&self) -> ra_core::error::Result<ShellCapability> {
        let base = self.process_manager.environment().clone();
        let mut policy = crate::thread_settings::CodingCommandPolicy::new(base);
        let mut capability =
            ShellCapability::for_workspace(&self.workspace, Arc::clone(&self.process_manager))?;
        if self.exec_permission_approvals {
            policy = policy.with_exec_permission_approvals();
            capability = capability.with_additional_permissions();
        }
        Ok(capability
            .with_completion_observer(Arc::new(crate::hooks::CodingExecCompletionObserver))
            .with_command_policy(Arc::new(policy))
            .with_stdin_policy(Arc::new(crate::thread_settings::CodingStdinPolicy)))
    }

    /// Creates the coding product's workspace-confined patch tool.
    ///
    /// This and the five entries below reach their tool through the capability that owns it rather
    /// than constructing one directly. A capability is where a tool's configuration is decided —
    /// which workspace confines it, which process manager it shares — so a second construction path
    /// beside it is a second set of those decisions, and the two disagree the first time either
    /// changes.
    pub fn apply_patch_tool(&self) -> ra_core::error::Result<Arc<dyn Tool>> {
        Ok(self.apply_patch_capability()?.apply_patch())
    }

    /// Creates the workspace-confined file-reading entry.
    pub fn read_file_tool(&self) -> ra_core::error::Result<Arc<dyn Tool>> {
        Ok(self.filesystem_capability()?.read_file())
    }

    /// Creates the workspace-confined text-search entry.
    pub fn grep_tool(&self) -> ra_core::error::Result<Arc<dyn Tool>> {
        Ok(self.search_capability()?.grep())
    }

    /// Creates the workspace-confined file-pattern lookup entry.
    pub fn glob_tool(&self) -> ra_core::error::Result<Arc<dyn Tool>> {
        Ok(self.search_capability()?.glob())
    }

    /// Creates the workspace-confined image entry.
    pub fn view_image_tool(&self) -> ra_core::error::Result<Arc<dyn Tool>> {
        Ok(self.view_image_capability()?.view_image())
    }

    /// Creates the plan-board entry.
    pub fn update_plan_tool(&self) -> ra_core::error::Result<Arc<dyn Tool>> {
        Ok(self.todo_capability()?.update_plan())
    }

    /// Creates the workspace-rooted command entry backed by this host's session manager.
    pub fn exec_command_tool(&self) -> ra_core::error::Result<Arc<dyn Tool>> {
        Ok(self.shell_capability()?.exec_command())
    }

    /// Creates the input entry for sessions started by [`Self::exec_command_tool`].
    pub fn write_stdin_tool(&self) -> ra_core::error::Result<Arc<dyn Tool>> {
        Ok(self.shell_capability()?.write_stdin())
    }

    /// Creates an authenticated [`HostEventEmitter`] bound to this host's sink and the given allocator.
    #[must_use]
    pub fn emitter(&self, agent_id: AgentId, allocator: EventSeqAllocator) -> HostEventEmitter {
        HostEventEmitter::new(agent_id, allocator, Arc::clone(&self.event_sink))
    }
}
