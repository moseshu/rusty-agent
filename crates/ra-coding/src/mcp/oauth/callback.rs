// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! OAuth callback identity and authorization-server mix-up protection.
//!
//! Many independent MCP servers can authorize through this client. If those servers share a
//! callback URL and a response does not identify its authorization server, the client could
//! associate an authorization code with the wrong server and send that code to an
//! attacker-controlled token endpoint. RFC 9700 calls this an authorization-server mix-up attack:
//! <https://www.rfc-editor.org/rfc/rfc9700#section-4.4>
//!
//! - `IssuerBound`: reuse a stable callback only when authorization metadata advertises
//!   `authorization_response_iss_parameter_supported` and contains its issuer. RMCP validates the
//!   response's `iss` against that metadata issuer before exchanging the authorization code.
//! - `CallbackSpecific`: append an ID derived from the complete MCP server URL, so distinct
//!   callback paths bind each response to its intended server.
//!
//! Discovery reports the mode here. Registering and validating the callback belong to the
//! interactive login, which arrives with it.

use anyhow::Result;
use anyhow::bail;
use rmcp::transport::auth::AuthorizationMetadata;

/// The OAuth mix-up defense associated with a newly registered callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpOAuthCallbackMode {
    /// A server-specific redirect path identifies the authorization server.
    CallbackSpecific,
    /// A validated authorization-response issuer permits a shared redirect.
    IssuerBound,
}

pub(crate) fn callback_mode(metadata: &AuthorizationMetadata) -> Result<McpOAuthCallbackMode> {
    let issuer_response_supported = metadata
        .additional_fields
        .get("authorization_response_iss_parameter_supported")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    if !issuer_response_supported {
        return Ok(McpOAuthCallbackMode::CallbackSpecific);
    }
    if metadata.issuer.is_none() {
        bail!("OAuth authorization server advertises issuer support without a metadata issuer");
    }

    Ok(McpOAuthCallbackMode::IssuerBound)
}

#[cfg(feature = "test-api")]
pub(super) mod test_api {
    #![allow(missing_docs, reason = "Test-only access to callback mode selection.")]
    use super::McpOAuthCallbackMode;

    pub fn callback_mode(
        metadata: &rmcp::transport::auth::AuthorizationMetadata,
    ) -> anyhow::Result<McpOAuthCallbackMode> {
        super::callback_mode(metadata)
    }
}
