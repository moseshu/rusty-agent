// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Keeps one OAuth refresh and persistence owner for the lifetime of a connection.
//!
//! Both modes use cached expiry to prepare credentials before a request is sent.
//! Coordinated preparation owns a task so caller cancellation cannot interrupt persistence.
//! It locks the manager before the credential store, matching RMCP's lock order.
//! RMCP commits through the pinned store while Legacy retains the source's persistor.
//!
//! The source selects the mode in `oauth_refresh_mode.rs`; the enum lives here with its runtime.

use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use rmcp::transport::auth::AuthorizationManager;
use tokio::sync::Mutex;
use tracing::warn;

use super::StoredOAuthTokens;
use super::credential_store::OAuthCredentialStore;
use super::persistor::OAuthPersistor;
use super::token_needs_refresh;

/// MCP OAuth policy pinned for the lifetime of a connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum McpOAuthRefreshMode {
    /// Keep the existing refresh and persistence path.
    #[default]
    Legacy,
    /// Let RMCP coordinate refresh through the product's credential store.
    Coordinated,
}

#[derive(Clone)]
pub(crate) enum OAuthRuntime {
    Legacy(OAuthPersistor),
    Coordinated {
        auth_manager: Arc<Mutex<AuthorizationManager>>,
        store: OAuthCredentialStore,
    },
}

impl OAuthRuntime {
    /// Manager access follows RMCP's manager-before-credential lock order.
    pub(crate) async fn refresh_if_needed(&self) -> Result<()> {
        match self {
            Self::Legacy(persistor) => persistor.refresh_if_needed().await,
            Self::Coordinated {
                auth_manager,
                store,
            } => {
                let expires_at = store
                    .stored_credentials()
                    .await
                    .and_then(|tokens| tokens.expires_at);
                if !token_needs_refresh(expires_at) {
                    return Ok(());
                }
                let auth_manager = Arc::clone(auth_manager);
                let store = store.clone();
                tokio::spawn(async move {
                    let mut manager = auth_manager.lock().await;
                    let result = store.refresh_if_needed(&mut manager).await;
                    if result.is_err() {
                        // Keep the summary in the owned task without logging credential/provider data.
                        warn!("MCP OAuth preparation failed");
                    }
                    result
                })
                .await
                .context("OAuth refresh task failed")?
            }
        }
    }

    /// Writes back tokens the manager refreshed during a request. RMCP commits Coordinated
    /// refreshes through the pinned store itself.
    pub(crate) async fn persist_if_needed(&self) -> Result<()> {
        match self {
            Self::Legacy(persistor) => persistor.persist_if_needed().await,
            Self::Coordinated { .. } => Ok(()),
        }
    }

    /// The credentials this connection currently manages.
    pub(crate) async fn stored_credentials(&self) -> Option<StoredOAuthTokens> {
        match self {
            Self::Legacy(persistor) => persistor.stored_credentials().await,
            Self::Coordinated { store, .. } => store.stored_credentials().await,
        }
    }
}

/// Refresh owners exposed to the separate test workspace.
#[cfg(feature = "test-api")]
pub(super) mod test_api {
    #![allow(missing_docs, reason = "Test-only access to the OAuth refresh owners.")]
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::Result;
    use ra_keyring_store::DefaultKeyringStore;
    use ra_keyring_store::KeyringStore;
    use rmcp::transport::auth::AuthorizationManager;
    use tokio::sync::Mutex;

    use super::super::ResolvedOAuthCredentialStore;
    use super::super::StoredOAuthTokens;
    use super::super::credential_store::OAuthCredentialStore;
    use super::super::persistor::OAuthPersistor;
    use super::McpOAuthRefreshMode;
    use super::OAuthRuntime;

    /// One connection's refresh owner over the File store.
    #[derive(Clone)]
    pub struct RefreshRuntime {
        runtime: OAuthRuntime,
        manager: Arc<Mutex<AuthorizationManager>>,
    }

    impl RefreshRuntime {
        /// Builds the owner the product selects for `mode`, installing `tokens` as the source's
        /// connection setup does.
        pub fn new(
            home: &Path,
            tokens: &StoredOAuthTokens,
            mut manager: AuthorizationManager,
            mode: McpOAuthRefreshMode,
        ) -> Self {
            let store = ResolvedOAuthCredentialStore::file();
            match mode {
                McpOAuthRefreshMode::Legacy => {
                    let manager = Arc::new(Mutex::new(manager));
                    Self {
                        runtime: OAuthRuntime::Legacy(OAuthPersistor::new(
                            home.to_path_buf(),
                            tokens.server_name.clone(),
                            tokens.url.clone(),
                            Arc::clone(&manager),
                            store,
                            Some(tokens.clone()),
                            None,
                        )),
                        manager,
                    }
                }
                McpOAuthRefreshMode::Coordinated => {
                    let credential_store = OAuthCredentialStore::new(
                        home.to_path_buf(),
                        tokens.clone(),
                        store,
                        DefaultKeyringStore,
                        None,
                    );
                    manager.set_credential_store(credential_store.clone());
                    let manager = Arc::new(Mutex::new(manager));
                    Self {
                        runtime: OAuthRuntime::Coordinated {
                            auth_manager: Arc::clone(&manager),
                            store: credential_store,
                        },
                        manager,
                    }
                }
            }
        }

        #[must_use]
        pub fn manager(&self) -> Arc<Mutex<AuthorizationManager>> {
            Arc::clone(&self.manager)
        }

        pub async fn refresh_if_needed(&self) -> Result<()> {
            self.runtime.refresh_if_needed().await
        }

        /// Runs a Legacy refresh with an injected provider timeout and keyring.
        pub async fn legacy_refresh_with<K: KeyringStore + Clone + 'static>(
            &self,
            keyring: &K,
            timeout: Duration,
        ) -> Result<()> {
            match &self.runtime {
                OAuthRuntime::Legacy(persistor) => {
                    persistor.refresh_if_needed_in(keyring, timeout).await
                }
                OAuthRuntime::Coordinated { .. } => {
                    anyhow::bail!("the injected refresh path belongs to the Legacy owner")
                }
            }
        }

        pub async fn persist_if_needed(&self) -> Result<()> {
            self.runtime.persist_if_needed().await
        }

        pub async fn stored_credentials(&self) -> Option<StoredOAuthTokens> {
            self.runtime.stored_credentials().await
        }
    }

    /// Whether a refresh error is the source's authentication-required failure.
    #[must_use]
    pub fn requires_authentication(error: &anyhow::Error) -> bool {
        super::super::connection::auth_failure(error)
            == ra_mcp::client::http::McpHttpAuthFailure::AuthenticationRequired
    }
}
