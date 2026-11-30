//! MCP OAuth credential storage: store policy, fallback File, encrypted secrets and locks.
//!
//! Ported from the source's `oauth.rs`, `oauth/tests/store_lock_tests.rs` and
//! `oauth/refresh_lock_tests.rs`. Every test passes its own private product home and uses an
//! in-memory keyring.

mod mcp_oauth_support;

use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Result;
use keyring::Error as KeyringError;
use mcp_oauth_support::TempHome;
use mcp_oauth_support::assert_tokens_match_without_expiry;
use mcp_oauth_support::sample_tokens;
use oauth2::AccessToken;
use oauth2::RefreshToken;
use oauth2::TokenResponse;
use pretty_assertions::assert_eq;
use ra_coding::mcp::oauth::StoredOAuthCredentialSnapshot;
use ra_coding::mcp::oauth::StoredOAuthTokens;
use ra_coding::mcp::oauth::stored_oauth_credential_snapshot;
use ra_coding::mcp::oauth::stored_oauth_credentials;
use ra_coding::mcp::oauth::test_api;
use ra_coding::mcp::oauth::test_api::OAuthStoreKind;
use ra_coding::mcp::oauth::test_api::OAuthStoreLockKind;
use ra_coding::mcp::oauth::test_api::ResolvedStore;
use ra_config::AuthKeyringBackendKind;
use ra_config::OAuthCredentialsStoreMode;
use ra_keyring_store::KeyringStore;
use ra_keyring_store::tests::MockKeyringStore;
use ra_secrets::LocalSecretsNamespace;
use ra_secrets::SecretScope;
use ra_secrets::SecretsBackendKind;
use ra_secrets::SecretsManager;
use ra_secrets::compute_keyring_account;
use tracing::Event;
use tracing::Id;
use tracing::Metadata;
use tracing::Subscriber;
use tracing::span::Attributes;
use tracing::span::Record;
use tracing::subscriber::Interest;

const KEYRING_SERVICE: &str = test_api::KEYRING_SERVICE;

fn secrets_manager(home: &std::path::Path, store: &MockKeyringStore) -> SecretsManager {
    SecretsManager::new_with_keyring_store_and_namespace(
        home.to_path_buf(),
        SecretsBackendKind::Local,
        Arc::new(store.clone()),
        LocalSecretsNamespace::McpOAuth,
    )
}

#[test]
fn stored_oauth_credentials_ignore_derived_expiration_and_track_token_changes() -> Result<()> {
    let env = TempHome::new();
    let mut tokens = sample_tokens();
    let credentials = test_api::normalized_oauth_credentials(Some(&tokens));
    tokens
        .token_response
        .0
        .set_expires_in(Some(&Duration::from_secs(1)));
    assert_eq!(
        credentials,
        test_api::normalized_oauth_credentials(Some(&tokens))
    );
    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;
    assert_eq!(
        credentials,
        stored_oauth_credentials(
            env.path(),
            &tokens.server_name,
            &tokens.url,
            OAuthCredentialsStoreMode::File,
            AuthKeyringBackendKind::Direct,
        )?
    );

    tokens
        .token_response
        .0
        .set_access_token(AccessToken::new("new-access-token".to_string()));
    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;
    assert_ne!(
        credentials,
        stored_oauth_credentials(
            env.path(),
            &tokens.server_name,
            &tokens.url,
            OAuthCredentialsStoreMode::File,
            AuthKeyringBackendKind::Direct,
        )?
    );
    Ok(())
}

#[test]
fn resolve_oauth_tokens_from_store_policy_uses_keyring_when_available() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    let tokens = sample_tokens();
    let expected = tokens.clone();
    let serialized = serde_json::to_string(&tokens)?;
    let key = test_api::compute_store_key(&tokens.server_name, &tokens.url)?;
    store.save(KEYRING_SERVICE, &key, &serialized)?;

    let (resolved, resolved_store) = test_api::resolve_oauth_tokens_from_store_policy(
        env.path(),
        &store,
        &tokens.server_name,
        &tokens.url,
        OAuthCredentialsStoreMode::Auto,
        AuthKeyringBackendKind::Direct,
    )?
    .expect("tokens should load from keyring");
    assert_eq!(
        resolved_store,
        ResolvedStore::Keyring(AuthKeyringBackendKind::Direct)
    );
    assert_tokens_match_without_expiry(&resolved, &expected);
    Ok(())
}

#[test]
fn load_oauth_tokens_falls_back_when_missing_in_keyring() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    let tokens = sample_tokens();
    let expected = tokens.clone();

    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;

    let (resolved, resolved_store) = test_api::resolve_oauth_tokens_from_store_policy(
        env.path(),
        &store,
        &tokens.server_name,
        &tokens.url,
        OAuthCredentialsStoreMode::Auto,
        AuthKeyringBackendKind::Direct,
    )?
    .expect("tokens should load from fallback");
    assert_eq!(resolved_store, ResolvedStore::File);
    assert_tokens_match_without_expiry(&resolved, &expected);
    Ok(())
}

#[test]
fn load_oauth_tokens_falls_back_when_keyring_errors() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    let tokens = sample_tokens();
    let expected = tokens.clone();
    let key = test_api::compute_store_key(&tokens.server_name, &tokens.url)?;
    store.set_error(&key, KeyringError::Invalid("error".into(), "load".into()));

    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;

    let (resolved, resolved_store) = test_api::resolve_oauth_tokens_from_store_policy(
        env.path(),
        &store,
        &tokens.server_name,
        &tokens.url,
        OAuthCredentialsStoreMode::Auto,
        AuthKeyringBackendKind::Direct,
    )?
    .expect("tokens should load from fallback");
    assert_eq!(resolved_store, ResolvedStore::File);
    assert_tokens_match_without_expiry(&resolved, &expected);
    Ok(())
}

#[test]
fn exact_store_operations_do_not_adopt_or_mutate_the_other_store() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    let file_tokens = sample_tokens();
    let mut keyring_tokens = file_tokens.clone();
    keyring_tokens
        .token_response
        .0
        .set_access_token(AccessToken::new("keyring-access-token".to_string()));

    test_api::save_oauth_tokens_to_file(env.path(), &file_tokens)?;
    let fallback_path = test_api::fallback_file_path(env.path());
    let fallback_before = fs::read(&fallback_path)?;
    test_api::save_oauth_tokens_with_keyring(
        env.path(),
        &store,
        AuthKeyringBackendKind::Direct,
        &keyring_tokens.server_name,
        &keyring_tokens,
    )?;

    assert_eq!(fs::read(fallback_path)?, fallback_before);
    let loaded = test_api::load_from_resolved_store(
        env.path(),
        ResolvedStore::Keyring(AuthKeyringBackendKind::Direct),
        &store,
        &keyring_tokens.server_name,
        &keyring_tokens.url,
    )?
    .expect("tokens should load from the selected keyring store");
    assert_tokens_match_without_expiry(&loaded, &keyring_tokens);
    Ok(())
}

#[test]
fn save_oauth_tokens_prefers_keyring_when_available() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    let tokens = sample_tokens();
    let key = test_api::compute_store_key(&tokens.server_name, &tokens.url)?;

    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;

    test_api::save_oauth_tokens_with_keyring_with_fallback_to_file(
        env.path(),
        &store,
        AuthKeyringBackendKind::Direct,
        &tokens.server_name,
        &tokens,
    )?;

    let fallback_path = test_api::fallback_file_path(env.path());
    assert!(!fallback_path.exists(), "fallback file should be removed");
    let stored = store.saved_value(&key).expect("value saved to keyring");
    assert_eq!(serde_json::from_str::<StoredOAuthTokens>(&stored)?, tokens);
    Ok(())
}

#[test]
fn save_oauth_tokens_writes_fallback_when_keyring_fails() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    let tokens = sample_tokens();
    let key = test_api::compute_store_key(&tokens.server_name, &tokens.url)?;
    store.set_error(&key, KeyringError::Invalid("error".into(), "save".into()));

    test_api::save_oauth_tokens_with_keyring_with_fallback_to_file(
        env.path(),
        &store,
        AuthKeyringBackendKind::Direct,
        &tokens.server_name,
        &tokens,
    )?;

    let fallback_path = test_api::fallback_file_path(env.path());
    assert!(fallback_path.exists(), "fallback file should be created");
    let saved = test_api::read_fallback_entries(env.path())?.expect("fallback file should load");
    let (_, server_name, server_url, client_id, access_token) = saved
        .into_iter()
        .find(|(stored_key, ..)| stored_key == &key)
        .expect("entry for key");
    assert_eq!(server_name, tokens.server_name);
    assert_eq!(server_url, tokens.url);
    assert_eq!(client_id, tokens.client_id);
    assert_eq!(
        access_token,
        tokens.token_response.0.access_token().secret().as_str()
    );
    assert!(store.saved_value(&key).is_none());
    Ok(())
}

#[cfg(unix)]
#[test]
fn fallback_file_is_private_at_creation() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "RA_TEST_OAUTH_PERMISSIVE_UMASK";

    if std::env::var_os(CHILD).is_none() {
        // Change umask only in the child running this one test.
        let status = Command::new("/bin/sh")
            .args(["-c", "umask 000; exec \"$@\"", "sh"])
            .arg(std::env::current_exe()?)
            .args(["--exact", "fallback_file_is_private_at_creation"])
            .env(CHILD, "1")
            .status()?;
        anyhow::ensure!(status.success(), "creation-permissions test failed");
        return Ok(());
    }

    let env = TempHome::new();
    let path = test_api::fallback_file_path(env.path());
    let file = test_api::open_fallback_file_for_write(&path)?;
    assert_eq!(file.metadata()?.permissions().mode() & 0o777, 0o600);
    Ok(())
}

#[test]
fn fallback_file_updates_the_existing_file() -> Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let env = TempHome::new();
    test_api::save_oauth_tokens_to_file(env.path(), &sample_tokens())?;
    let path = test_api::fallback_file_path(env.path());
    let original = env.path().join("original-file");
    fs::hard_link(&path, &original)?;
    #[cfg(unix)]
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;

    let expected = test_api::rewrite_fallback_access_tokens(env.path(), "new")?;

    assert_eq!(
        [fs::read(original)?, fs::read(&path)?],
        [expected.clone(), expected]
    );
    #[cfg(unix)]
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    Ok(())
}

#[cfg(any(unix, windows))]
#[test]
fn fallback_file_write_does_not_follow_symlinks() -> Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file as symlink;

    let env = TempHome::new();
    let path = test_api::fallback_file_path(env.path());
    let target = env.path().join("symlink-target");
    fs::write(&target, "synthetic credentials")?;
    let linked = symlink(&target, &path);
    #[cfg(windows)]
    if linked
        .as_ref()
        .is_err_and(|error| error.raw_os_error() == Some(1314))
    {
        eprintln!("Skipping symlink test: Windows symlink privilege unavailable");
        return Ok(());
    }
    linked?;

    assert!(test_api::open_fallback_file_for_write(&path).is_err());

    assert_eq!(fs::read_to_string(target)?, "synthetic credentials");
    assert!(fs::symlink_metadata(path)?.file_type().is_symlink());
    Ok(())
}

#[test]
fn save_oauth_tokens_with_secrets_backend_writes_encrypted_storage() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    let tokens = sample_tokens();
    let key = test_api::compute_store_key(&tokens.server_name, &tokens.url)?;
    let serialized = serde_json::to_string(&tokens)?;
    store.save(KEYRING_SERVICE, &key, &serialized)?;
    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;

    test_api::save_oauth_tokens_with_keyring_with_fallback_to_file(
        env.path(),
        &store,
        AuthKeyringBackendKind::Secrets,
        &tokens.server_name,
        &tokens,
    )?;

    let manager = secrets_manager(env.path(), &store);
    let secret_name = test_api::compute_secret_name(&tokens.server_name, &tokens.url)?;
    let stored = manager
        .get(&SecretScope::Global, &secret_name)?
        .expect("tokens should be saved to encrypted storage");
    assert_eq!(serde_json::from_str::<StoredOAuthTokens>(&stored)?, tokens);
    assert_eq!(store.saved_value(&key), Some(serialized));
    assert!(env.path().join("secrets").join("mcp_oauth.age").exists());
    assert!(!env.path().join("secrets").join("local.age").exists());
    assert!(!test_api::fallback_file_path(env.path()).exists());
    Ok(())
}

#[test]
fn load_oauth_tokens_with_secrets_backend_reads_encrypted_storage() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    let tokens = sample_tokens();
    let expected = tokens.clone();

    test_api::save_oauth_tokens_with_keyring(
        env.path(),
        &store,
        AuthKeyringBackendKind::Secrets,
        &tokens.server_name,
        &tokens,
    )?;

    let loaded = test_api::load_oauth_tokens_from_keyring(
        env.path(),
        &store,
        AuthKeyringBackendKind::Secrets,
        &tokens.server_name,
        &tokens.url,
    )?
    .expect("tokens should load from encrypted storage");
    assert_tokens_match_without_expiry(&loaded, &expected);
    Ok(())
}

#[test]
fn load_oauth_tokens_with_secrets_backend_ignores_direct_entry() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    let tokens = sample_tokens();
    let key = test_api::compute_store_key(&tokens.server_name, &tokens.url)?;
    let serialized = serde_json::to_string(&tokens)?;
    store.save(KEYRING_SERVICE, &key, &serialized)?;

    let loaded = test_api::load_oauth_tokens_from_keyring(
        env.path(),
        &store,
        AuthKeyringBackendKind::Secrets,
        &tokens.server_name,
        &tokens.url,
    )?;

    assert!(loaded.is_none());
    Ok(())
}

#[test]
fn save_oauth_tokens_with_secrets_backend_falls_back_to_file_when_keyring_fails() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    store.set_error(
        &compute_keyring_account(env.path(), LocalSecretsNamespace::McpOAuth),
        KeyringError::Invalid("error".into(), "save".into()),
    );
    let tokens = sample_tokens();

    test_api::save_oauth_tokens_with_keyring_with_fallback_to_file(
        env.path(),
        &store,
        AuthKeyringBackendKind::Secrets,
        &tokens.server_name,
        &tokens,
    )?;

    let saved = test_api::read_fallback_entries(env.path())?.expect("fallback file should load");
    let key = test_api::compute_store_key(&tokens.server_name, &tokens.url)?;
    assert!(saved.iter().any(|(stored_key, ..)| stored_key == &key));
    Ok(())
}

#[test]
fn delete_oauth_tokens_with_secrets_backend_removes_secrets_and_file() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    let tokens = sample_tokens();
    let serialized = serde_json::to_string(&tokens)?;
    let key = test_api::compute_store_key(&tokens.server_name, &tokens.url)?;
    store.save(KEYRING_SERVICE, &key, &serialized)?;
    test_api::save_oauth_tokens_with_keyring(
        env.path(),
        &store,
        AuthKeyringBackendKind::Secrets,
        &tokens.server_name,
        &tokens,
    )?;
    store.save(KEYRING_SERVICE, &key, &serialized)?;
    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;

    let removed = test_api::delete_oauth_tokens_from_keyring_and_file(
        env.path(),
        &store,
        OAuthCredentialsStoreMode::Auto,
        AuthKeyringBackendKind::Secrets,
        &tokens.server_name,
        &tokens.url,
    )?;

    let manager = secrets_manager(env.path(), &store);
    let secret_name = test_api::compute_secret_name(&tokens.server_name, &tokens.url)?;
    assert!(removed);
    assert!(manager.get(&SecretScope::Global, &secret_name)?.is_none());
    assert!(store.saved_value(&key).is_none());
    assert!(!test_api::fallback_file_path(env.path()).exists());
    Ok(())
}

#[test]
fn delete_oauth_tokens_removes_all_storage() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    let tokens = sample_tokens();
    let serialized = serde_json::to_string(&tokens)?;
    let key = test_api::compute_store_key(&tokens.server_name, &tokens.url)?;
    store.save(KEYRING_SERVICE, &key, &serialized)?;
    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;

    let removed = test_api::delete_oauth_tokens_from_keyring_and_file(
        env.path(),
        &store,
        OAuthCredentialsStoreMode::Auto,
        AuthKeyringBackendKind::Direct,
        &tokens.server_name,
        &tokens.url,
    )?;
    assert!(removed);
    assert!(!store.contains(&key));
    assert!(!test_api::fallback_file_path(env.path()).exists());
    Ok(())
}

#[test]
fn delete_oauth_tokens_file_mode_removes_keyring_only_entry() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    let tokens = sample_tokens();
    let serialized = serde_json::to_string(&tokens)?;
    let key = test_api::compute_store_key(&tokens.server_name, &tokens.url)?;
    store.save(KEYRING_SERVICE, &key, &serialized)?;
    assert!(store.contains(&key));

    let removed = test_api::delete_oauth_tokens_from_keyring_and_file(
        env.path(),
        &store,
        OAuthCredentialsStoreMode::Auto,
        AuthKeyringBackendKind::Direct,
        &tokens.server_name,
        &tokens.url,
    )?;
    assert!(removed);
    assert!(!store.contains(&key));
    assert!(!test_api::fallback_file_path(env.path()).exists());
    Ok(())
}

#[test]
fn delete_oauth_tokens_propagates_keyring_errors() -> Result<()> {
    let env = TempHome::new();
    let store = MockKeyringStore::default();
    let tokens = sample_tokens();
    let key = test_api::compute_store_key(&tokens.server_name, &tokens.url)?;
    store.set_error(&key, KeyringError::Invalid("error".into(), "delete".into()));
    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;

    let result = test_api::delete_oauth_tokens_from_keyring_and_file(
        env.path(),
        &store,
        OAuthCredentialsStoreMode::Auto,
        AuthKeyringBackendKind::Direct,
        &tokens.server_name,
        &tokens.url,
    );
    assert!(result.is_err());
    assert!(test_api::fallback_file_path(env.path()).exists());
    Ok(())
}

#[test]
fn refresh_expires_in_from_timestamp_restores_future_durations() {
    let mut tokens = sample_tokens();
    let expires_at = tokens.expires_at.expect("expires_at should be set");

    tokens.token_response.0.set_expires_in(None);
    test_api::refresh_expires_in_from_timestamp(&mut tokens);

    let actual = tokens
        .token_response
        .0
        .expires_in()
        .expect("expires_in should be restored")
        .as_secs();
    let expected = test_api::expires_in_from_timestamp(expires_at)
        .expect("expires_at should still be in the future");
    let diff = actual.abs_diff(expected);
    assert!(diff <= 1, "expires_in drift too large: diff={diff}");
}

#[test]
fn refresh_expires_in_from_timestamp_marks_expired_tokens() {
    let mut tokens = sample_tokens();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0));
    let expired_at = u64::try_from(now.as_millis()).expect("current time fits in u64");
    tokens.expires_at = Some(expired_at.saturating_sub(1000));

    let duration = Duration::from_secs(600);
    tokens.token_response.0.set_expires_in(Some(&duration));

    test_api::refresh_expires_in_from_timestamp(&mut tokens);

    assert_eq!(tokens.token_response.0.expires_in(), Some(Duration::ZERO));
}

#[test]
fn oauth_tokens_are_usable_when_expiry_is_unknown() {
    let mut tokens = sample_tokens();
    tokens.expires_at = None;
    tokens.token_response.0.set_refresh_token(None);

    assert!(test_api::oauth_tokens_are_usable(&tokens));
}

#[test]
fn oauth_tokens_are_usable_when_unexpired_without_refresh_token() {
    let mut tokens = sample_tokens();
    tokens.token_response.0.set_refresh_token(None);

    assert!(test_api::oauth_tokens_are_usable(&tokens));
}

#[test]
fn oauth_tokens_are_usable_when_expired_but_refreshable() {
    let mut tokens = sample_tokens();
    tokens.expires_at = Some(0);

    assert!(test_api::oauth_tokens_are_usable(&tokens));
}

#[test]
fn oauth_tokens_are_not_usable_when_expired_and_unrefreshable() {
    let mut tokens = sample_tokens();
    tokens.expires_at = Some(0);
    tokens.token_response.0.set_refresh_token(None);

    assert!(!test_api::oauth_tokens_are_usable(&tokens));
}

#[test]
fn oauth_tokens_are_not_usable_when_near_expiry_and_unrefreshable() {
    let mut tokens = sample_tokens();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0));
    let now = u64::try_from(now.as_millis()).expect("current time fits in u64");
    tokens.expires_at = Some(now.saturating_add(test_api::REFRESH_SKEW_MILLIS - 1));
    tokens.token_response.0.set_refresh_token(None);

    assert!(!test_api::oauth_tokens_are_usable(&tokens));
}

#[test]
fn oauth_tokens_are_not_usable_when_client_id_is_blank() {
    let mut tokens = sample_tokens();
    tokens.client_id = " ".to_string();

    assert!(!test_api::oauth_tokens_are_usable(&tokens));
}

#[test]
fn oauth_tokens_are_not_usable_when_access_token_is_blank() {
    let mut tokens = sample_tokens();
    tokens
        .token_response
        .0
        .set_access_token(AccessToken::new(" ".to_string()));

    assert!(!test_api::oauth_tokens_are_usable(&tokens));
}

#[test]
fn oauth_tokens_are_not_usable_when_required_refresh_token_is_blank() {
    let mut tokens = sample_tokens();
    tokens.expires_at = Some(0);
    tokens
        .token_response
        .0
        .set_refresh_token(Some(RefreshToken::new(" ".to_string())));

    assert!(!test_api::oauth_tokens_are_usable(&tokens));
}

// Store-lock tests, ported from the source's `oauth/tests/store_lock_tests.rs`.

const STORE_LOCK_CONTENTION_EVENT_TARGET: &str = test_api::STORE_LOCK_CONTENTION_EVENT_TARGET;
// Contention is proven by the tracing event emitted after a real WouldBlock. Keep the timeout
// generous because it only bounds a failed test; it must not turn worker scheduling latency into
// a false failure on loaded CI hosts.
const STORE_LOCK_CONTENTION_EVENT_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 10);

#[test]
fn file_credentials_keep_repeated_local_prefixes_isolated() -> Result<()> {
    let env = TempHome::new();
    let config: ra_config::McpServerConfig = serde_json::from_value(serde_json::json!({
        "url": "https://example.test",
    }))?;
    let mut first = sample_tokens();
    first.server_name = config.oauth_credential_name("local:foo").into_owned();
    first.expires_at = None;
    first.token_response.0.set_expires_in(None);
    test_api::save_oauth_tokens_to_file(env.path(), &first)?;

    let second_name = config.oauth_credential_name("local:local:foo");
    assert_eq!(
        test_api::load_oauth_tokens_from_file(env.path(), &second_name, &first.url)?,
        None
    );

    let mut second = first.clone();
    second.server_name = second_name.into_owned();
    second
        .token_response
        .0
        .set_access_token(AccessToken::new("second-token".to_string()));
    test_api::save_oauth_tokens_to_file(env.path(), &second)?;

    for expected in [first, second] {
        assert_eq!(
            test_api::load_oauth_tokens_from_file(
                env.path(),
                &expected.server_name,
                &expected.url
            )?,
            Some(expected)
        );
    }
    Ok(())
}

#[test]
fn legacy_rmcp_oauth_keyring_credentials_remain_readable() -> Result<()> {
    let env = TempHome::new();
    let keyring_store = MockKeyringStore::default();
    let mut expected = sample_tokens();
    expected.expires_at = None;
    expected.token_response.0.set_expires_in(None);

    let serialized = serde_json::json!({
        "server_name": "test-server",
        "url": "https://example.test",
        "client_id": "client-id",
        "token_response": {
            "access_token": "access-token",
            "token_type": "Bearer",
            "refresh_token": "refresh-token",
            "scope": "scope-a scope-b",
        },
    })
    .to_string();
    let key = test_api::compute_store_key(&expected.server_name, &expected.url)?;
    keyring_store.save(KEYRING_SERVICE, &key, &serialized)?;

    let (resolved, resolved_store) = test_api::resolve_oauth_tokens_from_store_policy(
        env.path(),
        &keyring_store,
        &expected.server_name,
        &expected.url,
        OAuthCredentialsStoreMode::Auto,
        AuthKeyringBackendKind::Direct,
    )?
    .expect("OAuth credentials written before the rmcp upgrade should remain readable");

    assert_eq!(
        resolved_store,
        ResolvedStore::Keyring(AuthKeyringBackendKind::Direct)
    );
    // The legacy record carries no issuer.
    expected.issuer = None;
    assert_tokens_match_without_expiry(&resolved, &expected);
    assert!(test_api::oauth_tokens_are_usable(&resolved));
    Ok(())
}

const LOCK_HOLDER_CHILD_TEST: &str = "store_lock_is_released_when_holder_process_exits_child";
const LOCK_HOLDER_READY_PATH_ENV: &str = "RA_OAUTH_STORE_LOCK_CHILD_READY_PATH";
const LOCK_HOLDER_HOME_ENV: &str = "RA_OAUTH_STORE_LOCK_CHILD_HOME";

#[test]
fn store_lock_is_released_when_holder_process_exits() -> Result<()> {
    let env = TempHome::new();
    let ready_file = env.path().join("lock-holder-ready");
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--exact")
        .arg(LOCK_HOLDER_CHILD_TEST)
        .arg("--ignored")
        .env(LOCK_HOLDER_HOME_ENV, env.path())
        .env(LOCK_HOLDER_READY_PATH_ENV, &ready_file)
        .spawn()
        .context("spawn OAuth store lock holder test process")?;

    let test_result = (|| -> Result<()> {
        let started = Instant::now();
        while !ready_file.exists() {
            if started.elapsed() > Duration::from_secs(/*secs*/ 5) {
                anyhow::bail!("timed out waiting for child process to acquire OAuth store lock");
            }
            std::thread::sleep(Duration::from_millis(/*millis*/ 20));
        }

        let Err(timed_out) = test_api::acquire_store_lock_in(
            env.path(),
            OAuthStoreKind::File,
            Duration::from_millis(/*millis*/ 100),
            OAuthStoreLockKind::Exclusive,
        ) else {
            anyhow::bail!("live holder process should keep the OAuth store lock unavailable")
        };
        assert!(timed_out);

        child
            .kill()
            .context("kill OAuth store lock holder process")?;
        let status = child
            .wait()
            .context("wait for killed OAuth store lock holder process")?;
        assert!(!status.success());
        let _lock = test_api::acquire_store_lock_in(
            env.path(),
            OAuthStoreKind::File,
            Duration::from_secs(/*secs*/ 1),
            OAuthStoreLockKind::Exclusive,
        )
        .map_err(|_| anyhow::anyhow!("the lock should be free after its holder exits"))?;
        Ok(())
    })();

    if let Ok(None) = child.try_wait() {
        let _ = child.kill();
        let _ = child.wait();
    }

    test_result
}

#[test]
#[ignore = "child process for store_lock_is_released_when_holder_process_exits"]
fn store_lock_is_released_when_holder_process_exits_child() -> Result<()> {
    let (Some(ready_file), Some(home)) = (
        std::env::var_os(LOCK_HOLDER_READY_PATH_ENV).map(std::path::PathBuf::from),
        std::env::var_os(LOCK_HOLDER_HOME_ENV).map(std::path::PathBuf::from),
    ) else {
        return Ok(());
    };
    let _lock = test_api::acquire_store_lock_for_write(&home, OAuthStoreKind::File)?;
    std::fs::write(ready_file, b"ready")?;
    loop {
        std::thread::sleep(Duration::from_secs(/*secs*/ 60));
    }
}

#[test]
fn auto_save_secrets_lock_failure_does_not_fall_back_to_file() -> Result<()> {
    let env = TempHome::new();
    let lock_dir = env.path().join("mcp-oauth-locks");
    std::fs::create_dir_all(&lock_dir)?;
    // Break only the Secrets lock path. The distinct File lock remains usable, so Auto would
    // successfully write fallback credentials if it mistook coordination failure for backend
    // unavailability.
    std::fs::create_dir(lock_dir.join("secrets-store.lock"))?;
    let keyring_store = MockKeyringStore::default();
    let tokens = sample_tokens();

    let error = test_api::save_oauth_tokens_with_keyring_with_fallback_to_file(
        env.path(),
        &keyring_store,
        AuthKeyringBackendKind::Secrets,
        &tokens.server_name,
        &tokens,
    )
    .expect_err("aggregate-store lock failure must abort Auto persistence");

    assert!(test_api::is_store_lock_failure(&error));
    assert!(!test_api::fallback_file_path(env.path()).exists());
    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;
    let loaded =
        test_api::load_oauth_tokens_from_file(env.path(), &tokens.server_name, &tokens.url)?
            .expect("fallback File should remain independently writable");
    assert_tokens_match_without_expiry(&loaded, &tokens);
    Ok(())
}

#[test]
fn auto_load_secrets_lock_failure_does_not_fall_back_to_file() -> Result<()> {
    let env = TempHome::new();
    let keyring_store = MockKeyringStore::default();
    let tokens = sample_tokens();
    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;

    let lock_dir = env.path().join("mcp-oauth-locks");
    std::fs::create_dir(lock_dir.join("secrets-store.lock"))?;
    let error = test_api::resolve_oauth_tokens_from_store_policy(
        env.path(),
        &keyring_store,
        &tokens.server_name,
        &tokens.url,
        OAuthCredentialsStoreMode::Auto,
        AuthKeyringBackendKind::Secrets,
    )
    .expect_err("aggregate-store lock failure must abort Auto resolution");

    assert!(test_api::is_store_lock_failure(&error));
    let loaded =
        test_api::load_oauth_tokens_from_file(env.path(), &tokens.server_name, &tokens.url)?
            .expect("fallback File should remain independently readable");
    assert_tokens_match_without_expiry(&loaded, &tokens);
    Ok(())
}

#[test]
fn oauth_credential_probes_skip_contended_file_and_secrets_stores() -> Result<()> {
    let env = TempHome::new();
    let tokens = sample_tokens();
    let file = OAuthCredentialsStoreMode::File;
    let auto = OAuthCredentialsStoreMode::Auto;
    let direct = AuthKeyringBackendKind::Direct;
    let secrets = AuthKeyringBackendKind::Secrets;
    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;
    let snapshot = stored_oauth_credential_snapshot(
        env.path(),
        &tokens.server_name,
        &tokens.url,
        file,
        direct,
    )?
    .expect("fallback credentials should exist before contention");
    let reload = |store_mode, keyring_backend_kind| {
        snapshot.reload(
            env.path(),
            &tokens.server_name,
            &tokens.url,
            store_mode,
            keyring_backend_kind,
        )
    };
    let probe = |store_mode, keyring_backend_kind| {
        StoredOAuthCredentialSnapshot::for_runtime_refresh(
            env.path(),
            /*previous*/ None,
            &tokens.server_name,
            &tokens.url,
            store_mode,
            keyring_backend_kind,
        )
    };
    let refresh = |url| {
        StoredOAuthCredentialSnapshot::for_runtime_refresh(
            env.path(),
            Some(&snapshot),
            &tokens.server_name,
            url,
            file,
            direct,
        )
    };

    {
        let _lock = test_api::acquire_store_lock_for_write(env.path(), OAuthStoreKind::File)?;
        assert_eq!(reload(file, direct)?, None);
        assert_eq!(reload(auto, secrets)?, None);
        assert_eq!(probe(file, direct)?, None);
        let contended = refresh(&tokens.url)?.expect("the previous snapshot should be retained");
        assert!(contended.store_was_contended());
        assert_eq!(contended, snapshot);
        assert_eq!(
            refresh("https://another.example.test")?,
            None,
            "store contention must not replay credentials for another endpoint",
        );
    }

    assert_eq!(reload(file, direct)?, Some(snapshot.credentials().clone()));
    let refreshed = refresh(&tokens.url)?.expect("the unlocked store should still contain tokens");
    assert!(!refreshed.store_was_contended());

    let _lock = test_api::acquire_store_lock_for_write(env.path(), OAuthStoreKind::Secrets)?;
    assert_eq!(
        probe(auto, secrets)?,
        None,
        "a locked Secrets authority must not fall back to the stale File entry",
    );
    Ok(())
}

struct LockContentionSubscriber {
    contended_tx: mpsc::Sender<()>,
}

impl Subscriber for LockContentionSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == STORE_LOCK_CONTENTION_EVENT_TARGET
    }

    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if self.enabled(metadata) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(tracing::level_filters::LevelFilter::DEBUG)
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(/*u*/ 1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows_from: &Id) {}

    fn event(&self, event: &Event<'_>) {
        if self.enabled(event.metadata()) {
            self.contended_tx
                .send(())
                .expect("signal actual OAuth store lock contention");
        }
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

fn complete_after_store_lock_contention<T>(
    home: &std::path::Path,
    store: OAuthStoreKind,
    while_locked: impl FnOnce() -> Result<()>,
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T>
where
    T: Send + 'static,
{
    std::thread::scope(|scope| {
        let held_lock = test_api::acquire_store_lock_in(
            home,
            store,
            Duration::from_millis(/*millis*/ 100),
            OAuthStoreLockKind::Exclusive,
        )
        .map_err(|_| anyhow::anyhow!("acquire the contended store lock"))?;
        let (contended_tx, contended_rx) = mpsc::channel();
        let worker = scope.spawn(move || {
            tracing::subscriber::with_default(LockContentionSubscriber { contended_tx }, operation)
        });

        // This event is emitted only after `try_lock()` returns WouldBlock, so the test fails if the
        // operation stops acquiring the aggregate-store lock.
        contended_rx
            .recv_timeout(STORE_LOCK_CONTENTION_EVENT_TIMEOUT)
            .context("timed out waiting for actual OAuth store lock contention")?;
        while_locked()?;
        drop(held_lock);
        worker
            .join()
            .expect("contending OAuth store worker should finish")
    })
}

#[test]
fn aggregate_store_readers_share_access_while_writers_remain_exclusive() -> Result<()> {
    let env = TempHome::new();

    for store in [OAuthStoreKind::File, OAuthStoreKind::Secrets] {
        let readers = (0..2)
            .map(|_| {
                test_api::acquire_store_lock_in(
                    env.path(),
                    store,
                    Duration::from_millis(/*millis*/ 100),
                    OAuthStoreLockKind::Shared,
                )
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| anyhow::anyhow!("readers should share the store lock"))?;

        let Err(timed_out) = test_api::acquire_store_lock_in(
            env.path(),
            store,
            Duration::from_millis(/*millis*/ 100),
            OAuthStoreLockKind::Exclusive,
        ) else {
            anyhow::bail!("an active OAuth store reader must exclude writers")
        };
        assert!(timed_out);
        drop(readers);
        let _writer = test_api::acquire_store_lock_in(
            env.path(),
            store,
            Duration::from_millis(/*millis*/ 100),
            OAuthStoreLockKind::Exclusive,
        )
        .map_err(|_| anyhow::anyhow!("the writer should acquire after readers leave"))?;
    }

    Ok(())
}

#[test]
fn aggregate_store_credential_loads_can_share_an_existing_reader() -> Result<()> {
    let env = TempHome::new();
    let keyring_store = MockKeyringStore::default();
    let tokens = sample_tokens();
    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;
    test_api::save_oauth_tokens_with_keyring(
        env.path(),
        &keyring_store,
        AuthKeyringBackendKind::Secrets,
        &tokens.server_name,
        &tokens,
    )?;

    let file_reader = test_api::acquire_store_lock_in(
        env.path(),
        OAuthStoreKind::File,
        Duration::from_millis(/*millis*/ 100),
        OAuthStoreLockKind::Shared,
    )
    .map_err(|_| anyhow::anyhow!("acquire a File reader"))?;
    let file_tokens =
        test_api::load_oauth_tokens_from_file(env.path(), &tokens.server_name, &tokens.url)?
            .expect("a File credential read should coexist with another reader");
    assert_tokens_match_without_expiry(&file_tokens, &tokens);
    drop(file_reader);

    let secrets_reader = test_api::acquire_store_lock_in(
        env.path(),
        OAuthStoreKind::Secrets,
        Duration::from_millis(/*millis*/ 100),
        OAuthStoreLockKind::Shared,
    )
    .map_err(|_| anyhow::anyhow!("acquire a Secrets reader"))?;
    let secrets_tokens = test_api::load_oauth_tokens_from_keyring(
        env.path(),
        &keyring_store,
        AuthKeyringBackendKind::Secrets,
        &tokens.server_name,
        &tokens.url,
    )?
    .expect("a Secrets credential read should coexist with another reader");
    assert_tokens_match_without_expiry(&secrets_tokens, &tokens);
    drop(secrets_reader);

    Ok(())
}

#[test]
fn file_store_lock_preserves_updates_for_different_servers() -> Result<()> {
    let env = TempHome::new();
    let first = sample_tokens();
    let mut second = sample_tokens();
    second.server_name = "second-server".to_string();
    second.url = "https://second.example.test".to_string();

    let second_for_writer = second.clone();
    let writer_home = env.path().to_path_buf();
    complete_after_store_lock_contention(
        env.path(),
        OAuthStoreKind::File,
        || test_api::save_oauth_tokens_to_file_with_lock_held(env.path(), &first),
        move || test_api::save_oauth_tokens_to_file(&writer_home, &second_for_writer),
    )?;

    let loaded_first =
        test_api::load_oauth_tokens_from_file(env.path(), &first.server_name, &first.url)?
            .expect("first server tokens should remain stored");
    let loaded_second =
        test_api::load_oauth_tokens_from_file(env.path(), &second.server_name, &second.url)?
            .expect("second server tokens should be stored");
    assert_tokens_match_without_expiry(&loaded_first, &first);
    assert_tokens_match_without_expiry(&loaded_second, &second);
    Ok(())
}

#[test]
fn file_store_load_and_delete_observe_aggregate_lock() -> Result<()> {
    let env = TempHome::new();
    let tokens = sample_tokens();
    test_api::save_oauth_tokens_to_file(env.path(), &tokens)?;

    let server_name = tokens.server_name.clone();
    let url = tokens.url.clone();
    let writer_home = env.path().to_path_buf();
    let loaded = complete_after_store_lock_contention(
        env.path(),
        OAuthStoreKind::File,
        || Ok(()),
        move || test_api::load_oauth_tokens_from_file(&writer_home, &server_name, &url),
    )?
    .expect("file credentials should remain readable after contention");
    assert_tokens_match_without_expiry(&loaded, &tokens);

    let key = test_api::compute_store_key(&tokens.server_name, &tokens.url)?;
    let writer_home = env.path().to_path_buf();
    let removed = complete_after_store_lock_contention(
        env.path(),
        OAuthStoreKind::File,
        || Ok(()),
        move || test_api::delete_oauth_tokens_from_file(&writer_home, &key),
    )?;
    assert!(removed);
    assert!(
        test_api::load_oauth_tokens_from_file(env.path(), &tokens.server_name, &tokens.url)?
            .is_none()
    );
    Ok(())
}

#[test]
fn secrets_store_lock_preserves_updates_for_different_servers() -> Result<()> {
    let env = TempHome::new();
    let keyring_store = MockKeyringStore::default();
    let first = sample_tokens();
    let mut second = sample_tokens();
    second.server_name = "second-server".to_string();
    second.url = "https://second.example.test".to_string();

    let store_for_writer = keyring_store.clone();
    let second_for_writer = second.clone();
    let writer_home = env.path().to_path_buf();
    complete_after_store_lock_contention(
        env.path(),
        OAuthStoreKind::Secrets,
        || {
            let first_serialized = serde_json::to_string(&first)?;
            test_api::save_oauth_tokens_to_secrets_keyring_with_lock_held(
                env.path(),
                &keyring_store,
                &first.server_name,
                &first,
                &first_serialized,
            )
        },
        move || {
            test_api::save_oauth_tokens_with_keyring(
                &writer_home,
                &store_for_writer,
                AuthKeyringBackendKind::Secrets,
                &second_for_writer.server_name,
                &second_for_writer,
            )
        },
    )?;

    let loaded_first = test_api::load_oauth_tokens_from_keyring(
        env.path(),
        &keyring_store,
        AuthKeyringBackendKind::Secrets,
        &first.server_name,
        &first.url,
    )?
    .expect("first server tokens should remain stored");
    let loaded_second = test_api::load_oauth_tokens_from_keyring(
        env.path(),
        &keyring_store,
        AuthKeyringBackendKind::Secrets,
        &second.server_name,
        &second.url,
    )?
    .expect("second server tokens should be stored");
    assert_tokens_match_without_expiry(&loaded_first, &first);
    assert_tokens_match_without_expiry(&loaded_second, &second);
    Ok(())
}

#[test]
fn secrets_store_load_and_delete_observe_aggregate_lock() -> Result<()> {
    let env = TempHome::new();
    let keyring_store = MockKeyringStore::default();
    let tokens = sample_tokens();
    test_api::save_oauth_tokens_with_keyring(
        env.path(),
        &keyring_store,
        AuthKeyringBackendKind::Secrets,
        &tokens.server_name,
        &tokens,
    )?;

    let store_for_load = keyring_store.clone();
    let server_name = tokens.server_name.clone();
    let url = tokens.url.clone();
    let writer_home = env.path().to_path_buf();
    let loaded = complete_after_store_lock_contention(
        env.path(),
        OAuthStoreKind::Secrets,
        || Ok(()),
        move || {
            test_api::load_oauth_tokens_from_keyring(
                &writer_home,
                &store_for_load,
                AuthKeyringBackendKind::Secrets,
                &server_name,
                &url,
            )
        },
    )?
    .expect("encrypted credentials should remain readable after contention");
    assert_tokens_match_without_expiry(&loaded, &tokens);

    let store_for_delete = keyring_store.clone();
    let server_name = tokens.server_name.clone();
    let url = tokens.url.clone();
    let writer_home = env.path().to_path_buf();
    let removed = complete_after_store_lock_contention(
        env.path(),
        OAuthStoreKind::Secrets,
        || Ok(()),
        move || {
            test_api::delete_oauth_tokens_from_secrets_keyring(
                &writer_home,
                &store_for_delete,
                &server_name,
                &url,
            )
        },
    )?;
    assert!(removed);
    assert!(
        test_api::load_oauth_tokens_from_keyring(
            env.path(),
            &keyring_store,
            AuthKeyringBackendKind::Secrets,
            &tokens.server_name,
            &tokens.url,
        )?
        .is_none()
    );
    Ok(())
}

// Ported from the source's `oauth/refresh_lock_tests.rs`.
#[tokio::test]
async fn acquisition_times_out_without_stealing() -> Result<()> {
    let home = tempfile::tempdir()?;
    let store_key = "test-store-key";
    let held_lock = test_api::acquire_refresh_lock_in(
        home.path(),
        store_key,
        Duration::from_millis(/*millis*/ 100),
    )
    .await?;

    let Err(error) = test_api::acquire_refresh_lock_in(
        home.path(),
        store_key,
        Duration::from_millis(/*millis*/ 50),
    )
    .await
    else {
        panic!("contending lock acquisition should time out");
    };
    assert!(
        error
            .to_string()
            .contains("timed out after 50ms waiting for OAuth refresh lock"),
        "unexpected error: {error:#}"
    );

    drop(held_lock);
    let _reacquired = test_api::acquire_refresh_lock_in(
        home.path(),
        store_key,
        Duration::from_millis(/*millis*/ 100),
    )
    .await?;
    Ok(())
}
