// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Resolves the configured MCP OAuth store and pins that concrete source for one client lifecycle.
//!
//! The source also records storage metrics against the originating client, including a separate
//! refresh-persistence milestone; those come from its `OTel` instrumentation and are omitted with
//! it, so refresh persistence is an ordinary pinned save here.

use anyhow::Context;
use anyhow::Result;
use ra_config::AuthKeyringBackendKind;
use ra_config::OAuthCredentialsStoreMode;
use ra_keyring_store::KeyringStore;
use std::path::Path;

use super::OAuthKeyringLoadError;
use super::OAuthStore;
use super::OAuthStoreLock;
use super::OAuthStoreLockFailure;
use super::StoredOAuthTokens;
use super::compute_store_key;
use super::delete_oauth_tokens_from_direct_keyring;
use super::delete_oauth_tokens_from_file;
use super::delete_oauth_tokens_from_secrets_keyring;
use super::load_oauth_tokens_from_file;
use super::load_oauth_tokens_from_file_with_lock_held;
use super::load_oauth_tokens_from_keyring;
use super::load_oauth_tokens_from_secrets_keyring_with_lock_held;
use super::normalized_oauth_credentials;
use super::read_fallback_file_unlocked;
use super::save_oauth_tokens_to_direct_keyring;
use super::save_oauth_tokens_to_file;
use super::save_oauth_tokens_to_secrets_keyring_with_lock_held;
use super::save_oauth_tokens_with_keyring;
use super::write_fallback_file;

/// Concrete credential store resolved for one MCP OAuth client lifecycle.
///
/// This is intentionally not durable. `Auto` may resolve differently in a later process, but a
/// client that loaded credentials from one store must reread, refresh, persist, and remove only
/// through that store. A mid-lifecycle backend failure is unexpected and must return an error
/// rather than falling back to another possibly stale refresh token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedOAuthCredentialStore {
    pub(super) backend: Backend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Backend {
    File,
    Keyring(AuthKeyringBackendKind),
}

impl ResolvedOAuthCredentialStore {
    pub(crate) fn file() -> Self {
        Self {
            backend: Backend::File,
        }
    }

    pub(crate) fn keyring(kind: AuthKeyringBackendKind) -> Self {
        Self {
            backend: Backend::Keyring(kind),
        }
    }

    /// Loads credentials only from this already-resolved authority.
    ///
    /// Unlike `resolve_oauth_tokens_from_store_policy`, this never evaluates configured
    /// `Auto` fallback policy.
    pub(crate) fn load<K: KeyringStore + Clone + 'static>(
        self,
        home: &Path,
        keyring_store: &K,
        server_name: &str,
        url: &str,
    ) -> Result<Option<StoredOAuthTokens>> {
        match self.backend {
            Backend::File => load_oauth_tokens_from_file(home, server_name, url)
                .context("failed to reread OAuth tokens from resolved file storage"),
            Backend::Keyring(keyring_backend_kind) => load_oauth_tokens_from_keyring(home,
                keyring_store,
                keyring_backend_kind,
                server_name,
                url,
            )
            .map_err(anyhow::Error::from)
            .context(
                "failed to reread OAuth tokens from resolved keyring storage; refusing file fallback",
            ),
        }
    }

    /// Reads the selected authority without waiting for its aggregate-store lock.
    pub(crate) fn try_load<K: KeyringStore + Clone + 'static>(
        self,
        home: &Path,
        keyring_store: &K,
        server_name: &str,
        url: &str,
    ) -> Result<Option<StoredOAuthTokens>> {
        match self.backend {
            Backend::File => {
                let _store_lock = OAuthStoreLock::try_acquire_for_read(home, OAuthStore::File)?;
                load_oauth_tokens_from_file_with_lock_held(home, server_name, url)
                    .map(|entry| entry.map(|(_, tokens)| tokens))
                    .context("failed to probe OAuth tokens from resolved file storage")
            }
            Backend::Keyring(AuthKeyringBackendKind::Direct) => load_oauth_tokens_from_keyring(home,
                keyring_store,
                AuthKeyringBackendKind::Direct,
                server_name,
                url,
            )
            .map_err(anyhow::Error::from)
            .context(
                "failed to reread OAuth tokens from resolved keyring storage; refusing file fallback",
            ),
            Backend::Keyring(AuthKeyringBackendKind::Secrets) => {
                let _store_lock = OAuthStoreLock::try_acquire_for_read(home, OAuthStore::Secrets)?;
                load_oauth_tokens_from_secrets_keyring_with_lock_held(home,
                    keyring_store,
                    server_name,
                    url,
                )
                .map_err(anyhow::Error::from)
            }
        }
    }
    /// Saves credentials only to this already-resolved authority.
    pub(crate) fn save<K: KeyringStore + Clone + 'static>(
        self,
        home: &Path,
        keyring_store: &K,
        server_name: &str,
        tokens: &StoredOAuthTokens,
    ) -> Result<()> {
        match self.backend {
            Backend::File => save_oauth_tokens_to_file(home, tokens),
            Backend::Keyring(keyring_backend_kind) => save_oauth_tokens_with_keyring(
                home,
                keyring_store,
                keyring_backend_kind,
                server_name,
                tokens,
            ),
        }
    }

    /// Retires a rejected refresh token only while its durable snapshot still matches.
    ///
    /// File and Secrets keep one exclusive aggregate lock across the comparison and write,
    /// including against legacy writers that do not take the caller's refresh guard. Direct
    /// keyring callers must hold that guard.
    pub(crate) fn retire_refresh_token_if_matches<K: KeyringStore + Clone + 'static>(
        self,
        home: &Path,
        keyring_store: &K,
        server_name: &str,
        url: &str,
        expected: &StoredOAuthTokens,
    ) -> Result<()> {
        let _store_lock = match self.backend {
            Backend::File => Some(OAuthStoreLock::acquire_for_write(home, OAuthStore::File)?),
            Backend::Keyring(AuthKeyringBackendKind::Secrets) => Some(
                OAuthStoreLock::acquire_for_write(home, OAuthStore::Secrets)?,
            ),
            Backend::Keyring(AuthKeyringBackendKind::Direct) => None,
        };
        let mut file_key = None;
        let current = match self.backend {
            Backend::File => load_oauth_tokens_from_file_with_lock_held(home, server_name, url)?
                .map(|(key, tokens)| {
                    file_key = Some(key);
                    tokens
                }),
            Backend::Keyring(AuthKeyringBackendKind::Secrets) => {
                load_oauth_tokens_from_secrets_keyring_with_lock_held(
                    home,
                    keyring_store,
                    server_name,
                    url,
                )?
            }
            Backend::Keyring(AuthKeyringBackendKind::Direct) => load_oauth_tokens_from_keyring(
                home,
                keyring_store,
                AuthKeyringBackendKind::Direct,
                server_name,
                url,
            )?,
        };
        if normalized_oauth_credentials(current.as_ref())
            != normalized_oauth_credentials(Some(expected))
        {
            return Ok(());
        }
        let mut retired = expected.clone();
        retired.token_response.0.set_refresh_token(None);
        match self.backend {
            Backend::File => {
                let mut store =
                    read_fallback_file_unlocked(home)?.context("OAuth file disappeared")?;
                // Reuse the key we compared: another binary may compute a different key.
                let key = file_key.context("missing loaded OAuth file key")?;
                store
                    .get_mut(&key)
                    .context("OAuth file entry disappeared")?
                    .refresh_token = None;
                write_fallback_file(home, &store)
            }
            Backend::Keyring(AuthKeyringBackendKind::Secrets) => {
                let serialized =
                    serde_json::to_string(&retired).context("failed to serialize OAuth tokens")?;
                save_oauth_tokens_to_secrets_keyring_with_lock_held(
                    home,
                    keyring_store,
                    server_name,
                    &retired,
                    &serialized,
                )
            }
            Backend::Keyring(AuthKeyringBackendKind::Direct) => {
                save_oauth_tokens_to_direct_keyring(keyring_store, server_name, &retired)
            }
        }
    }

    /// Deletes credentials only from this already-resolved authority.
    pub(crate) fn delete<K: KeyringStore + Clone + 'static>(
        self,
        home: &Path,
        keyring_store: &K,
        server_name: &str,
        url: &str,
    ) -> Result<bool> {
        match self.backend {
            Backend::File => compute_store_key(server_name, url)
                .and_then(|key| delete_oauth_tokens_from_file(home, &key)),
            Backend::Keyring(AuthKeyringBackendKind::Direct) => {
                delete_oauth_tokens_from_direct_keyring(keyring_store, server_name, url)
            }
            Backend::Keyring(AuthKeyringBackendKind::Secrets) => {
                delete_oauth_tokens_from_secrets_keyring(home, keyring_store, server_name, url)
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct ResolvedOAuthTokens {
    pub(crate) tokens: StoredOAuthTokens,
    pub(crate) store: ResolvedOAuthCredentialStore,
}

pub(crate) fn resolve_oauth_tokens_from_store_policy<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
    server_name: &str,
    url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<Option<ResolvedOAuthTokens>> {
    let file = |tokens| ResolvedOAuthTokens {
        tokens,
        store: ResolvedOAuthCredentialStore::file(),
    };
    let keyring = |tokens| ResolvedOAuthTokens {
        tokens,
        store: ResolvedOAuthCredentialStore::keyring(keyring_backend_kind),
    };
    match store_mode {
        OAuthCredentialsStoreMode::Auto => {
            // Auto remains keyring-first at lifecycle startup. The returned source is then pinned
            // by the client transport recipe and OAuth persistor so retries, recovery, and
            // refresh work cannot hot-switch stores. Different processes can still resolve Auto
            // to different stores when keyring availability differs; solving that needs durable
            // backend selection, which the source also leaves open.
            match load_oauth_tokens_from_keyring(
                home,
                keyring_store,
                keyring_backend_kind,
                server_name,
                url,
            ) {
                Ok(Some(tokens)) => Ok(Some(keyring(tokens))),
                Ok(None) => Ok(load_oauth_tokens_from_file(home, server_name, url)?.map(file)),
                // Auto may fall back when the keyring backend is unavailable, but a Secrets
                // aggregate-lock failure means authority may be changing. Consulting File in
                // that state could replay credentials hidden behind a newer Secrets entry.
                Err(OAuthKeyringLoadError::StoreLock(error)) => Err(error.into()),
                Err(error) => Ok(load_oauth_tokens_from_file(home, server_name, url)
                    .with_context(|| format!("failed to read OAuth tokens from keyring: {error}"))?
                    .map(file)),
            }
        }
        OAuthCredentialsStoreMode::File => {
            Ok(load_oauth_tokens_from_file(home, server_name, url)?.map(file))
        }
        OAuthCredentialsStoreMode::Keyring => Ok(load_oauth_tokens_from_keyring(
            home,
            keyring_store,
            keyring_backend_kind,
            server_name,
            url,
        )
        .map_err(anyhow::Error::from)
        .context("failed to read OAuth tokens from keyring")?
        .map(keyring)),
    }
}

pub(crate) fn try_resolve_oauth_tokens_from_store_policy<K: KeyringStore + Clone + 'static>(
    home: &Path,
    keyring_store: &K,
    server_name: &str,
    url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
) -> Result<Option<ResolvedOAuthTokens>> {
    let load = |store: ResolvedOAuthCredentialStore| {
        store
            .try_load(home, keyring_store, server_name, url)
            .map(|tokens| tokens.map(|tokens| ResolvedOAuthTokens { tokens, store }))
    };
    let keyring = ResolvedOAuthCredentialStore::keyring(keyring_backend_kind);
    match store_mode {
        OAuthCredentialsStoreMode::File => load(ResolvedOAuthCredentialStore::file()),
        OAuthCredentialsStoreMode::Keyring => load(keyring),
        OAuthCredentialsStoreMode::Auto => match load(keyring) {
            Ok(Some(tokens)) => Ok(Some(tokens)),
            Ok(None) => load(ResolvedOAuthCredentialStore::file()),
            Err(error) if error.downcast_ref::<OAuthStoreLockFailure>().is_some() => Err(error),
            Err(error) => load(ResolvedOAuthCredentialStore::file())
                .with_context(|| format!("failed to read OAuth tokens from keyring: {error}")),
        },
    }
}
