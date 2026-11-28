// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Routes a connection's MCP prompts through its owning thread.

use ra_config::AskForApproval;
use ra_mcp::{
    client::{ElicitationResponse, SendElicitation},
    rmcp::model::{ElicitRequestParams, ElicitationAction, RequestParamsMeta},
};
use ra_protocol::server::{
    ThreadServerRequests,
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

#[derive(Debug, Default)]
pub(crate) struct ElicitationOwner(OnceLock<ThreadServerRequests>);

impl ElicitationOwner {
    pub(crate) fn attach(&self, requests: ThreadServerRequests) {
        let _ = self.0.set(requests);
    }

    pub(super) fn sender(self: &Arc<Self>, server_name: &str) -> SendElicitation {
        let owner = Arc::clone(self);
        let server_name = server_name.to_owned();
        Arc::new(move |params| {
            let owner = Arc::clone(&owner);
            let server_name = server_name.clone();
            Box::pin(async move {
                let Some(requests) = owner.0.get() else {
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
    params: ElicitRequestParams,
) -> ElicitationResponse {
    let decline = || ElicitationResponse::new(ElicitationAction::Decline);
    let Some((turn_id, config)) = requests.mcp_elicitation_context() else {
        return decline();
    };
    let Some(settings) = config
        .app_context()
        .and_then(|context| context.downcast_ref::<CodingThreadSettings>())
    else {
        return decline();
    };

    let meta = params.meta();
    if meta
        .and_then(|meta| meta.get("codex_approval_kind"))
        .and_then(Value::as_str)
        == Some("tool_suggestion")
    {
        return decline();
    }
    if !matches!(
        meta.and_then(|meta| meta.get("codex_strict_auto_review")),
        None | Some(Value::Bool(false))
    ) {
        // The product has no MCP Guardian reviewer to attest to a strict review.
        return ElicitationResponse::from_parts(
            ElicitationAction::Decline,
            None,
            Some(
                json!({"message": "Automated review of this operation failed. Do not proceed without asking the user for explicit approval."}),
            ),
        );
    }

    let policy = settings.approval_policy();
    let auto_approved = mcp_permission_prompt_is_auto_approved(
        policy,
        settings.permissions_state().permission_profile(),
        McpPermissionPromptAutoApproveContext::default(),
    );
    if auto_approved
        && matches!(&params, ElicitRequestParams::FormElicitationParams {
        requested_schema, ..
    } if requested_schema.properties.is_empty())
    {
        return ElicitationResponse::from_parts(ElicitationAction::Accept, Some(json!({})), None);
    }
    let full_access_form = auto_approved
        && requests.full_access_form_input()
        && meta.is_none_or(|meta| !meta.contains_key("codex_approval_kind"))
        && matches!(&params, ElicitRequestParams::FormElicitationParams { .. });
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

    let Some(request) = app_server_request(params) else {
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

fn app_server_request(params: ElicitRequestParams) -> Option<McpServerElicitationRequest> {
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
