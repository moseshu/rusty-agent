// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Product MCP approval before execution, over the framework's recoverable in-call interruption.

use super::ToolCallBinding;
use crate::thread_settings::CodingThreadSettings;
use async_trait::async_trait;
use ra_config::{AppToolApproval, AskForApproval};
use ra_core::{
    error::{Error, Result, ToolErrorKind},
    item::ToolApproval,
    tool::{
        Tool, ToolApprovalPolicy, ToolApprovalRequest, ToolContext, ToolOptions, ToolOrigin,
        ToolOutput, ToolSchema,
    },
};
use ra_mcp::{McpServerSource, ResolvedMcpServer, tool::McpTool};
use ra_protocol::server::{
    PendingApproval, ReviewDecision,
    protocol::{
        McpServerElicitationRequest, McpServerElicitationRequestParams, ServerRequestPayload,
        ToolRequestUserInputOption, ToolRequestUserInputParams, ToolRequestUserInputQuestion,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, PoisonError},
};

#[derive(Clone)]
pub(super) struct ProductMcpPolicy {
    default_mode: AppToolApproval,
    overrides: BTreeMap<String, AppToolApproval>,
    output_limits: BTreeMap<String, usize>,
    pub(super) plugin_id: Option<String>,
    pub(super) http_origin: Option<String>,
    pub(super) executor_owned: bool,
    allow_persistent: bool,
    pub(super) elicitation: bool,
    pub(super) persist_path: Option<PathBuf>,
}
impl ProductMcpPolicy {
    pub(super) fn new(server: &ResolvedMcpServer) -> Self {
        Self {
            default_mode: server
                .config()
                .default_tools_approval_mode
                .unwrap_or_default(),
            overrides: server
                .config()
                .tools
                .iter()
                .filter_map(|(name, tool)| tool.approval_mode.map(|mode| (name.clone(), mode)))
                .collect(),
            output_limits: server
                .config()
                .tools
                .iter()
                .filter_map(|(name, tool)| {
                    tool.output_token_limit
                        .map(|limit| (name.clone(), limit.get()))
                })
                .collect(),
            http_origin: super::product::http_origin(server.config()),
            executor_owned: !server.config().is_local_environment(),
            plugin_id: match server.source() {
                McpServerSource::Plugin(plugin) | McpServerSource::SelectedPlugin(plugin) => {
                    Some(plugin.plugin_id().to_owned())
                }
                _ => None,
            },
            allow_persistent: !matches!(server.source(), McpServerSource::SelectedPlugin(_)),
            elicitation: true,
            persist_path: None,
        }
    }
}

/// Non-account source cache identity; arguments deliberately do not scope a session grant.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct McpApprovalKey {
    server: String,
    plugin_id: Option<String>,
    connector_id: Option<String>,
    link_id: Option<String>,
    tool_name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct McpApprovalState {
    product_mcp_approval: bool,
    run_id: String,
    call_id: String,
    arguments: Value,
    key: McpApprovalKey,
    mode: AppToolApproval,
    elicitation: bool,
    allow_persistent: bool,
    persist_path: Option<PathBuf>,
    title: Option<String>,
    description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    declaration: Option<String>,
}
impl McpApprovalState {
    pub(crate) fn from_approval(approval: &ToolApproval) -> Option<Self> {
        let state: Self = serde_json::from_value(approval.resume()?.state().clone()).ok()?;
        (state.product_mcp_approval
            && state.call_id == approval.call_id().as_str()
            && state.arguments == *approval.arguments())
        .then_some(state)
    }
    pub(crate) fn request(&self, pending: PendingApproval<'_>) -> ServerRequestPayload {
        let question_id = format!("mcp_tool_call_approval_{}", self.call_id);
        let message = format!(
            "Allow the {} MCP server to run tool \"{}\"?",
            self.key.server, self.key.tool_name
        );
        let session = self.mode == AppToolApproval::Auto;
        if self.elicitation {
            let mut meta = serde_json::Map::new();
            meta.insert("codex_approval_kind".into(), json!("mcp_tool_call"));
            if session {
                meta.insert(
                    "persist".into(),
                    if self.allow_persistent {
                        json!(["session", "always"])
                    } else {
                        json!("session")
                    },
                );
            }
            if let Some(title) = &self.title {
                meta.insert("tool_title".into(), json!(title));
            }
            if let Some(description) = &self.description {
                meta.insert("tool_description".into(), json!(description));
            }
            meta.insert("tool_params".into(), self.arguments.clone());
            if let Some(params) = self.arguments.as_object() {
                let mut display = params
                    .iter()
                    .map(
                        |(name, value)| json!({"name": name, "display_name": name, "value": value}),
                    )
                    .collect::<Vec<_>>();
                display.sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));
                meta.insert("tool_params_display".into(), json!(display));
            }
            return ServerRequestPayload::McpServerElicitationRequest(
                McpServerElicitationRequestParams::new(
                    pending.thread_id().into(),
                    Some(pending.turn_id().into()),
                    self.key.server.clone(),
                    McpServerElicitationRequest::Form {
                        meta: Some(Value::Object(meta)),
                        message,
                        requested_schema: json!({"type":"object", "properties":{}}),
                    },
                ),
            );
        }
        let mut options = vec![ToolRequestUserInputOption::new(
            "Allow",
            "Run the tool and continue.",
        )];
        if session {
            options.push(ToolRequestUserInputOption::new(
                "Allow for this session",
                "Run the tool and remember this choice for this session.",
            ));
        }
        options.push(ToolRequestUserInputOption::new(
            "Cancel",
            "Cancel this tool call.",
        ));
        ServerRequestPayload::ToolRequestUserInput(ToolRequestUserInputParams::new(
            pending.thread_id(),
            pending.turn_id(),
            &self.call_id,
            [
                ToolRequestUserInputQuestion::new(question_id, "Approve app tool call?", message)
                    .with_options(options),
            ],
        ))
    }
    pub(crate) async fn apply(&self, settings: &CodingThreadSettings, decision: &ReviewDecision) {
        if self.mode != AppToolApproval::Auto {
            return;
        }
        if !matches!(
            decision,
            ReviewDecision::ApprovedForSession | ReviewDecision::ApprovedMcpPolicyAmendment
        ) {
            return;
        }
        if matches!(decision, ReviewDecision::ApprovedMcpPolicyAmendment) && self.allow_persistent {
            if let Some(path) = &self.persist_path {
                let mut segments = self.key.plugin_id.as_ref().map_or_else(
                    || vec!["mcp_servers".into()],
                    |plugin| vec!["plugins".into(), plugin.clone(), "mcp_servers".into()],
                );
                segments.extend([
                    self.key.server.clone(),
                    "tools".into(),
                    self.key.tool_name.clone(),
                    "approval_mode".into(),
                ]);
                if let Err(error) = ra_config::ConfigEditsBuilder::for_config_path(path)
                    .with_edits([ra_config::ConfigEdit::SetPath {
                        segments,
                        value: toml_edit::value("approve"),
                    }])
                    .apply()
                    .await
                {
                    tracing::error!(%error, "failed to persist MCP tool approval; remembering it for this session");
                }
            } else {
                tracing::error!(
                    "MCP approval has no writable config source; remembering it for this session"
                );
            }
        }
        settings
            .mcp_approvals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(self.key.clone());
    }
}

pub(crate) struct ProductMcpTool {
    inner: Arc<McpTool>,
    policy: Option<Arc<ProductMcpPolicy>>,
    binding: Option<ToolCallBinding>,
}
impl ProductMcpTool {
    pub(super) fn new(
        inner: Arc<McpTool>,
        policy: Option<Arc<ProductMcpPolicy>>,
        binding: Option<ToolCallBinding>,
    ) -> Self {
        Self {
            inner,
            policy,
            binding,
        }
    }
    pub(crate) fn hook_name(&self) -> &str {
        self.inner.hook_name()
    }

    fn check_catalog(&self) -> Result<()> {
        if matches!(&self.binding, Some(ToolCallBinding::Live(catalog)) if !catalog.is_current()) {
            let info = self.inner.info();
            return Err(Error::tool(
                ToolErrorKind::ExecutionFailed,
                self.origin().name(),
                format!(
                    "tool call rejected because the catalog changed after `{}/{}` was prepared",
                    ra_mcp::catalog::safe_server_name(info.server_name()),
                    info.tool().name,
                ),
            ));
        }
        Ok(())
    }

    async fn invoke(&self, context: &ToolContext<'_>) -> Result<ToolOutput> {
        self.check_catalog()?;
        let result = self.inner.invoke_raw(context.arguments().clone()).await?;
        if let Some(limits) = context
            .run()
            .app_context::<CodingThreadSettings>()
            .and_then(|settings| settings.tool_hook_results.as_ref())
        {
            let output = ra_mcp::tool::map_tool_result(result.clone())?;
            let key = (context.run().run_id().clone(), context.call_id().clone());
            let token_limit = self
                .policy
                .as_ref()
                .and_then(|policy| {
                    policy
                        .output_limits
                        .get(self.inner.info().tool().name.as_ref())
                })
                .copied();
            limits
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(
                    key,
                    crate::hooks::ToolHookRecord::Mcp(crate::hooks::McpHookResult {
                        result,
                        input: context.arguments().clone(),
                        token_limit,
                    }),
                );
            Ok(output)
        } else {
            ra_mcp::tool::map_tool_result(result)
        }
    }

    fn state(
        &self,
        context: &ToolContext<'_>,
        policy: &ProductMcpPolicy,
        declaration: Option<String>,
    ) -> McpApprovalState {
        let info = self.inner.info();
        let mode = policy
            .overrides
            .get(info.tool().name.as_ref())
            .copied()
            .unwrap_or(policy.default_mode);
        McpApprovalState {
            product_mcp_approval: true,
            run_id: context.run().run_id().as_str().to_owned(),
            call_id: context.call_id().as_str().to_owned(),
            arguments: context.arguments().clone(),
            key: McpApprovalKey {
                server: info.server_name().into(),
                plugin_id: policy.plugin_id.clone(),
                connector_id: info.connector_id().map(str::to_owned),
                link_id: None,
                tool_name: info.tool().name.to_string(),
            },
            mode,
            elicitation: policy.elicitation,
            allow_persistent: policy.allow_persistent,
            persist_path: policy.persist_path.clone(),
            title: info.tool().title.clone(),
            description: info.tool().description.as_ref().map(ToString::to_string),
            declaration,
        }
    }
}

/// Source context for automatically resolving a product MCP permission prompt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct McpPermissionPromptAutoApproveContext {
    /// The configured tool override, if any.
    pub tool_approval_mode: Option<AppToolApproval>,
}

/// Returns whether the selected effective profile automatically approves an MCP prompt.
#[must_use]
pub fn mcp_permission_prompt_is_auto_approved(
    approval_policy: AskForApproval,
    permission_profile: &ra_filesystem::models::PermissionProfile,
    context: McpPermissionPromptAutoApproveContext,
) -> bool {
    use ra_filesystem::models::PermissionProfile;
    if context.tool_approval_mode == Some(AppToolApproval::Approve) {
        return true;
    }
    if approval_policy != AskForApproval::Never {
        return false;
    }
    match permission_profile {
        PermissionProfile::Disabled | PermissionProfile::External { .. } => true,
        PermissionProfile::Managed { file_system, .. } => {
            file_system.to_sandbox_policy().has_full_disk_write_access()
        }
    }
}

fn auto_approved(settings: &CodingThreadSettings, mode: AppToolApproval) -> bool {
    use ra_config::SandboxPolicy;
    use ra_filesystem::legacy::{NetworkAccess, SandboxPolicy as Legacy};
    // The app-server and executor legacy policies have different nominal and wire types.
    // Lower the selected policy through the shared source implementation, including carveouts.
    let legacy = match settings.sandbox_policy() {
        SandboxPolicy::DangerFullAccess => Legacy::DangerFullAccess,
        SandboxPolicy::ExternalSandbox { network_access } => Legacy::ExternalSandbox {
            network_access: if *network_access == ra_config::NetworkAccess::Enabled {
                NetworkAccess::Enabled
            } else {
                NetworkAccess::Restricted
            },
        },
        SandboxPolicy::ReadOnly { network_access } => Legacy::ReadOnly {
            network_access: *network_access,
        },
        SandboxPolicy::WorkspaceWrite {
            writable_roots,
            network_access,
            exclude_tmpdir_env_var,
            exclude_slash_tmp,
        } => {
            let Ok(writable_roots) = writable_roots
                .iter()
                .map(ra_paths::AbsolutePathBuf::from_absolute_path)
                .collect::<std::result::Result<Vec<_>, _>>()
            else {
                return false;
            };
            Legacy::WorkspaceWrite {
                writable_roots,
                network_access: *network_access,
                exclude_tmpdir_env_var: *exclude_tmpdir_env_var,
                exclude_slash_tmp: *exclude_slash_tmp,
            }
        }
        _ => return false,
    };
    let profile = ra_filesystem::models::PermissionProfile::from_legacy_sandbox_policy_for_cwd(
        &legacy,
        settings.cwd(),
    );
    mcp_permission_prompt_is_auto_approved(
        settings.approval_policy(),
        &profile,
        McpPermissionPromptAutoApproveContext {
            tool_approval_mode: Some(mode),
        },
    )
}

#[async_trait]
impl Tool for ProductMcpTool {
    fn origin(&self) -> &ToolOrigin {
        self.inner.origin()
    }
    fn recipient_binding(&self) -> Option<Value> {
        self.inner.recipient_binding()
    }
    fn schema(&self) -> &ToolSchema {
        self.inner.schema()
    }
    fn title(&self) -> Option<&str> {
        self.inner.title()
    }
    // Product approval is requested inside the invocation, as in the source. Framework
    // always-approve answers and action-class auto-allow cannot turn it into a persistent grant.
    fn options(&self) -> ToolOptions {
        if self.policy.is_some() {
            self.inner
                .options()
                .with_approval(ToolApprovalPolicy::Never)
        } else {
            self.inner.options()
        }
    }
    async fn needs_approval(&self, context: &ToolContext<'_>) -> Result<bool> {
        self.inner.needs_approval(context).await
    }
    async fn call(&self, context: ToolContext<'_>) -> Result<ToolOutput> {
        if let Some(ToolCallBinding::Startup(deferred)) = &self.binding {
            let prepared = Box::pin(deferred.prepare_tool(&self.inner, &context)).await?;
            return prepared.call_prepared(context, true).await;
        }
        self.call_prepared(context, false).await
    }
}

impl ProductMcpTool {
    async fn call_prepared(
        &self,
        context: ToolContext<'_>,
        track_declaration: bool,
    ) -> Result<ToolOutput> {
        let Some(policy) = self.policy.as_ref() else {
            return self.invoke(&context).await;
        };
        self.check_catalog()?;
        let saved = context
            .resume_state()
            .cloned()
            .and_then(|value| serde_json::from_value::<McpApprovalState>(value).ok());
        // A resumed invocation can be rediscovered from a live catalog. Carry the declaration
        // check forward when approval for a cached tool started on an earlier binding.
        let declaration = if track_declaration
            || saved
                .as_ref()
                .is_some_and(|saved| saved.declaration.is_some())
        {
            let mut value = serde_json::to_value(self.inner.info().tool()).map_err(|error| {
                Error::config("failed to capture MCP tool declaration").with_source(error)
            })?;
            value.sort_all_objects();
            Some(format!("{:x}", Sha256::digest(value.to_string())))
        } else {
            None
        };
        let state = self.state(&context, policy, declaration);
        // Live and older approvals can resume through a cached binding that computes a digest.
        if let Some(saved) = &saved
            && saved.declaration.is_some()
            && (saved.declaration != state.declaration || saved.mode != state.mode)
        {
            return Err(Error::tool(
                ToolErrorKind::ExecutionFailed,
                self.origin().name(),
                "MCP tool declaration or approval policy changed after approval was requested",
            ));
        }
        let settings = context.run().app_context::<CodingThreadSettings>();
        if settings.is_some_and(|settings| auto_approved(settings, state.mode))
            || !self.inner.needs_approval(&context).await?
        {
            return self.invoke(&context).await;
        }
        if state.mode == AppToolApproval::Auto
            && settings.is_some_and(|settings| {
                settings
                    .mcp_approvals
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .contains(&state.key)
            })
        {
            return self.invoke(&context).await;
        }
        let refusal = |message| {
            Error::tool(
                ToolErrorKind::PermissionDenied,
                self.origin().name(),
                message,
            )
        };
        if settings.is_some_and(|settings| settings.approval_policy() == AskForApproval::Never) {
            return Err(refusal(
                "MCP tool call requires approval, but approval policy is never",
            ));
        }
        if !state.elicitation && context.run().parent_run_id().is_some() {
            return Err(refusal(
                "MCP tool approval via request_user_input requires the root thread. Ask the parent agent to handle this request. Do not retry the blocked action until the parent confirms the blocker is resolved.",
            ));
        }
        if let Some(saved) = saved {
            if saved.product_mcp_approval
                && saved.run_id == state.run_id
                && saved.call_id == state.call_id
                && saved.key == state.key
                && saved.arguments == state.arguments
            {
                return self.invoke(&context).await;
            }
            return Err(refusal("MCP approval does not match this invocation"));
        }
        let state = serde_json::to_value(state)
            .map_err(|error| Error::config("failed to capture MCP approval").with_source(error))?;
        Err(ToolApprovalRequest::new(state).into_error(self.origin().name()))
    }
}
