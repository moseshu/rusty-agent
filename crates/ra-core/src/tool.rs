//! Provider-neutral tool contracts and stable runtime identity.
//!
//! A tool has two deliberately separate names:
//!
//! - [`ToolOrigin::qualified_name`] is for diagnostics and traces;
//! - [`ToolOrigin::lookup_key`] is the collision-free, serializable routing identity.
//!
//! Dispatch and persistence must use the lookup key. Reconstructing identity by splitting a
//! dotted display name is ambiguous as soon as namespaces or tool names themselves contain dots.

use async_trait::async_trait;
use std::{collections::BTreeSet, sync::Arc};

use crate::{
    context::RunContext,
    error::Result,
    model::{ApiProtocol, ModelToolDefinition},
};
use serde_json::Value;

/// Resolves a provider-executed declaration against the turn's context and resolved protocol.
///
/// Implementations may select an access mode or omit the tool. They never execute a model call.
pub trait HostedToolResolver: Send + Sync + 'static {
    /// Returns this turn's declaration, or no declaration when unavailable.
    ///
    /// `protocol` comes from the resolved model, including any per-run model override.
    fn resolve(
        &self,
        context: &RunContext,
        protocol: ApiProtocol,
    ) -> Result<Option<ModelToolDefinition>>;

    /// Resolves against the enabled local tools that survived this turn's collision policy.
    /// The default preserves the ordinary resolver contract. Product adapters can use the exact
    /// handlers to distinguish their selected backend from an unrelated same-name tool.
    fn resolve_with_tools(
        &self,
        context: &RunContext,
        protocol: ApiProtocol,
        _tools: &[Arc<dyn Tool>],
    ) -> Result<Option<ModelToolDefinition>> {
        self.resolve(context, protocol)
    }
}

pub use crate::permission::ActionClass;

/// Resolves an agent's external tools for each model call, as Python's `Agent.get_mcp_tools`.
///
/// The implementation owns its transport and discovery policy. This boundary carries only
/// framework tools so the loop can refresh an inventory without depending on an MCP adapter.
#[async_trait]
pub trait ToolResolver: Send + Sync {
    /// Whether discovery needs enabled handoff names before resolving tools.
    /// Defaults to false so ordinary discovery precedes handoff enablement.
    fn requires_reserved_tool_names(&self) -> bool {
        false
    }

    /// Resolves one inventory using the live run and, when requested, reserved local/handoff names.
    async fn get_tools(
        &self,
        context: &RunContext,
        reserved_tool_names: &BTreeSet<String>,
    ) -> Result<Vec<Arc<dyn Tool>>>;
}

pub mod context;
pub mod function_output;
pub mod namespace;
pub mod options;
pub mod origin;
pub mod output;
pub mod resource;
pub mod schema;
pub mod services;
pub mod timeout;

/// Dependencies and codecs used only by procedural macro expansions.
#[doc(hidden)]
pub mod __private {
    pub use async_trait::async_trait;
    pub use schemars;
    pub use serde;
    pub use serde_json;
    pub use tokio;

    /// Renders a JSON-serializable return value as model-readable text.
    pub fn function_output<T: serde::Serialize + 'static>(
        value: T,
    ) -> crate::error::Result<super::ToolOutput> {
        if let Some(output) = (&value as &dyn std::any::Any).downcast_ref::<super::ToolOutput>() {
            return Ok(output.clone());
        }
        let value = serde_json::to_value(value).map_err(|error| {
            crate::error::Error::config("failed to serialize function tool output")
                .with_source(error)
        })?;
        Ok(super::ToolOutput::text(match value {
            serde_json::Value::String(text) => text,
            value => value.to_string(),
        }))
    }

    /// Validates typed callable output before rendering it as text.
    pub fn function_output_with_schema<T: serde::Serialize + 'static>(
        value: T,
        schema: Option<&super::FunctionToolOutputSchema>,
        tool_name: &str,
    ) -> crate::error::Result<super::ToolOutput> {
        let Some(schema) = schema else {
            return function_output(value);
        };
        if !schema.is_typed()
            && let Some(output) = (&value as &dyn std::any::Any).downcast_ref::<super::ToolOutput>()
        {
            return Ok(output.clone());
        }
        let value = serde_json::to_value(value).map_err(|error| {
            crate::error::Error::config("cannot serialize function output").with_source(error)
        })?;
        let value = schema.validate_return(value).map_err(|error| {
            crate::error::Error::config(format!("Function tool {tool_name} returned an output that does not match its declared output type")).with_source(error)
        })?;
        function_output(value)
    }

    /// Preserves framework errors and wraps another Rust error with its concrete source intact.
    pub fn function_error<E>(name: &str, error: E) -> crate::error::Error
    where
        E: Into<crate::error::BoxError>,
    {
        let error = error.into();
        match error.downcast::<crate::error::Error>() {
            Ok(error) => *error,
            Err(error) => crate::error::Error::tool(
                crate::error::ToolErrorKind::ExecutionFailed,
                name,
                error.to_string(),
            )
            .with_source(error),
        }
    }
}

pub use context::{ToolApprovalRequest, ToolCaller, ToolContext};
pub use function_output::FunctionToolOutputSchema;
pub use namespace::ToolNamespace;
pub use options::{
    DEFAULT_MAX_NO_PROGRESS_STREAK, DEFAULT_MAX_REPEAT_STREAK, TOOL_OPTIONS_SCHEMA_VERSION,
    ToolApprovalPolicy, ToolAvailability, ToolConcurrency, ToolExposure, ToolFailureHandling,
    ToolGuardrailId, ToolOptions, ToolTimeoutBehavior,
};
pub use origin::{
    TOOL_LOOKUP_KEY_SCHEMA_VERSION, TOOL_ORIGIN_SCHEMA_VERSION, ToolLookupKey, ToolLookupKind,
    ToolOrigin,
};
pub use output::{
    ArtifactRef, MODEL_EXCERPT_SCHEMA_VERSION, ModelExcerpt, OBSERVATION_METADATA_SCHEMA_VERSION,
    ObservationMetadata, TOOL_OUTPUT_SCHEMA_VERSION, TRUNCATION_SCHEMA_VERSION, ToolOutput,
    ToolOutputBlock, ToolOutputProjection, ToolOutputProjector, ToolOutputReferenceExtractor,
    Truncation, TruncationStage,
};
pub use resource::{ResourceAccess, ResourceClaim, ResourceId, ResourceKind};
pub use schema::{
    ArgumentShapeViolation, DecodedToolInput, FUNC_SCHEMA_VERSION, FuncSchema, TOOL_SCHEMA_VERSION,
    ToolArgumentDecodeError, ToolInput, ToolSchema,
};
pub use services::ToolServices;
pub use timeout::ToolTimeoutError;

/// An executable tool exposed by an application or integration.
///
/// Only identity, schema, and invocation are required. Runtime policies have safe defaults so a
/// future framework release can add another optional hook without breaking third-party tools.
/// The existing static lifetime also permits adapter-owned hooks to inspect the selected tool
/// through [`std::any::Any`], without deriving adapter identity from a public tool name.
#[async_trait]
pub trait Tool: std::any::Any + Send + Sync + 'static {
    /// Stable source and routing identity.
    fn origin(&self) -> &ToolOrigin;
    /// Stable adapter-owned recipient identity retained with an approval across rediscovery.
    /// The runner compares this opaque value; transport-specific fields remain in the adapter.
    fn recipient_binding(&self) -> Option<Value> {
        None
    }

    /// Provider-neutral model-facing schema.
    fn schema(&self) -> &ToolSchema;

    /// Optional short display label, kept on run items separately from the model-facing schema.
    fn title(&self) -> Option<&str> {
        None
    }

    /// Optional typed function schema from which the default [`Tool::decode_input`] is derived.
    ///
    /// A tool that returns one has its parsed model arguments schema-validated and decoded before
    /// [`Tool::call`] runs. The resulting value is available through
    /// [`ToolContext::decoded_input`]. Implementations that override [`Tool::decode_input`] must
    /// use this same decoder. Calls are checked against the input type's own defaults and
    /// unknown-field policy, not its strict advertised schema, as Python's `function_schema`
    /// does. The runtime calls `decode_input`, not this method, directly.
    /// Tools without a Rust input type, such as a remote MCP proxy, keep receiving the
    /// parsed JSON value unchanged.
    fn func_schema(&self) -> Option<&FuncSchema> {
        None
    }

    /// Decodes one normalized argument object at the common invocation boundary.
    ///
    /// Typed tools may override this to preserve a domain-specific error source for their custom
    /// failure formatter. Such implementations must not block: decoding runs synchronously before
    /// the cancellation scope can poll or interrupt it. Returning `None` declares that the tool
    /// accepts parsed JSON directly.
    fn decode_input(&self, arguments: &Value) -> Result<Option<DecodedToolInput>> {
        self.func_schema()
            .map(|schema| schema.decode_value(arguments.clone()))
            .transpose()
    }

    /// Whether the approval callbacks can inspect these arguments.
    ///
    /// By default, handwritten tools can inspect the original parsed arguments. Generated
    /// function bindings override this to check that the arguments can be bound unchanged without
    /// running application code. Returning false skips the dynamic callback and requires explicit
    /// approval when the policy is dynamic. An approval question then carries the original
    /// arguments without prepared state.
    fn approval_arguments_inspectable(&self, _arguments: &Value) -> bool {
        true
    }

    /// Executes one already-resolved call.
    ///
    /// The context carries the call and the run it belongs to; see [`ToolContext`] for why those
    /// are one value rather than an invocation beside a separately threaded host object.
    async fn call(&self, context: ToolContext<'_>) -> Result<ToolOutput>;

    /// Declarative execution and exposure policies.
    fn options(&self) -> ToolOptions {
        ToolOptions::default()
    }

    /// Evaluates dynamic availability. Static policies are handled by the default implementation.
    ///
    /// Asked before the turn advertises anything, so there is no call yet — only the run.
    async fn is_enabled(&self, _context: &RunContext) -> Result<bool> {
        match self.options().availability() {
            ToolAvailability::Enabled => Ok(true),
            ToolAvailability::Disabled => Ok(false),
            ToolAvailability::Dynamic => Err(crate::error::Error::caller(format!(
                "tool `{}` declares dynamic availability but does not implement Tool::is_enabled",
                self.origin().qualified_name()
            ))),
            ToolAvailability::DynamicForProtocol => Err(crate::error::Error::caller(
                "protocol-dependent availability requires a resolved turn protocol",
            )),
        }
    }

    /// Evaluates dynamic availability with the framework ports the run was given.
    ///
    /// For a tool whose availability depends on one of its own ports — the ones [`Tool::call`]
    /// would receive through [`ToolContext::services`] — rather than on the run alone. The runner
    /// asks this method; the default answers [`Tool::is_enabled`], so a tool overrides one or the
    /// other.
    async fn is_enabled_with_services(
        &self,
        context: &RunContext,
        _services: &ToolServices,
    ) -> Result<bool> {
        self.is_enabled(context).await
    }

    /// Evaluates explicitly selected protocol-dependent availability after model resolution.
    ///
    /// This Rusty extension is called once per preparation, within the cancellation scope. It is
    /// not called when recovering an already-issued local call from an approval checkpoint.
    async fn is_enabled_for_protocol(
        &self,
        _context: &RunContext,
        _services: &ToolServices,
        _protocol: ApiProtocol,
    ) -> Result<bool> {
        Err(crate::error::Error::caller(format!(
            "tool `{}` declares protocol-dependent availability but does not implement Tool::is_enabled_for_protocol",
            self.origin().qualified_name()
        )))
    }

    /// Evaluates whether this call requires host approval.
    async fn needs_approval(&self, _context: &ToolContext<'_>) -> Result<bool> {
        match self.options().approval() {
            ToolApprovalPolicy::Never => Ok(false),
            ToolApprovalPolicy::Always => Ok(true),
            ToolApprovalPolicy::Dynamic => Err(crate::error::Error::caller(format!(
                "tool `{}` declares dynamic approval but does not implement Tool::needs_approval",
                self.origin().qualified_name()
            ))),
        }
    }

    /// State to keep with the approval this call is about to be asked about, handed back through
    /// [`ToolContext::resume_state`] when the approved call runs.
    ///
    /// For inspectable arguments, the runtime calls this once per question before the permission
    /// hooks, so the state reaches the call whether a hook or the host answers. This applies to
    /// dynamic approval, a fixed `ask` rule, and an `Always` policy. When arguments cannot be
    /// inspected, the runtime asks about the original input without prepared state. A tool keeps
    /// here what it decided while asking, so the approved call runs as it was decided even when
    /// the approval is answered in another process. The default keeps nothing.
    ///
    /// This is also where a tool prepares what the question is about, as Codex's handlers verify a
    /// call and announce its item before their orchestrator asks: it may check the call against
    /// the workspace and emit host events here. An error of kind
    /// [`ToolErrorKind::InvalidInput`](crate::error::ToolErrorKind::InvalidInput) ends the call as
    /// its failure, through the tool's failure handling, and nobody is asked.
    async fn approval_state(
        &self,
        _context: &ToolContext<'_>,
    ) -> Result<Option<serde_json::Value>> {
        Ok(None)
    }

    /// Optionally turns a call failure into a model-visible result.
    ///
    /// The common executor calls this only when [`ToolFailureHandling::Custom`] is selected.
    /// Returning `None` means the failure remains unhandled and must be propagated.
    async fn handle_failure(
        &self,
        _context: &ToolContext<'_>,
        _error: &crate::error::Error,
    ) -> Result<Option<ToolOutput>> {
        Ok(None)
    }

    /// Whether failures use the reference's sanitized default rather than a user formatter.
    /// Default failures bypass the declared output schema for direct calls.
    fn uses_default_failure_handler(&self) -> bool {
        false
    }

    /// Formats a runner deadline when timeout behavior returns an error as a result.
    /// `None` selects the SDK's default timeout message and bypasses output-schema validation.
    async fn handle_timeout(
        &self,
        _context: &ToolContext<'_>,
        _error: &ToolTimeoutError,
    ) -> Result<Option<ToolOutput>> {
        Ok(None)
    }

    /// Optional strict function-output schema, separate from the agent's final output.
    fn output_schema(&self) -> Option<&FunctionToolOutputSchema> {
        None
    }

    /// Extracts JSON-compatible SDK data after final output validation and output guardrails.
    /// It is persisted with the tool output item and removed from model input projections.
    async fn extract_custom_data(
        &self,
        _context: &mut FunctionToolCustomDataContext<'_>,
    ) -> Result<Option<serde_json::Map<String, Value>>> {
        Ok(None)
    }

    /// Evaluates resource claims for this invocation.
    ///
    /// Defaults to the static claims declared in [`ToolOptions::resource_claims`].
    async fn resource_claims(&self, _context: &ToolContext<'_>) -> Result<Vec<ResourceClaim>> {
        Ok(self.options().resource_claims().to_vec())
    }

    /// Checks invariants shared by registries and runners.
    fn validate(&self) -> Result<()> {
        self.origin().validate()?;
        self.schema().validate()?;
        self.options().validate()?;
        if self.origin().name() != self.schema().name() {
            return Err(crate::error::Error::caller(format!(
                "tool origin name `{}` does not match schema name `{}`",
                self.origin().name(),
                self.schema().name()
            )));
        }
        Ok(())
    }

    /// Produces the model-boundary projection without leaking runtime policies.
    ///
    /// A tool whose origin has a namespace is advertised in it, as the reference advertises a
    /// `tool_namespace()` tool: its routing identity and what the model calls it by are one.
    fn model_definition(&self) -> ModelToolDefinition {
        let mut definition = self
            .schema()
            .to_model_definition()
            .with_defer_loading(self.options().is_discoverable());
        if let Some(schema) = self.output_schema() {
            definition = definition.with_output_json_schema(schema.json_schema_value().clone());
        }
        if let Some(callers) = self.options().allowed_callers() {
            definition = definition.with_allowed_callers(callers.to_vec());
        }
        match self.origin().namespace() {
            Some(namespace) => definition.with_namespace(
                namespace.as_str(),
                self.schema().namespace_description().map(str::to_owned),
            ),
            None => definition,
        }
    }
}

/// The completed invocation view supplied to a function tool's custom-data extractor.
/// The raw item is an owned snapshot; editing it cannot alter the result replayed to the model.
pub struct FunctionToolCustomDataContext<'a> {
    tool_context: ToolContext<'a>,
    tool: &'a dyn Tool,
    output: &'a ToolOutput,
    raw_item: crate::item::ToolCallOutput,
}

impl<'a> FunctionToolCustomDataContext<'a> {
    /// Creates a completed invocation view from its final output and an isolated raw-item copy.
    #[must_use]
    pub const fn new(
        tool_context: ToolContext<'a>,
        tool: &'a dyn Tool,
        output: &'a ToolOutput,
        raw_item: crate::item::ToolCallOutput,
    ) -> Self {
        Self {
            tool_context,
            tool,
            output,
            raw_item,
        }
    }
    /// The invocation context.
    #[must_use]
    pub const fn tool_context(&self) -> &ToolContext<'a> {
        &self.tool_context
    }
    /// The invoked tool.
    #[must_use]
    pub const fn tool(&self) -> &dyn Tool {
        self.tool
    }
    /// Final tool output after guardrails.
    #[must_use]
    pub const fn output(&self) -> &ToolOutput {
        self.output
    }
    /// The raw neutral output record that will be replayed.
    #[must_use]
    pub const fn raw_item(&self) -> &crate::item::ToolCallOutput {
        &self.raw_item
    }
    /// An isolated copy that the extractor may replace without mutating replay data.
    pub const fn raw_item_mut(&mut self) -> &mut crate::item::ToolCallOutput {
        &mut self.raw_item
    }
}
