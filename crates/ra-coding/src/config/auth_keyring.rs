// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Keyring backend selection for product-owned credentials.
//!
//! The source also builds the account login configuration here. Account sign-in is out of
//! scope, so only the backend selection used by MCP OAuth credential storage remains.

use ra_config::AuthKeyringBackendKind;
use ra_config::Feature;

use super::product::Config;

impl Config {
    /// Selects encrypted secrets storage when `secret_auth_storage` is enabled, otherwise direct
    /// OS keyring entries.
    #[must_use]
    pub fn auth_keyring_backend_kind(&self) -> AuthKeyringBackendKind {
        auth_keyring_backend_kind_from_secret_auth_storage(
            self.features.enabled(Feature::SecretAuthStorage),
        )
    }
}

fn auth_keyring_backend_kind_from_secret_auth_storage(
    secret_auth_storage_enabled: bool,
) -> AuthKeyringBackendKind {
    if secret_auth_storage_enabled {
        AuthKeyringBackendKind::Secrets
    } else {
        AuthKeyringBackendKind::Direct
    }
}
