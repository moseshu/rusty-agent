//! Syntax checks for extension safety with file-and-type scoped upstream exceptions.

use syn::{Item, Visibility};

/// Public enums allowed to stay exhaustive.
///
/// `NextStep` is deliberate: it is the single point where control flow converges, the framework
/// `match`es it itself, and adding a state **must** be a compile error. An outward-facing data
/// enum and an inward-facing control-flow enum are constraints in opposite directions, not a
/// contradiction.
///
/// `ResolvedInstructions` is the same shape of decision. Its variants distinguish static and
/// generated system instructions from the explicitly selected volatile tail extension. Turn
/// preparation `match`es it to decide the placement. A `_` arm could silently misplace a new
/// variant, which is the failure the type was introduced to make impossible.
///
/// `SummarySlot` is a fixed external format, not an open classification. A tenth slot would make
/// an existing compaction summary no longer conform to its own durable format, so consumers must
/// be able to match all nine slots and a format change has to be deliberate and breaking.
///
/// `ShellInvocation` is the reference's `shell: bool | list[str]`, a closed union every sandbox
/// backend `match`es to shape the command it runs. A `_` arm would run a new kind of invocation
/// through whichever shaping the arm picked, so a new variant has to stop every backend at compile
/// time until it says how to run it.
///
/// `FileMode` names the reference's fixed `FileMode` values, the octal digits of one permission
/// triplet. The set is POSIX's, not an open classification, and code that turns a mode into bits
/// must be able to cover all of it.
const EXHAUSTIVE_ALLOWED: &[(&str, &str)] = &[
    // OAuth public states keep the coding API’s exhaustive matches. Runtime statuses follow the
    // existing lifecycle taxonomy and Codex’s startup event states, matched exhaustively by the host.
    (
        "crates/ra-mcp/src/oauth/auth_status.rs",
        "OAuthDiscoveryTimeout",
    ),
    ("crates/ra-mcp-protocol/src/lib.rs", "McpAuthState"),
    ("crates/ra-mcp-protocol/src/lib.rs", "McpLoginRequirement"),
    (
        "crates/ra-mcp/src/oauth/callback.rs",
        "McpOAuthCallbackMode",
    ),
    (
        "crates/ra-mcp/src/oauth/client_registration.rs",
        "McpOAuthClientRegistration",
    ),
    (
        "crates/ra-mcp/src/oauth/http_client.rs",
        "StreamableHttpRedirectMode",
    ),
    (
        "crates/ra-mcp/src/oauth/login_support.rs",
        "McpOAuthLoginSupport",
    ),
    (
        "crates/ra-mcp/src/oauth/login_support.rs",
        "McpOAuthScopesSource",
    ),
    ("crates/ra-mcp/src/oauth/runtime.rs", "McpOAuthRefreshMode"),
    // Existing test API projections have fixed variants for the storage implementation's branches.
    ("crates/ra-mcp/src/oauth.rs", "ResolvedStore"),
    ("crates/ra-mcp/src/oauth/store_lock.rs", "OAuthStoreKind"),
    (
        "crates/ra-mcp/src/oauth/store_lock.rs",
        "OAuthStoreLockKind",
    ),
    ("crates/ra-mcp-protocol/src/lib.rs", "McpStartupStatus"),
    (
        "crates/ra-mcp-protocol/src/lib.rs",
        "McpStartupFailureReason",
    ),
    // Codex core-plugin-common's identifier error stays exhaustive at the old re-export.
    ("crates/ra-plugin/src/identity.rs", "PluginIdError"),
    // Codex plugin/src/manifest.rs and provider.rs: manifest declarations, resource locators and
    // the containment error were public and exhaustive at their `ra_coding::plugins` paths, which
    // still re-export them. Codex utils/plugins classifies a root document into exactly three
    // schema states; consumers match all three to pick the manifest format.
    (
        "crates/ra-plugin/src/manifest.rs",
        "PluginManifestMcpServers",
    ),
    ("crates/ra-plugin/src/manifest.rs", "PluginManifestHooks"),
    ("crates/ra-plugin/src/provider.rs", "PluginResourceLocator"),
    ("crates/ra-plugin/src/provider.rs", "ResolvedPluginLocation"),
    ("crates/ra-plugin/src/provider.rs", "ResolvedPluginError"),
    (
        "crates/ra-plugin/src/plugin_namespace.rs",
        "AgentPluginSchemaStatus",
    ),
    // Codex skills/src/interface.rs, mentions.rs, parser.rs and lib.rs: the asset-path policy,
    // the two mention link kinds, the frontmatter parse errors and the system-skill install
    // error are public and exhaustive upstream and were so at their `ra_coding::skills` paths,
    // which still re-export them.
    (
        "crates/ra-skills/src/interface.rs",
        "SkillInterfaceAssetPolicy",
    ),
    ("crates/ra-skills/src/mentions.rs", "ToolMentionKind"),
    ("crates/ra-skills/src/parser.rs", "SkillParseError"),
    ("crates/ra-skills/src/system.rs", "SystemSkillsError"),
    // Codex hooks/src (types.rs, events/*.rs, engine/mod.rs): the after-agent hook event and
    // result, the permission decision a PermissionRequest hook returns, the session-start and
    // stop targets and the listed handler kinds are public and exhaustive upstream, and were so
    // at their `ra_coding::hooks` paths, which still re-export them.
    ("crates/ra-hooks/src/types.rs", "HookEvent"),
    ("crates/ra-hooks/src/types.rs", "HookResult"),
    (
        "crates/ra-hooks/src/events/permission_request.rs",
        "PermissionRequestDecision",
    ),
    (
        "crates/ra-hooks/src/events/session_start.rs",
        "StartHookTarget",
    ),
    ("crates/ra-hooks/src/events/stop.rs", "StopHookTarget"),
    ("crates/ra-hooks/src/engine.rs", "HookListEntryHandler"),
    // Codex hooks/src/engine/{matcher,output_parser}.rs: crate-private upstream, but public
    // modules at `ra_coding::hooks::{matcher, output_parser}` that the ported parser and matcher
    // tests use; the engine matches every variant.
    ("crates/ra-hooks/src/matcher.rs", "HookMatcher"),
    (
        "crates/ra-hooks/src/output_parser.rs",
        "PermissionRequestDecision",
    ),
    // Codex hooks/src/engine/mod.rs handler records, crate-private upstream and nameable only
    // through the feature-gated source-test facade that the ported engine tests use.
    ("crates/ra-hooks/src/engine.rs", "ConfiguredHandlerKind"),
    ("crates/ra-hooks/src/engine.rs", "HandlerSourcePath"),
    // Codex sandboxing/src/seatbelt.rs keeps allow-all and allowlist Unix-socket modes disjoint;
    // policy lowering matches both, and a third mode must be handled there, not defaulted.
    (
        "crates/ra-exec/src/sandbox/seatbelt_profile.rs",
        "UnixDomainSocketPolicy",
    ),
    ("crates/ra-core/src/step.rs", "NextStep"),
    ("crates/ra-core/src/agent.rs", "ResolvedInstructions"),
    ("crates/ra-context/src/compaction/summary.rs", "SummarySlot"),
    ("crates/ra-core/src/sandbox/session.rs", "ShellInvocation"),
    // Codex protocol/src/mcp_policy.rs defines closed deserialization unions. Adding a form must
    // force matcher and validation consumers to handle it rather than selecting a fallback.
    ("crates/ra-config/src/mcp_policy.rs", "McpServerIdentity"),
    (
        "crates/ra-config/src/mcp_policy.rs",
        "McpServerValueMatcher",
    ),
    ("crates/ra-config/src/mcp_policy.rs", "McpServerRequirement"),
    // Native shell and PID isolation choices are closed source control-flow unions.
    // Adding a variant must force each launch/detection backend to handle it.
    (
        "crates/ra-exec/src/filesystem/runtime_options.rs",
        "LinuxSandboxPidNamespace",
    ),
    ("crates/ra-exec/src/shell_detect.rs", "ShellType"),
    ("crates/ra-core/src/sandbox/types.rs", "FileMode"),
    // Codex @ 815ef9bb: app-server-protocol/src/protocol/v2/config.rs.
    // Config omits forced_chatgpt_workspace_id, forced_login_method and apps (account services).
    // ConfigLayerSource/Metadata/Layer gain From<ra_config::...>; request records gain Eq.
    // These representation adaptations preserve the retained fields, defaults and serde rules.
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfigLayerSource",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "AllowDenyRequirement",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "MergeStrategy",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "WriteStatus",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfigWriteErrorCode",
    ),
    // Codex's experimental feature catalog has a closed wire lifecycle.
    (
        "crates/ra-protocol/src/server/protocol/experimental_feature.rs",
        "ExperimentalFeatureStage",
    ),
    // Codex @ 815ef9bb: app-server-protocol/src/protocol/v2/{config,application,windows_sandbox}.rs.
    // The `configRequirements/read` wire unions; clients match their closed variant sets.
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "WindowsSandboxImplementation",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "BrowserUseAccessApprovalLifetime",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfiguredHookHandler",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "NetworkDomainPermission",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "NetworkUnixSocketPermission",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ResidencyRequirement",
    ),
    // Codex @ 815ef9bb: app-server-protocol/src/protocol/v2/plugin.rs.
    // PluginListMarketplaceKind retains Local, omitting Vertical, WorkspaceDirectory,
    // SharedWithMe and CreatedByMeRemote; PluginSource omits Remote (remote catalog/sharing).
    // Retained Local/Git/Npm source fields and tags keep the upstream shape.
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginListMarketplaceKind",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "SkillScope",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "HookHandlerMetadata",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginSource",
    ),
    // Codex @ 815ef9bb: protocol/src/protocol.rs hook lifecycle records, moved from `ra-protocol`
    // into `ra-hooks-protocol` (both `ra-protocol` and `ra-hooks` re-export them) so the hook
    // engine and the app server share the records without depending on each other.
    // Keep the core snake_case representation, not app-server v2's camelCase projection.
    // HookTrustStatus keeps its existing non_exhaustive adaptation.
    ("crates/ra-hooks-protocol/src/lib.rs", "HookHandlerType"),
    ("crates/ra-hooks-protocol/src/lib.rs", "HookExecutionMode"),
    ("crates/ra-hooks-protocol/src/lib.rs", "HookScope"),
    ("crates/ra-hooks-protocol/src/lib.rs", "HookSource"),
    ("crates/ra-hooks-protocol/src/lib.rs", "HookRunStatus"),
    ("crates/ra-hooks-protocol/src/lib.rs", "HookOutputEntryKind"),
    // Codex @ 815ef9bb: app-server-protocol/src/protocol/v2/hook.rs `HookEventName`, the
    // camelCase client projection the hook/started and hook/completed notifications carry. The
    // other enums of that file are generated by a macro and mirror the core records above.
    (
        "crates/ra-protocol/src/server/protocol/hook_notifications.rs",
        "HookEventName",
    ),
    // Codex v2/plugin.rs policy-source and schedule unions retain their closed source shape.
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginInstallPolicySource",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "ScheduledTaskSchedule",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "ScheduledTaskWeekday",
    ),
    // Codex @ 815ef9bb utils/pty/src/child_command.rs: each launch backend handles these
    // closed process-group/session choices explicitly; adding a choice must revisit every backend.
    (
        "crates/ra-exec/src/native_process/child_command.rs",
        "ProcessMode",
    ),
    // Codex codex-mcp/src/server.rs: explicit credential authority remains a closed decision.
    // It is public here because catalog snapshots and ra-coding cross the upstream crate boundary.
    ("crates/ra-mcp/src/lib.rs", "McpCredentialPolicy"),
    // Codex rmcp-client/src/protocol_mode.rs: retain its two source compatibility selections.
    // This value port does not claim that the SDK transport implements the newer lifecycle.
    ("crates/ra-mcp/src/lib.rs", "McpProtocolMode"),
    // Codex codex-mcp/src/catalog.rs registration provenance, environment authority and actions.
    // McpServerSource::Extension omits only host_owned_apps, used by the excluded account Apps
    // policy exemption. The other variants and precedence/authority meanings retain the source.
    (
        "crates/ra-mcp/src/registration_catalog.rs",
        "McpServerSource",
    ),
    (
        "crates/ra-mcp/src/registration_catalog.rs",
        "McpEnvironmentAuthority",
    ),
    (
        "crates/ra-mcp/src/registration_catalog.rs",
        "McpServerConflictAction",
    ),
    // Codex @ e58bf8f5 app-server-protocol/src/protocol/v2/plugin_search.rs: the search scope
    // keeps the source's three variants.
    (
        "crates/ra-protocol/src/server/protocol/plugin_search.rs",
        "PluginSearchScope",
    ),
];

/// Structs allowed to have public fields, by the file they are declared in and their name.
///
/// The bar is narrow on purpose: an upstream record or one of the projections listed inline below,
/// whether it configures something or reports a result, where the repository's porting rule already
/// fixes the shape and a builder would be this implementation inventing a surface the reference
/// does not have. A type this port introduced itself, such as a request that bundles a reference
/// method's keyword arguments, does not qualify and uses a constructor or a builder, as the rest of
/// the crate's public structs do.
///
/// Scoped by path so the exemption cannot spread to a same-named type elsewhere, and listed one by
/// one so adding another is a decision somebody makes rather than a module-wide pass. Each entry
/// names the upstream type it mirrors; the comments list exclusions and representation changes
/// so the rationale travels with the source. This is not a general exemption for product records,
/// nor approval of every omitted service. These exemptions retain source compatibility costs.
const PUBLIC_FIELDS_ALLOWED: &[(&str, &str)] = &[
    // Ported OAuth credential and discovery records retain their existing public fields.
    // Runtime plan and binding metadata carry host-supplied registration inputs.
    ("crates/ra-mcp/src/oauth.rs", "StoredOAuthTokens"),
    ("crates/ra-mcp/src/oauth.rs", "WrappedOAuthTokenResponse"),
    (
        "crates/ra-mcp/src/oauth/auth_status.rs",
        "StreamableHttpOAuthDiscovery",
    ),
    (
        "crates/ra-mcp/src/oauth/login_support.rs",
        "McpOAuthLoginConfig",
    ),
    (
        "crates/ra-mcp/src/oauth/login_support.rs",
        "ResolvedMcpOAuthScopes",
    ),
    ("crates/ra-mcp-runtime/src/lib.rs", "RuntimeMcpPlan"),
    ("crates/ra-mcp-runtime/src/lib.rs", "McpBindingMetadata"),
    // Codex plugin identity and contribution records retain literal construction through existing
    // product re-exports. App declarations are data only and do not access the account backend.
    ("crates/ra-plugin/src/identity.rs", "PluginId"),
    ("crates/ra-plugin/src/contributions.rs", "AppConnectorId"),
    ("crates/ra-plugin/src/contributions.rs", "AppDeclaration"),
    (
        "crates/ra-plugin/src/contributions.rs",
        "PluginCapabilitySummary",
    ),
    ("crates/ra-plugin/src/contributions.rs", "PluginHookSource"),
    (
        "crates/ra-plugin/src/executor_hook_source.rs",
        "ExecutorPluginHookSource",
    ),
    ("crates/ra-plugin/src/skill_roots.rs", "PluginIdentity"),
    ("crates/ra-plugin/src/skill_roots.rs", "PluginSkillRoot"),
    ("crates/ra-plugin/src/load_outcome.rs", "LoadedPlugin"),
    // Codex skills/src (loading, metadata, model, parser) and ext/skills/src/host_outcome.rs
    // records: public with public fields upstream, built by literal in the original tests and Host
    // loaders, and so at their `ra_coding::skills` paths.
    ("crates/ra-skills/src/host_outcome.rs", "SkillLoadOutcome"),
    ("crates/ra-skills/src/loading.rs", "SkillError"),
    ("crates/ra-skills/src/loading.rs", "LoadedSkillRoot"),
    ("crates/ra-skills/src/loading.rs", "LoadedSkills"),
    ("crates/ra-skills/src/loading.rs", "SkillRootLoadRequest"),
    (
        "crates/ra-skills/src/metadata_parser.rs",
        "ParsedSkillMetadata",
    ),
    ("crates/ra-skills/src/model.rs", "SkillMetadata"),
    ("crates/ra-skills/src/model.rs", "EnvironmentSkillMetadata"),
    ("crates/ra-skills/src/model.rs", "SkillPolicy"),
    ("crates/ra-skills/src/model.rs", "SkillInterface"),
    ("crates/ra-skills/src/model.rs", "SkillDependencies"),
    ("crates/ra-skills/src/model.rs", "SkillToolDependency"),
    ("crates/ra-skills/src/parser.rs", "ParsedSkillFrontmatter"),
    // Codex hooks/src records (declarations.rs, registry.rs, mcp.rs, types.rs, engine/mod.rs and
    // every events/*.rs request and outcome): public with public fields upstream, built by literal
    // by hosts and the original tests, and so at their `ra_coding::hooks` paths. The hook prompt
    // fragment is Codex protocol/src/items.rs `HookPromptFragment`, which the stop outcome carries.
    (
        "crates/ra-hooks/src/declarations.rs",
        "PluginHookDeclaration",
    ),
    ("crates/ra-hooks/src/registry.rs", "HooksConfig"),
    ("crates/ra-hooks/src/registry.rs", "HookListOutcome"),
    ("crates/ra-hooks/src/engine.rs", "HookListEntry"),
    ("crates/ra-hooks/src/mcp.rs", "HookMcpCall"),
    ("crates/ra-hooks/src/types.rs", "Hook"),
    ("crates/ra-hooks/src/types.rs", "HookPayload"),
    ("crates/ra-hooks/src/types.rs", "HookEventAfterAgent"),
    ("crates/ra-hooks/src/types.rs", "HookResponse"),
    ("crates/ra-hooks/src/lib.rs", "HookPromptFragment"),
    (
        "crates/ra-hooks/src/events/common.rs",
        "SubagentHookContext",
    ),
    ("crates/ra-hooks/src/events/compact.rs", "PreCompactRequest"),
    ("crates/ra-hooks/src/events/compact.rs", "PreCompactOutcome"),
    (
        "crates/ra-hooks/src/events/compact.rs",
        "PostCompactRequest",
    ),
    (
        "crates/ra-hooks/src/events/compact.rs",
        "StatelessHookOutcome",
    ),
    (
        "crates/ra-hooks/src/events/interrupt.rs",
        "InterruptRequest",
    ),
    (
        "crates/ra-hooks/src/events/interrupt.rs",
        "InterruptOutcome",
    ),
    (
        "crates/ra-hooks/src/events/permission_request.rs",
        "PermissionRequestRequest",
    ),
    (
        "crates/ra-hooks/src/events/permission_request.rs",
        "PermissionRequestOutcome",
    ),
    (
        "crates/ra-hooks/src/events/post_tool_use.rs",
        "PostToolUseRequest",
    ),
    (
        "crates/ra-hooks/src/events/post_tool_use.rs",
        "PostToolUseOutcome",
    ),
    (
        "crates/ra-hooks/src/events/pre_tool_use.rs",
        "PreToolUseRequest",
    ),
    (
        "crates/ra-hooks/src/events/pre_tool_use.rs",
        "PreToolUseOutcome",
    ),
    (
        "crates/ra-hooks/src/events/session_end.rs",
        "SessionEndRequest",
    ),
    (
        "crates/ra-hooks/src/events/session_end.rs",
        "SessionEndOutcome",
    ),
    (
        "crates/ra-hooks/src/events/session_start.rs",
        "SessionStartRequest",
    ),
    (
        "crates/ra-hooks/src/events/session_start.rs",
        "SessionStartOutcome",
    ),
    ("crates/ra-hooks/src/events/stop.rs", "StopRequest"),
    ("crates/ra-hooks/src/events/stop.rs", "StopOutcome"),
    (
        "crates/ra-hooks/src/events/user_prompt_submit.rs",
        "UserPromptSubmitRequest",
    ),
    (
        "crates/ra-hooks/src/events/user_prompt_submit.rs",
        "UserPromptSubmitOutcome",
    ),
    // Codex hooks/src/engine/output_parser.rs parsed outputs: crate-private upstream, but public
    // at `ra_coding::hooks::output_parser`, where the ported parser tests read them field by field.
    ("crates/ra-hooks/src/output_parser.rs", "UniversalOutput"),
    ("crates/ra-hooks/src/output_parser.rs", "SessionStartOutput"),
    ("crates/ra-hooks/src/output_parser.rs", "PreToolUseOutput"),
    (
        "crates/ra-hooks/src/output_parser.rs",
        "PermissionRequestOutput",
    ),
    ("crates/ra-hooks/src/output_parser.rs", "PostToolUseOutput"),
    (
        "crates/ra-hooks/src/output_parser.rs",
        "UserPromptSubmitOutput",
    ),
    ("crates/ra-hooks/src/output_parser.rs", "StopOutput"),
    (
        "crates/ra-hooks/src/output_parser.rs",
        "StatelessHookOutput",
    ),
    ("crates/ra-hooks/src/output_parser.rs", "InterruptOutput"),
    // Codex hooks/src engine, runner, discovery and output-spill records: crate-private upstream
    // and nameable only through the feature-gated source-test facade the ported tests use.
    ("crates/ra-hooks/src/engine.rs", "ClaudeHooksEngine"),
    ("crates/ra-hooks/src/engine.rs", "CommandShell"),
    ("crates/ra-hooks/src/engine.rs", "ConfiguredHandler"),
    ("crates/ra-hooks/src/engine.rs", "HandlerRunResult"),
    (
        "crates/ra-hooks/src/engine/command_runner.rs",
        "CommandHookRuntime",
    ),
    ("crates/ra-hooks/src/engine/discovery.rs", "DiscoveryResult"),
    ("crates/ra-hooks/src/output_spill.rs", "AdditionalContext"),
    // Codex plugin/src/manifest.rs: parsed manifests are generic over their resource locator and
    // are rebuilt field by field when owners map resources, as they were at the product path.
    ("crates/ra-plugin/src/manifest.rs", "PluginManifest"),
    ("crates/ra-plugin/src/manifest.rs", "PluginManifestPaths"),
    (
        "crates/ra-plugin/src/manifest.rs",
        "PluginManifestInterface",
    ),
    // Private native records become nameable only through the feature-gated source-test facade.
    // The launch request retains the filesystem-facing fields of Codex's sandbox ExecRequest;
    // SandboxCwd and CancellableReader keep the source records used by the original tests.
    (
        "crates/ra-exec/src/filesystem/fs_sandbox.rs",
        "SandboxExecRequest",
    ),
    ("crates/ra-exec/src/filesystem/fs_sandbox.rs", "SandboxCwd"),
    // Codex protocol/src/network_policy.rs and core/src/network_policy_decision.rs records, built
    // by literal in the original decision tests.
    (
        "crates/ra-coding/src/network_policy_decision.rs",
        "NetworkPolicyDecisionPayload",
    ),
    (
        "crates/ra-coding/src/network_policy_decision.rs",
        "ExecPolicyNetworkRuleAmendment",
    ),
    // Codex sandboxing/src/seatbelt.rs managed-network inputs: the Seatbelt argument bundle and
    // the derived proxy policy inputs the original seatbelt tests build by literal.
    (
        "crates/ra-exec/src/sandbox/seatbelt_profile.rs",
        "CreateSeatbeltCommandArgsParams",
    ),
    (
        "crates/ra-exec/src/sandbox/seatbelt_profile.rs",
        "ProxyPolicyInputs",
    ),
    (
        "crates/ra-exec/src/filesystem/local_file_system_read.rs",
        "CancellableReader",
    ),
    // Source runtime options, shell results and per-server parser outcomes retain their records.
    (
        "crates/ra-exec/src/filesystem/runtime_options.rs",
        "ExecServerRuntimeOptions",
    ),
    ("crates/ra-exec/src/shell_detect.rs", "DetectedShell"),
    (
        "crates/ra-mcp/src/plugin_config.rs",
        "PluginMcpServerParseError",
    ),
    (
        "crates/ra-mcp/src/plugin_config.rs",
        "PluginMcpConfigParseOutcome",
    ),
    // Codex protocol/src/mcp_policy.rs records retain their field-for-field upstream shape.
    ("crates/ra-config/src/mcp_policy.rs", "EnvironmentMcpPolicy"),
    (
        "crates/ra-config/src/mcp_policy.rs",
        "McpServerCommandMatcher",
    ),
    (
        "crates/ra-config/src/mcp_policy.rs",
        "PluginMcpRequirements",
    ),
    // Codex ext/skills/src/required.rs::EnvironmentSkillRequirements is a borrowed public record.
    (
        "crates/ra-tools/src/skills_ns/required.rs",
        "EnvironmentSkillRequirements",
    ),
    // Codex skill catalog and callback records retain the upstream public field surface.
    ("crates/ra-tools/src/skills_ns/catalog.rs", "SkillAuthority"),
    ("crates/ra-tools/src/skills_ns/catalog.rs", "SkillPackageId"),
    (
        "crates/ra-tools/src/skills_ns/catalog.rs",
        "SkillCatalogEntry",
    ),
    ("crates/ra-tools/src/skills_ns/catalog.rs", "SkillCatalog"),
    (
        "crates/ra-tools/src/skills_ns/catalog.rs",
        "SkillReadResult",
    ),
    (
        "crates/ra-tools/src/skills_ns/catalog.rs",
        "SkillProviderError",
    ),
    (
        "crates/ra-tools/src/skills_ns/provider.rs",
        "SkillListQuery",
    ),
    (
        "crates/ra-tools/src/skills_ns/provider.rs",
        "SkillReadRequest",
    ),
    // Agents SDK WebSearchTool, its image settings and OpenAI filter/location records. Their
    // public fields preserve the upstream configuration surface and forward-compatible filters.
    (
        "crates/ra-model/src/openai/responses/web_search.rs",
        "WebSearchTool",
    ),
    (
        "crates/ra-model/src/openai/responses/web_search.rs",
        "WebSearchToolImageSettings",
    ),
    (
        "crates/ra-model/src/openai/responses/web_search.rs",
        "WebSearchFilters",
    ),
    (
        "crates/ra-model/src/openai/responses/web_search.rs",
        "WebSearchUserLocation",
    ),
    // Codex ToolSpec::WebSearch fields, with the framework's optional image settings.
    (
        "crates/ra-model/src/openai/responses/web_search.rs",
        "ResponsesWebSearchTool",
    ),
    // The exact optional keyword record from `memory/session.py`,
    // `OpenAIResponsesCompactionArgs`; provider mode remains in its adapter.
    (
        "crates/ra-model/src/openai/compaction.rs",
        "OpenAiResponsesCompactionArgs",
    ),
    // Mount provider records: `sandbox/entries/mounts/providers/*.py`. Each is the provider's own
    // field list — bucket, container, credentials, endpoints — and a manifest written against the
    // reference has to read back here field for field.
    ("crates/ra-core/src/sandbox/entries/mounts.rs", "S3Mount"),
    ("crates/ra-core/src/sandbox/entries/mounts.rs", "GcsMount"),
    (
        "crates/ra-core/src/sandbox/entries/mounts.rs",
        "AzureBlobMount",
    ),
    ("crates/ra-core/src/sandbox/entries/mounts.rs", "BoxMount"),
    ("crates/ra-core/src/sandbox/entries/mounts.rs", "R2Mount"),
    (
        "crates/ra-core/src/sandbox/entries/mounts.rs",
        "S3FilesMount",
    ),
    // Mount pattern option records: `sandbox/entries/mounts/patterns.py`. Same argument — these are
    // the options each mount tool takes, spelled the way the reference spells them.
    (
        "crates/ra-core/src/sandbox/entries/mounts.rs",
        "FuseOptions",
    ),
    (
        "crates/ra-core/src/sandbox/entries/mounts.rs",
        "MountpointOptions",
    ),
    (
        "crates/ra-core/src/sandbox/entries/mounts.rs",
        "RcloneOptions",
    ),
    (
        "crates/ra-core/src/sandbox/entries/mounts.rs",
        "S3FilesOptions",
    ),
    // The manifest: `sandbox/manifest.py` `Manifest`. It is written by hand and read back from
    // serialized state, and its fields are the reference's.
    ("crates/ra-core/src/sandbox/manifest.rs", "Manifest"),
    // Accounts, permissions and results: `sandbox/types.py` `User`, `Group`, `Permissions`,
    // `ExecResult` and `ExposedPortEndpoint`.
    ("crates/ra-core/src/sandbox/types.rs", "User"),
    ("crates/ra-core/src/sandbox/types.rs", "Group"),
    ("crates/ra-core/src/sandbox/types.rs", "Permissions"),
    ("crates/ra-core/src/sandbox/types.rs", "ExecResult"),
    ("crates/ra-core/src/sandbox/types.rs", "ExposedPortEndpoint"),
    // A directory listing entry: `sandbox/files.py` `FileEntry`.
    ("crates/ra-core/src/sandbox/files.rs", "FileEntry"),
    // Interactive output: `sandbox/session/pty_types.py` `PtyExecUpdate`.
    ("crates/ra-core/src/sandbox/pty.rs", "PtyExecUpdate"),
    // Resolved mount tool configurations: `sandbox/entries/mounts/patterns.py`
    // `FuseMountConfig`, `MountpointMountConfig`, `RcloneMountConfig` and `S3FilesMountConfig`.
    ("crates/ra-sandbox/src/mounts/config.rs", "FuseMountConfig"),
    (
        "crates/ra-sandbox/src/mounts/config.rs",
        "MountpointMountConfig",
    ),
    (
        "crates/ra-sandbox/src/mounts/config.rs",
        "RcloneMountConfig",
    ),
    (
        "crates/ra-sandbox/src/mounts/config.rs",
        "S3FilesMountConfig",
    ),
    // The reference's `build_docker_volume_driver_config` returns the fixed tuple
    // `(driver, options, read_only)`; this names its three positions and adds nothing.
    (
        "crates/ra-sandbox/src/mounts/config.rs",
        "DockerVolumeDriverConfig",
    ),
    // Thread management payloads: Codex `app-server-protocol/src/protocol/v2/thread.rs`
    // `ThreadMetadataGitInfoUpdateParams`, `ThreadUnarchiveResponse`,
    // `ThreadMetadataUpdateResponse`, `ThreadListParams`, `ThreadListResponse`, `ThreadReadState`,
    // `ThreadArchivedNotification`, `ThreadDeletedNotification`, `ThreadUnarchivedNotification`
    // and `ThreadNameUpdatedNotification`. They are wire records whose fields are Codex's.
    (
        "crates/ra-protocol/src/server/protocol/thread_management.rs",
        "ThreadArchivedNotification",
    ),
    (
        "crates/ra-protocol/src/server/protocol/thread_management.rs",
        "ThreadDeletedNotification",
    ),
    (
        "crates/ra-protocol/src/server/protocol/thread_management.rs",
        "ThreadUnarchivedNotification",
    ),
    (
        "crates/ra-protocol/src/server/protocol/thread_management.rs",
        "ThreadNameUpdatedNotification",
    ),
    (
        "crates/ra-protocol/src/server/protocol/thread_management.rs",
        "ThreadMetadataGitInfoUpdateParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/thread_management.rs",
        "ThreadUnarchiveResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/thread_management.rs",
        "ThreadMetadataUpdateResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/thread_management.rs",
        "ThreadListParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/thread_management.rs",
        "ThreadListResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/thread_management.rs",
        "ThreadReadState",
    ),
    // Field-for-field Codex read-state update and notification wire records.
    (
        "crates/ra-protocol/src/server/protocol/thread_management.rs",
        "ThreadReadStateUpdateParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/thread_management.rs",
        "ThreadReadStateUpdateResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/thread_management.rs",
        "ThreadReadStateChangedNotification",
    ),
    // Persisted Git facts and their patch: Codex `protocol/src/protocol.rs` `GitInfo` and
    // `thread-store/src/types.rs` `GitInfoPatch`.
    ("crates/ra-session/src/store/git.rs", "GitInfo"),
    ("crates/ra-session/src/store/git.rs", "GitInfoPatch"),
    // Codex @ 815ef9bb: app-server-protocol/src/protocol/v2/config.rs.
    // Config omits forced_chatgpt_workspace_id, forced_login_method and apps (account services).
    // ConfigLayerSource/Metadata/Layer gain From<ra_config::...>; request records gain Eq.
    // These representation adaptations preserve the retained fields, defaults and serde rules.
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "SandboxWorkspaceWrite",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ToolsV2",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "AnalyticsConfig",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "BrowserUseConfig",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "BrowserUseOriginPolicyConfig",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ComputerUseConfig",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ComputerUseMacosConfig",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ComputerUseWindowsConfig",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ComputerUseWindowsExeConfig",
    ),
    ("crates/ra-protocol/src/server/protocol/config.rs", "Config"),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfigLayerMetadata",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfigLayer",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "OverriddenMetadata",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfigWriteResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfigReadParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfigReadResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfigValueWriteParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfigBatchWriteParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfigEdit",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "SkillsConfigWriteParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "SkillsConfigWriteResponse",
    ),
    // Codex's experimental feature RPC records retain their public fields and serde shapes.
    (
        "crates/ra-protocol/src/server/protocol/experimental_feature.rs",
        "ExperimentalFeature",
    ),
    (
        "crates/ra-protocol/src/server/protocol/experimental_feature.rs",
        "ExperimentalFeatureListParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/experimental_feature.rs",
        "ExperimentalFeatureListResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/experimental_feature.rs",
        "ExperimentalFeatureEnablementSetParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/experimental_feature.rs",
        "ExperimentalFeatureEnablementSetResponse",
    ),
    // Codex @ 815ef9bb: app-server-protocol/src/protocol/v2/{config,application}.rs.
    // `configRequirements/read` records. ConfigRequirements omits allowed_login_methods,
    // cli_auth_credentials_store and chatgpt_base_url (account settings); the rest keep Codex's
    // fields, defaults and serde rules.
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfigRequirementsReadResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfigRequirements",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "AutoReviewRequirements",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ModelsRequirements",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "NewThreadModelDefaults",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "FeedbackRequirements",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ComputerUseRequirements",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ComputerUseMacosRequirements",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ComputerUseWindowsRequirements",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ComputerUseWindowsExeRequirement",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "BrowserUseRequirements",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "BrowserUseExtensionRequirements",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "RequestHeader",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "BrowserUseOriginPolicy",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "InAppBrowserRequirements",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ManagedHooksRequirements",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ConfiguredHookMatcherGroup",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "NetworkRequirements",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ApplicationRequirements",
    ),
    (
        "crates/ra-protocol/src/server/protocol/config.rs",
        "ApplicationNetworkRequirements",
    ),
    // Codex @ 815ef9bb: app-server-protocol/src/protocol/v2/plugin.rs.
    // Remote catalog/sharing projection: PluginReadParams and PluginInstallParams omit
    // remote_marketplace_name; PluginInstallResponse omits apps_needing_auth.
    // PluginSummary omits remote_plugin_id, version, share_context, installed_at,
    // availability, disabled_reason and eligible_plan_types. The retained install_policy_source
    // and must_show_installation_interstitial are None in the source local converters.
    // PluginDetail omits share_url, apps and app_templates. Its retained scheduled_tasks is None
    // in the source local converter; the source remote converter forwards service data.
    // PluginListResponse retains featured_plugin_ids. The source trigger matches openai-curated
    // exactly; this product's openai-api-curated lists return [] without requesting the service.
    // The anonymous fetch and source cache remain available for the exact-name trigger.
    // PluginListParams retains upstream field order; force_refetch keeps only the local Git/npm
    // cache refresh, omitting the source's remote catalog refresh. Eq derives support requests.
    // These explicit projections retain public record construction, not full wire parity.
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "SkillsListParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "SkillsListResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "SkillsExtraRootsSetParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "HooksListParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "HooksListResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "MarketplaceAddParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "MarketplaceAddResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "MarketplaceRemoveParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "MarketplaceRemoveResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "MarketplaceUpgradeParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "MarketplaceUpgradeResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "MarketplaceUpgradeErrorInfo",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginListParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginListResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginInstalledParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginInstalledResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "MarketplaceLoadErrorInfo",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginReadParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginReadResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "SkillMetadata",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "SkillInterface",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "SkillDependencies",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "SkillToolDependency",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "SkillErrorInfo",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "SkillsListEntry",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "HooksListEntry",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "HookMetadata",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "HookErrorInfo",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginMarketplaceEntry",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "MarketplaceInterface",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginSummary",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginDetail",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginHookSummary",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "SkillSummary",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginInterface",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginInstallParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginInstallResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginUninstallParams",
    ),
    // Codex @ e58bf8f5: app-server-protocol/src/protocol/v2/plugin.rs reconciliation records.
    // Keep the source Rust fields and camelCase wire members for the shared app-server contract.
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginReconcileParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginReconcileResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "PluginReconcileChangedPlugin",
    ),
    // Codex @ 815ef9bb: protocol/src/protocol.rs hook lifecycle records, moved from `ra-protocol`
    // into `ra-hooks-protocol` (both `ra-protocol` and `ra-hooks` re-export them) so the hook
    // engine and the app server share the records without depending on each other.
    // Keep the core snake_case representation, not app-server v2's camelCase projection.
    // HookTrustStatus keeps its existing non_exhaustive adaptation.
    ("crates/ra-hooks-protocol/src/lib.rs", "HookOutputEntry"),
    ("crates/ra-hooks-protocol/src/lib.rs", "HookRunSummary"),
    ("crates/ra-hooks-protocol/src/lib.rs", "HookStartedEvent"),
    ("crates/ra-hooks-protocol/src/lib.rs", "HookCompletedEvent"),
    // Codex's environment-selection wire record retains public fields for client construction.
    (
        "crates/ra-protocol/src/server/protocol/environments.rs",
        "TurnEnvironmentParams",
    ),
    // Codex @ 815ef9bb: app-server-protocol/src/protocol/v2/hook.rs client projection of the hook
    // run summary and the hook/started and hook/completed notifications that carry it.
    (
        "crates/ra-protocol/src/server/protocol/hook_notifications.rs",
        "HookOutputEntry",
    ),
    (
        "crates/ra-protocol/src/server/protocol/hook_notifications.rs",
        "HookRunSummary",
    ),
    (
        "crates/ra-protocol/src/server/protocol/hook_notifications.rs",
        "HookStartedNotification",
    ),
    (
        "crates/ra-protocol/src/server/protocol/hook_notifications.rs",
        "HookCompletedNotification",
    ),
    // Codex v2/item.rs retains the fragment DTO used by hook-prompt history.
    (
        "crates/ra-protocol/src/server/protocol/hooks.rs",
        "HookPromptFragment",
    ),
    // Codex v2/plugin.rs ScheduledTaskSummary retains all four source fields.
    (
        "crates/ra-protocol/src/server/protocol/plugin_management.rs",
        "ScheduledTaskSummary",
    ),
    // Codex @ 815ef9bb utils/pty/src/child.rs: Child retains the three owned Tokio stdio
    // handles. The private inner field already prevents external literal construction.
    ("crates/ra-exec/src/native_process/child.rs", "Child"),
    // Codex @ 815ef9bb codex-mcp/src/catalog.rs: preserve the complete conflict result record
    // (name, outcome, contenders) used by the source precedence and veto tests.
    (
        "crates/ra-mcp/src/registration_catalog.rs",
        "McpServerConflict",
    ),
    // Codex @ e58bf8f5 app-server-protocol/src/protocol/v2/plugin_search.rs: plugin/search
    // records keep the source fields. Only local results exist here, so responses have one page.
    (
        "crates/ra-protocol/src/server/protocol/plugin_search.rs",
        "PluginSearchParams",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_search.rs",
        "PluginSearchResponse",
    ),
    (
        "crates/ra-protocol/src/server/protocol/plugin_search.rs",
        "PluginSearchResult",
    ),
];

/// Checks public records and enums in one workspace-relative source file.
///
/// Parsing failures are returned rather than treated as a passing check. Both path separators
/// are accepted so the same exact file exceptions apply on Unix and Windows.
pub fn check_source(path: &str, source: &str) -> Result<Vec<String>, syn::Error> {
    let parsed = syn::parse_file(source)?;
    let mut violations = Vec::new();
    check_items(&parsed.items, &path.replace('\\', "/"), &mut violations);
    Ok(violations)
}

fn is_allowed(entries: &[(&str, &str)], path: &str, name: &str) -> bool {
    entries
        .iter()
        .any(|(allowed_path, allowed_name)| *allowed_path == path && *allowed_name == name)
}

fn check_items(items: &[Item], where_: &str, violations: &mut Vec<String>) {
    for item in items {
        match item {
            Item::Enum(e) if matches!(e.vis, Visibility::Public(_)) => {
                let name = e.ident.to_string();
                let has_attr = e
                    .attrs
                    .iter()
                    .any(|attr| attr.path().is_ident("non_exhaustive"));
                if !has_attr && !is_allowed(EXHAUSTIVE_ALLOWED, where_, &name) {
                    violations.push(format!(
                        "{where_}：公开枚举 `{name}` 缺 `#[non_exhaustive]`（扩展安全 ①）——\
                         加一个变体就会让所有下游 match 编译失败。\
                         若它是已核验的上游移植或封闭控制流，按文件和类型登记例外并写明理由"
                    ));
                }
            }
            Item::Struct(s) if matches!(s.vis, Visibility::Public(_)) => {
                let name = s.ident.to_string();
                if is_allowed(PUBLIC_FIELDS_ALLOWED, where_, &name) {
                    continue;
                }
                for field in &s.fields {
                    if matches!(field.vis, Visibility::Public(_)) {
                        let field_name = field
                            .ident
                            .as_ref()
                            .map_or_else(|| "0".to_owned(), ToString::to_string);
                        violations.push(format!(
                            "{where_}：公开结构体 `{name}` 有公开字段 `{field_name}`（扩展安全 ②）——\
                             字面量构造一旦流行，加字段就是破坏性变更。用构造函数或 builder"
                        ));
                    }
                }
            }
            Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    check_items(inner, where_, violations);
                }
            }
            _ => {}
        }
    }
}
