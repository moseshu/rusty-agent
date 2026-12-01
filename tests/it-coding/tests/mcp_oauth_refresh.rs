// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Refresh transactions of the Legacy persistor and RMCP's coordinated credential store.
//!
//! Ported from the source's `oauth/tests/persistor_tests.rs`. The source points `CODEX_HOME` at a
//! temporary directory; storage here takes the home explicitly, so each test owns one.

#[path = "mcp_oauth_support/mod.rs"]
mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use http::HeaderMap;
use oauth2::AccessToken;
use oauth2::TokenResponse;
use pretty_assertions::assert_eq;
use ra_coding::mcp::oauth::McpOAuthRefreshMode;
use ra_coding::mcp::oauth::StoredOAuthTokens;
use ra_coding::mcp::oauth::WrappedOAuthTokenResponse;
use ra_coding::mcp::oauth::test_api;
use ra_coding::mcp::oauth::test_api::RefreshRuntime;
use ra_config::AuthKeyringBackendKind;
use ra_config::OAuthCredentialsStoreMode;
use ra_executor::RouteAwareHttpClient;
use ra_http::HttpClientFactory;
use ra_http::OutboundProxyPolicy;
use rmcp::transport::auth::AuthError;
use rmcp::transport::auth::AuthorizationManager;
use rmcp::transport::auth::OAuthState;
use support::TempHome;
use support::assert_tokens_match_without_expiry;
use support::sample_tokens;
use tracing::Event;
use tracing::Id;
use tracing::Metadata;
use tracing::Subscriber;
use tracing::span::Attributes;
use tracing::span::Record;
use tracing::subscriber::Interest;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_string_contains;
use wiremock::matchers::method;
use wiremock::matchers::path;

const REFRESH_LOCK_CONTENTION_EVENT_TARGET: &str =
    "ra_coding::mcp::oauth::refresh_lock::contention";
const MODES: [McpOAuthRefreshMode; 2] = [
    McpOAuthRefreshMode::Legacy,
    McpOAuthRefreshMode::Coordinated,
];

async fn test_context() -> Result<(TempHome, MockServer, StoredOAuthTokens)> {
    let home = TempHome::new();
    let server = MockServer::start().await;
    mount_oauth_metadata(&server).await;
    let tokens = expired_tokens(&format!("{}/mcp", server.uri()));
    Ok((home, server, tokens))
}

async fn authorization_manager_for(tokens: &StoredOAuthTokens) -> Result<AuthorizationManager> {
    let oauth_http_client = test_api::OAuthHttpAdapter::new(
        Arc::new(RouteAwareHttpClient::new(HttpClientFactory::new(
            OutboundProxyPolicy::ReqwestDefault,
        ))),
        HeaderMap::new(),
        &tokens.url,
    )
    .into_oauth_http_client();
    let mut state =
        OAuthState::new_with_oauth_http_client(tokens.url.clone(), oauth_http_client).await?;
    state
        .set_credentials(&tokens.client_id, tokens.token_response.0.clone())
        .await?;
    match state {
        OAuthState::Authorized(manager) | OAuthState::Unauthorized(manager) => Ok(manager),
        _ => anyhow::bail!("unexpected OAuth state"),
    }
}

async fn runtime_for(
    home: &Path,
    tokens: &StoredOAuthTokens,
    mode: McpOAuthRefreshMode,
) -> Result<RefreshRuntime> {
    Ok(RefreshRuntime::new(
        home,
        tokens,
        authorization_manager_for(tokens).await?,
        mode,
    ))
}

async fn persistor_for(home: &Path, tokens: &StoredOAuthTokens) -> Result<RefreshRuntime> {
    runtime_for(home, tokens, McpOAuthRefreshMode::Legacy).await
}

async fn mount_oauth_metadata(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server/mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuer": format!("{}/mcp", server.uri()),
            "authorization_endpoint": format!("{}/oauth/authorize", server.uri()),
            "token_endpoint": format!("{}/oauth/token", server.uri()),
            "scopes_supported": ["scope-a", "scope-b"],
        })))
        .mount(server)
        .await;
}

async fn mount_delayed_refresh(server: &MockServer, response_access_token: &str) {
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=refresh-token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(200))
                .set_body_json(serde_json::json!({
                    "access_token": response_access_token,
                    "token_type": "Bearer",
                    "expires_in": 3600,
                })),
        )
        .expect(1)
        .mount(server)
        .await;
}

fn expired_tokens(url: &str) -> StoredOAuthTokens {
    let mut tokens = sample_tokens();
    tokens.url = url.to_string();
    tokens.issuer = Some(url.to_string());
    tokens.expires_at = Some(0);
    tokens
        .token_response
        .0
        .set_expires_in(Some(&Duration::ZERO));
    tokens
}

fn load(home: &Path, tokens: &StoredOAuthTokens) -> Result<Option<StoredOAuthTokens>> {
    test_api::load_oauth_tokens_from_file(home, &tokens.server_name, &tokens.url)
}

async fn hold_refresh_lock(
    home: &Path,
    tokens: &StoredOAuthTokens,
    timeout: Duration,
) -> Result<test_api::HeldRefreshCredentialLock> {
    test_api::acquire_refresh_lock_in(
        home,
        &test_api::compute_store_key(&tokens.server_name, &tokens.url)?,
        timeout,
    )
    .await
}

fn requires_authentication(error: &anyhow::Error) -> bool {
    test_api::requires_authentication(error)
}

struct LockContentionSubscriber {
    contended_tx: mpsc::Sender<()>,
}

impl Subscriber for LockContentionSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == REFRESH_LOCK_CONTENTION_EVENT_TARGET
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
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows_from: &Id) {}

    fn event(&self, event: &Event<'_>) {
        if self.enabled(event.metadata()) {
            let _ = self.contended_tx.send(());
        }
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

async fn wait_for_lock_contention(rx: mpsc::Receiver<()>, expected_count: usize) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        for _ in 0..expected_count {
            rx.recv_timeout(Duration::from_secs(5))
                .context("timed out waiting for lock contention")?;
        }
        Ok(())
    })
    .await?
}

#[tokio::test(flavor = "current_thread")]
async fn fresh_preparation_skips_storage_and_refresh_lock() -> Result<()> {
    let (home, server, mut initial) = test_context().await?;
    let fresh = sample_tokens();
    initial.token_response = fresh.token_response;
    initial.expires_at = fresh.expires_at;
    std::fs::create_dir(home.path().join(".credentials.json"))?;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    for mode in MODES {
        let runtime = runtime_for(home.path(), &initial, mode).await?;
        let held_lock = hold_refresh_lock(home.path(), &initial, Duration::from_secs(5)).await?;
        tokio::time::timeout(Duration::from_millis(100), runtime.refresh_if_needed())
            .await
            .context("fresh preparation must not wait for the refresh lock")??;
        drop(held_lock);
    }
    server.verify().await;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_refreshes_call_provider_once_and_carry_omitted_fields() -> Result<()> {
    for mode in MODES {
        assert_concurrent_refreshes(mode).await?;
    }
    Ok(())
}

async fn assert_concurrent_refreshes(mode: McpOAuthRefreshMode) -> Result<()> {
    let (home, server, initial) = test_context().await?;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=refresh-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "refreshed-access-token",
            "token_type": "Bearer",
            "expires_in": 3600,
        })))
        .expect(1)
        .mount(&server)
        .await;
    test_api::save_oauth_tokens_to_file(home.path(), &initial)?;

    // Hold the real credential lock until both refresh transactions report WouldBlock, so the
    // assertion does not depend on task scheduling.
    let held_lock = hold_refresh_lock(home.path(), &initial, Duration::from_secs(5)).await?;
    let (contended_tx, contended_rx) = mpsc::channel();
    let _subscriber_guard =
        tracing::subscriber::set_default(LockContentionSubscriber { contended_tx });

    let first = runtime_for(home.path(), &initial, mode).await?;
    let second = runtime_for(home.path(), &initial, mode).await?;
    let first_task = tokio::spawn({
        let first = first.clone();
        async move { first.refresh_if_needed().await }
    });
    let second_task = tokio::spawn({
        let second = second.clone();
        async move { second.refresh_if_needed().await }
    });

    wait_for_lock_contention(contended_rx, 2).await?;
    drop(held_lock);
    first_task.await??;
    second_task.await??;
    server.verify().await;

    // The Legacy owner still runs RMCP's persistence hook after operations. A raw provider
    // response that omitted refresh token and scopes must not overwrite the merged credential.
    first.persist_if_needed().await?;
    let stored = load(home.path(), &initial)?.expect("refreshed credentials should be stored");
    assert_eq!(stored.issuer, initial.issuer);
    let disk_credentials = ra_coding::mcp::oauth::stored_oauth_credentials(
        home.path(),
        &initial.server_name,
        &initial.url,
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
    )?;
    assert_eq!(first.stored_credentials().await, disk_credentials);
    let mut expected_response = initial.token_response.0.clone();
    expected_response.set_access_token(AccessToken::new("refreshed-access-token".to_string()));
    expected_response.set_expires_in(stored.token_response.0.expires_in().as_ref());
    assert_eq!(
        stored.token_response,
        WrappedOAuthTokenResponse(expected_response)
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn missing_authoritative_credentials_require_reauthorization() -> Result<()> {
    let (home, _server, initial) = test_context().await?;
    let persistor = persistor_for(home.path(), &initial).await?;

    let error = persistor
        .refresh_if_needed()
        .await
        .expect_err("a removed authoritative credential should abort refresh");
    assert!(error.chain().any(|source| matches!(
        source.downcast_ref::<AuthError>(),
        Some(AuthError::AuthorizationRequired)
    )));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_refresh_token_requires_reauthorization() -> Result<()> {
    for mode in MODES {
        let (home, server, initial) = test_context().await?;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("refresh_token=refresh-token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_grant",
                "error_description": "refresh token expired or revoked",
            })))
            .expect(1)
            .mount(&server)
            .await;
        test_api::save_oauth_tokens_to_file(home.path(), &initial)?;
        let runtime = runtime_for(home.path(), &initial, mode).await?;

        let error = runtime
            .refresh_if_needed()
            .await
            .expect_err("a provider-rejected refresh token should require reauthorization");
        assert!(requires_authentication(&error), "{mode:?}: {error:#}");
        let stored = load(home.path(), &initial)?
            .expect("rejected refresh must preserve the durable credentials");
        match mode {
            McpOAuthRefreshMode::Legacy => assert_tokens_match_without_expiry(&stored, &initial),
            // The coordinated store retires only the rejected refresh capability.
            McpOAuthRefreshMode::Coordinated => {
                assert!(stored.token_response.0.refresh_token().is_none());
                assert_eq!(
                    stored.token_response.0.access_token().secret(),
                    initial.token_response.0.access_token().secret()
                );
            }
        }
        server.verify().await;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn changed_or_missing_issuer_requires_reauthorization_before_refresh() -> Result<()> {
    for issuer in [Some("https://original-issuer.example.test"), None] {
        let (home, server, mut initial) = test_context().await?;
        initial.issuer = issuer.map(str::to_owned);
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        test_api::save_oauth_tokens_to_file(home.path(), &initial)?;
        let persistor = persistor_for(home.path(), &initial).await?;

        let error = persistor
            .refresh_if_needed()
            .await
            .expect_err("an unbound issuer must abort refresh");
        assert!(requires_authentication(&error));
        server.verify().await;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn issuerless_newer_credentials_are_not_adopted_before_refresh() -> Result<()> {
    let (home, server, initial) = test_context().await?;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    test_api::save_oauth_tokens_to_file(home.path(), &initial)?;
    let persistor = persistor_for(home.path(), &initial).await?;

    let mut latest = initial.clone();
    latest.issuer = None;
    latest.expires_at = Some(u64::MAX);
    test_api::save_oauth_tokens_to_file(home.path(), &latest)?;

    let error = persistor
        .refresh_if_needed()
        .await
        .expect_err("an issuer-less refresh token must not be adopted");
    assert!(requires_authentication(&error));
    server.verify().await;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn proactive_refresh_failure_with_unexpired_token_does_not_require_reauthorization()
-> Result<()> {
    let (home, server, mut initial) = test_context().await?;
    initial
        .token_response
        .0
        .set_expires_in(Some(&Duration::from_secs(30)));
    initial.expires_at = test_api::compute_expires_at_millis(&initial.token_response.0);
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=refresh-token"))
        .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({
            "error": "temporarily_unavailable",
            "error_description": "provider is temporarily unavailable",
        })))
        .expect(1)
        .mount(&server)
        .await;
    test_api::save_oauth_tokens_to_file(home.path(), &initial)?;
    let persistor = persistor_for(home.path(), &initial).await?;

    let error = persistor
        .refresh_if_needed()
        .await
        .expect_err("a transient provider failure should not erase valid credentials");
    assert!(!requires_authentication(&error));
    assert!(error.chain().any(|source| matches!(
        source.downcast_ref::<AuthError>(),
        Some(AuthError::TokenRefreshFailed(_))
    )));
    let stored = load(home.path(), &initial)?
        .expect("a transient refresh failure must preserve durable credentials");
    assert_tokens_match_without_expiry(&stored, &initial);
    server.verify().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_cancellation_does_not_cancel_refresh_persistence() -> Result<()> {
    for mode in MODES {
        assert_caller_cancellation(mode).await?;
    }
    Ok(())
}

async fn assert_caller_cancellation(mode: McpOAuthRefreshMode) -> Result<()> {
    let (home, server, initial) = test_context().await?;
    let (request_received_tx, request_received_rx) = mpsc::channel();
    let (release_response_tx, release_response_rx) = mpsc::channel::<()>();
    let release_response_rx = Arc::new(std::sync::Mutex::new(release_response_rx));
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=refresh-token"))
        .respond_with(move |_request: &wiremock::Request| {
            request_received_tx
                .send(())
                .expect("signal OAuth refresh request");
            release_response_rx
                .lock()
                .expect("lock OAuth refresh response gate")
                .recv()
                .expect("wait to release OAuth refresh response");
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "cancel-safe-access-token",
                "token_type": "Bearer",
                "expires_in": 3600,
            }))
        })
        .expect(1)
        .mount(&server)
        .await;
    test_api::save_oauth_tokens_to_file(home.path(), &initial)?;
    let runtime = runtime_for(home.path(), &initial, mode).await?;
    let caller = tokio::spawn(async move { runtime.refresh_if_needed().await });

    tokio::task::spawn_blocking(move || {
        request_received_rx
            .recv_timeout(Duration::from_secs(5))
            .context("timed out waiting for OAuth refresh request")
    })
    .await??;
    caller.abort();
    assert!(
        caller
            .await
            .expect_err("caller should be cancelled")
            .is_cancelled()
    );

    release_response_tx
        .send(())
        .context("release OAuth refresh response")?;

    // Reacquiring the credential lock waits for the detached refresh to persist and release it.
    let _lock = hold_refresh_lock(home.path(), &initial, Duration::from_secs(2))
        .await
        .context("detached refresh did not release its credential lock")?;
    let stored = load(home.path(), &initial)?.expect("detached refresh should persist credentials");
    assert_eq!(
        stored.token_response.0.access_token().secret(),
        "cancel-safe-access-token"
    );
    server.verify().await;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn failed_refresh_adopts_login_completed_during_request() -> Result<()> {
    for expires_in in [Some(Duration::from_secs(3600)), None] {
        let (home, server, initial) = test_context().await?;
        let mut replacement = initial.clone();
        replacement.client_id = "new-login-client".to_string();
        replacement
            .token_response
            .0
            .set_access_token(AccessToken::new("new-login-access-token".to_string()));
        replacement
            .token_response
            .0
            .set_expires_in(expires_in.as_ref());
        replacement.expires_at = test_api::compute_expires_at_millis(&replacement.token_response.0);
        test_api::save_oauth_tokens_to_file(home.path(), &initial)?;
        let persistor = persistor_for(home.path(), &initial).await?;
        let provider_replacement = replacement.clone();
        let provider_home = home.path().to_path_buf();
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .respond_with(move |_request: &wiremock::Request| {
                // A browser login writes independently of the refresh transaction lock.
                test_api::save_oauth_tokens_to_file(&provider_home, &provider_replacement)
                    .expect("complete new login");
                ResponseTemplate::new(200).set_body_string("not an OAuth token response")
            })
            .expect(1)
            .mount(&server)
            .await;

        persistor.refresh_if_needed().await?;
        let live = persistor.stored_credentials().await.expect("adopted login");
        let mut expected_live = replacement.clone();
        expected_live.token_response.0.set_expires_in(None);
        assert_eq!(live, expected_live);
        persistor.persist_if_needed().await?;
        let stored = load(home.path(), &initial)?.expect("new login must remain stored");
        assert_tokens_match_without_expiry(&stored, &replacement);
        server.verify().await;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn failed_refresh_does_not_adopt_unbound_replacement_credentials() -> Result<()> {
    for issuer in [None, Some("https://different-issuer.example.test")] {
        let (home, server, initial) = test_context().await?;
        let mut replacement = initial.clone();
        replacement.issuer = issuer.map(str::to_string);
        replacement.expires_at = Some(u64::MAX);
        replacement
            .token_response
            .0
            .set_access_token(AccessToken::new("replacement-access-token".to_string()));
        test_api::save_oauth_tokens_to_file(home.path(), &initial)?;
        let persistor = persistor_for(home.path(), &initial).await?;
        let provider_replacement = replacement.clone();
        let provider_home = home.path().to_path_buf();
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .respond_with(move |_request: &wiremock::Request| {
                test_api::save_oauth_tokens_to_file(&provider_home, &provider_replacement)
                    .expect("complete new login");
                ResponseTemplate::new(200).set_body_string("invalid JSON")
            })
            .expect(1)
            .mount(&server)
            .await;

        let error = persistor
            .refresh_if_needed()
            .await
            .expect_err("an unbound replacement must not enter the authorization manager");
        assert!(requires_authentication(&error));
        let live = persistor
            .stored_credentials()
            .await
            .expect("original credentials");
        let mut expected_live = initial.clone();
        expected_live.token_response.0.set_expires_in(None);
        assert_eq!(live, expected_live);
        let stored = load(home.path(), &initial)?
            .expect("the replacement must not be deleted or overwritten");
        assert_tokens_match_without_expiry(&stored, &replacement);
        server.verify().await;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn expired_refresh_failure_preserves_credentials_for_a_later_retry() -> Result<()> {
    let (home, server, initial) = test_context().await?;
    test_api::save_oauth_tokens_to_file(home.path(), &initial)?;
    let persistor = persistor_for(home.path(), &initial).await?;
    let failure = Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_string("invalid JSON"))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let error = persistor
        .refresh_if_needed()
        .await
        .expect_err("refresh failed");
    assert!(requires_authentication(&error));
    let stored =
        load(home.path(), &initial)?.expect("failed refresh must preserve stored credentials");
    assert_tokens_match_without_expiry(&stored, &initial);
    drop(failure);
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string_contains("refresh_token=refresh-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "retry-access-token",
            "token_type": "Bearer",
            "expires_in": 3600,
        })))
        .expect(1)
        .mount(&server)
        .await;

    persistor.refresh_if_needed().await?;
    let stored =
        load(home.path(), &initial)?.expect("successful retry must persist new credentials");
    assert_eq!(
        stored.token_response.0.access_token().secret(),
        "retry-access-token"
    );
    server.verify().await;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn provider_timeout_releases_lock_and_preserves_durable_credentials() -> Result<()> {
    let (home, server, initial) = test_context().await?;
    mount_delayed_refresh(&server, "late-access-token").await;
    test_api::save_oauth_tokens_to_file(home.path(), &initial)?;
    let persistor = persistor_for(home.path(), &initial).await?;

    let error = persistor
        .legacy_refresh_with(
            &ra_keyring_store::tests::MockKeyringStore::default(),
            Duration::from_millis(50),
        )
        .await
        .expect_err("provider request should reach its explicit timeout");
    assert!(
        error.to_string().contains("timed out after 50ms"),
        "{error:#}"
    );
    assert!(requires_authentication(&error));

    let _lock = hold_refresh_lock(home.path(), &initial, Duration::from_millis(100))
        .await
        .context("provider timeout did not release the credential lock")?;
    let stored = load(home.path(), &initial)?
        .expect("timed-out refresh must leave durable credentials present");
    assert_tokens_match_without_expiry(&stored, &initial);
    server.verify().await;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_persistence_writes_tokens_the_manager_refreshed() -> Result<()> {
    let (home, _server, mut initial) = test_context().await?;
    let fresh = sample_tokens();
    initial.token_response = fresh.token_response;
    initial.expires_at = fresh.expires_at;
    test_api::save_oauth_tokens_to_file(home.path(), &initial)?;
    let persistor = persistor_for(home.path(), &initial).await?;

    // RMCP refreshed after a challenge and kept the result in its in-memory store.
    let mut rotated = initial.token_response.0.clone();
    rotated.set_access_token(AccessToken::new("rotated-access-token".to_string()));
    persistor.manager().lock().await.set_credential_store({
        let store = rmcp::transport::auth::InMemoryCredentialStore::new();
        rmcp::transport::auth::CredentialStore::save(
            &store,
            rmcp::transport::auth::StoredCredentials::new(
                initial.client_id.clone(),
                Some(rotated),
                Vec::new(),
                None,
            ),
        )
        .await?;
        store
    });
    persistor.persist_if_needed().await?;

    let stored = load(home.path(), &initial)?.expect("persisted refresh");
    assert_eq!(
        stored.token_response.0.access_token().secret(),
        "rotated-access-token"
    );
    assert_eq!(stored.issuer, initial.issuer);
    Ok(())
}
