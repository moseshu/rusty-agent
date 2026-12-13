// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Login inputs resolved from a server's configuration: whether it supports OAuth, which
//! callback a registered client uses and which scopes to request. Ported from the source's
//! `codex-mcp` authentication helpers; its status computation lives in `status.rs`.
#![allow(
    clippy::implicit_hasher,
    reason = "Preserve the source's public login signatures."
)]

use std::collections::HashMap;
use std::sync::Arc;

use crate::client::http::McpHttpOAuthExchange;
use anyhow::Result;
use ra_config::McpServerConfig;
use ra_config::McpServerTransportConfig;
use ra_executor::HttpClient;

use super::McpOAuthCallbackMode;
use super::OAuthDiscoveryTimeout;
use super::StreamableHttpRedirectMode;
use super::auth_status::discover_streamable_http_oauth_with_helper;
use super::callback::resolve_mcp_oauth_callback_url;
use super::login::OAuthProviderError;

/// The login inputs of an HTTP server that may support OAuth.
#[derive(Debug, Clone)]
#[allow(missing_docs, reason = "Fields keep the source's login configuration.")]
pub struct McpOAuthLoginConfig {
    pub url: String,
    pub http_headers: Option<HashMap<String, String>>,
    pub env_http_headers: Option<HashMap<String, String>>,
    pub discovered_scopes: Option<Vec<String>>,
    pub callback_mode: McpOAuthCallbackMode,
}

/// Whether a server supports an interactive OAuth login.
#[derive(Debug)]
pub enum McpOAuthLoginSupport {
    /// Discovery found OAuth metadata.
    Supported(McpOAuthLoginConfig),
    /// The transport or server does not use OAuth.
    Unsupported,
    /// Discovery failed.
    Unknown(anyhow::Error),
}

/// Where the requested scopes came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpOAuthScopesSource {
    /// The login request named them.
    Explicit,
    /// The server configuration named them.
    Configured,
    /// Discovery reported them.
    Discovered,
    /// No source named any.
    Empty,
}

/// The scopes a login requests and their source.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs, reason = "Fields keep the source's scope resolution.")]
pub struct ResolvedMcpOAuthScopes {
    pub scopes: Vec<String>,
    pub source: McpOAuthScopesSource,
}

/// Keeps registered callbacks tied to their client while preserving legacy redirects.
///
/// # Errors
///
/// Fails when a registered client's callback cannot be resolved from the server URL.
pub fn resolve_oauth_callback(
    server: &McpServerConfig,
    server_url: &str,
    global_callback_url: Option<&str>,
) -> Result<Option<String>> {
    if let Some(callback_url) = server
        .oauth
        .as_ref()
        .and_then(|oauth| oauth.callback_url.as_deref())
    {
        return Ok(Some(callback_url.to_string()));
    }

    if server
        .oauth_client_id()
        .is_none_or(|client_id| client_id.trim().is_empty())
    {
        return Ok(global_callback_url.map(ToOwned::to_owned));
    }

    resolve_mcp_oauth_callback_url(
        server_url,
        global_callback_url,
        McpOAuthCallbackMode::CallbackSpecific,
    )
    .map(Some)
}

/// Discovers whether `transport` supports OAuth.
pub async fn oauth_login_support(
    transport: &McpServerTransportConfig,
    http_client: Arc<dyn HttpClient>,
    discovery_timeout: OAuthDiscoveryTimeout,
    redirect_mode: StreamableHttpRedirectMode,
) -> McpOAuthLoginSupport {
    oauth_login_support_with_helper(
        transport,
        http_client,
        discovery_timeout,
        redirect_mode,
        None,
    )
    .await
}

/// Checks interactive OAuth support with the supplied header exchange.
pub async fn oauth_login_support_with_helper(
    transport: &McpServerTransportConfig,
    http_client: Arc<dyn HttpClient>,
    discovery_timeout: OAuthDiscoveryTimeout,
    redirect_mode: StreamableHttpRedirectMode,
    helper_exchange: Option<McpHttpOAuthExchange>,
) -> McpOAuthLoginSupport {
    let Some(mut config) = oauth_login_candidate(transport) else {
        return McpOAuthLoginSupport::Unsupported;
    };
    match discover_streamable_http_oauth_with_helper(
        &config.url,
        config.http_headers.clone(),
        config.env_http_headers.clone(),
        http_client,
        discovery_timeout,
        redirect_mode,
        helper_exchange,
    )
    .await
    {
        Ok(Some(discovery)) => {
            config.discovered_scopes = discovery.scopes_supported;
            config.callback_mode = discovery.callback_mode;
            McpOAuthLoginSupport::Supported(config)
        }
        Ok(None) => McpOAuthLoginSupport::Unsupported,
        Err(err) => McpOAuthLoginSupport::Unknown(err),
    }
}

fn oauth_login_candidate(transport: &McpServerTransportConfig) -> Option<McpOAuthLoginConfig> {
    let McpServerTransportConfig::StreamableHttp {
        url,
        bearer_token_env_var,
        http_headers,
        env_http_headers,
        ..
    } = transport
    else {
        return None;
    };
    if bearer_token_env_var.is_some() {
        return None;
    }
    Some(McpOAuthLoginConfig {
        url: url.clone(),
        http_headers: http_headers.clone(),
        env_http_headers: env_http_headers.clone(),
        discovered_scopes: None,
        callback_mode: McpOAuthCallbackMode::CallbackSpecific,
    })
}

/// The scopes discovery reports for `transport`, if it supports OAuth.
pub async fn discover_supported_scopes(
    transport: &McpServerTransportConfig,
    http_client: Arc<dyn HttpClient>,
    discovery_timeout: OAuthDiscoveryTimeout,
    redirect_mode: StreamableHttpRedirectMode,
) -> Option<Vec<String>> {
    discover_supported_scopes_with_helper(
        transport,
        http_client,
        discovery_timeout,
        redirect_mode,
        None,
    )
    .await
}

/// Discovers supported scopes with the supplied header exchange.
async fn discover_supported_scopes_with_helper(
    transport: &McpServerTransportConfig,
    http_client: Arc<dyn HttpClient>,
    discovery_timeout: OAuthDiscoveryTimeout,
    redirect_mode: StreamableHttpRedirectMode,
    helper_exchange: Option<McpHttpOAuthExchange>,
) -> Option<Vec<String>> {
    match oauth_login_support_with_helper(
        transport,
        http_client,
        discovery_timeout,
        redirect_mode,
        helper_exchange,
    )
    .await
    {
        McpOAuthLoginSupport::Supported(config) => config.discovered_scopes,
        McpOAuthLoginSupport::Unsupported | McpOAuthLoginSupport::Unknown(_) => None,
    }
}

/// Picks the requested scopes: explicit, then configured (even when empty), then nonempty
/// discovered scopes.
#[must_use]
pub fn resolve_oauth_scopes(
    explicit_scopes: Option<Vec<String>>,
    configured_scopes: Option<Vec<String>>,
    discovered_scopes: Option<Vec<String>>,
) -> ResolvedMcpOAuthScopes {
    if let Some(scopes) = explicit_scopes {
        return ResolvedMcpOAuthScopes {
            scopes,
            source: McpOAuthScopesSource::Explicit,
        };
    }

    if let Some(scopes) = configured_scopes {
        return ResolvedMcpOAuthScopes {
            scopes,
            source: McpOAuthScopesSource::Configured,
        };
    }

    if let Some(scopes) = discovered_scopes
        && !scopes.is_empty()
    {
        return ResolvedMcpOAuthScopes {
            scopes,
            source: McpOAuthScopesSource::Discovered,
        };
    }

    ResolvedMcpOAuthScopes {
        scopes: Vec::new(),
        source: McpOAuthScopesSource::Empty,
    }
}

/// Whether a login that failed with discovered scopes should be retried without them.
#[must_use]
pub fn should_retry_without_scopes(scopes: &ResolvedMcpOAuthScopes, error: &anyhow::Error) -> bool {
    scopes.source == McpOAuthScopesSource::Discovered
        && error.downcast_ref::<OAuthProviderError>().is_some()
}
