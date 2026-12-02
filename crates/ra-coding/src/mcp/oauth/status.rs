// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Authentication status reported by `mcpServerStatus/list`.
//!
//! The source computes this for every listed server from its effective configuration. Here each
//! product registration carries a probe built from the same resolved server, so the listing can
//! attach the status to the server's inventory.
//!
//! The source's `ChatGPT` runtime-auth branch has no counterpart because account sign-in is out of
//! scope. Its EMA branch is kept: without an account owner the source always reports that a
//! login is required once a registration exists, and this product never has one.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use ra_config::AuthKeyringBackendKind;
use ra_config::McpServerAuth;
use ra_config::McpServerConfig;
use ra_config::McpServerTransportConfig;
use ra_config::OAuthCredentialsStoreMode;
use ra_executor::HttpClient;
use ra_protocol::server::protocol::McpAuthStatus;
use ra_protocol::server::protocol::McpServerStartupFailureReason;
use tracing::warn;

use super::McpAuthState;
use super::McpLoginRequirement;
use super::OAuthDiscoveryTimeout;
use super::StreamableHttpRedirectMode;
use super::auth_status::auth_status_from_credentials_async;
use super::determine_streamable_http_auth_status;

/// Computes one product server's authentication status on demand.
pub(crate) struct AuthStatusProbe {
    home: PathBuf,
    name: String,
    config: McpServerConfig,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    http_client: std::result::Result<Arc<dyn HttpClient>, String>,
    redirect_mode: StreamableHttpRedirectMode,
}

impl AuthStatusProbe {
    /// Captures the inputs the source reads when it lists this server.
    ///
    /// Discovery for a remote server goes through its executor; a missing executor environment
    /// makes the status unknown, as the source's runtime-context resolution failure does.
    pub(crate) fn new(
        home: &Path,
        name: &str,
        server: &ra_mcp::ResolvedMcpServer,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        local_http_client: &Arc<dyn HttpClient>,
        remote_mcp: Option<&ra_executor::EnvironmentManager>,
    ) -> Self {
        let config = server.config().clone();
        let http_client = if config.is_local_environment() {
            Ok(Arc::clone(local_http_client))
        } else {
            remote_mcp
                .and_then(|manager| manager.get_environment(&config.environment_id))
                .filter(|environment| environment.is_remote())
                .map(|environment| environment.get_http_client())
                .ok_or_else(|| {
                    format!(
                        "MCP server `{name}` belongs to execution environment `{}`, which is not available",
                        config.environment_id
                    )
                })
        };
        let redirect_mode = if server.source().is_agent_plugin() {
            StreamableHttpRedirectMode::AgentPluginV1
        } else {
            StreamableHttpRedirectMode::Legacy
        };
        Self {
            home: home.to_path_buf(),
            name: name.to_owned(),
            config,
            store_mode,
            keyring_backend_kind,
            http_client,
            redirect_mode,
        }
    }

    /// The HTTP route of discovery, or why the server has none.
    pub(crate) fn http_client(&self) -> std::result::Result<Arc<dyn HttpClient>, String> {
        self.http_client.clone()
    }

    /// Where the server's credentials are stored.
    pub(crate) const fn store_mode(&self) -> OAuthCredentialsStoreMode {
        self.store_mode
    }

    /// The keyring backend of the server's credentials.
    pub(crate) const fn keyring_backend_kind(&self) -> AuthKeyringBackendKind {
        self.keyring_backend_kind
    }

    /// The redirect policy of the server's OAuth requests.
    pub(crate) const fn redirect_mode(&self) -> StreamableHttpRedirectMode {
        self.redirect_mode
    }

    /// An invalidated HTTP probe cannot establish the current authentication state.
    pub(crate) fn invalidated_status(&self, enabled: bool) -> McpAuthStatus {
        if enabled
            && matches!(
                self.config.transport,
                McpServerTransportConfig::StreamableHttp { .. }
            )
        {
            McpAuthStatus::Unknown
        } else {
            McpAuthStatus::Unsupported
        }
    }

    /// Returns the wire status, reporting an undeterminable status as `unknown`.
    pub(crate) async fn status(&self, enabled: bool) -> McpAuthStatus {
        if !enabled {
            return McpAuthStatus::Unsupported;
        }
        if let Ok(state) = compute_auth_status(
            &self.home,
            &self.name,
            &self.config,
            self.store_mode,
            self.keyring_backend_kind,
            self.http_client.clone(),
            self.redirect_mode,
        )
        .await
        {
            auth_status(state)
        } else {
            // Discovery errors can contain credential-bearing URLs and remote diagnostics.
            warn!(server = %self.name, "failed to determine MCP authentication status");
            McpAuthStatus::Unknown
        }
    }
}

impl AuthStatusProbe {
    /// The stored-credential state the source reads after an authentication failure. It never
    /// runs discovery or a headers helper.
    pub(crate) async fn stored_auth_state(&self) -> Option<McpAuthState> {
        if matches!(self.config.auth, McpServerAuth::EmaAuth) {
            return None;
        }
        let McpServerTransportConfig::StreamableHttp {
            url,
            bearer_token_env_var,
            http_headers,
            env_http_headers,
            ..
        } = &self.config.transport
        else {
            return None;
        };
        let home = self.home.clone();
        let credential_name = self.config.oauth_credential_name(&self.name).into_owned();
        let url = url.clone();
        let bearer_token_env_var = bearer_token_env_var.clone();
        let http_headers = http_headers.clone();
        let env_http_headers = env_http_headers.clone();
        let store_mode = self.store_mode;
        let keyring_backend_kind = self.keyring_backend_kind;
        let state = tokio::task::spawn_blocking(move || {
            super::determine_streamable_http_auth_status_from_credentials(
                &home,
                &credential_name,
                &url,
                bearer_token_env_var.as_deref(),
                http_headers,
                env_http_headers,
                store_mode,
                keyring_backend_kind,
            )
        })
        .await;
        if let Ok(Ok(state)) = state {
            state
        } else {
            warn!(server = %self.name, "failed to read stored auth status for an MCP server");
            None
        }
    }
}

/// Port of the source's `mcp_startup_failure_reason`: only an authentication failure with
/// existing or rejected OAuth credentials requires reauthentication.
pub(crate) fn startup_failure_reason(
    auth_state: Option<McpAuthState>,
    authentication_required: bool,
) -> Option<McpServerStartupFailureReason> {
    if !authentication_required {
        return None;
    }
    match auth_state {
        Some(
            McpAuthState::LoggedOut(McpLoginRequirement::Reauthentication) | McpAuthState::OAuth,
        ) => Some(McpServerStartupFailureReason::ReauthenticationRequired),
        Some(
            McpAuthState::Unsupported
            | McpAuthState::Unknown
            | McpAuthState::LoggedOut(McpLoginRequirement::Login)
            | McpAuthState::BearerToken,
        )
        | None => None,
    }
}

/// Maps the internal state to the reported wire status.
pub(crate) fn auth_status(state: McpAuthState) -> McpAuthStatus {
    match state {
        McpAuthState::Unsupported => McpAuthStatus::Unsupported,
        McpAuthState::Unknown => McpAuthStatus::Unknown,
        McpAuthState::LoggedOut(_) => McpAuthStatus::NotLoggedIn,
        McpAuthState::BearerToken => McpAuthStatus::BearerToken,
        McpAuthState::OAuth => McpAuthStatus::OAuth,
    }
}

/// A server without a connection route can still have a configuration-only status.
pub(crate) fn unavailable_auth_status(config: &McpServerConfig) -> McpAuthStatus {
    if matches!(config.auth, McpServerAuth::EmaAuth) {
        if config.ema_registration().is_none() {
            McpAuthStatus::Unsupported
        } else if config.validate_ema_auth_transport().is_ok() {
            McpAuthStatus::NotLoggedIn
        } else {
            McpAuthStatus::Unknown
        }
    } else if matches!(config.transport, McpServerTransportConfig::Stdio { .. }) {
        McpAuthStatus::Unsupported
    } else {
        McpAuthStatus::Unknown
    }
}

async fn compute_auth_status(
    home: &Path,
    server_name: &str,
    config: &McpServerConfig,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    http_client: std::result::Result<Arc<dyn HttpClient>, String>,
    redirect_mode: StreamableHttpRedirectMode,
) -> Result<McpAuthState> {
    if matches!(config.auth, McpServerAuth::EmaAuth) {
        if config.ema_registration().is_none() {
            return Ok(McpAuthState::Unsupported);
        }
        config
            .validate_ema_auth_transport()
            .map_err(anyhow::Error::msg)?;
        // The source scopes EMA credentials to an account; with none, login is required.
        return Ok(McpAuthState::LoggedOut(McpLoginRequirement::Login));
    }

    match &config.transport {
        McpServerTransportConfig::Stdio { .. } => Ok(McpAuthState::Unsupported),
        McpServerTransportConfig::StreamableHttp {
            url,
            bearer_token_env_var,
            http_headers,
            env_http_headers,
            http_headers_helper,
        } => {
            let oauth_credential_name = config.oauth_credential_name(server_name);
            if http_headers_helper.is_some() {
                // Status inspection must not execute an arbitrary local helper. Existing
                // credentials remain reportable; otherwise discovery waits for startup/login.
                return auth_status_from_credentials_async(
                    home,
                    oauth_credential_name.as_ref(),
                    url,
                    bearer_token_env_var.as_deref(),
                    http_headers.clone(),
                    env_http_headers.clone(),
                    store_mode,
                    keyring_backend_kind,
                )
                .await;
            }
            let http_client = http_client.map_err(anyhow::Error::msg)?;
            let discovery_timeout = if config.is_local_environment() {
                OAuthDiscoveryTimeout::LOCAL
            } else {
                OAuthDiscoveryTimeout::Requested
            };
            Box::pin(determine_streamable_http_auth_status(
                home,
                oauth_credential_name.as_ref(),
                url,
                bearer_token_env_var.as_deref(),
                http_headers.clone(),
                env_http_headers.clone(),
                store_mode,
                keyring_backend_kind,
                http_client,
                discovery_timeout,
                redirect_mode,
            ))
            .await
        }
    }
}

/// Status computation exposed to the separate test workspace.
#[cfg(feature = "test-api")]
pub(super) mod test_api {
    #![allow(missing_docs, reason = "Test-only access to the listing status probe.")]
    use std::sync::Arc;

    use ra_config::AuthKeyringBackendKind;
    use ra_config::OAuthCredentialsStoreMode;
    use ra_executor::HttpClient;
    use ra_protocol::server::protocol::McpAuthStatus;

    /// Computes the status `mcpServerStatus/list` reports for one resolved server.
    pub async fn listed_auth_status(
        home: &std::path::Path,
        name: &str,
        server: &ra_mcp::ResolvedMcpServer,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        local_http_client: &Arc<dyn HttpClient>,
        remote_mcp: Option<&ra_executor::EnvironmentManager>,
    ) -> McpAuthStatus {
        super::AuthStatusProbe::new(
            home,
            name,
            server,
            store_mode,
            keyring_backend_kind,
            local_http_client,
            remote_mcp,
        )
        .status(server.config().enabled)
        .await
    }
}
