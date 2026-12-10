// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! The typed requests, notifications and payloads of the app server's methods: Codex's
//! `app-server-protocol` (`protocol/common.rs`, `protocol/v1.rs`, `experimental_api.rs`).
//!
//! A client opens a connection with `initialize`, naming itself and declaring what it can take,
//! and then sends the `initialized` notification. Every other method is refused until `initialize`
//! has succeeded, and a method or notification marked experimental is withheld from a connection
//! that did not opt into the experimental API.
//!
//! A client starts a thread with `thread/start`, loads a stored one — or attaches to one already
//! loaded — with `thread/resume`, and starts a new thread on a copy of another's history with
//! `thread/fork`; every connection is sent `thread/started` for a new thread, and
//! `thread/status/changed` as a loaded thread's status changes. `thread/read` reads a thread, and
//! `thread/loaded/list` the ids of those loaded.
//!
//! A client starts a thread's turns with `turn/start`, adds input to the running one with
//! `turn/steer` and stops it with `turn/interrupt`; `thread/settings/update` changes the settings
//! of the turns the thread starts next. The thread's connections are sent `turn/started` and
//! `turn/completed` as its turns start and end.
//!
//! As a turn runs, the thread's connections are sent `item/started` and `item/completed` for what
//! it is made of — the user's input, the agent's messages and reasoning, the commands it runs —
//! and `turn/completed` carries the turn's answer. A client that comes back reads what it missed
//! with `thread/turns/list`, rebuilt from the thread's rollout.
//!
//! A connection leaves a thread with `thread/unsubscribe`; every connection is sent
//! `thread/closed` once a thread is unloaded. `thread/backgroundTerminals/list`, `terminate` and
//! `clean` list and stop the commands a thread's tools left running.
//!
//! While a turn runs, the server asks the client in turn with a [`ServerRequest`]: to approve a
//! command, file changes or extra permissions, to call a tool the client provides, or to put
//! questions to the user. The client answers with a response carrying the method's answer, and the
//! connections of the thread are sent `serverRequest/resolved` once the request no longer needs
//! one.
//!
//! Field names are Codex's, in camelCase. Members a type does not define are ignored when it is
//! read, so a client that sends what Codex's server reads and this one does not — such as the
//! capabilities listed on [`InitializeCapabilities`] — still connects. The one exception is
//! [`RequestPermissionProfile`], which refuses them as Codex does.

mod config;
mod dynamic_tools;
mod experimental_feature;
mod gateway_oauth;
mod hook_notifications;
mod hooks;
mod item;
mod mcp;
mod mcp_elicitation;
mod mcp_policy;
mod permissions;
mod plugin_management;
mod plugin_search;
mod plugins;
mod server_request;
mod settings;
mod streaming;
mod thread;
mod thread_data;
mod thread_item;
mod thread_lifecycle;
mod thread_management;
mod turn;

use std::path::{Path, PathBuf};

pub use mcp_elicitation::{
    McpServerElicitationAction, McpServerElicitationRequest, McpServerElicitationRequestParams,
    McpServerElicitationRequestResponse,
};
use serde::{Deserialize, Deserializer, Serialize, de::Error};

pub use self::config::{
    AllowDenyRequirement, AnalyticsConfig, BrowserUseConfig, BrowserUseOriginPolicyConfig,
    ComputerUseConfig, ComputerUseMacosConfig, ComputerUseWindowsConfig,
    ComputerUseWindowsExeConfig, Config, ConfigBatchWriteParams, ConfigEdit, ConfigLayer,
    ConfigLayerMetadata, ConfigLayerSource, ConfigReadParams, ConfigReadResponse,
    ConfigRequirements, ConfigRequirementsReadResponse, ConfigValueWriteParams,
    ConfigWriteErrorCode, ConfigWriteResponse, MergeStrategy, OverriddenMetadata,
    SandboxWorkspaceWrite, SkillsConfigWriteParams, SkillsConfigWriteResponse, ToolsV2,
    WriteStatus,
};
pub use self::experimental_feature::{
    ExperimentalFeature, ExperimentalFeatureEnablementSetParams,
    ExperimentalFeatureEnablementSetResponse, ExperimentalFeatureListParams,
    ExperimentalFeatureListResponse, ExperimentalFeatureStage,
};
/// The managed requirement records `configRequirements/read` answers with.
pub mod config_requirements {
    pub use super::config::{
        AllowDenyRequirement, ApplicationNetworkRequirements, ApplicationRequirements,
        AutoReviewRequirements, BrowserUseAccessApprovalLifetime, BrowserUseExtensionRequirements,
        BrowserUseOriginPolicy, BrowserUseRequirements, ComputerUseMacosRequirements,
        ComputerUseRequirements, ComputerUseWindowsExeRequirement, ComputerUseWindowsRequirements,
        ConfiguredHookHandler, ConfiguredHookMatcherGroup, FeedbackRequirements,
        InAppBrowserRequirements, ManagedHooksRequirements, ModelsRequirements,
        NetworkDomainPermission, NetworkRequirements, NetworkUnixSocketPermission,
        NewThreadModelDefaults, RequestHeader, ResidencyRequirement, WindowsSandboxImplementation,
    };
}
pub use self::gateway_oauth::{
    GATEWAY_OAUTH_CHANGED_METHOD, GatewayOAuthCancelResponse, GatewayOAuthChangedNotification,
    GatewayOAuthLoginResponse, GatewayOAuthReadResponse, GatewayOAuthStatus,
};
pub use self::hook_notifications::{
    HOOK_COMPLETED_METHOD, HOOK_STARTED_METHOD, HookCompletedNotification, HookStartedNotification,
};
/// The client form of a hook run summary, as `hook/started` and `hook/completed` carry it.
pub mod hook_notification {
    pub use super::hook_notifications::{
        HookEventName, HookExecutionMode, HookHandlerType, HookOutputEntry, HookOutputEntryKind,
        HookRunStatus, HookRunSummary, HookScope, HookSource,
    };
}
pub use self::hooks::HookPromptFragment;
pub use self::hooks::{
    HookCompletedEvent, HookExecutionMode, HookHandlerType, HookOutputEntry, HookOutputEntryKind,
    HookRunStatus, HookRunSummary, HookScope, HookSource, HookStartedEvent, HookTrustStatus,
};
pub use self::mcp::*;
pub use self::mcp_policy::{
    EnvironmentMcpPolicy, McpServerCommandMatcher, McpServerIdentity, McpServerRequirement,
    McpServerValueMatcher, PluginMcpRequirements,
};
pub use self::plugin_management::{
    HookErrorInfo, HookHandlerMetadata, HookMetadata, HooksListEntry, HooksListParams,
    HooksListResponse, MarketplaceAddParams, MarketplaceAddResponse, MarketplaceInterface,
    MarketplaceLoadErrorInfo, MarketplaceRemoveParams, MarketplaceRemoveResponse,
    MarketplaceUpgradeErrorInfo, MarketplaceUpgradeParams, MarketplaceUpgradeResponse,
    PluginDetail, PluginHookSummary, PluginInstallParams, PluginInstallPolicySource,
    PluginInstallResponse, PluginInstalledParams, PluginInstalledResponse, PluginInterface,
    PluginListMarketplaceKind, PluginListParams, PluginListResponse, PluginMarketplaceEntry,
    PluginReadParams, PluginReadResponse, PluginSource, PluginSummary, PluginUninstallParams,
    PluginUninstallResponse, ScheduledTaskSchedule, ScheduledTaskSummary, ScheduledTaskWeekday,
    SkillDependencies, SkillErrorInfo, SkillInterface, SkillMetadata, SkillScope, SkillSummary,
    SkillToolDependency, SkillsChangedNotification, SkillsExtraRootsSetParams,
    SkillsExtraRootsSetResponse, SkillsListEntry, SkillsListParams, SkillsListResponse,
};
pub use self::plugin_management::{
    PluginReconcileChangedPlugin, PluginReconcileParams, PluginReconcileResponse,
};
pub use self::plugin_search::{
    PluginSearchParams, PluginSearchResponse, PluginSearchResult, PluginSearchScope,
};
pub use self::plugins::{PluginAuthPolicy, PluginInstallPolicy, Product};
pub use self::streaming::*;
pub use self::thread::{ThreadCompactStartParams, ThreadCompactStartResponse};
pub(crate) use self::thread_lifecycle::ThreadPolicyFields;
pub use self::thread_management::*;
pub use self::{
    dynamic_tools::{
        DynamicToolFunctionSpec, DynamicToolNamespaceSpec, DynamicToolNamespaceTool,
        DynamicToolSpec, group_dynamic_tools_by_namespace, normalize_dynamic_tool_specs,
    },
    item::{
        CommandAction, CommandExecutionApprovalDecision, CommandExecutionApprovalKind,
        CommandExecutionRequestApprovalParams, CommandExecutionRequestApprovalResponse,
        DynamicToolCallOutputContentItem, DynamicToolCallParams, DynamicToolCallResponse,
        FileChangeApprovalDecision, FileChangeRequestApprovalParams,
        FileChangeRequestApprovalResponse, ToolRequestUserInputAnswer, ToolRequestUserInputOption,
        ToolRequestUserInputParams, ToolRequestUserInputQuestion, ToolRequestUserInputResponse,
    },
    permissions::{
        AdditionalFileSystemPermissions, AdditionalNetworkPermissions, AdditionalPermissionProfile,
        ExecPolicyAmendment, FileSystemAccessMode, FileSystemPath, FileSystemSandboxEntry,
        FileSystemSpecialPath, GrantedPermissionProfile, NetworkApprovalContext,
        NetworkApprovalProtocol, NetworkPolicyAmendment, NetworkPolicyRuleAction,
        PermissionGrantScope, PermissionsRequestApprovalParams, PermissionsRequestApprovalResponse,
        RequestPermissionProfile,
    },
    server_request::{
        SERVER_REQUEST_RESOLVED_METHOD, ServerRequest, ServerRequestPayload,
        ServerRequestResolvedNotification,
    },
    settings::{
        ApprovalsReviewer, AskForApproval, NetworkAccess, ReasoningSummary, SandboxPolicy,
        THREAD_SETTINGS_UPDATED_METHOD, ThreadPolicyOverrides, ThreadSettingsUpdatedNotification,
        TurnSettingsUpdateParams, TurnSettingsUpdateResponse, TurnSettingsUpdateStatus,
    },
    thread::{
        SortDirection, THREAD_CLOSED_METHOD, ThreadBackgroundTerminal,
        ThreadBackgroundTerminalsCleanParams, ThreadBackgroundTerminalsCleanResponse,
        ThreadBackgroundTerminalsListParams, ThreadBackgroundTerminalsListResponse,
        ThreadBackgroundTerminalsTerminateParams, ThreadBackgroundTerminalsTerminateResponse,
        ThreadClosedNotification, ThreadItemEntry, ThreadItemsListAnchor, ThreadItemsListCursor,
        ThreadItemsListParams, ThreadItemsListResponse, ThreadTurnsListParams,
        ThreadTurnsListResponse, ThreadUnsubscribeParams, ThreadUnsubscribeResponse,
        ThreadUnsubscribeStatus,
    },
    thread_data::{
        THREAD_STARTED_METHOD, THREAD_STATUS_CHANGED_METHOD, Thread, ThreadActiveFlag,
        ThreadHistoryMode, ThreadStartedNotification, ThreadStatus,
        ThreadStatusChangedNotification,
    },
    thread_item::{
        CommandExecutionItem, CommandExecutionSource, CommandExecutionStatus, DynamicToolCallItem,
        DynamicToolCallStatus, FileUpdateChange, ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD,
        ItemCompletedNotification, ItemStartedNotification, MessagePhase, PatchApplyStatus,
        PatchChangeKind, ThreadItem,
    },
    thread_lifecycle::{
        SandboxMode, ThreadForkParams, ThreadForkResponse, ThreadLoadedListParams,
        ThreadLoadedListResponse, ThreadReadParams, ThreadReadResponse,
        ThreadResumeInitialTurnsPageParams, ThreadResumeParams, ThreadResumeResponse,
        ThreadSettingsRecord, ThreadStartParams, ThreadStartResponse, ThreadStartSource, TurnsPage,
    },
    turn::{
        ByteRange, ERROR_METHOD, ErrorNotification, ImageDetail, ImageReference,
        TURN_COMPLETED_METHOD, TURN_STARTED_METHOD, TextElement, ThreadSettingsUpdateParams,
        ThreadSettingsUpdateResponse, Turn, TurnCompletedNotification, TurnError,
        TurnInterruptParams, TurnInterruptResponse, TurnItemsView, TurnStartParams,
        TurnStartResponse, TurnStartedNotification, TurnStatus, TurnSteerParams, TurnSteerResponse,
        UserInput, WARNING_METHOD, WarningNotification,
    },
};
use crate::{
    absolute_path,
    frame::{JsonRpcRequest, RequestId},
};

/// The message a request that needs the experimental API gets without it: Codex's
/// `experimental_required_message`. `reason` names the method, or the method and field, that is
/// experimental.
#[must_use]
pub fn experimental_required_message(reason: &str) -> String {
    format!("{reason} requires experimentalApi capability")
}

/// A request from the client: Codex's `ClientRequest`.
///
/// It is read from a [`JsonRpcRequest`] by its method, and its parameters must fit that method's.
/// Codex's server has one variant per method; the methods of later protocol work are added here
/// as they are ported.
// A request is read once and handed to its method; boxing the larger parameters would only add an
// allocation and change how each variant is built and matched.
#[allow(clippy::large_enum_variant)]
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method")]
pub enum ClientRequest {
    /// Handles the selected product's `skills/list` operation.
    #[serde(rename = "skills/list")]
    SkillsList {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: SkillsListParams,
    },
    /// Handles the selected product's `skills/extraRoots/set` operation.
    #[serde(rename = "skills/extraRoots/set")]
    SkillsExtraRootsSet {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: SkillsExtraRootsSetParams,
    },
    /// Handles the selected product's `hooks/list` operation.
    #[serde(rename = "hooks/list")]
    HooksList {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: HooksListParams,
    },
    /// Handles the selected product's `marketplace/add` operation.
    #[serde(rename = "marketplace/add")]
    MarketplaceAdd {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: MarketplaceAddParams,
    },
    /// Handles the selected product's `marketplace/remove` operation.
    #[serde(rename = "marketplace/remove")]
    MarketplaceRemove {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: MarketplaceRemoveParams,
    },
    /// Handles the selected product's `marketplace/upgrade` operation.
    #[serde(rename = "marketplace/upgrade")]
    MarketplaceUpgrade {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: MarketplaceUpgradeParams,
    },
    /// Handles the selected product's `plugin/list` operation.
    #[serde(rename = "plugin/list")]
    PluginList {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: PluginListParams,
    },
    /// Searches the selected product's local plugin marketplaces. Experimental, as in Codex.
    #[serde(rename = "plugin/search")]
    PluginSearch {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: PluginSearchParams,
    },
    /// Handles the selected product's `plugin/installed` operation.
    #[serde(rename = "plugin/installed")]
    PluginInstalled {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: PluginInstalledParams,
    },
    /// Reconciles installed plugin bundles.
    #[serde(rename = "plugin/reconcile")]
    PluginReconcile {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: PluginReconcileParams,
    },
    /// Handles the selected product's `plugin/read` operation.
    #[serde(rename = "plugin/read")]
    PluginRead {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: PluginReadParams,
    },
    /// Handles the selected product's `plugin/install` operation.
    #[serde(rename = "plugin/install")]
    PluginInstall {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: PluginInstallParams,
    },
    /// Handles the selected product's `plugin/uninstall` operation.
    #[serde(rename = "plugin/uninstall")]
    PluginUninstall {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: PluginUninstallParams,
    },
    /// Handles the selected product's `skills/config/write` operation.
    #[serde(rename = "skills/config/write")]
    SkillsConfigWrite {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: SkillsConfigWriteParams,
    },
    /// Reads the selected product's effective configuration.
    #[serde(rename = "config/read")]
    ConfigRead {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: ConfigReadParams,
    },
    /// Writes one value to the selected product's user configuration layer.
    #[serde(rename = "config/value/write")]
    ConfigValueWrite {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: ConfigValueWriteParams,
    },
    /// Writes ordered edits to the selected product's user configuration layer.
    #[serde(rename = "config/batchWrite")]
    ConfigBatchWrite {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Source-compatible operation arguments.
        params: ConfigBatchWriteParams,
    },
    /// Reads the managed requirements the selected product applies.
    #[serde(rename = "configRequirements/read")]
    ConfigRequirementsRead {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Takes no parameters.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<()>,
    },

    /// Lists feature metadata and effective enablement.
    #[serde(rename = "experimentalFeature/list")]
    ExperimentalFeatureList {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Pagination and optional loaded thread.
        params: ExperimentalFeatureListParams,
    },
    /// Updates feature defaults for the server process.
    #[serde(rename = "experimentalFeature/enablement/set")]
    ExperimentalFeatureEnablementSet {
        /// Request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Named feature defaults to update.
        params: ExperimentalFeatureEnablementSetParams,
    },

    /// Lists configured servers and their current inventory.
    #[serde(rename = "mcpServerStatus/list")]
    McpServerStatusList {
        /// The request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// MCP control parameters.
        params: ListMcpServerStatusParams,
    },
    /// Reconciles the installed registry while retaining unchanged connections.
    #[serde(rename = "config/mcpServer/reload")]
    McpServerRefresh {
        /// The request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// MCP control parameters.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<()>,
    },
    /// Retries one or all enabled servers.
    #[serde(rename = "mcpServer/reconnect")]
    McpServerReconnect {
        /// The request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// MCP control parameters.
        params: McpServerReconnectParams,
    },
    /// Enables or disables one configured server.
    #[serde(rename = "mcpServer/toggle")]
    McpServerToggle {
        /// The request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// MCP control parameters.
        params: McpServerToggleParams,
    },
    /// Starts an interactive OAuth login for one configured MCP server.
    #[serde(rename = "mcpServer/oauth/login")]
    McpServerOauthLogin {
        /// The request identity.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The server and login options.
        params: McpServerOauthLoginParams,
    },
    /// Opens the connection; nothing else is answered before it succeeds.
    #[serde(rename = "initialize")]
    Initialize {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Who the client is and what it can take.
        params: InitializeParams,
    },
    /// Starts a thread and subscribes the connection to it.
    #[serde(rename = "thread/start")]
    ThreadStart {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread's settings.
        params: ThreadStartParams,
    },
    /// Loads a stored thread, or attaches to the loaded one, and subscribes the connection to it.
    #[serde(rename = "thread/resume")]
    ThreadResume {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread and the settings it resumes with.
        params: ThreadResumeParams,
    },
    /// Starts a new thread on a copy of another's history.
    #[serde(rename = "thread/fork")]
    ThreadFork {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread forked, where to cut it, and the new thread's settings.
        params: ThreadForkParams,
    },
    /// The `thread/archive` request.
    #[serde(rename = "thread/archive")]
    ThreadArchive {
        /// The response correlation id.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The method parameters.
        params: ThreadArchiveParams,
    },
    /// The `thread/delete` request.
    #[serde(rename = "thread/delete")]
    ThreadDelete {
        /// The response correlation id.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The method parameters.
        params: ThreadDeleteParams,
    },
    /// The `thread/unarchive` request.
    #[serde(rename = "thread/unarchive")]
    ThreadUnarchive {
        /// The response correlation id.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The method parameters.
        params: ThreadUnarchiveParams,
    },
    /// The `thread/name/set` request.
    #[serde(rename = "thread/name/set")]
    ThreadSetName {
        /// The response correlation id.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The method parameters.
        params: ThreadSetNameParams,
    },
    /// The `thread/metadata/update` request.
    #[serde(rename = "thread/metadata/update")]
    ThreadMetadataUpdate {
        /// The response correlation id.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The method parameters.
        params: ThreadMetadataUpdateParams,
    },
    /// The `thread/list` request.
    #[serde(rename = "thread/list")]
    ThreadList {
        /// The response correlation id.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The method parameters.
        params: ThreadListParams,
    },
    /// Removes the connection's subscription to a thread.
    #[serde(rename = "thread/unsubscribe")]
    ThreadUnsubscribe {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread.
        params: ThreadUnsubscribeParams,
    },
    /// Reads the ids of the loaded threads.
    #[serde(rename = "thread/loaded/list")]
    ThreadLoadedList {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The page.
        params: ThreadLoadedListParams,
    },
    /// Reads a thread, and if asked its turns.
    #[serde(rename = "thread/read")]
    ThreadRead {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread.
        params: ThreadReadParams,
    },
    /// Applies a revision-checked durable read or unread mark.
    #[serde(rename = "thread/readState/update")]
    ThreadReadStateUpdate {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread, mark and observed revision.
        params: ThreadReadStateUpdateParams,
    },
    /// Reads a page of a thread's turns.
    #[serde(rename = "thread/turns/list")]
    ThreadTurnsList {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread and the page.
        params: ThreadTurnsListParams,
    },
    /// Reads a page of a thread's items.
    #[serde(rename = "thread/items/list")]
    ThreadItemsList {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread and the page.
        params: ThreadItemsListParams,
    },
    /// Starts a standalone compaction turn.
    #[serde(rename = "thread/compact/start")]
    ThreadCompactStart {
        /// Request ID.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Thread to compact.
        params: ThreadCompactStartParams,
    },
    /// Stops every command a thread's tools left running. Experimental, as in Codex.
    #[serde(rename = "thread/backgroundTerminals/clean")]
    ThreadBackgroundTerminalsClean {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread.
        params: ThreadBackgroundTerminalsCleanParams,
    },
    /// Lists the commands a thread's tools left running. Experimental, as in Codex.
    #[serde(rename = "thread/backgroundTerminals/list")]
    ThreadBackgroundTerminalsList {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread and the page.
        params: ThreadBackgroundTerminalsListParams,
    },
    /// Stops one command a thread's tools left running. Experimental, as in Codex.
    #[serde(rename = "thread/backgroundTerminals/terminate")]
    ThreadBackgroundTerminalsTerminate {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread and the terminal.
        params: ThreadBackgroundTerminalsTerminateParams,
    },
    /// Changes the settings of the turns a thread starts next. Experimental, as in Codex.
    #[serde(rename = "thread/settings/update")]
    ThreadSettingsUpdate {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread and its new settings.
        params: ThreadSettingsUpdateParams,
    },
    /// Publishes settings for subsequent steps of one running turn.
    #[serde(rename = "turn/settings/update")]
    TurnSettingsUpdate {
        /// Correlates the response with this request.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Settings published for subsequent steps of the targeted turn.
        params: TurnSettingsUpdateParams,
    },
    /// Starts a turn of a thread, or steers the one running.
    #[serde(rename = "turn/start")]
    TurnStart {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread, the input and the settings it carries.
        params: TurnStartParams,
    },
    /// Adds input to the running turn of a thread.
    #[serde(rename = "turn/steer")]
    TurnSteer {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread, the turn and the input.
        params: TurnSteerParams,
    },
    /// Stops the running turn of a thread; answered once it has ended.
    #[serde(rename = "turn/interrupt")]
    TurnInterrupt {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The thread and the turn.
        params: TurnInterruptParams,
    },
    /// Reads the effective provider's gateway OAuth readiness without refreshing or signing in.
    #[serde(rename = "account/gatewayOAuth/read")]
    GatewayOAuthRead {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Takes no parameters.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<()>,
    },
    /// Runs browser authorization for the effective provider's gateway until the credential is
    /// saved.
    #[serde(rename = "account/gatewayOAuth/login")]
    GatewayOAuthLogin {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Takes no parameters.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<()>,
    },
    /// Cancels the calling connection's gateway sign-in.
    #[serde(rename = "account/gatewayOAuth/cancel")]
    GatewayOAuthCancel {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// Takes no parameters.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<()>,
    },
    /// Echoes its value back. It exists to exercise the experimental gate, as Codex's does.
    #[serde(rename = "mock/experimentalMethod")]
    MockExperimentalMethod {
        /// The id its answer will carry.
        #[serde(rename = "id")]
        request_id: RequestId,
        /// The value to echo.
        params: MockExperimentalMethodParams,
    },
}

impl ClientRequest {
    /// The id its answer will carry.
    #[must_use]
    pub const fn id(&self) -> &RequestId {
        match self {
            Self::SkillsList { request_id, .. }
            | Self::SkillsExtraRootsSet { request_id, .. }
            | Self::HooksList { request_id, .. }
            | Self::MarketplaceAdd { request_id, .. }
            | Self::MarketplaceRemove { request_id, .. }
            | Self::MarketplaceUpgrade { request_id, .. }
            | Self::PluginList { request_id, .. }
            | Self::PluginSearch { request_id, .. }
            | Self::PluginInstalled { request_id, .. }
            | Self::PluginReconcile { request_id, .. }
            | Self::PluginRead { request_id, .. }
            | Self::PluginInstall { request_id, .. }
            | Self::PluginUninstall { request_id, .. }
            | Self::SkillsConfigWrite { request_id, .. }
            | Self::ConfigRead { request_id, .. }
            | Self::ConfigValueWrite { request_id, .. }
            | Self::ConfigBatchWrite { request_id, .. }
            | Self::ConfigRequirementsRead { request_id, .. }
            | Self::ExperimentalFeatureList { request_id, .. }
            | Self::ExperimentalFeatureEnablementSet { request_id, .. }
            | Self::McpServerStatusList { request_id, .. }
            | Self::McpServerRefresh { request_id, .. }
            | Self::McpServerReconnect { request_id, .. }
            | Self::McpServerToggle { request_id, .. }
            | Self::McpServerOauthLogin { request_id, .. }
            | Self::Initialize { request_id, .. }
            | Self::ThreadArchive { request_id, .. }
            | Self::ThreadDelete { request_id, .. }
            | Self::ThreadUnarchive { request_id, .. }
            | Self::ThreadSetName { request_id, .. }
            | Self::ThreadMetadataUpdate { request_id, .. }
            | Self::ThreadList { request_id, .. }
            | Self::ThreadStart { request_id, .. }
            | Self::ThreadResume { request_id, .. }
            | Self::ThreadFork { request_id, .. }
            | Self::ThreadLoadedList { request_id, .. }
            | Self::ThreadRead { request_id, .. }
            | Self::ThreadReadStateUpdate { request_id, .. }
            | Self::ThreadUnsubscribe { request_id, .. }
            | Self::ThreadTurnsList { request_id, .. }
            | Self::ThreadItemsList { request_id, .. }
            | Self::ThreadCompactStart { request_id, .. }
            | Self::ThreadBackgroundTerminalsClean { request_id, .. }
            | Self::ThreadBackgroundTerminalsList { request_id, .. }
            | Self::ThreadBackgroundTerminalsTerminate { request_id, .. }
            | Self::ThreadSettingsUpdate { request_id, .. }
            | Self::TurnSettingsUpdate { request_id, .. }
            | Self::TurnStart { request_id, .. }
            | Self::TurnSteer { request_id, .. }
            | Self::TurnInterrupt { request_id, .. }
            | Self::GatewayOAuthRead { request_id, .. }
            | Self::GatewayOAuthLogin { request_id, .. }
            | Self::GatewayOAuthCancel { request_id, .. }
            | Self::MockExperimentalMethod { request_id, .. } => request_id,
        }
    }

    /// The method called.
    #[must_use]
    pub const fn method_name(&self) -> &'static str {
        match self {
            Self::SkillsList { .. } => "skills/list",
            Self::SkillsExtraRootsSet { .. } => "skills/extraRoots/set",
            Self::HooksList { .. } => "hooks/list",
            Self::MarketplaceAdd { .. } => "marketplace/add",
            Self::MarketplaceRemove { .. } => "marketplace/remove",
            Self::MarketplaceUpgrade { .. } => "marketplace/upgrade",
            Self::PluginList { .. } => "plugin/list",
            Self::PluginSearch { .. } => "plugin/search",
            Self::PluginInstalled { .. } => "plugin/installed",
            Self::PluginReconcile { .. } => "plugin/reconcile",
            Self::PluginRead { .. } => "plugin/read",
            Self::PluginInstall { .. } => "plugin/install",
            Self::PluginUninstall { .. } => "plugin/uninstall",
            Self::SkillsConfigWrite { .. } => "skills/config/write",
            Self::ConfigRead { .. } => "config/read",
            Self::ConfigRequirementsRead { .. } => "configRequirements/read",
            Self::ExperimentalFeatureList { .. } => "experimentalFeature/list",
            Self::ExperimentalFeatureEnablementSet { .. } => "experimentalFeature/enablement/set",
            Self::ConfigValueWrite { .. } => "config/value/write",
            Self::ConfigBatchWrite { .. } => "config/batchWrite",

            Self::McpServerStatusList { .. } => "mcpServerStatus/list",
            Self::McpServerRefresh { .. } => "config/mcpServer/reload",
            Self::McpServerReconnect { .. } => "mcpServer/reconnect",
            Self::McpServerToggle { .. } => "mcpServer/toggle",
            Self::McpServerOauthLogin { .. } => "mcpServer/oauth/login",
            Self::Initialize { .. } => "initialize",
            Self::ThreadArchive { .. } => "thread/archive",
            Self::ThreadDelete { .. } => "thread/delete",
            Self::ThreadUnarchive { .. } => "thread/unarchive",
            Self::ThreadSetName { .. } => "thread/name/set",
            Self::ThreadMetadataUpdate { .. } => "thread/metadata/update",
            Self::ThreadList { .. } => "thread/list",
            Self::ThreadStart { .. } => "thread/start",
            Self::ThreadResume { .. } => "thread/resume",
            Self::ThreadFork { .. } => "thread/fork",
            Self::ThreadLoadedList { .. } => "thread/loaded/list",
            Self::ThreadRead { .. } => "thread/read",
            Self::ThreadReadStateUpdate { .. } => "thread/readState/update",
            Self::ThreadUnsubscribe { .. } => "thread/unsubscribe",
            Self::ThreadTurnsList { .. } => "thread/turns/list",
            Self::ThreadItemsList { .. } => "thread/items/list",
            Self::ThreadCompactStart { .. } => "thread/compact/start",
            Self::ThreadBackgroundTerminalsClean { .. } => "thread/backgroundTerminals/clean",
            Self::ThreadBackgroundTerminalsList { .. } => "thread/backgroundTerminals/list",
            Self::ThreadBackgroundTerminalsTerminate { .. } => {
                "thread/backgroundTerminals/terminate"
            }
            Self::ThreadSettingsUpdate { .. } => "thread/settings/update",
            Self::TurnSettingsUpdate { .. } => "turn/settings/update",
            Self::TurnStart { .. } => "turn/start",
            Self::TurnSteer { .. } => "turn/steer",
            Self::TurnInterrupt { .. } => "turn/interrupt",
            Self::GatewayOAuthRead { .. } => "account/gatewayOAuth/read",
            Self::GatewayOAuthLogin { .. } => "account/gatewayOAuth/login",
            Self::GatewayOAuthCancel { .. } => "account/gatewayOAuth/cancel",
            Self::MockExperimentalMethod { .. } => "mock/experimentalMethod",
        }
    }

    /// Why the request needs the experimental API, or `None` if it does not: Codex's
    /// `experimental_reason` — the method's name for a method that is experimental as a whole,
    /// and otherwise the reason of the first experimental field its parameters carry.
    ///
    /// Codex derives it from attributes on the methods and on the fields of their parameters;
    /// here each method's parameters say it.
    #[must_use]
    pub fn experimental_reason(&self) -> Option<&'static str> {
        match self {
            Self::SkillsList { .. }
            | Self::SkillsExtraRootsSet { .. }
            | Self::HooksList { .. }
            | Self::MarketplaceAdd { .. }
            | Self::MarketplaceRemove { .. }
            | Self::MarketplaceUpgrade { .. }
            | Self::PluginList { .. }
            | Self::PluginInstalled { .. }
            | Self::PluginReconcile { .. }
            | Self::PluginRead { .. }
            | Self::PluginInstall { .. }
            | Self::PluginUninstall { .. }
            | Self::SkillsConfigWrite { .. }
            | Self::ConfigRead { .. }
            | Self::ConfigValueWrite { .. }
            | Self::ConfigBatchWrite { .. }
            | Self::ConfigRequirementsRead { .. }
            | Self::ExperimentalFeatureList { .. }
            | Self::ExperimentalFeatureEnablementSet { .. }
            | Self::McpServerStatusList { .. }
            | Self::McpServerRefresh { .. }
            | Self::McpServerReconnect { .. }
            | Self::McpServerToggle { .. }
            | Self::McpServerOauthLogin { .. }
            | Self::Initialize { .. }
            | Self::ThreadArchive { .. }
            | Self::ThreadDelete { .. }
            | Self::ThreadUnarchive { .. }
            | Self::ThreadSetName { .. }
            | Self::ThreadLoadedList { .. }
            | Self::ThreadRead { .. }
            | Self::ThreadUnsubscribe { .. }
            | Self::ThreadTurnsList { .. }
            | Self::ThreadItemsList { .. }
            | Self::ThreadCompactStart { .. }
            | Self::TurnInterrupt { .. }
            | Self::GatewayOAuthRead { .. }
            | Self::GatewayOAuthLogin { .. }
            | Self::GatewayOAuthCancel { .. } => None,
            Self::ThreadMetadataUpdate { params, .. } => params.experimental_reason(),
            Self::ThreadList { params, .. } => params.experimental_reason(),
            Self::ThreadStart { params, .. } => params.experimental_reason(),
            Self::ThreadResume { params, .. } => params.experimental_reason(),
            Self::ThreadFork { params, .. } => params.experimental_reason(),
            Self::ThreadBackgroundTerminalsClean { .. } => Some("thread/backgroundTerminals/clean"),
            Self::ThreadBackgroundTerminalsList { .. } => Some("thread/backgroundTerminals/list"),
            Self::ThreadBackgroundTerminalsTerminate { .. } => {
                Some("thread/backgroundTerminals/terminate")
            }
            Self::ThreadReadStateUpdate { .. } => Some("thread/readState/update"),
            Self::ThreadSettingsUpdate { .. } => Some("thread/settings/update"),
            Self::TurnSettingsUpdate { .. } => Some("turn/settings/update"),
            Self::TurnStart { params, .. } => params.experimental_reason(),
            Self::TurnSteer { params, .. } => params.experimental_reason(),
            Self::MockExperimentalMethod { .. } => Some("mock/experimentalMethod"),
            Self::PluginSearch { .. } => Some("plugin/search"),
        }
    }
}

/// The state a request accesses in arrival order, as in Codex's serialization scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClientRequestSerializationScope {
    /// One exclusive registry shared by all client connections.
    Global(&'static str),
    /// Consecutive read-only global requests may run together.
    GlobalSharedRead(&'static str),
    /// One thread shared by all client connections.
    Thread {
        /// The thread's protocol identity.
        thread_id: String,
    },
    /// The interactive OAuth logins of one MCP server name.
    McpOauth {
        /// The configured server name.
        server_name: String,
    },
}

impl ClientRequest {
    /// The state whose requests this method runs in arrival order with.
    #[must_use]
    pub(crate) fn serialization_scope(&self) -> Option<ClientRequestSerializationScope> {
        let thread_id = match self {
            // Product configuration, plugin and skill reads share the `config` queue with its
            // writes, as in Codex.
            Self::SkillsList { .. }
            | Self::HooksList { .. }
            | Self::ConfigRead { .. }
            | Self::ConfigRequirementsRead { .. } => {
                return Some(ClientRequestSerializationScope::GlobalSharedRead("config"));
            }
            Self::SkillsExtraRootsSet { .. }
            | Self::MarketplaceAdd { .. }
            | Self::MarketplaceRemove { .. }
            | Self::MarketplaceUpgrade { .. }
            | Self::PluginInstall { .. }
            | Self::PluginUninstall { .. }
            | Self::SkillsConfigWrite { .. }
            | Self::ConfigValueWrite { .. }
            | Self::ConfigBatchWrite { .. }
            | Self::ExperimentalFeatureList { .. }
            | Self::ExperimentalFeatureEnablementSet { .. } => {
                return Some(ClientRequestSerializationScope::Global("config"));
            }
            // Codex runs catalog reads unserialized.
            Self::PluginList { .. }
            | Self::PluginSearch { .. }
            | Self::PluginInstalled { .. }
            | Self::PluginReconcile { .. }
            | Self::PluginRead { .. } => {
                return None;
            }
            Self::McpServerStatusList { .. }
            | Self::McpServerRefresh { .. }
            | Self::McpServerReconnect { .. }
            | Self::McpServerToggle { .. } => {
                return Some(ClientRequestSerializationScope::Global("mcp-registry"));
            }
            // Codex orders logins per server name, apart from the registry methods.
            Self::McpServerOauthLogin { params, .. } => {
                return Some(ClientRequestSerializationScope::McpOauth {
                    server_name: params.name().to_owned(),
                });
            }
            // Codex reads history alongside anything, as it reads append-only rollouts.
            Self::Initialize { .. }
            | Self::ThreadStart { .. }
            | Self::ThreadList { .. }
            | Self::ThreadLoadedList { .. }
            | Self::ThreadTurnsList { .. }
            | Self::ThreadItemsList { .. }
            // Codex runs gateway OAuth methods unserialized.
            | Self::GatewayOAuthRead { .. }
            | Self::GatewayOAuthLogin { .. }
            | Self::GatewayOAuthCancel { .. }
            | Self::MockExperimentalMethod { .. } => None,
            // Codex keys these by path when one is given; a path is not supported here.
            Self::ThreadArchive { params, .. } => Some(params.thread_id()),
            Self::ThreadDelete { params, .. } => Some(params.thread_id()),
            Self::ThreadUnarchive { params, .. } => Some(params.thread_id()),
            Self::ThreadSetName { params, .. } => Some(params.thread_id()),
            Self::ThreadMetadataUpdate { params, .. } => Some(params.thread_id()),
            Self::ThreadResume { params, .. } => Some(params.thread_id()),
            Self::ThreadFork { params, .. } => Some(params.thread_id()),
            Self::ThreadRead { params, .. } => Some(params.thread_id()),
            Self::ThreadReadStateUpdate { params, .. } => Some(params.thread_id.as_str()),
            Self::ThreadUnsubscribe { params, .. } => Some(params.thread_id()),
            Self::ThreadCompactStart { params, .. } => Some(params.thread_id()),
            Self::ThreadBackgroundTerminalsClean { params, .. } => Some(params.thread_id()),
            Self::ThreadBackgroundTerminalsList { params, .. } => Some(params.thread_id()),
            Self::ThreadBackgroundTerminalsTerminate { params, .. } => Some(params.thread_id()),
            Self::ThreadSettingsUpdate { params, .. } => Some(params.thread_id()),
            Self::TurnSettingsUpdate { params, .. } => Some(params.thread_id()),
            Self::TurnStart { params, .. } => Some(params.thread_id()),
            Self::TurnSteer { params, .. } => Some(params.thread_id()),
            Self::TurnInterrupt { params, .. } => Some(params.thread_id()),
        }?;
        Some(ClientRequestSerializationScope::Thread {
            thread_id: thread_id.to_owned(),
        })
    }
}

impl TryFrom<JsonRpcRequest> for ClientRequest {
    type Error = serde_json::Error;

    /// Reads the request by its method, as Codex's `TryFrom<JSONRPCRequest>` does: an unknown
    /// method or parameters that do not fit fail with serde's description of the mismatch.
    fn try_from(request: JsonRpcRequest) -> Result<Self, Self::Error> {
        let mut object = serde_json::Map::new();
        object.insert("id".to_owned(), serde_json::to_value(request.id())?);
        object.insert(
            "method".to_owned(),
            serde_json::Value::String(request.method().to_owned()),
        );
        if let Some(params) = request.into_params() {
            object.insert("params".to_owned(), params);
        }
        serde_json::from_value(serde_json::Value::Object(object))
    }
}

/// A notification from the client: Codex's `ClientNotification`.
///
/// As in Codex, the server reads no notification from a client: it logs them. `initialized`
/// completes the handshake from the client's side, but the connection is open once `initialize`
/// has been answered.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "camelCase")]
pub enum ClientNotification {
    /// Sent after the answer to `initialize`.
    Initialized,
}

/// The parameters of `initialize`: Codex's `InitializeParams`.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    client_info: ClientInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capabilities: Option<InitializeCapabilities>,
}

impl InitializeParams {
    /// The parameters of a client that declares no capabilities.
    #[must_use]
    pub fn new(client_info: ClientInfo) -> Self {
        Self {
            client_info,
            capabilities: None,
        }
    }

    /// Declares the client's capabilities.
    #[must_use]
    pub fn with_capabilities(mut self, capabilities: InitializeCapabilities) -> Self {
        self.capabilities = Some(capabilities);
        self
    }

    /// Who the client is.
    #[must_use]
    pub const fn client_info(&self) -> &ClientInfo {
        &self.client_info
    }

    /// What the client can take, if it said.
    #[must_use]
    pub const fn capabilities(&self) -> Option<&InitializeCapabilities> {
        self.capabilities.as_ref()
    }

    pub(crate) fn into_parts(self) -> (ClientInfo, Option<InitializeCapabilities>) {
        (self.client_info, self.capabilities)
    }
}

/// Who the client is: Codex's `ClientInfo`.
///
/// The name must be a valid HTTP header value, or `initialize` is refused, as in Codex.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    name: String,
    title: Option<String>,
    version: String,
}

impl ClientInfo {
    /// The client `name` at `version`, without a display title.
    #[must_use]
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            title: None,
            version: version.into(),
        }
    }

    /// Sets the title to display.
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// The client's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The title to display, if any.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// The client's version.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    pub(crate) fn into_name_and_version(self) -> (String, String) {
        (self.name, self.version)
    }
}

/// What the client declares it can take: Codex's `InitializeCapabilities`.
///
/// The supported `extensions`, with the legacy `mcpServerOpenaiFormElicitation` opt-in folded in,
/// are bound to the threads this connection loads: the standard form extension opts user-created
/// threads into interactive forms in full access, and the others are advertised to their MCP
/// servers.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeCapabilities {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    explicit_gateway_oauth: bool,
    #[serde(default)]
    experimental_api: bool,
    opt_out_notification_methods: Option<Vec<String>>,
    /// Legacy opt-in for the `openai/form` MCP extension; new clients declare it in `extensions`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    mcp_server_openai_form_elicitation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extensions: Option<serde_json::Map<String, serde_json::Value>>,
}

impl InitializeCapabilities {
    /// No experimental API and no notification left out.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses explicit gateway OAuth login instead of automatic browser authorization. It applies to
    /// the server's gateway sign-in policy, and later connections cannot undo it.
    #[must_use]
    pub const fn with_explicit_gateway_oauth(mut self, explicit_gateway_oauth: bool) -> Self {
        self.explicit_gateway_oauth = explicit_gateway_oauth;
        self
    }

    /// Whether the client signs in to gateways only through `account/gatewayOAuth/login`.
    #[must_use]
    pub const fn explicit_gateway_oauth(&self) -> bool {
        self.explicit_gateway_oauth
    }

    /// Opts into the experimental methods and notifications, or out of them.
    #[must_use]
    pub const fn with_experimental_api(mut self, experimental_api: bool) -> Self {
        self.experimental_api = experimental_api;
        self
    }

    /// The notification methods, by exact name, that this connection is not sent.
    #[must_use]
    pub fn with_opt_out_notification_methods(
        mut self,
        methods: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.opt_out_notification_methods = Some(methods.into_iter().map(Into::into).collect());
        self
    }

    /// Whether the client opted into the experimental API.
    #[must_use]
    pub const fn experimental_api(&self) -> bool {
        self.experimental_api
    }

    /// The notification methods the client opted out of, if it named any.
    #[must_use]
    pub fn opt_out_notification_methods(&self) -> Option<&[String]> {
        self.opt_out_notification_methods.as_deref()
    }

    /// The supported MCP extensions the client declared, with the legacy form opt-in folded in.
    pub(crate) fn client_mcp_extensions(&self) -> super::ClientMcpExtensions {
        super::client_mcp_extensions::client_mcp_extensions(
            self.extensions.as_ref(),
            self.mcp_server_openai_form_elicitation,
        )
    }

    pub(crate) fn into_parts(self) -> (bool, bool, Vec<String>) {
        (
            self.explicit_gateway_oauth,
            self.experimental_api,
            self.opt_out_notification_methods.unwrap_or_default(),
        )
    }
}

/// The answer to `initialize`: Codex's `InitializeResponse`.
///
/// `codexHome` is the host's configuration and state directory. The wire name remains Codex's;
/// the host supplies the directory when building [`super::AppServer`]. Codex stores it as an
/// `AbsolutePathBuf`; here it is a `PathBuf`, normalized at construction and deserialization.
/// Responses carry an absolute path, so no thread-local deserialization base is needed.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResponse {
    user_agent: String,
    #[serde(deserialize_with = "deserialize_absolute_path")]
    codex_home: PathBuf,
    platform_family: String,
    platform_os: String,
}

impl InitializeResponse {
    pub(crate) fn new(user_agent: impl Into<String>, codex_home: PathBuf) -> Self {
        Self {
            user_agent: user_agent.into(),
            codex_home,
            platform_family: std::env::consts::FAMILY.to_owned(),
            platform_os: std::env::consts::OS.to_owned(),
        }
    }

    /// The `User-Agent` the agent sends to model providers.
    #[must_use]
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// The absolute path to the server's configuration and state directory.
    #[must_use]
    pub fn codex_home(&self) -> &Path {
        &self.codex_home
    }

    /// The platform family the server runs on, such as `unix` or `windows`.
    #[must_use]
    pub fn platform_family(&self) -> &str {
        &self.platform_family
    }

    /// The operating system the server runs on, such as `macos`, `linux` or `windows`.
    #[must_use]
    pub fn platform_os(&self) -> &str {
        &self.platform_os
    }
}

/// Reads an absolute response path as Codex's `AbsolutePathBuf` does without a base override.
fn deserialize_absolute_path<'de, D>(deserializer: D) -> Result<PathBuf, D::Error>
where
    D: Deserializer<'de>,
{
    let path = PathBuf::deserialize(deserializer)?;
    if !path.is_absolute() {
        return Err(D::Error::custom(
            "AbsolutePathBuf deserialized without a base path",
        ));
    }
    absolute_path::from_absolute_path(&path).map_err(D::Error::custom)
}

/// The parameters of `mock/experimentalMethod`: Codex's `MockExperimentalMethodParams`.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MockExperimentalMethodParams {
    value: Option<String>,
}

impl MockExperimentalMethodParams {
    /// Parameters without a value.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the value to echo.
    #[must_use]
    pub fn with_value(mut self, value: impl Into<String>) -> Self {
        self.value = Some(value.into());
        self
    }

    /// The value to echo, if any.
    #[must_use]
    pub fn value(&self) -> Option<&str> {
        self.value.as_deref()
    }

    pub(crate) fn into_value(self) -> Option<String> {
        self.value
    }
}

/// The answer to `mock/experimentalMethod`: Codex's `MockExperimentalMethodResponse`.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MockExperimentalMethodResponse {
    echoed: Option<String>,
}

impl MockExperimentalMethodResponse {
    pub(crate) const fn new(echoed: Option<String>) -> Self {
        Self { echoed }
    }

    /// The value the request carried.
    #[must_use]
    pub fn echoed(&self) -> Option<&str> {
        self.echoed.as_deref()
    }
}

impl ClientRequest {
    pub(crate) fn plugin_request(&self) -> Option<PluginManagementRequest> {
        match self {
            Self::SkillsList { params, .. } => {
                Some(PluginManagementRequest::SkillsList(params.clone()))
            }
            Self::SkillsExtraRootsSet { params, .. } => {
                Some(PluginManagementRequest::SkillsExtraRootsSet(params.clone()))
            }
            Self::HooksList { params, .. } => {
                Some(PluginManagementRequest::HooksList(params.clone()))
            }
            Self::MarketplaceAdd { params, .. } => {
                Some(PluginManagementRequest::MarketplaceAdd(params.clone()))
            }
            Self::MarketplaceRemove { params, .. } => {
                Some(PluginManagementRequest::MarketplaceRemove(params.clone()))
            }
            Self::MarketplaceUpgrade { params, .. } => {
                Some(PluginManagementRequest::MarketplaceUpgrade(params.clone()))
            }
            Self::PluginList { params, .. } => {
                Some(PluginManagementRequest::PluginList(params.clone()))
            }
            Self::PluginSearch { params, .. } => {
                Some(PluginManagementRequest::PluginSearch(params.clone()))
            }
            Self::PluginInstalled { params, .. } => {
                Some(PluginManagementRequest::PluginInstalled(params.clone()))
            }
            Self::PluginReconcile { params, .. } => {
                Some(PluginManagementRequest::PluginReconcile(params.clone()))
            }
            Self::PluginRead { params, .. } => {
                Some(PluginManagementRequest::PluginRead(params.clone()))
            }
            Self::PluginInstall { params, .. } => {
                Some(PluginManagementRequest::PluginInstall(params.clone()))
            }
            Self::PluginUninstall { params, .. } => {
                Some(PluginManagementRequest::PluginUninstall(params.clone()))
            }
            Self::SkillsConfigWrite { params, .. } => {
                Some(PluginManagementRequest::SkillsConfigWrite(params.clone()))
            }
            Self::ConfigRead { params, .. } => {
                Some(PluginManagementRequest::ConfigRead(params.clone()))
            }
            Self::ConfigValueWrite { params, .. } => {
                Some(PluginManagementRequest::ConfigValueWrite(params.clone()))
            }
            Self::ConfigBatchWrite { params, .. } => {
                Some(PluginManagementRequest::ConfigBatchWrite(params.clone()))
            }
            Self::ConfigRequirementsRead { .. } => {
                Some(PluginManagementRequest::ConfigRequirementsRead)
            }
            Self::ExperimentalFeatureList { params, .. } => Some(
                PluginManagementRequest::ExperimentalFeatureList(params.clone()),
            ),
            Self::ExperimentalFeatureEnablementSet { params, .. } => Some(
                PluginManagementRequest::ExperimentalFeatureEnablementSet(params.clone()),
            ),
            _ => None,
        }
    }
}

/// Typed operations handled by an explicitly installed coding-product service.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PluginManagementRequest {
    /// `skills/list`.
    SkillsList(SkillsListParams),
    /// `skills/extraRoots/set`.
    SkillsExtraRootsSet(SkillsExtraRootsSetParams),
    /// `hooks/list`.
    HooksList(HooksListParams),
    /// `marketplace/add`.
    MarketplaceAdd(MarketplaceAddParams),
    /// `marketplace/remove`.
    MarketplaceRemove(MarketplaceRemoveParams),
    /// `marketplace/upgrade`.
    MarketplaceUpgrade(MarketplaceUpgradeParams),
    /// `plugin/list`.
    PluginList(PluginListParams),
    /// `plugin/search`.
    PluginSearch(PluginSearchParams),
    /// `plugin/installed`.
    PluginInstalled(PluginInstalledParams),
    /// `plugin/reconcile`.
    PluginReconcile(PluginReconcileParams),
    /// `plugin/read`.
    PluginRead(PluginReadParams),
    /// `plugin/install`.
    PluginInstall(PluginInstallParams),
    /// `plugin/uninstall`.
    PluginUninstall(PluginUninstallParams),
    /// `skills/config/write`.
    SkillsConfigWrite(SkillsConfigWriteParams),
    /// `config/read`.
    ConfigRead(ConfigReadParams),
    /// `config/value/write`.
    ConfigValueWrite(ConfigValueWriteParams),
    /// `config/batchWrite`.
    ConfigBatchWrite(ConfigBatchWriteParams),
    /// `configRequirements/read`.
    ConfigRequirementsRead,
    /// `experimentalFeature/list`.
    ExperimentalFeatureList(ExperimentalFeatureListParams),
    /// `experimentalFeature/enablement/set`.
    ExperimentalFeatureEnablementSet(ExperimentalFeatureEnablementSetParams),
}

mod environments;
pub use environments::TurnEnvironmentParams;
pub use ra_executor_protocol::capabilities::{CapabilityRootLocation, SelectedCapabilityRoot};
