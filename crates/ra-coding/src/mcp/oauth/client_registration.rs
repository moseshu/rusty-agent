// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Client registration for an interactive login without a pre-registered client.
//!
//! The MCP 2026-07-28 priority is a pre-registered client, then a Client ID Metadata Document
//! (CIMD), then Dynamic Client Registration (DCR):
//! <https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/client-registration>
//! Pre-registered clients never reach this module.
//!
//! # Difference from the source
//!
//! The source's CIMD client ID is a metadata document hosted by its vendor
//! (`https://chatgpt.com/oauth/codex[/{callback_id}]/client.json`). This client hosts no such
//! document, so it never offers CIMD: `Auto` registers through DCR only when discovered metadata
//! advertises a registration endpoint and otherwise fails, naming CIMD when that is all the server
//! supports. Unlike the source, `Auto` does not use the `/register` endpoint RMCP synthesizes when
//! no metadata is published; an explicit `Dcr` request still may, as the MCP legacy default. An
//! explicit `Cimd` request fails with a clear error, also for a pre-registered client (see
//! `login.rs`). The loopback-redirect checks that only qualify a CIMD offer are not ported.

use std::sync::Arc;

use anyhow::Result;
use anyhow::bail;
use rmcp::transport::AuthorizationManager;
use rmcp::transport::AuthorizationRequest;
use rmcp::transport::AuthorizationSession;
use rmcp::transport::auth::OAuthHttpClient;
use rmcp::transport::auth::OAuthState;

use super::callback::McpOAuthCallbackMode;
use super::callback::append_callback_id_to_redirect_uri;
use super::callback::callback_mode;
use super::callback::validate_callback_redirect;
use super::discovery::resolve_metadata;
use super::issuer_binding::validate_authorization_server_endpoints;

/// The client name presented to dynamic client registration.
const CLIENT_NAME: &str = "Rusty Agent";

/// Why an explicit CIMD request fails, with or without a pre-registered client.
pub(crate) const CIMD_UNSUPPORTED: &str = "MCP OAuth CIMD requires a hosted client metadata document, which this client does not provide; use dynamic registration or a pre-registered OAuth client";

/// OAuth client-registration strategy for one interactive HTTP MCP login.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpOAuthClientRegistration {
    /// Use advertised dynamic client registration. The source would prefer a supported CIMD;
    /// this client hosts no metadata document.
    #[default]
    Auto,
    /// Require a Client ID Metadata Document, which this client does not host.
    Cimd,
    /// Require the authorization server's Dynamic Client Registration endpoint.
    Dcr,
}

/// OAuth state prepared from one authorization-server metadata resolution.
pub(crate) struct PreparedOAuthLogin {
    pub(crate) oauth_state: OAuthState,
    pub(crate) authorization_server_issuer: Option<String>,
    pub(crate) redirect_uri: String,
}

pub(crate) async fn start_authorization(
    server_url: &str,
    http_client: Arc<dyn OAuthHttpClient>,
    scopes: &[&str],
    redirect_uri: &str,
    callback_id: &str,
    client_registration: McpOAuthClientRegistration,
) -> Result<PreparedOAuthLogin> {
    let mut auth_manager =
        AuthorizationManager::new_with_oauth_http_client(server_url, http_client).await?;
    auth_manager.set_allow_missing_issuer(true);
    let resolution = resolve_metadata(&auth_manager).await?;
    // RMCP synthesizes legacy endpoints, `/register` included, when no metadata is published.
    let discovered = resolution.source.is_discovered();
    let metadata = resolution.metadata;
    validate_authorization_server_endpoints(&metadata)?;
    let authorization_server_issuer = metadata.issuer.clone();
    let callback_mode = callback_mode(&metadata)?;

    let cimd_advertised = discovered
        && metadata
            .additional_fields
            .get("client_id_metadata_document_supported")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
    let dcr_advertised = discovered && metadata.registration_endpoint.is_some();

    let uses_shared_callback = callback_mode == McpOAuthCallbackMode::IssuerBound;
    let redirect_uri = if uses_shared_callback {
        redirect_uri.to_string()
    } else {
        append_callback_id_to_redirect_uri(redirect_uri, callback_id)?
    };
    validate_callback_redirect(&redirect_uri, callback_id, callback_mode)?;
    match client_registration {
        McpOAuthClientRegistration::Auto if !dcr_advertised && cimd_advertised => {
            bail!(
                "MCP authorization server supports only Client ID Metadata Documents, which this client does not host; configure a pre-registered OAuth client"
            );
        }
        McpOAuthClientRegistration::Auto if !dcr_advertised => {
            bail!(
                "MCP authorization server does not advertise dynamic client registration; configure a pre-registered OAuth client"
            );
        }
        McpOAuthClientRegistration::Auto | McpOAuthClientRegistration::Dcr => {}
        McpOAuthClientRegistration::Cimd => bail!(CIMD_UNSUPPORTED),
    }

    auth_manager.set_metadata(metadata);
    let request = AuthorizationRequest::new(redirect_uri.clone())
        .with_scopes(scopes.iter().copied())
        .with_client_name(CLIENT_NAME);
    let session = AuthorizationSession::new(auth_manager, request)
        .await
        .map_err(|(_auth_manager, error)| error)?;

    Ok(PreparedOAuthLogin {
        oauth_state: OAuthState::Session(session),
        authorization_server_issuer,
        redirect_uri,
    })
}
