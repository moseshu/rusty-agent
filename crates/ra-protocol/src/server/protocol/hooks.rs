// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Hook lifecycle records of the core protocol.
//!
//! The run records live in `ra-hooks-protocol`, which the hook engine also depends on, so the
//! engine does not depend on this app-server crate. They are re-exported here under their original
//! paths.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use ra_hooks_protocol::{
    HookCompletedEvent, HookExecutionMode, HookHandlerType, HookOutputEntry, HookOutputEntryKind,
    HookRunStatus, HookRunSummary, HookScope, HookSource, HookStartedEvent, HookTrustStatus,
};

/// A stop-hook continuation prompt and the handler run that produced it.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HookPromptFragment {
    /// Model-facing continuation request.
    pub text: String,
    /// Identity of the completed hook run.
    pub hook_run_id: String,
}
