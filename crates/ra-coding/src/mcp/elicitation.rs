// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Routes a connection's MCP prompts through its owning thread.

use ra_config::AskForApproval;
use ra_core::session::SessionId;
use ra_mcp::{
    client::{Elicitation, ElicitationResponse, SendElicitation},
    rmcp::model::{ElicitRequestParams, ElicitationAction},
};
use ra_protocol::server::{
    ClientMcpExtensions, ThreadServerRequests,
    protocol::{
        McpServerElicitationAction, McpServerElicitationRequest, McpServerElicitationRequestParams,
    },
};
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock};

use crate::thread_settings::CodingThreadSettings;

use super::approval::{
    McpPermissionPromptAutoApproveContext, mcp_permission_prompt_is_auto_approved,
};

/// Routes a thread's MCP prompts to its client, and carries the MCP extensions of the connection
/// that loaded the thread, which Codex binds to the thread's session.
#[derive(Debug, Default)]
pub(crate) struct ElicitationOwner {
    requests: OnceLock<ThreadServerRequests>,
    extensions: ClientMcpExtensions,
}

impl ElicitationOwner {
    pub(crate) fn new(extensions: &ClientMcpExtensions) -> Self {
        Self {
            requests: OnceLock::new(),
            extensions: extensions.for_mcp_servers(),
        }
    }

    pub(crate) fn attach(&self, requests: ThreadServerRequests) {
        let _ = self.requests.set(requests);
    }

    /// Gives a spawned session its own connection owner, since legacy MCP requests do not
    /// identify the tool invocation they came from.
    pub(crate) fn for_spawned_session(&self, session_id: &SessionId) -> Arc<Self> {
        let owner = Arc::new(Self::new(&self.extensions));
        if let Some(requests) = self.requests.get() {
            owner.attach(requests.for_spawned_agent(session_id.clone()));
        }
        owner
    }

    /// The extensions advertised to the thread's MCP servers.
    pub(crate) const fn mcp_server_extensions(&self) -> &ClientMcpExtensions {
        &self.extensions
    }

    pub(super) fn sender(self: &Arc<Self>, server_name: &str) -> SendElicitation {
        let owner = Arc::clone(self);
        let server_name = server_name.to_owned();
        Arc::new(move |params| {
            let owner = Arc::clone(&owner);
            let server_name = server_name.clone();
            Box::pin(async move {
                let Some(requests) = owner.requests.get() else {
                    return ElicitationResponse::new(ElicitationAction::Decline);
                };
                route(requests, server_name, params).await
            })
        })
    }
}

async fn route(
    requests: &ThreadServerRequests,
    server_name: String,
    elicitation: Elicitation,
) -> ElicitationResponse {
    let decline = || ElicitationResponse::new(ElicitationAction::Decline);
    let meta = elicitation.meta();
    if meta
        .and_then(|meta| meta.get("codex_approval_kind"))
        .and_then(Value::as_str)
        == Some("tool_suggestion")
    {
        return decline();
    }
    match meta.and_then(|meta| meta.get("codex_strict_auto_review")) {
        Some(Value::Bool(true)) => {
            let Some((_, config)) = requests.running_turn() else {
                return strict_auto_review_decline();
            };
            let Some(settings) = config
                .app_context()
                .and_then(|context| context.downcast_ref::<CodingThreadSettings>())
            else {
                return strict_auto_review_decline();
            };
            return strict_auto_review(settings, &elicitation);
        }
        None | Some(Value::Bool(false)) => {}
        Some(_) => return strict_auto_review_decline(),
    }

    let Some((turn_id, config)) = requests.mcp_elicitation_context() else {
        return decline();
    };
    let Some(settings) = config
        .app_context()
        .and_then(|context| context.downcast_ref::<CodingThreadSettings>())
    else {
        return decline();
    };
    let policy = settings.approval_policy();
    let auto_approved = mcp_permission_prompt_is_auto_approved(
        policy,
        settings.permissions_state().permission_profile(),
        McpPermissionPromptAutoApproveContext::default(),
    );
    // Codex auto-accepts only a standard form with nothing to fill in.
    if auto_approved
        && matches!(&elicitation, Elicitation::Mcp(ElicitRequestParams::FormElicitationParams {
        requested_schema, ..
    }) if requested_schema.properties.is_empty())
    {
        return ElicitationResponse::from_parts(ElicitationAction::Accept, Some(json!({})), None);
    }
    let full_access_form = auto_approved
        && requests.full_access_form_input()
        && meta.is_none_or(|meta| !meta.contains_key("codex_approval_kind"))
        && match &elicitation {
            Elicitation::Mcp(ElicitRequestParams::FormElicitationParams {
                requested_schema,
                ..
            }) => !requested_schema.properties.is_empty(),
            Elicitation::OpenAiElicitationForm {
                requested_schema, ..
            } => requested_schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|properties| !properties.is_empty()),
            _ => false,
        };
    if !full_access_form
        && matches!(
            policy,
            AskForApproval::Never
                | AskForApproval::Granular {
                    mcp_elicitations: false,
                    ..
                }
        )
    {
        return decline();
    }

    let Some(request) = app_server_request(elicitation) else {
        return decline();
    };
    let Some(response) = requests
        .request_mcp_elicitation(McpServerElicitationRequestParams::new(
            requests.thread_id().to_owned(),
            turn_id,
            server_name,
            request,
        ))
        .await
    else {
        return ElicitationResponse::new(ElicitationAction::Cancel);
    };
    ElicitationResponse::from_parts(
        match response.action() {
            McpServerElicitationAction::Accept => ElicitationAction::Accept,
            McpServerElicitationAction::Cancel => ElicitationAction::Cancel,
            _ => ElicitationAction::Decline,
        },
        response.content().cloned(),
        response.meta().cloned(),
    )
}

/// Answers an elicitation that demands a strict automated review.
///
/// Codex hands these to its MCP Guardian reviewer. Before any model inference, that reviewer
/// approves a standard form with nothing to fill in when the turn runs with Full Access, and
/// marks the answer as an automated review; every other request goes to a Guardian review whose
/// failure is a strict decline. The product has no MCP Guardian reviewer, so only the
/// deterministic Full Access approval is carried over and every request that would need a
/// review is declined. Like Codex's reviewer, this requires an active turn: a request between
/// turns is declined. An interrupted turn is no longer active and is declined too, where Codex
/// answers its in-flight cancellation with `cancel`.
fn strict_auto_review(
    settings: &CodingThreadSettings,
    elicitation: &Elicitation,
) -> ElicitationResponse {
    if has_full_access(settings.approval_policy(), settings)
        && matches!(elicitation, Elicitation::Mcp(ElicitRequestParams::FormElicitationParams {
            requested_schema, ..
        }) if requested_schema.properties.is_empty())
    {
        return ElicitationResponse::from_parts(
            ElicitationAction::Accept,
            Some(json!({})),
            Some(json!({"approvals_reviewer": "auto_review"})),
        );
    }
    strict_auto_review_decline()
}

/// Codex's `has_full_access`: no approvals and unrestricted permissions in every selected
/// environment. Environments here have no permission profile of their own and inherit the
/// thread's, so a selected environment counts once its startup has succeeded; one still starting,
/// failed or unknown is never Full Access, as Codex treats unresolved environments.
fn has_full_access(policy: AskForApproval, settings: &CodingThreadSettings) -> bool {
    policy == AskForApproval::Never
        && matches!(
            settings.permissions_state().permission_profile(),
            ra_filesystem::models::PermissionProfile::Disabled
        )
        && settings.environments.iter().all(|selected| {
            // The local environment has no startup to wait for.
            selected.environment_id == ra_executor::LOCAL_ENVIRONMENT_ID
                || settings
                    .executor_environments
                    .as_ref()
                    .and_then(|manager| manager.get_environment(&selected.environment_id))
                    .and_then(|environment| environment.readiness_result())
                    .is_some_and(|result| result.is_ok())
        })
}

fn strict_auto_review_decline() -> ElicitationResponse {
    ElicitationResponse::from_parts(
        ElicitationAction::Decline,
        None,
        Some(
            json!({"message": "Automated review of this operation failed. Do not proceed without asking the user for explicit approval."}),
        ),
    )
}

fn app_server_request(elicitation: Elicitation) -> Option<McpServerElicitationRequest> {
    let params = match elicitation {
        Elicitation::Mcp(params) => params,
        Elicitation::OpenAiForm {
            meta,
            message,
            requested_schema,
        } => {
            return Some(McpServerElicitationRequest::OpenAiForm {
                meta,
                message,
                requested_schema,
            });
        }
        Elicitation::OpenAiElicitationForm {
            meta,
            message,
            requested_schema,
        } => {
            return Some(McpServerElicitationRequest::OpenAiElicitationForm {
                meta,
                message,
                requested_schema,
            });
        }
        _ => return None,
    };
    Some(match params {
        ElicitRequestParams::FormElicitationParams {
            meta,
            message,
            requested_schema,
        } => {
            let requested_schema = serde_json::to_value(requested_schema).ok()?;
            McpServerElicitationRequest::Form {
                meta: meta.map(|meta| Value::Object(meta.0.0)),
                message,
                requested_schema,
            }
        }
        ElicitRequestParams::UrlElicitationParams {
            meta,
            message,
            url,
            elicitation_id,
        } => McpServerElicitationRequest::Url {
            meta: meta.map(|meta| Value::Object(meta.0.0)),
            message,
            url,
            elicitation_id,
        },
        _ => return None,
    })
}
