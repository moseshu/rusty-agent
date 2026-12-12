//! Configured hooks for the coding product.
//!
//! The hook engine lives in `ra-hooks`; every path it had here is re-exported with the same type.
//! This module adds the product bridge that binds the engine to coding threads: transcripts, thread
//! settings, tool and MCP routing, and the lifecycle notifications of the app server.

pub use ra_hooks::{matcher, output_parser, timing, trust};

/// Access to private wire schemas for fixed upstream fixture verification.
#[cfg(feature = "test-api")]
#[doc(hidden)]
pub use ra_hooks::test_api;

pub use ra_hooks::{
    HOOK_EVENT_NAMES, HOOK_EVENT_NAMES_WITH_MATCHERS, Hook, HookEvent, HookEventAfterAgent, HookFn,
    HookListEntry, HookListEntryHandler, HookListOutcome, HookMcpCall, HookMcpExecutor,
    HookPayload, HookPromptFragment, HookResponse, HookResult, Hooks, HooksConfig,
    InterruptOutcome, InterruptRequest, PermissionRequestDecision, PermissionRequestOutcome,
    PermissionRequestRequest, PluginHookDeclaration, PostCompactRequest, PostToolUseOutcome,
    PostToolUseRequest, PreCompactOutcome, PreCompactRequest, PreToolUseOutcome, PreToolUseRequest,
    SessionEndOutcome, SessionEndRequest, SessionStartOutcome, SessionStartRequest,
    SessionStartSource, StartHookTarget, StatelessHookOutcome, StopHookTarget, StopOutcome,
    StopRequest, SubagentHookContext, UserPromptSubmitOutcome, UserPromptSubmitRequest,
    hook_event_key_label, hook_execution_mode_label, hook_handler_type_label, hook_key,
    hook_states_from_stack, list_hooks, plugin_hook_declarations, write_schema_fixtures,
};

mod user_hook_bridge;
pub(crate) use user_hook_bridge::{ChildHookIdentity, HookThreadRole, ParentTranscriptLookup};
pub(crate) use user_hook_bridge::{
    CodingExecCompletionObserver, McpHookResult, ToolHookRecord, ToolHookResults,
};
pub use user_hook_bridge::{
    ExecutorHookSourceProvider, ProductHookRuntime, ProductHookSession, UnappliedHookEffect,
};
