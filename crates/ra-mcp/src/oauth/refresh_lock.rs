// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Cross-process serialization for one MCP OAuth credential's refresh transaction.
//!
//! The guard is intentionally acquired before the authoritative credential reread and retained
//! through provider refresh and persistence. This prevents two processes from replaying the same
//! rotating refresh token or observing a partially persisted transaction.

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use sha2::Digest;
use sha2::Sha256;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::path::Path;
use std::time::Duration;
use tokio::time::sleep;
use tokio::time::timeout;

const REFRESH_LOCK_DIR: &str = "mcp-oauth-locks";
const REFRESH_LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_mins(/*mins*/ 1);
const REFRESH_LOCK_RETRY_SLEEP: Duration = Duration::from_millis(/*millis*/ 50);
// Keep this internal target stable so diagnostics and cross-process tests can distinguish actual
// WouldBlock contention from a contender that merely started late and observed persisted tokens.
const LOCK_CONTENTION_EVENT_TARGET: &str = "ra_mcp::oauth::refresh_lock::contention";

pub(crate) struct RefreshCredentialLock {
    _file: File,
}

impl RefreshCredentialLock {
    pub(crate) async fn acquire_for_server(
        home: &Path,
        server_name: &str,
        url: &str,
    ) -> Result<Self> {
        let store_key = super::compute_store_key(server_name, url)?;
        Self::acquire_in(home, &store_key, REFRESH_LOCK_ACQUIRE_TIMEOUT)
            .await
            .with_context(|| format!("failed to acquire OAuth credential lock for {server_name}"))
    }

    async fn acquire_in(home: &Path, store_key: &str, acquire_timeout: Duration) -> Result<Self> {
        // Scope coordination to the product home alongside File and Secrets state. Direct keyring
        // coordination across homes needs a separate cross-platform rendezvous, which the
        // source has not defined either.
        let mut hasher = Sha256::new();
        hasher.update(store_key.as_bytes());
        let path = home
            .join(REFRESH_LOCK_DIR)
            .join(format!("{:x}.lock", hasher.finalize()));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("failed to open OAuth refresh lock {}", path.display()))?;

        // Bound every contender, but keep the acquired lock for the full provider request and
        // persistence transaction. Releasing it while awaiting the provider would allow concurrent
        // use of a rotating refresh token.
        let mut reported_contention = false;
        timeout(acquire_timeout, async {
            loop {
                match file.try_lock() {
                    Ok(()) => return Ok(()),
                    Err(std::fs::TryLockError::WouldBlock) => {
                        if !reported_contention {
                            tracing::debug!(
                                target: LOCK_CONTENTION_EVENT_TARGET,
                                lock_path = %path.display(),
                                "waiting for another process to finish refreshing MCP OAuth credentials"
                            );
                            reported_contention = true;
                        }
                        sleep(REFRESH_LOCK_RETRY_SLEEP).await;
                    }
                    Err(error) => return Err(std::io::Error::from(error)),
                }
            }
        })
        .await
        .map_err(|_| {
            anyhow!(
                "timed out after {acquire_timeout:?} waiting for OAuth refresh lock {}",
                path.display()
            )
        })?
        .with_context(|| format!("failed to lock OAuth refresh lock {}", path.display()))?;

        Ok(Self { _file: file })
    }
}

/// Lock acquisition exposed to the separate test workspace.
#[cfg(feature = "test-api")]
pub(super) mod test_api {
    #![allow(missing_docs, reason = "Test-only access to the credential lock.")]
    use std::path::Path;
    use std::time::Duration;

    /// Log target emitted after a refresh contender reaches the lock.
    pub const REFRESH_LOCK_CONTENTION_EVENT_TARGET: &str = super::LOCK_CONTENTION_EVENT_TARGET;

    /// Held per-credential lock. Dropping it releases the lock.
    pub struct HeldRefreshCredentialLock(
        #[allow(dead_code, reason = "Held for its drop.")] super::RefreshCredentialLock,
    );

    pub async fn acquire_refresh_lock_in(
        home: &Path,
        store_key: &str,
        acquire_timeout: Duration,
    ) -> anyhow::Result<HeldRefreshCredentialLock> {
        super::RefreshCredentialLock::acquire_in(home, store_key, acquire_timeout)
            .await
            .map(HeldRefreshCredentialLock)
    }
}
