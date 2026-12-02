// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! The product side of `mcpServer/oauth/login`: the source's app-server login handler for an
//! ordinary (non-enterprise) MCP server.
//!
//! Each runtime registration carries a target captured from the same resolved server as its
//! connection, so a thread-scoped login uses that thread's effective configuration, as the
//! source reads the thread's current MCP configuration.
//!
//! Differences from the source:
//! - A login without a thread resolves its target from the freshly loaded non-project
//!   configuration through the plugin services, as the source reloads its global configuration.
//!   Executor-routed servers go through the environment manager these services share with their
//!   threads, as the source uses its process-wide manager.
//!   Hosts without plugin services use their installed MCP runtime.
//! - The source invalidates every thread's MCP runtime through its thread manager. Here the
//!   runtime's plugin services invalidate the runtimes they keep reconciled; a runtime without
//!   plugin services is left for the host to reconnect.
//! - Enterprise-managed authorization is not ported (see `mcp::oauth`); such servers have no
//!   registration and therefore no login target.

use std::path::PathBuf;
use std::sync::Arc;

use ra_config::AuthKeyringBackendKind;
use ra_config::McpServerAuth;
use ra_config::McpServerConfig;
use ra_config::McpServerDisabledReason;
use ra_config::McpServerTransportConfig;
use ra_config::OAuthCredentialsStoreMode;
use ra_executor::HttpClient;
use ra_mcp::client::http::McpHttpParams;
use ra_protocol::frame::JsonRpcErrorObject;
use ra_protocol::server::McpOAuthLoginStart;
use ra_protocol::server::protocol::McpServerOauthClientRegistration;
use ra_protocol::server::protocol::McpServerOauthLoginParams;
use tracing::warn;

use super::McpOAuthClientRegistration;
use super::OAuthDiscoveryTimeout;
use super::StreamableHttpRedirectMode;
use super::login::OAuthCallbackSettings;
use super::login::OAuthHttpContext;
use super::login::OAuthLoginRequest;
use super::login::OAuthLoginStore;
use super::login::start_oauth_login;
use super::login_support::discover_supported_scopes_with_helper;
use super::login_support::resolve_oauth_callback;
use super::login_support::resolve_oauth_scopes;

/// Invalidates the MCP runtimes that use stored credentials after a successful login.
pub(crate) type OAuthLoginInvalidation = Arc<dyn Fn() + Send + Sync>;

/// Login settings shared by every server of one configuration.
#[derive(Debug, Clone)]
pub(crate) struct OAuthLoginSettings {
    pub(crate) callback_port: Option<u16>,
    pub(crate) callback_url: Option<String>,
    /// Where a local headers helper runs.
    pub(crate) local_process_cwd: PathBuf,
}

impl OAuthLoginSettings {
    pub(crate) fn for_config(config: &crate::plugins::PluginRuntimeConfig) -> Self {
        Self {
            callback_port: config.mcp_oauth_callback_port,
            callback_url: config.mcp_oauth_callback_url.clone(),
            local_process_cwd: config.cwd.to_path_buf(),
        }
    }
}

/// One registered server's login inputs.
pub(crate) struct OAuthLoginTarget {
    store: OAuthLoginStore,
    name: String,
    config: McpServerConfig,
    http_client: std::result::Result<Arc<dyn HttpClient>, String>,
    redirect_mode: StreamableHttpRedirectMode,
    settings: OAuthLoginSettings,
    /// Builds the headers helper exchange of a local server that configures a helper.
    helper_params: Option<McpHttpParams>,
}

impl OAuthLoginTarget {
    #[expect(
        clippy::too_many_arguments,
        reason = "Captures the inputs the source's login handler reads."
    )]
    pub(crate) fn new(
        home: &std::path::Path,
        name: &str,
        config: McpServerConfig,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        http_client: std::result::Result<Arc<dyn HttpClient>, String>,
        redirect_mode: StreamableHttpRedirectMode,
        settings: OAuthLoginSettings,
        helper_params: Option<McpHttpParams>,
    ) -> Self {
        Self {
            store: OAuthLoginStore {
                home: home.to_path_buf(),
                store_mode,
                keyring_backend_kind,
            },
            name: name.to_owned(),
            config,
            http_client,
            redirect_mode,
            settings,
            helper_params,
        }
    }

    /// Starts the login; the completion invalidates the runtimes after storing credentials.
    #[expect(
        clippy::too_many_lines,
        reason = "Follows the source's login handler step by step."
    )]
    pub(crate) async fn start(
        &self,
        params: &McpServerOauthLoginParams,
        invalidation: Option<OAuthLoginInvalidation>,
    ) -> std::result::Result<McpOAuthLoginStart, JsonRpcErrorObject> {
        let name = &self.name;
        let server = &self.config;
        if matches!(server.auth, McpServerAuth::EmaAuth) {
            // The source logs these in through its account-scoped enterprise flow.
            return Err(JsonRpcErrorObject::invalid_request(format!(
                "MCP server '{name}' requires enterprise-managed authorization, which this host does not provide"
            )));
        }
        let McpServerTransportConfig::StreamableHttp {
            url,
            http_headers,
            env_http_headers,
            http_headers_helper,
            ..
        } = &server.transport
        else {
            return Err(JsonRpcErrorObject::invalid_request(
                "OAuth login is only supported for streamable HTTP servers.",
            ));
        };
        let http_client = self.http_client().map_err(|err| {
            JsonRpcErrorObject::internal_error(format!(
                "failed to resolve MCP server runtime: {err}"
            ))
        })?;
        let helper_exchange = match (&self.helper_params, http_headers_helper) {
            (_, None) => None,
            (Some(params), Some(_)) => params.oauth_exchange().map_err(|_| {
                JsonRpcErrorObject::internal_error(
                    "failed to resolve MCP server runtime: invalid HTTP headers helper configuration",
                )
            })?,
            (None, Some(_)) => {
                return Err(JsonRpcErrorObject::internal_error(
                    "failed to resolve MCP server runtime: HTTP headers helpers can only run in the local environment",
                ));
            }
        };

        let discovered_scopes = if params.scopes().is_none() && server.scopes.is_none() {
            discover_supported_scopes_with_helper(
                &server.transport,
                Arc::clone(&http_client),
                OAuthDiscoveryTimeout::Requested,
                self.redirect_mode,
                helper_exchange.clone(),
            )
            .await
        } else {
            None
        };
        let resolved_scopes = resolve_oauth_scopes(
            params.scopes().map(<[String]>::to_vec),
            server.scopes.clone(),
            discovered_scopes,
        );
        let oauth_credential_name = server.oauth_credential_name(name);
        let client_registration = match params.client_registration().unwrap_or_default() {
            McpServerOauthClientRegistration::Cimd => McpOAuthClientRegistration::Cimd,
            McpServerOauthClientRegistration::Dcr => McpOAuthClientRegistration::Dcr,
            _ => McpOAuthClientRegistration::Auto,
        };
        let global_callback_url = self.settings.callback_url.as_deref();
        let callback_url =
            resolve_oauth_callback(server, url, global_callback_url).map_err(|err| {
                JsonRpcErrorObject::internal_error(format!(
                    "failed to resolve MCP OAuth callback: {err}"
                ))
            })?;

        let handle = start_oauth_login(
            &self.store,
            oauth_credential_name.as_ref(),
            url,
            OAuthHttpContext {
                http_headers: http_headers.clone(),
                env_http_headers: env_http_headers.clone(),
                http_client,
                redirect_mode: self.redirect_mode,
                helper_exchange,
            },
            OAuthLoginRequest {
                scopes: &resolved_scopes.scopes,
                oauth_config: server.oauth.as_ref(),
                client_registration,
                oauth_resource: server.oauth_resource.as_deref(),
            },
            OAuthCallbackSettings {
                callback_port: server.oauth_callback_port(self.settings.callback_port),
                callback_url: callback_url.as_deref(),
                global_callback_url,
            },
            params.timeout_secs(),
        )
        .await
        .map_err(|err| {
            JsonRpcErrorObject::internal_error(format!(
                "failed to login to MCP server '{name}': {err}"
            ))
        })?;

        let (authorization_url, completion) = handle.into_parts();
        let name = name.clone();
        Ok(McpOAuthLoginStart::new(authorization_url, async move {
            let result = match completion.await {
                Ok(result) => result,
                Err(err) => Err(anyhow::anyhow!("OAuth login task was cancelled: {err}")),
            };
            match result {
                Ok(()) => {
                    if let Some(invalidate) = invalidation {
                        invalidate();
                    } else {
                        warn!(
                            server = %name,
                            "MCP OAuth login completed without a runtime to refresh"
                        );
                    }
                    Ok(())
                }
                Err(err) => Err(err.to_string()),
            }
        }))
    }

    /// The source resolves the HTTP route through its helper policy, which refuses servers
    /// disabled by managed requirements before a helper can run.
    fn http_client(&self) -> std::result::Result<Arc<dyn HttpClient>, String> {
        if matches!(
            self.config.disabled_reason,
            Some(McpServerDisabledReason::Requirements { .. })
        ) {
            return Err("the MCP server is disabled by managed requirements".to_owned());
        }
        self.http_client.clone()
    }
}
