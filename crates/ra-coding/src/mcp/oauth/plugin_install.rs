// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Silent OAuth logins for the MCP servers of a newly installed plugin, ported from the source's
//! `PluginRequestProcessor::start_plugin_mcp_oauth_logins`.
//!
//! Differences from the source:
//! - The source wraps the server's HTTP client with its headers helper; here the helper exchange
//!   is passed alongside the client, as the rest of this crate's OAuth flow does.
//! - Enterprise-managed authorization is not ported (see `mcp::oauth`); such servers are skipped
//!   exactly as the source skips them.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use ra_config::McpServerAuth;
use ra_config::McpServerConfig;
use ra_executor::HttpClient;
use ra_protocol::server::PluginInstallNotifications;
use tracing::warn;

use super::McpOAuthClientRegistration;
use super::OAuthDiscoveryTimeout;
use super::StreamableHttpRedirectMode;
use super::login::OAuthCallbackSettings;
use super::login::OAuthHttpContext;
use super::login::OAuthLoginRequest;
use super::login::OAuthLoginStore;
use super::login::perform_oauth_login_with_browser_output;
use super::login_support::McpOAuthLoginSupport;
use super::login_support::oauth_login_support_with_helper;
use super::login_support::resolve_oauth_callback;
use super::login_support::resolve_oauth_scopes;
use super::login_support::should_retry_without_scopes;
use super::login_target::OAuthLoginInvalidation;
use crate::plugins::PluginRuntimeConfig;

/// Starts a background login for every enabled, locally run server of an installed plugin that
/// supports OAuth. Discovery runs before this returns; each login then runs on its own task,
/// invalidates the MCP runtimes on success and reports its outcome to connected clients.
#[expect(
    clippy::too_many_lines,
    reason = "Follows the source's login loop step by step."
)]
pub(crate) async fn start_plugin_mcp_oauth_logins(
    config: &PluginRuntimeConfig,
    plugin_id: &str,
    mut plugin_mcp_servers: HashMap<String, McpServerConfig>,
    redirect_mode: StreamableHttpRedirectMode,
    invalidation: OAuthLoginInvalidation,
    notifications: Option<PluginInstallNotifications>,
) {
    config.apply_plugin_mcp_server_requirements(plugin_id, &mut plugin_mcp_servers);
    let local_http_client: Arc<dyn HttpClient> = Arc::new(
        ra_executor::RouteAwareHttpClient::new(config.http_client_factory.clone())
            .with_tls_backend_fallback(),
    );
    for (name, server) in plugin_mcp_servers {
        // EMA uses the account's enterprise grant, never per-plugin OAuth fallback.
        if !server.enabled || matches!(server.auth, McpServerAuth::EmaAuth) {
            continue;
        }
        if !server.is_local_environment() {
            warn!(
                plugin = %plugin_id,
                server = %name,
                environment_id = %server.environment_id,
                "skipping plugin MCP OAuth for an unowned environment"
            );
            continue;
        }
        let helper_exchange = match crate::mcp::product::config_login_helper_params(
            &server,
            config.cwd.as_path(),
            &config.http_client_factory,
        )
        .map(|params| params.oauth_exchange())
        .transpose()
        {
            Ok(exchange) => exchange.flatten(),
            Err(err) => {
                warn!("failed to resolve MCP runtime for plugin install {name}: {err}");
                continue;
            }
        };
        let http_client = Arc::clone(&local_http_client);
        let login_support = oauth_login_support_with_helper(
            &server.transport,
            Arc::clone(&http_client),
            OAuthDiscoveryTimeout::LOCAL,
            redirect_mode,
            helper_exchange.clone(),
        )
        .await;
        let oauth_config = match login_support {
            McpOAuthLoginSupport::Supported(config) => config,
            McpOAuthLoginSupport::Unsupported => continue,
            McpOAuthLoginSupport::Unknown(err) => {
                warn!("MCP server may or may not require login for plugin install {name}: {err}");
                continue;
            }
        };

        let resolved_scopes = resolve_oauth_scopes(
            /*explicit_scopes*/ None,
            server.scopes.clone(),
            oauth_config.discovered_scopes.clone(),
        );

        let store = OAuthLoginStore {
            home: config.home.to_path_buf(),
            store_mode: config.mcp_oauth_credentials_store_mode,
            keyring_backend_kind: crate::plugins::runtime_config::auth_keyring_backend_kind(config),
        };
        let callback_port = server.oauth_callback_port(config.mcp_oauth_callback_port);
        let callback_url = match resolve_oauth_callback(
            &server,
            &oauth_config.url,
            config.mcp_oauth_callback_url.as_deref(),
        ) {
            Ok(callback_url) => callback_url,
            Err(error) => {
                warn!("failed to resolve MCP OAuth callback for plugin install {name}: {error}");
                continue;
            }
        };
        let notification_name = name.clone();
        let oauth_credential_name = server.oauth_credential_name(&name).into_owned();
        let global_callback_url = config.mcp_oauth_callback_url.clone();
        let invalidation = Arc::clone(&invalidation);
        let notifications = notifications.clone();

        tokio::spawn(async move {
            let attempt =
                |scopes: Vec<String>,
                 http_headers: Option<HashMap<String, String>>,
                 env_http_headers: Option<HashMap<String, String>>| {
                    let store = store.clone();
                    let oauth_credential_name = oauth_credential_name.clone();
                    let url = oauth_config.url.clone();
                    let http_client = Arc::clone(&http_client);
                    let helper_exchange = helper_exchange.clone();
                    let oauth = server.oauth.clone();
                    let oauth_resource = server.oauth_resource.clone();
                    let callback_url = callback_url.clone();
                    let global_callback_url = global_callback_url.clone();
                    async move {
                        perform_oauth_login_with_browser_output(
                            &store,
                            &oauth_credential_name,
                            &url,
                            OAuthHttpContext {
                                http_headers,
                                env_http_headers,
                                http_client,
                                redirect_mode,
                                helper_exchange,
                            },
                            OAuthLoginRequest {
                                scopes: &scopes,
                                oauth_config: oauth.as_ref(),
                                client_registration: McpOAuthClientRegistration::Auto,
                                oauth_resource: oauth_resource.as_deref(),
                            },
                            OAuthCallbackSettings {
                                callback_port,
                                callback_url: callback_url.as_deref(),
                                global_callback_url: global_callback_url.as_deref(),
                            },
                            /*emit_browser_url*/ false,
                        )
                        .await
                    }
                };
            let first_attempt = attempt(
                resolved_scopes.scopes.clone(),
                oauth_config.http_headers.clone(),
                oauth_config.env_http_headers.clone(),
            )
            .await;

            let final_result = match first_attempt {
                Err(err) if should_retry_without_scopes(&resolved_scopes, &err) => {
                    attempt(
                        Vec::new(),
                        oauth_config.http_headers.clone(),
                        oauth_config.env_http_headers.clone(),
                    )
                    .await
                }
                result => result,
            };

            let error = match final_result {
                Ok(()) => {
                    invalidation();
                    None
                }
                Err(err) => Some(err.to_string()),
            };
            if let Some(notifications) = notifications {
                notifications
                    .oauth_login_completed(notification_name, error)
                    .await;
            }
        });
    }
}

/// The source picks the agent-plugin redirect policy from the installed manifest.
pub(crate) fn plugin_redirect_mode(plugin_root: &Path) -> StreamableHttpRedirectMode {
    if crate::plugins::manifest::is_agent_plugin_manifest(plugin_root) {
        StreamableHttpRedirectMode::AgentPluginV1
    } else {
        StreamableHttpRedirectMode::Legacy
    }
}
