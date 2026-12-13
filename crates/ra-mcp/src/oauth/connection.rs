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
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::client::http::McpHttpAuthFailure;
use crate::client::http::{McpHttpOAuthConnection, McpHttpOAuthExchange};
use crate::client::http::{McpHttpOAuthHooks, McpHttpParams};
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use futures::future::BoxFuture;
use http::HeaderMap;
use oauth2::TokenResponse;
use ra_config::AuthKeyringBackendKind;
use ra_config::OAuthCredentialsStoreMode;
use ra_config::{McpServerConfig, McpServerOAuthConfig, McpServerTransportConfig};
use ra_executor::HttpClient;
use ra_keyring_store::DefaultKeyringStore;
use ra_keyring_store::KeyringStore;
use rmcp::transport::auth::AuthError;
use rmcp::transport::auth::AuthorizationManager;
use tracing::warn;

use super::ResolvedOAuthCredentialStore;
use super::StoredOAuthCredentialSnapshot;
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
use super::resolved_store::try_resolve_oauth_tokens_from_store_policy;
use super::runtime::McpOAuthRefreshMode;
use super::runtime::OAuthRuntime;

/// Stored-credential policy and network route for one server's OAuth connections.
pub struct OAuthConnectionFactory {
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
    pinned_store: StdMutex<Option<ResolvedOAuthCredentialStore>>,
    runtime: StdMutex<Option<OAuthRuntime>>,
    uses_stored_credentials: AtomicBool,
    /// The normalized credentials the latest connection attempt read.
    attempted_credentials: StdMutex<Option<Attempt>>,
}

/// What one connection attempt read from the credential store.
#[derive(Clone)]
struct Attempt {
    /// Counts attempts, so a recovery found for one attempt is not applied to a later one.
    generation: u64,
    credentials: Option<Box<StoredOAuthTokens>>,
}

/// Changed credentials found for a server's failed attempt, not yet applied.
pub struct RecoveredCredentials {
    store: ResolvedOAuthCredentialStore,
    attempt: u64,
}

/// Credential storage and refresh settings shared by the host's OAuth connections.
#[derive(Clone)]
pub struct OAuthConnectionPolicy {
    home: PathBuf,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    refresh_mode: McpOAuthRefreshMode,
}

/// Failure to read a registration's OAuth credentials.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OAuthSnapshotError {
    /// A writer currently holds the credential store lock.
    Contended,
    /// The credential store could not be read.
    Unreadable,
}

impl OAuthConnectionPolicy {
    /// Uses the selected store and refresh policy for the host's connections.
    #[must_use]
    pub const fn new(
        home: PathBuf,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        refresh_mode: McpOAuthRefreshMode,
    ) -> Self {
        Self {
            home,
            store_mode,
            keyring_backend_kind,
            refresh_mode,
        }
    }

    /// Home directory containing the selected credential store.
    #[must_use]
    pub fn home(&self) -> &std::path::Path {
        &self.home
    }

    /// The configured credential store.
    #[must_use]
    pub const fn store_mode(&self) -> OAuthCredentialsStoreMode {
        self.store_mode
    }

    /// The selected keyring backend.
    #[must_use]
    pub const fn keyring_backend_kind(&self) -> AuthKeyringBackendKind {
        self.keyring_backend_kind
    }

    /// The refresh policy used by new connections.
    #[must_use]
    pub const fn refresh_mode(&self) -> McpOAuthRefreshMode {
        self.refresh_mode
    }

    /// Reads stored credentials for comparing a new registration to its live connection.
    pub fn startup_credentials(
        &self,
        credential_name: &str,
        url: &str,
    ) -> std::result::Result<Option<StoredOAuthTokens>, OAuthSnapshotError> {
        StoredOAuthCredentialSnapshot::try_read_for_runtime(
            &self.home,
            credential_name,
            url,
            self.store_mode,
            self.keyring_backend_kind,
        )
        .map(|snapshot| snapshot.map(|snapshot| snapshot.credentials().clone()))
        .map_err(|error| {
            if super::oauth_store_is_contended(&error) {
                OAuthSnapshotError::Contended
            } else {
                OAuthSnapshotError::Unreadable
            }
        })
    }

    /// Installs stored-credential OAuth on a configured HTTP transport.
    ///
    /// The transport endpoint must exactly match the URL used to look up credentials.
    /// The returned handle tracks the credentials associated with each connection attempt.
    pub fn attach(
        &self,
        params: McpHttpParams,
        config: &McpServerConfig,
        credential_name: &str,
        http_client: Arc<dyn HttpClient>,
        redirect_mode: StreamableHttpRedirectMode,
    ) -> ra_core::error::Result<(McpHttpParams, Arc<OAuthConnectionFactory>)> {
        let McpServerTransportConfig::StreamableHttp {
            url,
            http_headers,
            env_http_headers,
            ..
        } = &config.transport
        else {
            return Err(ra_core::error::Error::config(
                "MCP OAuth requires an HTTP transport",
            ));
        };
        if params.endpoint() != url {
            return Err(ra_core::error::Error::config(
                "MCP OAuth endpoint does not match the configured URL",
            ));
        }
        let has_configured_headers = http_headers
            .as_ref()
            .is_some_and(|headers| !headers.is_empty())
            || env_http_headers
                .as_ref()
                .is_some_and(|headers| !headers.is_empty());
        let default_headers = super::http_client::build_default_headers(
            http_headers.clone(),
            env_http_headers.clone(),
        )
        .map_err(|_| ra_core::error::Error::config("invalid MCP HTTP headers"))?;
        let factory = Arc::new(OAuthConnectionFactory::new(
            self,
            credential_name.to_owned(),
            url.clone(),
            default_headers,
            has_configured_headers,
            http_client,
            redirect_mode,
            config.oauth.clone(),
        ));
        let connect = Arc::clone(&factory);
        Ok((
            params.with_oauth(move |exchange| Arc::clone(&connect).connect(exchange)),
            factory,
        ))
    }
}

impl OAuthConnectionFactory {
    #[expect(
        clippy::too_many_arguments,
        reason = "Mirrors the source's per-server transport recipe fields."
    )]
    /// Captures the transport and credential inputs for an MCP OAuth connection.
    fn new(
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
            pinned_store: StdMutex::new(None),
            runtime: StdMutex::new(None),
            uses_stored_credentials: AtomicBool::new(false),
            attempted_credentials: StdMutex::new(None),
        }
    }

    /// The credentials managed by the latest connection, or `None` when it manages none.
    pub async fn managed_credentials(&self) -> Option<Option<StoredOAuthTokens>> {
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        Some(runtime.stored_credentials().await)
    }

    /// Whether the current connection attempt used credentials read from storage.
    pub fn uses_stored_credentials(&self) -> bool {
        self.uses_stored_credentials.load(Ordering::Acquire)
    }

    /// Port of the source's `oauth_credentials_changed` for a server that failed
    /// authentication: the store now holding credentials other than those its latest connection
    /// attempt read, for example after another process logged in. A store that cannot be read, or
    /// holds nothing, reports no change. This only reads the store and may block; the caller
    /// applies the result with [`Self::apply_recovered_credentials`].
    ///
    /// The store is chosen as the source's snapshot `reload` does: a connection that used the
    /// file under `Auto` store policy, or found no credentials, follows store policy again, so it
    /// can move to the keyring; any other connection rereads the store it pinned.
    pub fn detect_recovered_credentials(&self) -> Option<RecoveredCredentials> {
        self.detect_recovered_credentials_in(&DefaultKeyringStore)
    }

    fn detect_recovered_credentials_in<K: KeyringStore + Clone + 'static>(
        &self,
        keyring_store: &K,
    ) -> Option<RecoveredCredentials> {
        let attempt = self
            .attempted_credentials
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        let pinned = *self
            .pinned_store
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = match pinned {
            Some(store)
                if store != ResolvedOAuthCredentialStore::file()
                    || self.store_mode != OAuthCredentialsStoreMode::Auto =>
            {
                store
                    .try_load(&self.home, keyring_store, &self.server_name, &self.url)
                    .map(|tokens| tokens.map(|tokens| ResolvedOAuthTokens { tokens, store }))
            }
            _ => try_resolve_oauth_tokens_from_store_policy(
                &self.home,
                keyring_store,
                &self.server_name,
                &self.url,
                self.store_mode,
                self.keyring_backend_kind,
            ),
        };
        match current {
            Ok(Some(current)) => {
                let store = current.store;
                let current = StoredOAuthCredentialSnapshot::new(current.tokens, store);
                (attempt.credentials.as_deref() != Some(current.credentials())).then_some(
                    RecoveredCredentials {
                        store,
                        attempt: attempt.generation,
                    },
                )
            }
            Ok(None) => None,
            Err(error) if super::oauth_store_is_contended(&error) => None,
            Err(_) => {
                warn!(server = %self.server_name, "failed to read stored MCP OAuth credentials");
                None
            }
        }
    }

    /// Pins the store of recovered credentials when no later connection attempt has run since
    /// they were found, so the reconnect reads them, as the source's rebuilt registration pins
    /// the store its fresh snapshot came from. Returns whether it applied.
    pub fn apply_recovered_credentials(&self, recovered: &RecoveredCredentials) -> bool {
        let attempt = self
            .attempted_credentials
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if attempt.as_ref().map(|attempt| attempt.generation) != Some(recovered.attempt) {
            return false;
        }
        *self
            .pinned_store
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(recovered.store);
        true
    }

    /// Records what a connection attempt read, normalized as stored-credential snapshots are.
    fn record_attempt(&self, resolved: Option<&ResolvedOAuthTokens>) {
        let mut attempt = self
            .attempted_credentials
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let generation = attempt
            .as_ref()
            .map_or(0, |attempt| attempt.generation.wrapping_add(1));
        *attempt = Some(Attempt {
            generation,
            credentials: resolved.map(|resolved| {
                Box::new(
                    StoredOAuthCredentialSnapshot::new(resolved.tokens.clone(), resolved.store)
                        .credentials()
                        .clone(),
                )
            }),
        });
    }

    /// Prepares one connection's authorization, mapping failures to safe framework errors.
    async fn connect(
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
        self.record_attempt(resolved.as_ref());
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
        self.load_in(&DefaultKeyringStore)
    }

    fn load_in<K: KeyringStore + Clone + 'static>(
        &self,
        keyring_store: &K,
    ) -> Result<Option<ResolvedOAuthTokens>> {
        let mut pinned = self
            .pinned_store
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(store) = *pinned {
            // Rebuilds reread the source selected during first construction. Only initial
            // construction below evaluates configured store policy.
            return store
                .load(&self.home, keyring_store, &self.server_name, &self.url)
                .map(|tokens| tokens.map(|tokens| ResolvedOAuthTokens { tokens, store }));
        }
        match resolve_oauth_tokens_from_store_policy(
            &self.home,
            keyring_store,
            &self.server_name,
            &self.url,
            self.store_mode,
            self.keyring_backend_kind,
        ) {
            Ok(tokens) => {
                if let Some(resolved) = tokens.as_ref() {
                    // Retries and session recovery rebuild this transport. Pin the first concrete
                    // source so Auto is not reevaluated mid-client; the lock serializes pinning.
                    *pinned = Some(resolved.store);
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

impl std::fmt::Debug for OAuthConnectionFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthConnectionFactory")
            .field("server_name", &self.server_name)
            .field("store_mode", &self.store_mode)
            .field("refresh_mode", &self.refresh_mode)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "test-api")]
pub(super) mod test_api {
    #![allow(
        missing_docs,
        clippy::missing_errors_doc,
        reason = "Test-only access to stored-credential recovery."
    )]
    use std::path::Path;
    use std::sync::Arc;

    use ra_config::AuthKeyringBackendKind;
    use ra_config::OAuthCredentialsStoreMode;
    use ra_keyring_store::KeyringStore;

    use super::OAuthConnectionFactory;
    use super::OAuthConnectionPolicy;
    use super::StoredOAuthTokens;

    /// One server's stored-credential connection policy, driven with an injected keyring.
    pub struct ConnectionCredentials(OAuthConnectionFactory);

    /// Changed credentials found by a recovery check.
    pub struct Recovery(super::RecoveredCredentials);

    impl ConnectionCredentials {
        #[must_use]
        pub fn new(
            home: &Path,
            server_name: &str,
            url: &str,
            store_mode: OAuthCredentialsStoreMode,
            keyring_backend_kind: AuthKeyringBackendKind,
        ) -> Self {
            Self(OAuthConnectionFactory::new(
                &OAuthConnectionPolicy {
                    home: home.to_path_buf(),
                    store_mode,
                    keyring_backend_kind,
                    refresh_mode: super::McpOAuthRefreshMode::Legacy,
                },
                server_name.to_owned(),
                url.to_owned(),
                http::HeaderMap::new(),
                false,
                Arc::new(ra_executor::RouteAwareHttpClient::new(
                    ra_http::HttpClientFactory::new(ra_http::OutboundProxyPolicy::ReqwestDefault),
                )),
                super::StreamableHttpRedirectMode::Legacy,
                None,
            ))
        }

        /// Reads credentials as a connection attempt does, pinning and recording what it read.
        pub fn attempt<K: KeyringStore + Clone + 'static>(
            &self,
            keyring_store: &K,
        ) -> anyhow::Result<Option<StoredOAuthTokens>> {
            let resolved = self.0.load_in(keyring_store)?;
            self.0.record_attempt(resolved.as_ref());
            Ok(resolved.map(|resolved| resolved.tokens))
        }

        /// The per-step recovery check, without applying it.
        pub fn detect<K: KeyringStore + Clone + 'static>(
            &self,
            keyring_store: &K,
        ) -> Option<Recovery> {
            self.0
                .detect_recovered_credentials_in(keyring_store)
                .map(Recovery)
        }

        /// Applies a detection as recovery does under the registry lock.
        pub fn apply(&self, recovery: &Recovery) -> bool {
            self.0.apply_recovered_credentials(&recovery.0)
        }

        /// Detects and applies, as one recovery step.
        pub fn recover<K: KeyringStore + Clone + 'static>(&self, keyring_store: &K) -> bool {
            self.detect(keyring_store)
                .is_some_and(|recovery| self.apply(&recovery))
        }
    }
}
