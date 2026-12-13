//! Coding product OAuth RPC and plugin installation adapters.

mod login_target;
mod plugin_install;

pub(crate) use login_target::{OAuthLoginInvalidation, OAuthLoginSettings, OAuthLoginTarget};
pub(crate) use plugin_install::{plugin_redirect_mode, start_plugin_mcp_oauth_logins};

pub use ra_mcp::oauth::{
    McpAuthState, McpLoginRequirement, McpOAuthCallbackMode, McpOAuthClientRegistration,
    McpOAuthLoginConfig, McpOAuthLoginSupport, McpOAuthRefreshMode, McpOAuthScopesSource,
    OAuthDiscoveryTimeout, OAuthProviderError, OauthLoginHandle, ResolvedMcpOAuthScopes,
    StoredOAuthCredentialSnapshot, StoredOAuthTokens, StreamableHttpOAuthDiscovery,
    StreamableHttpRedirectMode, WrappedOAuthTokenResponse, delete_oauth_tokens,
    determine_streamable_http_auth_status, determine_streamable_http_auth_status_from_credentials,
    discover_authorization_metadata, discover_streamable_http_oauth, discover_supported_scopes,
    oauth_login_support, perform_oauth_login, perform_oauth_login_return_url,
    perform_oauth_login_silent, perform_oauth_login_with_callback_input,
    resolve_mcp_oauth_callback_url, resolve_oauth_callback, resolve_oauth_scopes,
    save_oauth_tokens, should_retry_without_scopes, stored_oauth_credential_snapshot,
    stored_oauth_credentials,
};

/// Test adapters for the storage and login transport contracts.
#[cfg(feature = "test-api")]
#[doc(hidden)]
pub mod test_api {
    pub use ra_mcp::oauth::test_api::*;

    /// Computes the inventory's wire authentication status for a resolved server.
    pub async fn listed_auth_status(
        home: &std::path::Path,
        name: &str,
        server: &ra_mcp::ResolvedMcpServer,
        store_mode: ra_config::OAuthCredentialsStoreMode,
        keyring_backend_kind: ra_config::AuthKeyringBackendKind,
        local_http_client: &std::sync::Arc<dyn ra_executor::HttpClient>,
        remote_mcp: Option<&ra_executor::EnvironmentManager>,
    ) -> ra_protocol::server::protocol::McpAuthStatus {
        ra_mcp_runtime::auth_test_api::listed_auth_status(
            home,
            name,
            server,
            store_mode,
            keyring_backend_kind,
            local_http_client,
            remote_mcp,
        )
        .await
    }
}
