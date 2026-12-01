// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Prepares stored OAuth credentials for each Streamable HTTP connection.
//!
//! This is the OAuth branch of the source's transport recipe: each connection rereads the store
//! pinned by the first connection that found credentials, resolves and validates the issuer's
//! metadata, installs the tokens in an RMCP authorization manager, and selects the refresh owner.
//! A server without OAuth metadata falls back to the stored access token as a static bearer.
//! Without stored credentials the connection proceeds unauthenticated, so the server's challenge
//! reports that a login is required.
//!
//! The source keeps the selected refresh owner on its client and runs it around each MCP
//! operation. The native client owns operations here, so the owner runs as transport hooks
//! around each HTTP request and the latest owner is kept for connection reuse decisions.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use futures::future::BoxFuture;
use http::HeaderMap;
use oauth2::TokenResponse;
use ra_config::AuthKeyringBackendKind;
use ra_config::McpServerOAuthConfig;
use ra_config::OAuthCredentialsStoreMode;
use ra_executor::HttpClient;
use ra_keyring_store::DefaultKeyringStore;
use ra_mcp::client::http::McpHttpAuthFailure;
use ra_mcp::client::http::McpHttpOAuthHooks;
use ra_mcp::client::http::{McpHttpOAuthConnection, McpHttpOAuthExchange};
use rmcp::transport::auth::AuthError;
use rmcp::transport::auth::AuthorizationManager;
use tracing::warn;

use super::ResolvedOAuthCredentialStore;
use super::StoredOAuthTokens;
use super::client_credentials::OAuthClientCredentials;
use super::credential_store::OAuthCredentialStore;
use super::discovery::resolve_metadata;
use super::http_client::OAuthHttpClientAdapter;
use super::http_client::StreamableHttpRedirectMode;
use super::issuer_binding::validate_refresh_token_issuer;
use super::persistor::install_tokens_in_manager;
use super::persistor::{OAuthPersistor, REFRESH_REQUEST_TIMEOUT};
use super::resolved_store::ResolvedOAuthTokens;
use super::resolved_store::resolve_oauth_tokens_from_store_policy;
use super::runtime::McpOAuthRefreshMode;
use super::runtime::OAuthRuntime;

/// Stored-credential policy and network route for one product server's OAuth connections.
pub(crate) struct OAuthConnectionFactory {
    home: PathBuf,
    /// The credential name, which isolates servers of different environments.
    server_name: String,
    url: String,
    default_headers: HeaderMap,
    has_configured_headers: bool,
    http_client: Arc<dyn HttpClient>,
    redirect_mode: StreamableHttpRedirectMode,
    refresh_mode: McpOAuthRefreshMode,
    oauth_config: Option<McpServerOAuthConfig>,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    pinned_store: OnceLock<ResolvedOAuthCredentialStore>,
    runtime: StdMutex<Option<OAuthRuntime>>,
    uses_stored_credentials: AtomicBool,
}

/// Inputs shared by every OAuth-capable server of one product registry.
#[derive(Clone)]
pub(crate) struct OAuthConnectionPolicy {
    pub(crate) home: PathBuf,
    pub(crate) store_mode: OAuthCredentialsStoreMode,
    pub(crate) keyring_backend_kind: AuthKeyringBackendKind,
    pub(crate) refresh_mode: McpOAuthRefreshMode,
}

impl OAuthConnectionFactory {
    #[expect(
        clippy::too_many_arguments,
        reason = "Mirrors the source's per-server transport recipe fields."
    )]
    pub(crate) fn new(
        policy: &OAuthConnectionPolicy,
        server_name: String,
        url: String,
        default_headers: HeaderMap,
        has_configured_headers: bool,
        http_client: Arc<dyn HttpClient>,
        redirect_mode: StreamableHttpRedirectMode,
        oauth_config: Option<McpServerOAuthConfig>,
    ) -> Self {
        Self {
            home: policy.home.clone(),
            server_name,
            url,
            default_headers,
            has_configured_headers,
            http_client,
            redirect_mode,
            refresh_mode: policy.refresh_mode,
            oauth_config,
            store_mode: policy.store_mode,
            keyring_backend_kind: policy.keyring_backend_kind,
            pinned_store: OnceLock::new(),
            runtime: StdMutex::new(None),
            uses_stored_credentials: AtomicBool::new(false),
        }
    }

    /// The credentials managed by the latest connection, or `None` when it manages none.
    pub(crate) async fn managed_credentials(&self) -> Option<Option<StoredOAuthTokens>> {
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        Some(runtime.stored_credentials().await)
    }

    pub(crate) fn uses_stored_credentials(&self) -> bool {
        self.uses_stored_credentials.load(Ordering::Acquire)
    }

    /// Prepares one connection's authorization, mapping failures to safe framework errors.
    pub(crate) async fn connect(
        self: Arc<Self>,
        helper_exchange: Option<McpHttpOAuthExchange>,
    ) -> ra_core::error::Result<Option<McpHttpOAuthConnection>> {
        *self.runtime.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.uses_stored_credentials.store(false, Ordering::Release);
        self.prepare(helper_exchange).await.map_err(|error| {
            let failure = auth_failure(&error);
            // Discovery and provider errors can contain credential-bearing URLs.
            warn!(server = %self.server_name, ?failure, "failed to prepare MCP OAuth credentials");
            ra_core::error::Error::tool(
                ra_core::error::ToolErrorKind::ExecutionFailed,
                "mcp",
                "MCP OAuth credentials could not be prepared",
            )
            .with_source(failure)
        })
    }

    async fn prepare(
        self: &Arc<Self>,
        helper_exchange: Option<McpHttpOAuthExchange>,
    ) -> Result<Option<McpHttpOAuthConnection>> {
        OAuthClientCredentials::resolve(self.oauth_config.as_ref())?;
        let factory = Arc::clone(self);
        let resolved = tokio::task::spawn_blocking(move || factory.load())
            .await
            .map_err(|error| anyhow!("OAuth credential loading task failed: {error}"))??;
        let Some(ResolvedOAuthTokens {
            tokens: initial_tokens,
            store,
        }) = resolved
        else {
            return Ok(None);
        };
        self.uses_stored_credentials.store(true, Ordering::Release);
        match self
            .authorize(initial_tokens.clone(), store, helper_exchange)
            .await
        {
            Ok(connection) => Ok(Some(connection)),
            Err(error)
                if error
                    .downcast_ref::<AuthError>()
                    .is_some_and(|error| matches!(error, AuthError::NoAuthorizationSupport)) =>
            {
                warn!(
                    server = %self.server_name,
                    "OAuth metadata discovery is unavailable for this MCP server; falling back to stored bearer token authentication"
                );
                Ok(Some(McpHttpOAuthConnection::with_access_token(
                    initial_tokens
                        .token_response
                        .0
                        .access_token()
                        .secret()
                        .clone(),
                )))
            }
            Err(error) => Err(error),
        }
    }

    fn load(&self) -> Result<Option<ResolvedOAuthTokens>> {
        if let Some(store) = self.pinned_store.get().copied() {
            // Rebuilds reread the source selected during first construction. Only initial
            // construction below evaluates configured store policy.
            return store
                .load(
                    &self.home,
                    &DefaultKeyringStore,
                    &self.server_name,
                    &self.url,
                )
                .map(|tokens| tokens.map(|tokens| ResolvedOAuthTokens { tokens, store }));
        }
        match resolve_oauth_tokens_from_store_policy(
            &self.home,
            &DefaultKeyringStore,
            &self.server_name,
            &self.url,
            self.store_mode,
            self.keyring_backend_kind,
        ) {
            Ok(tokens) => {
                if let Some(resolved) = tokens.as_ref() {
                    // Retries and session recovery rebuild this transport. Pin the first concrete
                    // source so Auto is not reevaluated mid-client.
                    self.pinned_store.set(resolved.store).map_err(|_| {
                        anyhow!("OAuth credential store pinned concurrently for an MCP server")
                    })?;
                }
                Ok(tokens)
            }
            Err(error) => {
                warn!(
                    server = %self.server_name,
                    "failed to read tokens for an MCP server: {error}"
                );
                Ok(None)
            }
        }
    }

    async fn authorize(
        self: &Arc<Self>,
        initial_tokens: StoredOAuthTokens,
        credential_store: ResolvedOAuthCredentialStore,
        helper_exchange: Option<McpHttpOAuthExchange>,
    ) -> Result<McpHttpOAuthConnection> {
        let oauth_config = self.oauth_config.as_ref();
        OAuthClientCredentials::resolve(oauth_config)?
            .validate_stored_client_id(&initial_tokens.client_id)?;
        let oauth_http_client = Arc::new(
            OAuthHttpClientAdapter::new_with_max_timeout_and_redirect_mode(
                Arc::clone(&self.http_client),
                self.default_headers.clone(),
                &self.url,
                REFRESH_REQUEST_TIMEOUT,
                self.has_configured_headers,
                self.redirect_mode,
            )?
            .with_helper_exchange(helper_exchange),
        );
        let mut manager =
            AuthorizationManager::new_with_oauth_http_client(self.url.clone(), oauth_http_client)
                .await?;
        manager.set_allow_missing_issuer(true);
        let metadata = resolve_metadata(&manager)
            .await
            .context("failed to resolve OAuth metadata before using stored credentials")?
            .metadata;
        let use_stored_access_token_only =
            match validate_refresh_token_issuer(&metadata, &initial_tokens) {
                Ok(()) => false,
                Err(_error) if initial_tokens.access_token_is_usable_without_refresh() => true,
                Err(error) => return Err(error),
            };
        manager.set_metadata(metadata);
        let mut runtime_tokens = initial_tokens.clone();
        if use_stored_access_token_only {
            runtime_tokens.token_response.0.set_refresh_token(None);
            runtime_tokens.issuer = None;
        }
        install_tokens_in_manager(&mut manager, &runtime_tokens, oauth_config).await?;
        if use_stored_access_token_only {
            warn!(
                server = %self.server_name,
                "stored OAuth refresh credentials could not be bound to their issuer; using the stored access token without refresh"
            );
            return Ok(McpHttpOAuthConnection::new(manager));
        }
        let coordinated_store = match self.refresh_mode {
            McpOAuthRefreshMode::Coordinated => {
                let store = OAuthCredentialStore::new(
                    self.home.clone(),
                    initial_tokens.clone(),
                    credential_store,
                    DefaultKeyringStore,
                    self.oauth_config.clone(),
                );
                manager.set_credential_store(store.clone());
                Some(store)
            }
            McpOAuthRefreshMode::Legacy => None,
        };
        let factory = Arc::clone(self);
        Ok(
            McpHttpOAuthConnection::new(manager).with_hooks(move |auth_manager| {
                let runtime = match coordinated_store {
                    Some(store) => OAuthRuntime::Coordinated {
                        auth_manager,
                        store,
                    },
                    None => OAuthRuntime::Legacy(OAuthPersistor::new(
                        factory.home.clone(),
                        factory.server_name.clone(),
                        factory.url.clone(),
                        auth_manager,
                        credential_store,
                        Some(initial_tokens),
                        factory.oauth_config.clone(),
                    )),
                };
                *factory
                    .runtime
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(runtime.clone());
                Arc::new(RuntimeHooks(runtime))
            }),
        )
    }
}

struct RuntimeHooks(OAuthRuntime);

impl McpHttpOAuthHooks for RuntimeHooks {
    fn prepare(&self) -> BoxFuture<'_, std::result::Result<(), AuthError>> {
        Box::pin(async move {
            self.0
                .refresh_if_needed()
                .await
                .map_err(transport_auth_error)
        })
    }

    fn refresh_rejected<'a>(
        &'a self,
        rejected: &'a str,
    ) -> Option<BoxFuture<'a, std::result::Result<Option<String>, AuthError>>> {
        let OAuthRuntime::Legacy(persistor) = &self.0 else {
            return None;
        };
        Some(Box::pin(async move {
            persistor
                .refresh_rejected(rejected)
                .await
                .map_err(transport_auth_error)
        }))
    }

    fn persist(&self) -> BoxFuture<'_, std::result::Result<(), AuthError>> {
        Box::pin(async move {
            self.0.persist_if_needed().await.map_err(|_| {
                AuthError::CredentialStoreError("MCP OAuth credential write failed".to_owned())
            })
        })
    }
}

#[expect(clippy::needless_pass_by_value, reason = "Used as a map_err adapter.")]
fn transport_auth_error(error: anyhow::Error) -> AuthError {
    // Keep only the category: refresh failures can carry provider responses.
    match auth_failure(&error) {
        McpHttpAuthFailure::AuthenticationRequired => AuthError::AuthorizationRequired,
        _ => AuthError::TokenRefreshFailed("MCP OAuth refresh failed".to_owned()),
    }
}

/// Classifies a credential preparation failure as the source's startup classifier does.
pub(crate) fn auth_failure(error: &anyhow::Error) -> McpHttpAuthFailure {
    if error.chain().any(|source| {
        source.downcast_ref::<AuthError>().is_some_and(|error| {
            matches!(
                error,
                AuthError::AuthorizationRequired | AuthError::TokenExpired
            )
        })
    }) {
        McpHttpAuthFailure::AuthenticationRequired
    } else {
        McpHttpAuthFailure::AuthorizationFailed
    }
}

/// Shared handle used by product registrations and reuse decisions.
pub(crate) type SharedOAuthConnectionFactory = Arc<OAuthConnectionFactory>;

impl std::fmt::Debug for OAuthConnectionFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthConnectionFactory")
            .field("server_name", &self.server_name)
            .field("store_mode", &self.store_mode)
            .field("refresh_mode", &self.refresh_mode)
            .finish_non_exhaustive()
    }
}
