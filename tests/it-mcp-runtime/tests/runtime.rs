//! Connection ownership, catalogue discovery and refresh without a coding product.

use ra_core::{
    agent::{AgentId, AgentSpec},
    context::RunContext,
    error::Result,
    state::RunId,
    tool::ToolResolver,
};
use ra_mcp::{
    McpServerManagerOptions, client::McpClientOptions, resolver::McpClientSource,
    tool::McpDiscoveryOptions,
};
use ra_mcp_runtime::status::{McpStartupFailureReason, McpStartupStatus};
use ra_mcp_runtime::{
    McpRuntime, McpServerConfig, RuntimeMcpPlan, status::McpConnectionStatus as Status,
};
use serde_json::json;
use std::{
    collections::BTreeSet,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

#[path = "runtime/probe.rs"]
mod probe;
use probe::Probe;
#[allow(
    dead_code,
    reason = "The product fixture also provides a product-only wait helper."
)]
#[path = "../../it-mcp/tests/runtime_controls/fixtures.rs"]
mod fixtures;
#[path = "runtime/refresh.rs"]
mod refresh;
#[path = "runtime/replacement.rs"]
mod replacement;

fn runtime(probes: &[Arc<Probe>]) -> Arc<McpRuntime> {
    McpRuntime::new(
        probes
            .iter()
            .map(|p| McpServerConfig::new(p.clone()))
            .collect(),
        McpDiscoveryOptions::new(),
    )
    .unwrap()
}
fn context() -> RunContext {
    let agent = AgentSpec::builder()
        .id(AgentId::new("test"))
        .name("Test")
        .build()
        .unwrap();
    RunContext::new(RunId::new("runtime-controls"), &agent)
}
async fn names(runtime: &McpRuntime) -> Vec<String> {
    runtime
        .get_tools(&context(), &BTreeSet::new())
        .await
        .unwrap()
        .into_iter()
        .filter(|tool| {
            !matches!(
                tool.schema().name(),
                "list_mcp_resources" | "list_mcp_resource_templates" | "read_mcp_resource"
            )
        })
        .map(|tool| tool.schema().name().to_owned())
        .collect()
}

#[test]
fn startup_status_preserves_the_codex_event_shape() {
    let failed = McpStartupStatus::Failed {
        error: "OAuth rejected".to_owned(),
        reason: Some(McpStartupFailureReason::ReauthenticationRequired),
    };
    assert_eq!(
        serde_json::to_value(&failed).unwrap(),
        json!({"state": "failed", "error": "OAuth rejected", "reason": "reauthentication_required"})
    );
    assert_eq!(
        serde_json::to_value(McpStartupStatus::Ready).unwrap(),
        json!({"state": "ready"})
    );
    let without_reason = json!({"state": "failed", "error": "unavailable"});
    let parsed = serde_json::from_value::<McpStartupStatus>(without_reason.clone()).unwrap();
    assert!(matches!(
        parsed,
        McpStartupStatus::Failed { reason: None, .. }
    ));
    assert_eq!(serde_json::to_value(parsed).unwrap(), without_reason);
}
