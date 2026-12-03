// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! MCP OAuth credential storage and authentication status.
//!
//! Credentials are stored using the keyring crate, which uses OS-specific keyring services:
//! the macOS keychain, the Windows Credential Manager, and the `DBus` Secret Service and kernel
//! keyutils on Linux. With the `secret_auth_storage` feature, payloads instead live in the
//! product home's encrypted secrets file whose key is kept in the keyring. If the keyring is
//! unavailable or fails, `Auto` falls back to `.credentials.json` in the product home.
//!
//! Differences from the source, each forced by scope or embedding rather than by redesign:
//! - The source resolves the credential home from the process-wide `CODEX_HOME`, which always
//!   equals the configured home of a Codex process. Here the host chooses the product home
//!   (`Config::codex_home`), so storage, locks and status take that home explicitly, as the
//!   gateway OAuth storage in `ra-login` does. Store keys, file names and lock layout within the
//!   home are unchanged.
//! - Enterprise-managed authorization (EMA) is not ported because the source scopes those
//!   credentials to a `ChatGPT` account. Its store-key branch and generation invalidation are
//!   therefore absent; ordinary MCP OAuth keys are unchanged.
//! - Storage metrics come from the source's `OTel` instrumentation and are omitted with it. The
//!   `tracing` warnings remain.
//! - The keyring service carries this product's name.
//! - RMCP's discovery logs carry raw metadata URLs and challenges. Status discovery, connection
//!   setup and refresh resolve metadata with those logs suppressed; returned errors keep the chain.
//! - The source prepares and persists credentials around each RMCP client operation. The native
//!   client owns operations here, so the refresh owner runs as transport hooks around each HTTP
//!   request (see `connection.rs`); refreshes still complete in owned tasks.
//! - Interactive login never offers a Client ID Metadata Document: the source's document is hosted
//!   by its vendor and this client hosts none (see `client_registration.rs`). Dynamic
//!   registration presents this product's name.
//! - A successful login invalidates the runtimes kept by the plugin services rather than every
//!   thread of a thread manager (see `login_target.rs`).
//! - Before each model step the source rebuilds its runtime when an authentication-failed
//!   server's stored credentials changed. Here such a server reconnects in place, since its
//!   connection factory rereads the store (see `CodingMcpRuntime::get_tools`).

mod auth_status;
mod callback;
mod client_credentials;
mod client_registration;
mod connection;
mod credential_store;
mod discovery;
mod http_client;
mod issuer_binding;
mod login;
mod login_support;
mod login_target;
mod persistor;
mod plugin_install;
pub(crate) use self::plugin_install::{plugin_redirect_mode, start_plugin_mcp_oauth_logins};
mod refresh_lock;
mod resolved_store;
mod runtime;
mod status;
mod store_lock;

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Error;
use anyhow::Result;
use oauth2::AccessToken;
use oauth2::RefreshToken;
use oauth2::Scope;
use oauth2::TokenResponse;
use oauth2::basic::BasicTokenType;
use ra_config::AuthKeyringBackendKind;
use ra_config::OAuthCredentialsStoreMode;
use ra_keyring_store::DefaultKeyringStore;
use ra_keyring_store::KeyringStore;
use ra_secrets::LocalSecretsNamespace;
use ra_secrets::SecretName;
use ra_secrets::SecretScope;
use ra_secrets::SecretsBackendKind;
use ra_secrets::SecretsManager;
use rmcp::transport::auth::OAuthTokenResponse;
use rmcp::transport::auth::VendorExtraTokenFields;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::map::Map as JsonMap;
use sha2::Digest;
use sha2::Sha256;
use tracing::warn;

use self::store_lock::OAuthStore;
use self::store_lock::OAuthStoreLock;
use self::store_lock::OAuthStoreLockFailure;

pub use self::auth_status::McpAuthState;
pub use self::auth_status::McpLoginRequirement;
pub use self::auth_status::OAuthDiscoveryTimeout;
pub use self::auth_status::StreamableHttpOAuthDiscovery;
pub use self::auth_status::determine_streamable_http_auth_status;
pub use self::auth_status::determine_streamable_http_auth_status_from_credentials;
pub use self::auth_status::discover_streamable_http_oauth;
pub use self::callback::McpOAuthCallbackMode;
pub use self::callback::resolve_mcp_oauth_callback_url;
pub use self::client_registration::McpOAuthClientRegistration;
pub(crate) use self::connection::{
    OAuthConnectionFactory, OAuthConnectionPolicy, SharedOAuthConnectionFactory,
};
pub use self::discovery::discover_authorization_metadata;
pub use self::http_client::StreamableHttpRedirectMode;
pub(crate) use self::http_client::build_default_headers;
pub use self::login::{
    OAuthProviderError, OauthLoginHandle, perform_oauth_login, perform_oauth_login_return_url,
    perform_oauth_login_silent, perform_oauth_login_with_callback_input,
};
pub use self::login_support::{
    McpOAuthLoginConfig, McpOAuthLoginSupport, McpOAuthScopesSource, ResolvedMcpOAuthScopes,
    discover_supported_scopes, oauth_login_support, resolve_oauth_callback, resolve_oauth_scopes,
    should_retry_without_scopes,
};
pub(crate) use self::login_target::{OAuthLoginInvalidation, OAuthLoginSettings, OAuthLoginTarget};
pub(crate) use self::refresh_lock::RefreshCredentialLock;
pub(crate) use self::resolved_store::ResolvedOAuthCredentialStore;
pub(crate) use self::resolved_store::resolve_oauth_tokens_from_store_policy;
use self::resolved_store::try_resolve_oauth_tokens_from_store_policy;
pub use self::runtime::McpOAuthRefreshMode;
pub(crate) use self::status::{AuthStatusProbe, startup_failure_reason, unavailable_auth_status};

const KEYRING_SERVICE: &str = "Rusty Agent MCP Credentials";
const MCP_OAUTH_SECRET_PREFIX: &str = "MCP_OAUTH";
const REFRESH_SKEW_MILLIS: u64 = 30_000;

/// OAuth credentials persisted for one MCP server identity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[allow(
    missing_docs,
    reason = "Fields keep the source's persisted credential record."
)]
pub struct StoredOAuthTokens {
    pub server_name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    pub client_id: String,
    pub token_response: WrappedOAuthTokenResponse,
    #[serde(default)]
    pub expires_at: Option<u64>,
}

impl StoredOAuthTokens {
    pub(crate) fn has_refresh_token(&self) -> bool {
        self.token_response
            .0
            .refresh_token()
            .is_some_and(|refresh_token| !refresh_token.secret().trim().is_empty())
    }

    pub(crate) fn bound_issuer(&self) -> Option<&str> {
        self.issuer
            .as_deref()
            .filter(|issuer| !issuer.trim().is_empty())
    }

    pub(crate) fn access_token_is_usable_without_refresh(&self) -> bool {
        !token_needs_refresh(self.expires_at)
            && !self
                .token_response
                .0
                .access_token()
                .secret()
                .trim()
                .is_empty()
    }
}

/// OAuth credentials paired with the concrete store selected for their client lifecycle.
#[derive(Debug, Clone)]
pub struct StoredOAuthCredentialSnapshot {
    credentials: StoredOAuthTokens,
    store: ResolvedOAuthCredentialStore,
    store_was_contended: bool,
}

impl PartialEq for StoredOAuthCredentialSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.credentials == other.credentials && self.store == other.store
    }
}

impl StoredOAuthCredentialSnapshot {
    pub(crate) fn new(
        mut credentials: StoredOAuthTokens,
        store: ResolvedOAuthCredentialStore,
    ) -> Self {
        credentials.token_response.0.set_expires_in(None);
        Self {
            credentials,
            store,
            store_was_contended: false,
        }
    }

    /// Returns the normalized credentials originally read from the selected store.
    #[must_use]
    pub fn credentials(&self) -> &StoredOAuthTokens {
        &self.credentials
    }

    /// Returns whether this snapshot was retained because its store could not be read.
    #[must_use]
    pub fn store_was_contended(&self) -> bool {
        self.store_was_contended
    }

    /// Refreshes a runtime snapshot without waiting or discarding its last known authority.
    pub fn for_runtime_refresh(
        home: &Path,
        previous: Option<&Self>,
        server_name: &str,
        url: &str,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
    ) -> Result<Option<Self>> {
        match Self::try_read_for_runtime(home, server_name, url, store_mode, keyring_backend_kind) {
            Err(error) if oauth_store_is_contended(&error) => Ok(previous
                .filter(|previous| {
                    previous.credentials.server_name == server_name
                        && previous.credentials.url == url
                })
                .map(|previous| Self {
                    store_was_contended: true,
                    ..previous.clone()
                })),
            result => result,
        }
    }

    pub(crate) fn try_read_for_runtime(
        home: &Path,
        server_name: &str,
        url: &str,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
    ) -> Result<Option<Self>> {
        try_resolve_oauth_tokens_from_store_policy(
            home,
            &DefaultKeyringStore,
            server_name,
            url,
            store_mode,
            keyring_backend_kind,
        )
        .map(|resolved| resolved.map(|resolved| Self::new(resolved.tokens, resolved.store)))
    }

    /// Rereads the selected authority without waiting for a contended credential-store lock.
    pub fn reload(
        &self,
        home: &Path,
        server_name: &str,
        url: &str,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
    ) -> Result<Option<StoredOAuthTokens>> {
        if self.store == ResolvedOAuthCredentialStore::file()
            && store_mode == OAuthCredentialsStoreMode::Auto
        {
            return Self::for_runtime_refresh(
                home,
                /*previous*/ None,
                server_name,
                url,
                store_mode,
                keyring_backend_kind,
            )
            .map(|snapshot| snapshot.map(|snapshot| snapshot.credentials));
        }

        let credentials = match self
            .store
            .try_load(home, &DefaultKeyringStore, server_name, url)
        {
            Ok(credentials) => credentials,
            Err(error) if oauth_store_is_contended(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(normalized_oauth_credentials(credentials.as_ref()))
    }
}

/// Wrap `OAuthTokenResponse` to allow for partial equality comparison.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WrappedOAuthTokenResponse(pub OAuthTokenResponse);

impl PartialEq for WrappedOAuthTokenResponse {
    fn eq(&self, other: &Self) -> bool {
        match (serde_json::to_value(self), serde_json::to_value(other)) {
            (Ok(s1), Ok(s2)) => s1 == s2,
            _ => false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StoredOAuthTokenStatus {
    Missing,
    Usable,
    AuthorizationRequired,
}

pub(crate) fn oauth_token_status(
    home: &Path,
    server_name: &str,
    url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<StoredOAuthTokenStatus> {
    let resolved = resolve_oauth_tokens_from_store_policy(
        home,
        &DefaultKeyringStore,
        server_name,
        url,
        store_mode,
        keyring_backend_kind,
    )?;
    Ok(match resolved.as_ref().map(|resolved| &resolved.tokens) {
        None => StoredOAuthTokenStatus::Missing,
        Some(tokens) if oauth_tokens_are_usable(tokens) => StoredOAuthTokenStatus::Usable,
        Some(_) => StoredOAuthTokenStatus::AuthorizationRequired,
    })
}

/// Returns stored OAuth credentials without their derived expiration interval.
pub fn stored_oauth_credentials(
    home: &Path,
    server_name: &str,
    url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<Option<StoredOAuthTokens>> {
    Ok(
        stored_oauth_credential_snapshot(home, server_name, url, store_mode, keyring_backend_kind)?
            .map(|snapshot| snapshot.credentials),
    )
}

/// Loads OAuth credentials together with the concrete authority selected by store policy.
pub fn stored_oauth_credential_snapshot(
    home: &Path,
    server_name: &str,
    url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<Option<StoredOAuthCredentialSnapshot>> {
    let Some(resolved) = resolve_oauth_tokens_from_store_policy(
        home,
        &DefaultKeyringStore,
        server_name,
        url,
        store_mode,
        keyring_backend_kind,
    )?
    else {
        return Ok(None);
    };
    Ok(Some(StoredOAuthCredentialSnapshot::new(
        resolved.tokens,
        resolved.store,
    )))
}

pub(crate) fn oauth_store_is_contended(error: &Error) -> bool {
    matches!(
        error.downcast_ref::<OAuthStoreLockFailure>(),
        Some(OAuthStoreLockFailure::Timeout { acquire_timeout, .. })
            if acquire_timeout.is_zero()
    )
}

fn normalized_oauth_credentials(tokens: Option<&StoredOAuthTokens>) -> Option<StoredOAuthTokens> {
    tokens.map(|tokens| {
        let mut tokens = tokens.clone();
        tokens.token_response.0.set_expires_in(None);
        tokens
    })
}

fn oauth_tokens_are_usable(tokens: &StoredOAuthTokens) -> bool {
    if tokens.client_id.trim().is_empty() {
        return false;
    }

    if token_needs_refresh(tokens.expires_at) {
        return tokens.bound_issuer().is_some() && tokens.has_refresh_token();
    }

    tokens.access_token_is_usable_without_refresh()
}

fn refresh_expires_in_from_timestamp(tokens: &mut StoredOAuthTokens) {
    let Some(expires_at) = tokens.expires_at else {
        return;
    };

    if let Some(seconds) = expires_in_from_timestamp(expires_at) {
        let duration = Duration::from_secs(seconds);
        tokens.token_response.0.set_expires_in(Some(&duration));
    } else {
        // RMCP treats a missing expiry as unknown and uses the access token
        // as-is. Treat a known-expired timestamp as an explicit zero so
        // startup refreshes the token before the first request.
        tokens
            .token_response
            .0
            .set_expires_in(Some(&Duration::ZERO));
    }
}

fn load_oauth_tokens_from_keyring<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
    keyring_backend_kind: AuthKeyringBackendKind,
    server_name: &str,
    url: &str,
) -> std::result::Result<Option<StoredOAuthTokens>, OAuthKeyringLoadError> {
    match keyring_backend_kind {
        AuthKeyringBackendKind::Direct => {
            load_oauth_tokens_from_direct_keyring(keyring_store, server_name, url)
                .map_err(OAuthKeyringLoadError::Backend)
        }
        AuthKeyringBackendKind::Secrets => {
            load_oauth_tokens_from_secrets_keyring(home, keyring_store, server_name, url)
        }
    }
}

fn load_oauth_tokens_from_direct_keyring<K: KeyringStore>(
    keyring_store: &K,
    server_name: &str,
    url: &str,
) -> Result<Option<StoredOAuthTokens>> {
    let key = compute_store_key(server_name, url)?;
    match keyring_store.load(KEYRING_SERVICE, &key) {
        Ok(Some(serialized)) => {
            let mut tokens: StoredOAuthTokens = serde_json::from_str(&serialized)
                .context("failed to deserialize OAuth tokens from keyring")?;
            refresh_expires_in_from_timestamp(&mut tokens);
            Ok(Some(tokens))
        }
        Ok(None) => Ok(None),
        Err(error) => Err(Error::new(std::io::Error::from(error))),
    }
}

fn load_oauth_tokens_from_secrets_keyring<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
    server_name: &str,
    url: &str,
) -> std::result::Result<Option<StoredOAuthTokens>, OAuthKeyringLoadError> {
    let _store_lock = OAuthStoreLock::acquire_for_read(home, OAuthStore::Secrets)?;
    load_oauth_tokens_from_secrets_keyring_with_lock_held(home, keyring_store, server_name, url)
}

fn load_oauth_tokens_from_secrets_keyring_with_lock_held<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
    server_name: &str,
    url: &str,
) -> std::result::Result<Option<StoredOAuthTokens>, OAuthKeyringLoadError> {
    let manager = secrets_manager(home, keyring_store);
    let secret_name = compute_secret_name(server_name, url)?;
    match manager
        .get(&SecretScope::Global, &secret_name)
        .context("failed to load MCP OAuth tokens from encrypted storage")?
    {
        Some(serialized) => {
            let mut tokens: StoredOAuthTokens = serde_json::from_str(&serialized)
                .context("failed to deserialize OAuth tokens from encrypted storage")?;
            refresh_expires_in_from_timestamp(&mut tokens);
            Ok(Some(tokens))
        }
        None => Ok(None),
    }
}

fn secrets_manager<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
) -> SecretsManager {
    SecretsManager::new_with_keyring_store_and_namespace(
        home.to_path_buf(),
        SecretsBackendKind::Local,
        Arc::new(keyring_store.clone()),
        LocalSecretsNamespace::McpOAuth,
    )
}

/// Classifies keyring load failures that affect Auto fallback policy.
#[derive(Debug, thiserror::Error)]
enum OAuthKeyringLoadError {
    /// Store coordination failed, so consulting another authority would be unsafe.
    #[error(transparent)]
    StoreLock(#[from] OAuthStoreLockFailure),
    /// The selected keyring backend itself was unavailable or its data was invalid.
    #[error("{0}")]
    Backend(#[from] anyhow::Error),
}

/// Saves credentials under the server's credential lock according to store policy.
pub async fn save_oauth_tokens(
    home: &Path,
    server_name: &str,
    tokens: &StoredOAuthTokens,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<()> {
    let lock = RefreshCredentialLock::acquire_for_server(home, server_name, &tokens.url).await?;
    save_oauth_tokens_with_lock_held(
        home,
        &lock,
        server_name,
        tokens,
        store_mode,
        keyring_backend_kind,
    )
}

/// Save while retaining the matching credential lock acquired by the caller.
pub(crate) fn save_oauth_tokens_with_lock_held(
    home: &Path,
    _lock: &RefreshCredentialLock,
    server_name: &str,
    tokens: &StoredOAuthTokens,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<()> {
    let keyring_store = DefaultKeyringStore;
    match store_mode {
        OAuthCredentialsStoreMode::Auto => save_oauth_tokens_with_keyring_with_fallback_to_file(
            home,
            &keyring_store,
            keyring_backend_kind,
            server_name,
            tokens,
        ),
        OAuthCredentialsStoreMode::File => save_oauth_tokens_to_file(home, tokens),
        OAuthCredentialsStoreMode::Keyring => save_oauth_tokens_with_keyring_and_cleanup_file(
            home,
            &keyring_store,
            keyring_backend_kind,
            server_name,
            tokens,
        ),
    }
}

fn save_oauth_tokens_with_keyring<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
    keyring_backend_kind: AuthKeyringBackendKind,
    server_name: &str,
    tokens: &StoredOAuthTokens,
) -> Result<()> {
    // This exact-store writer is used after a client resolves its authority. Only login-time
    // policy resolution may clean up or update the non-selected store.
    match keyring_backend_kind {
        AuthKeyringBackendKind::Direct => {
            save_oauth_tokens_to_direct_keyring(keyring_store, server_name, tokens)
        }
        AuthKeyringBackendKind::Secrets => {
            save_oauth_tokens_to_secrets_keyring(home, keyring_store, server_name, tokens)
        }
    }
}

fn save_oauth_tokens_to_direct_keyring<K: KeyringStore>(
    keyring_store: &K,
    server_name: &str,
    tokens: &StoredOAuthTokens,
) -> Result<()> {
    let serialized = serde_json::to_string(tokens).context("failed to serialize OAuth tokens")?;

    let key = compute_store_key(server_name, &tokens.url)?;
    keyring_store
        .save(KEYRING_SERVICE, &key, &serialized)
        .map_err(std::io::Error::from)
        .context("failed to write OAuth tokens to keyring")
}

/// Saves one credential while holding the Secrets aggregate-store lock across the mutation.
fn save_oauth_tokens_to_secrets_keyring<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
    server_name: &str,
    tokens: &StoredOAuthTokens,
) -> Result<()> {
    let serialized = serde_json::to_string(tokens).context("failed to serialize OAuth tokens")?;
    let _store_lock = OAuthStoreLock::acquire_for_write(home, OAuthStore::Secrets)?;
    save_oauth_tokens_to_secrets_keyring_with_lock_held(
        home,
        keyring_store,
        server_name,
        tokens,
        &serialized,
    )
}

/// Writes one credential to Secrets. The caller must hold the Secrets aggregate-store lock.
fn save_oauth_tokens_to_secrets_keyring_with_lock_held<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
    server_name: &str,
    tokens: &StoredOAuthTokens,
    serialized: &str,
) -> Result<()> {
    let manager = secrets_manager(home, keyring_store);
    let secret_name = compute_secret_name(server_name, &tokens.url)?;
    manager
        .set(&SecretScope::Global, &secret_name, serialized)
        .context("failed to write OAuth tokens to encrypted storage")
}

/// Saves to the selected keyring backend, then best-effort removes the fallback File entry.
fn save_oauth_tokens_with_keyring_and_cleanup_file<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
    keyring_backend_kind: AuthKeyringBackendKind,
    server_name: &str,
    tokens: &StoredOAuthTokens,
) -> Result<()> {
    save_oauth_tokens_with_keyring(
        home,
        keyring_store,
        keyring_backend_kind,
        server_name,
        tokens,
    )?;
    let key = compute_store_key(server_name, &tokens.url)?;
    if delete_oauth_tokens_from_file(home, &key).is_err() {
        warn!("failed to remove OAuth tokens from fallback storage");
    }
    Ok(())
}

fn save_oauth_tokens_with_keyring_with_fallback_to_file<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
    keyring_backend_kind: AuthKeyringBackendKind,
    server_name: &str,
    tokens: &StoredOAuthTokens,
) -> Result<()> {
    match save_oauth_tokens_with_keyring_and_cleanup_file(
        home,
        keyring_store,
        keyring_backend_kind,
        server_name,
        tokens,
    ) {
        Ok(()) => Ok(()),
        // As on load, a store lock failure is a coordination failure rather than evidence that
        // the keyring backend is unavailable. Falling back could leave a newer File token hidden
        // behind a stale Secrets entry.
        Err(error) if error.downcast_ref::<OAuthStoreLockFailure>().is_some() => Err(error),
        Err(error) => {
            let message = error.to_string();
            save_oauth_tokens_to_file(home, tokens)
                .with_context(|| format!("failed to write OAuth tokens to keyring: {message}"))
        }
    }
}

/// Deletes credentials from the keyring and fallback File under the server's credential lock.
pub async fn delete_oauth_tokens(
    home: &Path,
    server_name: &str,
    url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<bool> {
    let lock = RefreshCredentialLock::acquire_for_server(home, server_name, url).await?;
    delete_oauth_tokens_with_lock_held(
        home,
        &lock,
        server_name,
        url,
        store_mode,
        keyring_backend_kind,
    )
}

/// Delete while retaining the matching credential lock acquired by the caller.
pub(crate) fn delete_oauth_tokens_with_lock_held(
    home: &Path,
    _lock: &RefreshCredentialLock,
    server_name: &str,
    url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<bool> {
    let keyring_store = DefaultKeyringStore;
    delete_oauth_tokens_from_keyring_and_file(
        home,
        &keyring_store,
        store_mode,
        keyring_backend_kind,
        server_name,
        url,
    )
}

fn delete_oauth_tokens_from_keyring_and_file<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    server_name: &str,
    url: &str,
) -> Result<bool> {
    let key = compute_store_key(server_name, url)?;
    let keyring_result = delete_oauth_tokens_from_keyring(
        home,
        keyring_store,
        keyring_backend_kind,
        server_name,
        url,
    );
    let keyring_removed = match keyring_result {
        Ok(removed) => removed,
        Err(error) => {
            warn!("failed to delete OAuth tokens from keyring");
            match store_mode {
                OAuthCredentialsStoreMode::Auto | OAuthCredentialsStoreMode::Keyring => {
                    return Err(error).context("failed to delete OAuth tokens from keyring");
                }
                OAuthCredentialsStoreMode::File => false,
            }
        }
    };

    let file_removed = delete_oauth_tokens_from_file(home, &key)?;
    Ok(keyring_removed || file_removed)
}

fn delete_oauth_tokens_from_keyring<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
    keyring_backend_kind: AuthKeyringBackendKind,
    server_name: &str,
    url: &str,
) -> Result<bool> {
    match keyring_backend_kind {
        AuthKeyringBackendKind::Direct => {
            delete_oauth_tokens_from_direct_keyring(keyring_store, server_name, url)
        }
        AuthKeyringBackendKind::Secrets => {
            let direct_removed =
                delete_oauth_tokens_from_direct_keyring(keyring_store, server_name, url)?;
            let secrets_removed =
                delete_oauth_tokens_from_secrets_keyring(home, keyring_store, server_name, url)?;
            Ok(direct_removed || secrets_removed)
        }
    }
}

fn delete_oauth_tokens_from_direct_keyring<K: KeyringStore>(
    keyring_store: &K,
    server_name: &str,
    url: &str,
) -> Result<bool> {
    let key = compute_store_key(server_name, url)?;
    keyring_store
        .delete(KEYRING_SERVICE, &key)
        .map_err(|error| Error::new(std::io::Error::from(error)))
}

fn delete_oauth_tokens_from_secrets_keyring<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
    server_name: &str,
    url: &str,
) -> Result<bool> {
    let _store_lock = OAuthStoreLock::acquire_for_write(home, OAuthStore::Secrets)?;
    let manager = secrets_manager(home, keyring_store);
    let secret_name = compute_secret_name(server_name, url)?;
    let secrets_removed = manager
        .delete(&SecretScope::Global, &secret_name)
        .context("failed to delete OAuth tokens from encrypted storage")?;
    Ok(secrets_removed)
}

const FALLBACK_FILENAME: &str = ".credentials.json";
const MCP_SERVER_TYPE: &str = "http";

type FallbackFile = BTreeMap<String, FallbackTokenEntry>;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FallbackTokenEntry {
    server_name: String,
    server_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issuer: Option<String>,
    client_id: String,
    access_token: String,
    #[serde(default)]
    expires_at: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scopes: Vec<String>,
    // Legacy host entries omit this marker, so executor lookups fail closed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    executor_owned: bool,
}

fn load_oauth_tokens_from_file(
    home: &Path,
    server_name: &str,
    url: &str,
) -> Result<Option<StoredOAuthTokens>> {
    let _store_lock = OAuthStoreLock::acquire_for_read(home, OAuthStore::File)?;
    load_oauth_tokens_from_file_with_lock_held(home, server_name, url)
        .map(|entry| entry.map(|(_, tokens)| tokens))
}

/// Retains the matched entry's key. The caller must hold the File aggregate-store lock.
fn load_oauth_tokens_from_file_with_lock_held(
    home: &Path,
    server_name: &str,
    url: &str,
) -> Result<Option<(String, StoredOAuthTokens)>> {
    let Some(store) = read_fallback_file_unlocked(home)? else {
        return Ok(None);
    };

    let key = compute_store_key(server_name, url)?;
    let local_server_name = server_name.strip_prefix("local:").unwrap_or(server_name);

    for (stored_key, entry) in &store {
        let matches_credential = if server_name.starts_with("executor:") {
            stored_key == &key
                && entry.executor_owned
                && entry.server_name == server_name
                && entry.server_url == url
        } else if entry.executor_owned {
            false
        } else {
            entry.server_url == url
                // Escaped names may also match another server's stored, escaped name.
                // Only accept a legacy unescaped entry under this identity's own key.
                && (!server_name.starts_with("local:") || stored_key == &key)
                && (entry.server_name == local_server_name
                    || (stored_key == &key && entry.server_name == server_name))
        };
        if !matches_credential {
            continue;
        }

        let mut token_response = OAuthTokenResponse::new(
            AccessToken::new(entry.access_token.clone()),
            BasicTokenType::Bearer,
            VendorExtraTokenFields::default(),
        );

        if let Some(refresh) = entry.refresh_token.clone() {
            token_response.set_refresh_token(Some(RefreshToken::new(refresh)));
        }

        let scopes = entry.scopes.clone();
        if !scopes.is_empty() {
            token_response.set_scopes(Some(scopes.into_iter().map(Scope::new).collect()));
        }

        let mut stored = StoredOAuthTokens {
            server_name: entry.server_name.clone(),
            url: entry.server_url.clone(),
            issuer: entry.issuer.clone(),
            client_id: entry.client_id.clone(),
            token_response: WrappedOAuthTokenResponse(token_response),
            expires_at: entry.expires_at,
        };
        refresh_expires_in_from_timestamp(&mut stored);

        return Ok(Some((stored_key.clone(), stored)));
    }

    Ok(None)
}

/// Saves one credential while holding the File aggregate-store lock across the full
/// read-modify-write operation.
fn save_oauth_tokens_to_file(home: &Path, tokens: &StoredOAuthTokens) -> Result<()> {
    let _store_lock = OAuthStoreLock::acquire_for_write(home, OAuthStore::File)?;
    save_oauth_tokens_to_file_with_lock_held(home, tokens)
}

/// Updates the fallback File. The caller must hold the File aggregate-store lock.
fn save_oauth_tokens_to_file_with_lock_held(home: &Path, tokens: &StoredOAuthTokens) -> Result<()> {
    let key = compute_store_key(&tokens.server_name, &tokens.url)?;
    let mut store = read_fallback_file_unlocked(home)?.unwrap_or_default();
    let executor_owned = tokens.server_name.starts_with("executor:");
    if executor_owned && store.get(&key).is_some_and(|entry| !entry.executor_owned) {
        anyhow::bail!("executor OAuth credential key conflicts with a host-owned credential");
    }

    let token_response = &tokens.token_response.0;
    let expires_at = tokens
        .expires_at
        .or_else(|| compute_expires_at_millis(token_response));
    let refresh_token = token_response
        .refresh_token()
        .map(|token| token.secret().clone());
    let scopes = token_response
        .scopes()
        .map(|s| s.iter().map(|s| s.to_string()).collect())
        .unwrap_or_default();
    let entry = FallbackTokenEntry {
        server_name: tokens.server_name.clone(),
        server_url: tokens.url.clone(),
        issuer: tokens.issuer.clone(),
        client_id: tokens.client_id.clone(),
        access_token: token_response.access_token().secret().clone(),
        expires_at,
        refresh_token,
        scopes,
        executor_owned,
    };

    store.insert(key, entry);
    write_fallback_file(home, &store)
}

fn delete_oauth_tokens_from_file(home: &Path, key: &str) -> Result<bool> {
    let _store_lock = OAuthStoreLock::acquire_for_write(home, OAuthStore::File)?;
    let Some(mut store) = read_fallback_file_unlocked(home)? else {
        return Ok(false);
    };

    if key.starts_with("executor:")
        && !key.contains('|')
        && store.get(key).is_some_and(|entry| !entry.executor_owned)
    {
        anyhow::bail!("executor OAuth credential key conflicts with a host-owned credential");
    }

    let removed = store.remove(key).is_some();

    if removed {
        write_fallback_file(home, &store)?;
    }

    Ok(removed)
}

pub(crate) fn compute_expires_at_millis(response: &OAuthTokenResponse) -> Option<u64> {
    let expires_in = response.expires_in()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0));
    let expiry = now.checked_add(expires_in)?;
    Some(u64::try_from(expiry.as_millis()).unwrap_or(u64::MAX))
}

fn now_millis() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0));
    u64::try_from(now.as_millis()).unwrap_or(u64::MAX)
}

fn expires_in_from_timestamp(expires_at: u64) -> Option<u64> {
    let now_ms = now_millis();

    if expires_at <= now_ms {
        None
    } else {
        Some((expires_at - now_ms) / 1000)
    }
}

fn token_needs_refresh(expires_at: Option<u64>) -> bool {
    let Some(expires_at) = expires_at else {
        return false;
    };

    now_millis().saturating_add(REFRESH_SKEW_MILLIS) >= expires_at
}

fn compute_store_key(server_name: &str, server_url: &str) -> Result<String> {
    let executor_owned = server_name.starts_with("executor:");
    let server_name = server_name.strip_prefix("local:").unwrap_or(server_name);
    let mut payload = JsonMap::new();
    payload.insert(
        "type".to_string(),
        Value::String(MCP_SERVER_TYPE.to_string()),
    );
    payload.insert("url".to_string(), Value::String(server_url.to_string()));
    payload.insert("headers".to_string(), Value::Object(JsonMap::new()));
    let truncated = sha_256_prefix(&Value::Object(payload))?;
    let separator = if executor_owned { ':' } else { '|' };
    Ok(format!("{server_name}{separator}{truncated}"))
}

/// Derive a valid secret-store name from the MCP OAuth store key.
///
/// `compute_store_key` intentionally includes readable identity components and
/// punctuation, but `SecretName` only allows `A-Z`, `0-9`, and `_`.
/// Re-hashing keeps the secret key deterministic while satisfying that
/// restricted alphabet.
fn compute_secret_name(server_name: &str, server_url: &str) -> Result<SecretName> {
    let key = compute_store_key(server_name, server_url)?;
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    let hex = format!("{digest:X}");
    SecretName::new(&format!("{MCP_OAUTH_SECRET_PREFIX}_{}", &hex[..32]))
}

fn fallback_file_path(home: &Path) -> PathBuf {
    home.join(FALLBACK_FILENAME)
}

fn read_fallback_file_unlocked(home: &Path) -> Result<Option<FallbackFile>> {
    let path = fallback_file_path(home);
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).context(format!(
                "failed to read credentials file at {}",
                path.display()
            ));
        }
    };

    match serde_json::from_str::<FallbackFile>(&contents) {
        Ok(store) => Ok(Some(store)),
        Err(e) => Err(e).context(format!(
            "failed to parse credentials file at {}",
            path.display()
        )),
    }
}

fn open_fallback_file_for_write(path: &std::path::Path) -> Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "credentials path is not a regular file"
    );
    Ok(file)
}

fn write_fallback_file(home: &Path, store: &FallbackFile) -> Result<()> {
    let path = fallback_file_path(home);

    if store.is_empty() {
        if path.exists() {
            fs::remove_file(path)?;
        }
        return Ok(());
    }

    let parent = path
        .parent()
        .context("credentials file path has no parent directory")?;
    fs::create_dir_all(parent)?;

    let serialized = serde_json::to_string(store)?;
    let mut file = open_fallback_file_for_write(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.set_len(/*size*/ 0)?;
    file.write_all(serialized.as_bytes())?;

    Ok(())
}

fn sha_256_prefix(value: &Value) -> Result<String> {
    let serialized =
        serde_json::to_string(&value).context("failed to serialize MCP OAuth key payload")?;
    let mut hasher = Sha256::new();
    hasher.update(serialized.as_bytes());
    let digest = hasher.finalize();
    let hex = format!("{digest:x}");
    let truncated = &hex[..16];
    Ok(truncated.to_string())
}

/// Internal storage operations exposed to the separate test workspace.
#[cfg(feature = "test-api")]
#[doc(hidden)]
#[allow(
    missing_docs,
    clippy::must_use_candidate,
    clippy::type_complexity,
    reason = "Thin test-only wrappers over ported private storage operations."
)]
pub mod test_api {
    pub use super::refresh_lock::test_api::*;
    pub use super::store_lock::test_api::*;
    use super::{
        AuthKeyringBackendKind, KeyringStore, OAuthCredentialsStoreMode, Path, Result,
        StoredOAuthTokens,
    };
    use oauth2::TokenResponse as _;

    pub const KEYRING_SERVICE: &str = super::KEYRING_SERVICE;
    pub const REFRESH_SKEW_MILLIS: u64 = super::REFRESH_SKEW_MILLIS;

    /// Where a resolved credential was found.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ResolvedStore {
        File,
        Keyring(AuthKeyringBackendKind),
    }

    fn resolved_store(store: super::ResolvedOAuthCredentialStore) -> ResolvedStore {
        if store == super::ResolvedOAuthCredentialStore::file() {
            ResolvedStore::File
        } else if store
            == super::ResolvedOAuthCredentialStore::keyring(AuthKeyringBackendKind::Direct)
        {
            ResolvedStore::Keyring(AuthKeyringBackendKind::Direct)
        } else {
            ResolvedStore::Keyring(AuthKeyringBackendKind::Secrets)
        }
    }

    pub fn compute_store_key(server_name: &str, url: &str) -> Result<String> {
        super::compute_store_key(server_name, url)
    }
    pub fn compute_secret_name(server_name: &str, url: &str) -> Result<ra_secrets::SecretName> {
        super::compute_secret_name(server_name, url)
    }
    pub fn compute_expires_at_millis(
        response: &rmcp::transport::auth::OAuthTokenResponse,
    ) -> Option<u64> {
        super::compute_expires_at_millis(response)
    }
    pub fn expires_in_from_timestamp(expires_at: u64) -> Option<u64> {
        super::expires_in_from_timestamp(expires_at)
    }
    pub fn refresh_expires_in_from_timestamp(tokens: &mut StoredOAuthTokens) {
        super::refresh_expires_in_from_timestamp(tokens);
    }
    pub fn normalized_oauth_credentials(
        tokens: Option<&StoredOAuthTokens>,
    ) -> Option<StoredOAuthTokens> {
        super::normalized_oauth_credentials(tokens)
    }
    pub fn oauth_tokens_are_usable(tokens: &StoredOAuthTokens) -> bool {
        super::oauth_tokens_are_usable(tokens)
    }
    pub fn fallback_file_path(home: &Path) -> std::path::PathBuf {
        super::fallback_file_path(home)
    }
    pub fn open_fallback_file_for_write(path: &std::path::Path) -> Result<std::fs::File> {
        super::open_fallback_file_for_write(path)
    }
    /// Reads the fallback File as `(key, server_name, server_url, client_id, access_token)`.
    pub fn read_fallback_entries(
        home: &Path,
    ) -> Result<Option<Vec<(String, String, String, String, String)>>> {
        Ok(super::read_fallback_file_unlocked(home)?.map(|store| {
            store
                .into_iter()
                .map(|(key, entry)| {
                    (
                        key,
                        entry.server_name,
                        entry.server_url,
                        entry.client_id,
                        entry.access_token,
                    )
                })
                .collect()
        }))
    }
    /// Rewrites every fallback File entry's access token, preserving the rest of the document.
    pub fn rewrite_fallback_access_tokens(home: &Path, access_token: &str) -> Result<Vec<u8>> {
        let mut store =
            super::read_fallback_file_unlocked(home)?.ok_or_else(|| anyhow::anyhow!("no file"))?;
        for entry in store.values_mut() {
            entry.access_token = access_token.to_string();
        }
        super::write_fallback_file(home, &store)?;
        Ok(serde_json::to_vec(&store)?)
    }
    pub fn save_oauth_tokens_to_file(home: &Path, tokens: &StoredOAuthTokens) -> Result<()> {
        super::save_oauth_tokens_to_file(home, tokens)
    }
    pub fn save_oauth_tokens_to_file_with_lock_held(
        home: &Path,
        tokens: &StoredOAuthTokens,
    ) -> Result<()> {
        super::save_oauth_tokens_to_file_with_lock_held(home, tokens)
    }
    pub fn load_oauth_tokens_from_file(
        home: &Path,
        server_name: &str,
        url: &str,
    ) -> Result<Option<StoredOAuthTokens>> {
        super::load_oauth_tokens_from_file(home, server_name, url)
    }
    pub fn delete_oauth_tokens_from_file(home: &Path, key: &str) -> Result<bool> {
        super::delete_oauth_tokens_from_file(home, key)
    }
    pub fn load_oauth_tokens_from_keyring<K: KeyringStore + Clone + 'static>(
        home: &Path,
        keyring_store: &K,
        keyring_backend_kind: AuthKeyringBackendKind,
        server_name: &str,
        url: &str,
    ) -> Result<Option<StoredOAuthTokens>> {
        Ok(super::load_oauth_tokens_from_keyring(
            home,
            keyring_store,
            keyring_backend_kind,
            server_name,
            url,
        )?)
    }
    pub fn save_oauth_tokens_with_keyring<K: KeyringStore + Clone + 'static>(
        home: &Path,
        keyring_store: &K,
        keyring_backend_kind: AuthKeyringBackendKind,
        server_name: &str,
        tokens: &StoredOAuthTokens,
    ) -> Result<()> {
        super::save_oauth_tokens_with_keyring(
            home,
            keyring_store,
            keyring_backend_kind,
            server_name,
            tokens,
        )
    }
    pub fn save_oauth_tokens_to_secrets_keyring_with_lock_held<
        K: KeyringStore + Clone + 'static,
    >(
        home: &Path,
        keyring_store: &K,
        server_name: &str,
        tokens: &StoredOAuthTokens,
        serialized: &str,
    ) -> Result<()> {
        super::save_oauth_tokens_to_secrets_keyring_with_lock_held(
            home,
            keyring_store,
            server_name,
            tokens,
            serialized,
        )
    }
    pub fn save_oauth_tokens_with_keyring_with_fallback_to_file<
        K: KeyringStore + Clone + 'static,
    >(
        home: &Path,
        keyring_store: &K,
        keyring_backend_kind: AuthKeyringBackendKind,
        server_name: &str,
        tokens: &StoredOAuthTokens,
    ) -> Result<()> {
        super::save_oauth_tokens_with_keyring_with_fallback_to_file(
            home,
            keyring_store,
            keyring_backend_kind,
            server_name,
            tokens,
        )
    }
    pub fn delete_oauth_tokens_from_keyring_and_file<K: KeyringStore + Clone + 'static>(
        home: &Path,
        keyring_store: &K,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        server_name: &str,
        url: &str,
    ) -> Result<bool> {
        super::delete_oauth_tokens_from_keyring_and_file(
            home,
            keyring_store,
            store_mode,
            keyring_backend_kind,
            server_name,
            url,
        )
    }
    pub fn delete_oauth_tokens_from_secrets_keyring<K: KeyringStore + Clone + 'static>(
        home: &Path,
        keyring_store: &K,
        server_name: &str,
        url: &str,
    ) -> Result<bool> {
        super::delete_oauth_tokens_from_secrets_keyring(home, keyring_store, server_name, url)
    }
    /// Resolves credentials by store policy and reports where they were found.
    pub fn resolve_oauth_tokens_from_store_policy<K: KeyringStore + Clone + 'static>(
        home: &Path,
        keyring_store: &K,
        server_name: &str,
        url: &str,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
    ) -> Result<Option<(StoredOAuthTokens, ResolvedStore)>> {
        Ok(super::resolve_oauth_tokens_from_store_policy(
            home,
            keyring_store,
            server_name,
            url,
            store_mode,
            keyring_backend_kind,
        )?
        .map(|resolved| (resolved.tokens, resolved_store(resolved.store))))
    }
    /// Loads only from an already-resolved store.
    pub fn load_from_resolved_store<K: KeyringStore + Clone + 'static>(
        home: &Path,
        store: ResolvedStore,
        keyring_store: &K,
        server_name: &str,
        url: &str,
    ) -> Result<Option<StoredOAuthTokens>> {
        let store = match store {
            ResolvedStore::File => super::ResolvedOAuthCredentialStore::file(),
            ResolvedStore::Keyring(kind) => super::ResolvedOAuthCredentialStore::keyring(kind),
        };
        store.load(home, keyring_store, server_name, url)
    }
    /// Returns whether `error` is an aggregate-store lock failure.
    pub fn is_store_lock_failure(error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<super::OAuthStoreLockFailure>()
            .is_some()
    }
    /// Returns the expiry interval of a token response, used to compare normalized records.
    pub fn expires_in(tokens: &StoredOAuthTokens) -> Option<std::time::Duration> {
        tokens.token_response.0.expires_in()
    }
    pub use super::auth_status::test_api::*;
    pub use super::callback::test_api::*;
    pub use super::connection::test_api::*;
    pub use super::http_client::test_api::*;
    pub use super::login::test_api::*;
    pub use super::runtime::test_api::*;
    pub use super::status::test_api::*;
}
