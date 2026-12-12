//! The hook engine that moved out of the coding product keeps its old public paths: each old name
//! is the shared `ra_hooks` type, every function keeps its signature, the public modules are the
//! shared modules, and the upstream enums can still be matched exhaustively there. The hook run
//! records keep their `ra_protocol` and `ra_hooks::protocol` paths as re-exports of the same
//! `ra_hooks_protocol` types.

#![allow(
    clippy::type_complexity,
    reason = "Each check spells out the exact signature the old path must keep."
)]

use std::collections::HashMap;
use std::path::Path;

use ra_coding::hooks;
use ra_config::{ConfigLayerStack, HookStateToml};
use ra_core::hook::HookEventName;
use ra_protocol::server::protocol as wire;

#[test]
fn existing_hook_paths_export_the_shared_types() {
    let _: fn(hooks::Hooks) -> ra_hooks::Hooks = |value| value;
    let _: fn(hooks::HooksConfig) -> ra_hooks::HooksConfig = |value| value;
    let _: fn(hooks::HookListOutcome) -> ra_hooks::HookListOutcome = |value| value;
    let _: fn(hooks::HookListEntry) -> ra_hooks::HookListEntry = |value| value;
    let _: fn(hooks::HookListEntryHandler) -> ra_hooks::HookListEntryHandler = |value| value;
    let _: fn(hooks::HookMcpCall) -> ra_hooks::HookMcpCall = |value| value;
    let _: fn(&dyn hooks::HookMcpExecutor) -> &dyn ra_hooks::HookMcpExecutor = |value| value;
    let _: fn(hooks::Hook) -> ra_hooks::Hook = |value| value;
    let _: fn(hooks::HookEvent) -> ra_hooks::HookEvent = |value| value;
    let _: fn(hooks::HookEventAfterAgent) -> ra_hooks::HookEventAfterAgent = |value| value;
    let _: fn(hooks::HookFn) -> ra_hooks::HookFn = |value| value;
    let _: fn(hooks::HookPayload) -> ra_hooks::HookPayload = |value| value;
    let _: fn(hooks::HookResponse) -> ra_hooks::HookResponse = |value| value;
    let _: fn(hooks::HookResult) -> ra_hooks::HookResult = |value| value;
    let _: fn(hooks::HookPromptFragment) -> ra_hooks::HookPromptFragment = |value| value;
    let _: fn(hooks::PluginHookDeclaration) -> ra_hooks::PluginHookDeclaration = |value| value;
    let _: fn(hooks::SubagentHookContext) -> ra_hooks::SubagentHookContext = |value| value;
    let _: fn(hooks::PreCompactRequest) -> ra_hooks::PreCompactRequest = |value| value;
    let _: fn(hooks::PreCompactOutcome) -> ra_hooks::PreCompactOutcome = |value| value;
    let _: fn(hooks::PostCompactRequest) -> ra_hooks::PostCompactRequest = |value| value;
    let _: fn(hooks::StatelessHookOutcome) -> ra_hooks::StatelessHookOutcome = |value| value;
    let _: fn(hooks::InterruptRequest) -> ra_hooks::InterruptRequest = |value| value;
    let _: fn(hooks::InterruptOutcome) -> ra_hooks::InterruptOutcome = |value| value;
    let _: fn(hooks::PermissionRequestRequest) -> ra_hooks::PermissionRequestRequest =
        |value| value;
    let _: fn(hooks::PermissionRequestOutcome) -> ra_hooks::PermissionRequestOutcome =
        |value| value;
    let _: fn(hooks::PermissionRequestDecision) -> ra_hooks::PermissionRequestDecision =
        |value| value;
    let _: fn(hooks::PostToolUseRequest) -> ra_hooks::PostToolUseRequest = |value| value;
    let _: fn(hooks::PostToolUseOutcome) -> ra_hooks::PostToolUseOutcome = |value| value;
    let _: fn(hooks::PreToolUseRequest) -> ra_hooks::PreToolUseRequest = |value| value;
    let _: fn(hooks::PreToolUseOutcome) -> ra_hooks::PreToolUseOutcome = |value| value;
    let _: fn(hooks::SessionEndRequest) -> ra_hooks::SessionEndRequest = |value| value;
    let _: fn(hooks::SessionEndOutcome) -> ra_hooks::SessionEndOutcome = |value| value;
    let _: fn(hooks::SessionStartRequest) -> ra_hooks::SessionStartRequest = |value| value;
    let _: fn(hooks::SessionStartOutcome) -> ra_hooks::SessionStartOutcome = |value| value;
    let _: fn(hooks::SessionStartSource) -> ra_hooks::SessionStartSource = |value| value;
    let _: fn(hooks::StartHookTarget) -> ra_hooks::StartHookTarget = |value| value;
    let _: fn(hooks::StopRequest) -> ra_hooks::StopRequest = |value| value;
    let _: fn(hooks::StopOutcome) -> ra_hooks::StopOutcome = |value| value;
    let _: fn(hooks::StopHookTarget) -> ra_hooks::StopHookTarget = |value| value;
    let _: fn(hooks::UserPromptSubmitRequest) -> ra_hooks::UserPromptSubmitRequest = |value| value;
    let _: fn(hooks::UserPromptSubmitOutcome) -> ra_hooks::UserPromptSubmitOutcome = |value| value;

    // Public modules are the shared modules.
    let _: fn(hooks::matcher::HookMatcher) -> ra_hooks::matcher::HookMatcher = |value| value;
    let _: fn(
        hooks::output_parser::PermissionRequestDecision,
    ) -> ra_hooks::output_parser::PermissionRequestDecision = |value| value;
    let _: fn(hooks::output_parser::UniversalOutput) -> ra_hooks::output_parser::UniversalOutput =
        |value| value;
    let _ = hooks::timing::normalize_command_hook;
    let _: fn(bool, Option<&HookStateToml>) -> Option<&str> = hooks::trust::hook_trusted_hash;

    let _: [&str; 12] = hooks::HOOK_EVENT_NAMES;
    let _: [&str; 9] = hooks::HOOK_EVENT_NAMES_WITH_MATCHERS;
    let _: fn(&str, HookEventName, usize, usize) -> String = hooks::hook_key;
    let _: fn(HookEventName) -> &'static str = hooks::hook_event_key_label;
    let _: fn(wire::HookExecutionMode) -> &'static str = hooks::hook_execution_mode_label;
    let _: fn(wire::HookHandlerType) -> &'static str = hooks::hook_handler_type_label;
    let _: fn(Option<&ConfigLayerStack>) -> HashMap<String, HookStateToml> =
        hooks::hook_states_from_stack;
    let _: fn(hooks::HooksConfig) -> hooks::HookListOutcome = hooks::list_hooks;
    let _: fn(&[ra_plugin::PluginHookSource]) -> Vec<hooks::PluginHookDeclaration> =
        hooks::plugin_hook_declarations;
    let _: fn(&Path) -> anyhow::Result<()> = hooks::write_schema_fixtures;

    // The feature-gated test facade is the shared one.
    let _: fn(hooks::test_api::ConfiguredHandler) -> ra_hooks::test_api::ConfiguredHandler =
        |value| value;
}

#[test]
fn protocol_hook_records_are_reexports_of_the_shared_records() {
    // `ra_hooks::protocol` is the record crate itself.
    let _: fn(ra_hooks::protocol::HookRunSummary) -> ra_hooks_protocol::HookRunSummary =
        |value| value;
    let _: fn(ra_hooks::protocol::HookTrustStatus) -> ra_hooks_protocol::HookTrustStatus =
        |value| value;
    let _: fn(wire::HookRunSummary) -> ra_hooks::protocol::HookRunSummary = |value| value;
    let _: fn(wire::HookStartedEvent) -> ra_hooks::protocol::HookStartedEvent = |value| value;
    let _: fn(wire::HookCompletedEvent) -> ra_hooks::protocol::HookCompletedEvent = |value| value;
    let _: fn(wire::HookOutputEntry) -> ra_hooks::protocol::HookOutputEntry = |value| value;
    let _: fn(wire::HookOutputEntryKind) -> ra_hooks::protocol::HookOutputEntryKind = |value| value;
    let _: fn(wire::HookRunStatus) -> ra_hooks::protocol::HookRunStatus = |value| value;
    let _: fn(wire::HookSource) -> ra_hooks::protocol::HookSource = |value| value;
    let _: fn(wire::HookScope) -> ra_hooks::protocol::HookScope = |value| value;
    let _: fn(wire::HookHandlerType) -> ra_hooks::protocol::HookHandlerType = |value| value;
    let _: fn(wire::HookExecutionMode) -> ra_hooks::protocol::HookExecutionMode = |value| value;
    let _: fn(wire::HookTrustStatus) -> ra_hooks::protocol::HookTrustStatus = |value| value;
}

/// Returns a label for every variant, so adding one fails to compile at the old path.
#[test]
fn upstream_hook_enums_stay_exhaustive_at_the_old_paths() {
    fn decision(value: &hooks::PermissionRequestDecision) -> &'static str {
        match value {
            hooks::PermissionRequestDecision::Allow => "allow",
            hooks::PermissionRequestDecision::Deny { .. } => "deny",
        }
    }
    fn start(value: &hooks::StartHookTarget) -> &'static str {
        match value {
            hooks::StartHookTarget::SessionStart { .. } => "session",
            hooks::StartHookTarget::SubagentStart { .. } => "subagent",
        }
    }
    fn stop(value: &hooks::StopHookTarget) -> &'static str {
        match value {
            hooks::StopHookTarget::Stop => "stop",
            hooks::StopHookTarget::MemoryConsolidation => "memory",
            hooks::StopHookTarget::SubagentStop { .. } => "subagent",
        }
    }
    fn handler(value: &hooks::HookListEntryHandler) -> &'static str {
        match value {
            hooks::HookListEntryHandler::Command { .. } => "command",
            hooks::HookListEntryHandler::McpTool { .. } => "mcp",
        }
    }
    fn result(value: &hooks::HookResult) -> &'static str {
        match value {
            hooks::HookResult::Success => "success",
            hooks::HookResult::FailedContinue(_) => "continue",
            hooks::HookResult::FailedAbort(_) => "abort",
        }
    }
    fn event(value: &hooks::HookEvent) -> &'static str {
        match value {
            hooks::HookEvent::AfterAgent { .. } => "after_agent",
        }
    }
    fn status(value: wire::HookRunStatus) -> &'static str {
        match value {
            wire::HookRunStatus::Running => "running",
            wire::HookRunStatus::Completed => "completed",
            wire::HookRunStatus::Failed => "failed",
            wire::HookRunStatus::Blocked => "blocked",
            wire::HookRunStatus::Stopped => "stopped",
        }
    }

    assert_eq!(decision(&hooks::PermissionRequestDecision::Allow), "allow");
    assert_eq!(stop(&hooks::StopHookTarget::Stop), "stop");
    assert_eq!(result(&hooks::HookResult::Success), "success");
    assert_eq!(status(wire::HookRunStatus::Blocked), "blocked");
    let _ = (start, handler, event);
}
