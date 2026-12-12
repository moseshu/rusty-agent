//! The hook run records keep the core protocol's `snake_case` wire form: the internal `builtin`
//! flag never crosses the wire, and a record without a source reads as an unknown source.
#![allow(clippy::expect_used)]

use pretty_assertions::assert_eq;
use ra_core::hook::HookEventName;
use ra_hooks_protocol::{
    HookCompletedEvent, HookExecutionMode, HookHandlerType, HookOutputEntry, HookOutputEntryKind,
    HookRunStatus, HookRunSummary, HookScope, HookSource, HookTrustStatus,
};
use ra_paths::AbsolutePathBuf;
use serde_json::json;

fn summary() -> HookRunSummary {
    HookRunSummary {
        builtin: true,
        id: "pre_tool_use:0:0".to_string(),
        event_name: HookEventName::PreToolUse,
        handler_type: HookHandlerType::McpTool,
        execution_mode: HookExecutionMode::Sync,
        scope: HookScope::Turn,
        source_path: AbsolutePathBuf::current_dir()
            .expect("current dir")
            .join("hooks.json"),
        source: HookSource::SessionFlags,
        display_order: 3,
        status: HookRunStatus::Blocked,
        status_message: Some("checking".to_string()),
        started_at: 10,
        completed_at: Some(12),
        duration_ms: Some(2_000),
        entries: vec![HookOutputEntry {
            kind: HookOutputEntryKind::Feedback,
            text: "denied".to_string(),
        }],
    }
}

#[test]
fn completed_event_uses_snake_case_and_omits_the_builtin_flag() {
    let run = summary();
    let event = HookCompletedEvent {
        turn_id: Some("turn-1".to_string()),
        run: run.clone(),
    };

    let value = serde_json::to_value(&event).expect("serialize event");

    assert_eq!(
        value,
        json!({
            "turn_id": "turn-1",
            "run": {
                "id": "pre_tool_use:0:0",
                "event_name": "pre_tool_use",
                "handler_type": "mcp_tool",
                "execution_mode": "sync",
                "scope": "turn",
                "source_path": run.source_path,
                "source": "session_flags",
                "display_order": 3,
                "status": "blocked",
                "status_message": "checking",
                "started_at": 10,
                "completed_at": 12,
                "duration_ms": 2000,
                "entries": [{ "kind": "feedback", "text": "denied" }],
            },
        })
    );

    let decoded: HookCompletedEvent = serde_json::from_value(value).expect("decode event");
    assert_eq!(
        decoded.run,
        HookRunSummary {
            builtin: false,
            ..run
        }
    );
}

#[test]
fn a_run_without_a_source_reads_as_unknown() {
    let mut value = serde_json::to_value(summary()).expect("serialize run");
    value.as_object_mut().expect("run object").remove("source");

    let decoded: HookRunSummary = serde_json::from_value(value).expect("decode run");

    assert_eq!(decoded.source, HookSource::Unknown);
}

#[test]
fn trust_and_source_labels_match_the_core_protocol() {
    let labels = [
        (
            HookSource::LegacyManagedConfigMdm,
            "legacy_managed_config_mdm",
        ),
        (HookSource::CloudRequirements, "cloud_requirements"),
        (HookSource::Plugin, "plugin"),
    ];
    for (source, label) in labels {
        assert_eq!(serde_json::to_value(source).expect("source"), json!(label));
    }
    assert_eq!(
        serde_json::to_value(HookTrustStatus::Modified).expect("trust"),
        json!("modified")
    );
}
