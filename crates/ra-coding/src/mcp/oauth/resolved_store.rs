// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Resolves the configured MCP OAuth store and pins that concrete source for one client lifecycle.
//!
//! The source also records storage metrics against the originating client; those come from its
//! `OTel` instrumentation and are omitted with it. Refresh-token retirement and refresh-persistence
//! belong to the refresh transaction and arrive with it.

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
use super::load_oauth_tokens_from_file;
use super::load_oauth_tokens_from_file_with_lock_held;
use super::load_oauth_tokens_from_keyring;
use super::load_oauth_tokens_from_secrets_keyring_with_lock_held;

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
    #[cfg_attr(
        not(feature = "test-api"),
        expect(
            dead_code,
            reason = "The refresh transaction rereads through the pinned store."
        )
    )]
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
