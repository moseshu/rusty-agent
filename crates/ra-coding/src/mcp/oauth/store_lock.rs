// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Cross-process serialization for MCP OAuth stores shared by multiple credentials.
//!
//! File and Secrets each keep credentials for multiple MCP servers in one aggregate document.
//! Writers hold an exclusive lock across the complete read-modify-write operation. Readers share
//! the same lock so concurrent MCP startup and status checks do not serialize behind one another.
//! Direct keyring entries are already stored independently per credential and do not use this lock.

use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

const OAUTH_LOCK_DIR: &str = "mcp-oauth-locks";
const STORE_LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_mins(1);
const STORE_LOCK_RETRY_SLEEP: Duration = Duration::from_millis(50);
// Tests listen for this event so they prove a contender reached the real WouldBlock branch.
pub(super) const LOCK_CONTENTION_EVENT_TARGET: &str =
    "ra_coding::mcp::oauth::store_lock::contention";

#[derive(Clone, Copy, Debug)]
pub(super) enum OAuthStore {
    File,
    Secrets,
}

impl OAuthStore {
    fn lock_filename(self) -> &'static str {
        match self {
            Self::File => "file-store.lock",
            Self::Secrets => "secrets-store.lock",
        }
    }
}

impl std::fmt::Display for OAuthStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File => f.write_str("fallback file"),
            Self::Secrets => f.write_str("encrypted secrets"),
        }
    }
}

/// Serializes one complete operation on an aggregate OAuth credential store.
pub(super) struct OAuthStoreLock {
    _file: File,
}

#[derive(Clone, Copy, Debug)]
enum OAuthStoreLockMode {
    Shared,
    Exclusive,
}

impl OAuthStoreLock {
    pub(super) fn acquire_for_write(
        home: &Path,
        store: OAuthStore,
    ) -> Result<Self, OAuthStoreLockFailure> {
        Self::acquire_with_timeout(
            home,
            store,
            STORE_LOCK_ACQUIRE_TIMEOUT,
            OAuthStoreLockMode::Exclusive,
        )
    }

    pub(super) fn acquire_for_read(
        home: &Path,
        store: OAuthStore,
    ) -> Result<Self, OAuthStoreLockFailure> {
        Self::acquire_with_timeout(
            home,
            store,
            STORE_LOCK_ACQUIRE_TIMEOUT,
            OAuthStoreLockMode::Shared,
        )
    }

    pub(super) fn try_acquire_for_read(
        home: &Path,
        store: OAuthStore,
    ) -> Result<Self, OAuthStoreLockFailure> {
        Self::acquire_with_timeout(home, store, Duration::ZERO, OAuthStoreLockMode::Shared)
    }

    fn acquire_with_timeout(
        home: &Path,
        store: OAuthStore,
        acquire_timeout: Duration,
        mode: OAuthStoreLockMode,
    ) -> Result<Self, OAuthStoreLockFailure> {
        // This lock intentionally follows the existing local File/Secrets credential-store
        // authority, which lives in the product home. If an embedder has no local
        // home/filesystem authority those stores already cannot operate. A future
        // provider-backed credential store should provide its own matching lock authority
        // instead of using this local path.
        Self::acquire_in_with_mode(home, store, acquire_timeout, mode)
    }

    fn acquire_in_with_mode(
        codex_home: &Path,
        store: OAuthStore,
        acquire_timeout: Duration,
        mode: OAuthStoreLockMode,
    ) -> Result<Self, OAuthStoreLockFailure> {
        let path = oauth_store_lock_path(codex_home, store);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| OAuthStoreLockFailure::CreateDir {
                store,
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|source| OAuthStoreLockFailure::Open {
                store,
                path: path.clone(),
                source,
            })?;
        let started = Instant::now();
        let mut reported_contention = false;

        loop {
            let result = match mode {
                OAuthStoreLockMode::Shared => file.try_lock_shared(),
                OAuthStoreLockMode::Exclusive => file.try_lock(),
            };
            match result {
                Ok(()) => return Ok(Self { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) if started.elapsed() >= acquire_timeout => {
                    return Err(OAuthStoreLockFailure::Timeout {
                        store,
                        path,
                        acquire_timeout,
                    });
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    if !reported_contention {
                        tracing::debug!(
                            target: LOCK_CONTENTION_EVENT_TARGET,
                            store = %store,
                            lock_path = %path.display(),
                            "waiting for another process to finish updating MCP OAuth store state"
                        );
                        reported_contention = true;
                    }
                    std::thread::sleep(STORE_LOCK_RETRY_SLEEP.min(acquire_timeout));
                }
                Err(error) => {
                    return Err(OAuthStoreLockFailure::Lock {
                        store,
                        path,
                        source: io::Error::from(error),
                    });
                }
            }
        }
    }
}

/// Auto may fall back when the configured keyring backend is unavailable, but it must surface a
/// lock failure. Falling back while another process owns the aggregate-store lock could leave the
/// newer credential in File while a stale Secrets entry remains preferred.
#[derive(Debug, thiserror::Error)]
pub(super) enum OAuthStoreLockFailure {
    #[error("failed to create MCP OAuth {store} aggregate-store lock directory {}", path.display())]
    CreateDir {
        store: OAuthStore,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to open MCP OAuth {store} aggregate-store lock {}", path.display())]
    Open {
        store: OAuthStore,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(
        "timed out after {acquire_timeout:?} waiting for MCP OAuth {store} aggregate-store lock {}",
        path.display()
    )]
    Timeout {
        store: OAuthStore,
        path: PathBuf,
        acquire_timeout: Duration,
    },
    #[error("failed to lock MCP OAuth {store} aggregate-store lock {}", path.display())]
    Lock {
        store: OAuthStore,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

fn oauth_store_lock_path(codex_home: &Path, store: OAuthStore) -> PathBuf {
    codex_home.join(OAUTH_LOCK_DIR).join(store.lock_filename())
}

/// Lock primitives exposed to the separate test workspace.
#[cfg(feature = "test-api")]
pub(super) mod test_api {
    #![allow(missing_docs, reason = "Test-only access to the aggregate-store lock.")]
    use std::path::Path;
    use std::time::Duration;

    /// Aggregate credential document guarded by a store lock.
    #[derive(Clone, Copy, Debug)]
    pub enum OAuthStoreKind {
        File,
        Secrets,
    }

    /// Lock mode used when acquiring an aggregate-store lock.
    #[derive(Clone, Copy, Debug)]
    pub enum OAuthStoreLockKind {
        Shared,
        Exclusive,
    }

    /// Held aggregate-store lock. Dropping it releases the lock.
    pub struct HeldOAuthStoreLock(
        #[allow(dead_code, reason = "Held for its drop.")] super::OAuthStoreLock,
    );

    pub const STORE_LOCK_CONTENTION_EVENT_TARGET: &str = super::LOCK_CONTENTION_EVENT_TARGET;

    fn store(kind: OAuthStoreKind) -> super::OAuthStore {
        match kind {
            OAuthStoreKind::File => super::OAuthStore::File,
            OAuthStoreKind::Secrets => super::OAuthStore::Secrets,
        }
    }

    /// Acquires a lock under `home`. A timeout failure reports `Err(true)`; other failures
    /// report `Err(false)`.
    pub fn acquire_store_lock_in(
        home: &Path,
        kind: OAuthStoreKind,
        acquire_timeout: Duration,
        mode: OAuthStoreLockKind,
    ) -> Result<HeldOAuthStoreLock, bool> {
        let mode = match mode {
            OAuthStoreLockKind::Shared => super::OAuthStoreLockMode::Shared,
            OAuthStoreLockKind::Exclusive => super::OAuthStoreLockMode::Exclusive,
        };
        super::OAuthStoreLock::acquire_in_with_mode(home, store(kind), acquire_timeout, mode)
            .map(HeldOAuthStoreLock)
            .map_err(|error| matches!(error, super::OAuthStoreLockFailure::Timeout { .. }))
    }

    /// Acquires the writer lock under `home` with the production timeout.
    pub fn acquire_store_lock_for_write(
        home: &Path,
        kind: OAuthStoreKind,
    ) -> anyhow::Result<HeldOAuthStoreLock> {
        Ok(HeldOAuthStoreLock(
            super::OAuthStoreLock::acquire_for_write(home, store(kind))?,
        ))
    }
}
