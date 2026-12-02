// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Interactive MCP OAuth login, callbacks, client registration and login inputs.
//!
//! Ported from the source's `perform_oauth_login.rs`, `oauth_callback_tests.rs`,
//! `oauth_callback_input_tests.rs`, `oauth_client_registration_tests.rs`, the login helpers of
//! `codex-mcp/src/mcp/auth.rs` and `tests/mcp_2026_oauth_discovery.rs`.
//!
//! This client hosts no Client ID Metadata Document, so the source's CIMD cases assert the
//! documented boundary instead: automatic registration uses advertised DCR, a CIMD-only server
//! fails clearly, and an explicit CIMD request fails without registering or exchanging a code.

mod mcp_oauth_support;

use std::collections::HashMap;
use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::anyhow;
use axum::Json;
use axum::Router;
use axum::routing::get;
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures::future::BoxFuture;
use http::HeaderMap;
use mcp_oauth_support::TempHome;
use oauth2::TokenResponse;
use pretty_assertions::assert_eq;
use ra_coding::mcp::oauth::McpOAuthCallbackMode;
use ra_coding::mcp::oauth::McpOAuthClientRegistration;
use ra_coding::mcp::oauth::McpOAuthScopesSource;
use ra_coding::mcp::oauth::OAuthDiscoveryTimeout;
use ra_coding::mcp::oauth::OAuthProviderError;
use ra_coding::mcp::oauth::ResolvedMcpOAuthScopes;
use ra_coding::mcp::oauth::StreamableHttpOAuthDiscovery;
use ra_coding::mcp::oauth::StreamableHttpRedirectMode;
use ra_coding::mcp::oauth::discover_streamable_http_oauth;
use ra_coding::mcp::oauth::perform_oauth_login;
use ra_coding::mcp::oauth::perform_oauth_login_return_url;
use ra_coding::mcp::oauth::perform_oauth_login_silent;
use ra_coding::mcp::oauth::resolve_mcp_oauth_callback_url;
use ra_coding::mcp::oauth::resolve_oauth_callback;
use ra_coding::mcp::oauth::resolve_oauth_scopes;
use ra_coding::mcp::oauth::should_retry_without_scopes;
use ra_coding::mcp::oauth::stored_oauth_credentials;
use ra_coding::mcp::oauth::test_api;
use ra_coding::mcp::oauth::test_api::LoginFlow;
use ra_coding::mcp::oauth::test_api::MCP_USER_AGENT;
use ra_coding::mcp::oauth::test_api::OAuthHttpAdapter;
use ra_config::AuthKeyringBackendKind;
use ra_config::McpServerOAuthConfig;
use ra_config::OAuthCredentialsStoreMode;
use ra_executor::ExecServerError;
use ra_executor::HttpClient;
use ra_executor::HttpResponseBodyStream;
use ra_executor::RouteAwareHttpClient;
use ra_executor::protocol::HttpRequestParams;
use ra_executor::protocol::HttpRequestResponse;
use ra_http::HttpClientFactory;
use ra_http::OutboundProxyPolicy;
use rmcp::transport::auth::AuthError;
use rmcp::transport::auth::AuthorizationMetadata;
use rmcp::transport::auth::OAuthHttpClient;
use rmcp::transport::auth::OAuthState;
use serde_json::Value;
use serde_json::json;
use tokio::net::TcpListener;
use url::Url;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Request;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

fn local_http_client() -> Arc<dyn HttpClient> {
    Arc::new(RouteAwareHttpClient::new(HttpClientFactory::new(
        OutboundProxyPolicy::ReqwestDefault,
    )))
}

fn oauth_http_client(resource_url: &str, headers: HeaderMap) -> Arc<dyn OAuthHttpClient> {
    OAuthHttpAdapter::new(local_http_client(), headers, resource_url).into_oauth_http_client()
}

/// Renders an error with its full source chain.
fn error_chain(error: &anyhow::Error) -> String {
    format!("{error:#}")
}

// ---- perform_oauth_login.rs ----

#[derive(Default)]
struct RecordingHttpClient {
    requests: AtomicUsize,
}

impl HttpClient for RecordingHttpClient {
    fn http_request(
        &self,
        _params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<HttpRequestResponse, ExecServerError>> {
        Box::pin(async {
            Err(ExecServerError::HttpRequest(
                "unexpected buffered OAuth request".to_string(),
            ))
        })
    }

    fn http_request_stream(
        &self,
        _params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError>> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Err(ExecServerError::HttpRequest(
                "configured OAuth client was used".to_string(),
            ))
        })
    }
}

async fn spawn_oauth_metadata_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind metadata listener");
    let addr = listener.local_addr().expect("read metadata listener addr");
    let base_url = format!("http://{addr}");
    let metadata = json!({
        "issuer": format!("{base_url}/mcp"),
        "authorization_endpoint": format!("{base_url}/oauth/authorize"),
        "token_endpoint": format!("{base_url}/oauth/token"),
        "registration_endpoint": format!("{base_url}/oauth/register"),
        "scopes_supported": ["read", "offline_access"],
    });
    let registration_requests = Arc::new(AtomicUsize::new(0));
    let captured_registration_requests = Arc::clone(&registration_requests);
    let path_scoped_metadata = metadata.clone();
    let app = Router::new()
        .route(
            "/.well-known/oauth-authorization-server/mcp",
            get(move || {
                let metadata = path_scoped_metadata.clone();
                async move { Json(metadata) }
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(move || {
                let metadata = metadata.clone();
                async move { Json(metadata) }
            }),
        )
        .route(
            "/oauth/register",
            post(move || {
                let registration_requests = Arc::clone(&captured_registration_requests);
                async move {
                    registration_requests.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"client_id": "unexpected-dynamic-client"}))
                }
            }),
        )
        .route(
            "/oauth/token",
            post(|| async {
                Json(json!({
                    "access_token": "test-access-token",
                    "token_type": "Bearer",
                }))
            }),
        );

    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve oauth metadata");
    });

    (base_url, registration_requests)
}

async fn send_oauth_callback(callback_url: Url) -> Result<()> {
    tokio::task::spawn_blocking(move || -> Result<()> {
        let host = callback_url
            .host_str()
            .ok_or_else(|| anyhow!("callback URL should include a host"))?;
        let port = callback_url
            .port()
            .ok_or_else(|| anyhow!("callback URL should include a port"))?;
        let mut stream = TcpStream::connect((host, port))?;
        let mut path = callback_url.path().to_string();
        if let Some(query) = callback_url.query() {
            path.push('?');
            path.push_str(query);
        }
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
        )?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        anyhow::ensure!(
            response.starts_with("HTTP/1.1 200"),
            "OAuth callback failed: {response}"
        );
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn ordinary_oauth_login_persists_issuer_without_a_refresh_token() -> Result<()> {
    let home = TempHome::new();
    let (base_url, _registration_requests) = spawn_oauth_metadata_server().await;
    let server_url = format!("{base_url}/mcp");
    let flow = LoginFlow::new(
        home.path(),
        "issuer-persistence-test",
        &server_url,
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
        local_http_client(),
        &[],
        Some(&McpServerOAuthConfig {
            client_id: Some("test-client".to_string()),
            ..Default::default()
        }),
        McpOAuthClientRegistration::Auto,
        Some(/*timeout_secs*/ 5),
    )
    .await?;
    let authorization_url = Url::parse(&flow.authorization_url())?;
    let query = authorization_url.query_pairs().collect::<HashMap<_, _>>();
    let redirect_uri = query
        .get("redirect_uri")
        .ok_or_else(|| anyhow!("authorization URL should include redirect_uri"))?;
    let state = query
        .get("state")
        .ok_or_else(|| anyhow!("authorization URL should include state"))?;
    let mut callback_url = Url::parse(redirect_uri)?;
    callback_url
        .query_pairs_mut()
        .append_pair("code", "test-code")
        .append_pair("state", state);
    send_oauth_callback(callback_url).await?;
    flow.finish().await?;

    let stored = stored_oauth_credentials(
        home.path(),
        "issuer-persistence-test",
        &server_url,
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
    )?
    .expect("OAuth login should persist credentials");
    assert_eq!(stored.issuer.as_deref(), Some(server_url.as_str()));
    assert!(stored.token_response.0.refresh_token().is_none());
    Ok(())
}

#[tokio::test]
async fn timed_out_login_closes_its_callback_listener() -> Result<()> {
    let home = TempHome::new();
    let (base_url, _registration_requests) = spawn_oauth_metadata_server().await;
    let flow = LoginFlow::new(
        home.path(),
        "timeout-test",
        &format!("{base_url}/mcp"),
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
        local_http_client(),
        &[],
        Some(&McpServerOAuthConfig {
            client_id: Some("test-client".to_string()),
            ..Default::default()
        }),
        McpOAuthClientRegistration::Auto,
        Some(/*timeout_secs*/ 1),
    )
    .await?;
    let closed = flow.callback_closed();
    let error = flow.finish().await.expect_err("no callback arrives");
    assert!(error_chain(&error).contains("timed out waiting for OAuth callback"));
    tokio::time::timeout(Duration::from_secs(5), closed)
        .await
        .context("callback listener should stop after the login ends")?;
    Ok(())
}

#[tokio::test]
async fn configured_client_preserves_exact_scopes_and_redirect_without_registration() {
    for (scopes, expected_scope) in [(&[][..], None), (&["read"][..], Some("read"))] {
        let (base_url, registration_requests) = spawn_oauth_metadata_server().await;
        let redirect_uri = "http://127.0.0.1:43123/callback/configured-client";
        let server_url = format!("{base_url}/mcp");
        let oauth_state = test_api::start_preregistered_authorization(
            &server_url,
            oauth_http_client(&server_url, HeaderMap::new()),
            scopes,
            redirect_uri,
            "configured-client",
            "eci-prd-pub-codex-123",
        )
        .await
        .expect("start pre-registered OAuth authorization");

        let authorization_url = oauth_state
            .get_authorization_url()
            .await
            .expect("read authorization URL");
        let query = Url::parse(&authorization_url)
            .expect("authorization URL should parse")
            .query_pairs()
            .into_owned()
            .collect::<HashMap<String, String>>();

        assert_eq!(
            query.get("client_id").map(String::as_str),
            Some("eci-prd-pub-codex-123")
        );
        assert_eq!(
            query.get("redirect_uri").map(String::as_str),
            Some(redirect_uri)
        );
        assert_eq!(query.get("scope").map(String::as_str), expected_scope);
        assert_eq!(registration_requests.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn oauth_callback_validates_rfc_9207_issuer_before_token_exchange() {
    for (supports_issuer, callback_issuer, expected_token_requests) in [
        (true, Some("matching"), 1),
        (true, Some("mismatched"), 0),
        (true, None, 0),
        (false, Some("mismatched"), 0),
        (false, None, 1),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind authorization metadata listener");
        let issuer = format!(
            "http://{}",
            listener.local_addr().expect("read listener address")
        );
        let token_requests = Arc::new(AtomicUsize::new(0));
        let captured_token_requests = Arc::clone(&token_requests);
        let authorization_issuer = format!("{issuer}/mcp");
        let metadata = json!({
            "issuer": authorization_issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/token"),
            "authorization_response_iss_parameter_supported": supports_issuer,
        });
        let scoped_metadata = metadata.clone();
        let app = Router::new()
            .route(
                "/.well-known/oauth-authorization-server/mcp",
                get(move || {
                    let metadata = scoped_metadata.clone();
                    async move { Json(metadata) }
                }),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                get(move || {
                    let metadata = metadata.clone();
                    async move { Json(metadata) }
                }),
            )
            .route(
                "/token",
                post(move || {
                    let token_requests = Arc::clone(&captured_token_requests);
                    async move {
                        token_requests.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"access_token":"test-token","token_type":"Bearer"}))
                    }
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve authorization metadata fixture");
        });
        let redirect_uri = if supports_issuer {
            "http://127.0.0.1/callback"
        } else {
            "http://127.0.0.1/callback/test-callback"
        };
        let server_url = format!("{issuer}/mcp");
        let mut state = test_api::start_preregistered_authorization(
            &server_url,
            oauth_http_client(&server_url, HeaderMap::new()),
            &[],
            redirect_uri,
            "test-callback",
            "test-client",
        )
        .await
        .expect("start issuer-aware authorization");
        let csrf_state = Url::parse(
            &state
                .get_authorization_url()
                .await
                .expect("retrieve authorization URL"),
        )
        .expect("parse authorization URL")
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.into_owned())
        .expect("authorization URL should contain state");
        let callback_issuer = match callback_issuer {
            Some("matching") => Some(authorization_issuer.as_str()),
            Some(_) => Some("https://unexpected.example"),
            None => None,
        };
        let result = state
            .handle_callback_with_issuer("test-code", &csrf_state, callback_issuer)
            .await;

        assert_eq!(
            token_requests.load(Ordering::SeqCst),
            expected_token_requests
        );
        assert_eq!(result.is_ok(), expected_token_requests == 1);

        if expected_token_requests == 0 {
            state
                .handle_callback_with_issuer(
                    "legitimate-code",
                    &csrf_state,
                    Some(authorization_issuer.as_str()),
                )
                .await
                .expect("issuer validation failures must preserve OAuth authorization state");
            assert_eq!(token_requests.load(Ordering::SeqCst), 1);
        }
        server.abort();
    }
}

#[tokio::test]
async fn interactive_oauth_login_uses_supplied_http_client() {
    let home = TempHome::new();
    let http_client = Arc::new(RecordingHttpClient::default());
    perform_oauth_login(
        home.path(),
        "configured-client",
        "http://127.0.0.1:1/mcp",
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
        /*http_headers*/ None,
        /*env_http_headers*/ None,
        &[],
        /*oauth_config*/ None,
        McpOAuthClientRegistration::Auto,
        /*oauth_resource*/ None,
        /*callback_port*/ None,
        /*callback_url*/ None,
        /*global_callback_url*/ None,
        http_client.clone(),
    )
    .await
    .expect_err("OAuth metadata discovery should fail through the supplied client");

    assert!(http_client.requests.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn silent_oauth_login_uses_supplied_http_client() {
    let home = TempHome::new();
    let http_client = Arc::new(RecordingHttpClient::default());
    perform_oauth_login_silent(
        home.path(),
        "configured-client",
        "http://127.0.0.1:1/mcp",
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
        /*http_headers*/ None,
        /*env_http_headers*/ None,
        &[],
        /*oauth_config*/ None,
        McpOAuthClientRegistration::Auto,
        /*oauth_resource*/ None,
        /*callback_port*/ None,
        /*callback_url*/ None,
        /*global_callback_url*/ None,
        http_client.clone(),
        StreamableHttpRedirectMode::Legacy,
    )
    .await
    .expect_err("OAuth metadata discovery should fail through the supplied client");

    assert!(http_client.requests.load(Ordering::SeqCst) > 0);
}

#[test]
fn parse_oauth_callback_accepts_default_path() {
    let parsed = test_api::parse_oauth_callback("/callback?code=abc&state=xyz", "/callback");
    assert!(parsed.is_ok());
}

#[test]
fn parse_oauth_callback_preserves_rfc_9207_issuer() {
    let parsed = test_api::parse_oauth_callback(
        "/callback?code=abc&state=xyz&iss=https%3A%2F%2Fissuer.example",
        "/callback",
    );
    assert_eq!(
        parsed,
        Ok((
            "abc".to_string(),
            "xyz".to_string(),
            Some("https://issuer.example".to_string()),
        ))
    );
}

#[test]
fn parse_oauth_callback_accepts_custom_path() {
    let parsed =
        test_api::parse_oauth_callback("/oauth/callback?code=abc&state=xyz", "/oauth/callback");
    assert!(parsed.is_ok());
}

#[test]
fn parse_oauth_callback_accepts_callback_id_path() {
    let parsed =
        test_api::parse_oauth_callback("/callback/abc123?code=abc&state=xyz", "/callback/abc123");
    assert!(parsed.is_ok());
}

#[test]
fn parse_oauth_callback_rejects_missing_callback_id_path() {
    let parsed = test_api::parse_oauth_callback("/callback?code=abc&state=xyz", "/callback/abc123");
    assert_eq!(parsed, Err(None));
}

#[test]
fn parse_oauth_callback_rejects_wrong_path() {
    let parsed = test_api::parse_oauth_callback("/callback?code=abc&state=xyz", "/oauth/callback");
    assert_eq!(parsed, Err(None));
}

#[test]
fn parse_oauth_callback_returns_provider_error() {
    let parsed = test_api::parse_oauth_callback(
        "/callback?error=invalid_scope&error_description=scope%20rejected",
        "/callback",
    );

    assert_eq!(
        parsed,
        Err(Some(
            OAuthProviderError::new(
                Some("invalid_scope".to_string()),
                Some("scope rejected".to_string()),
            )
            .to_string()
        ))
    );
}

#[test]
fn callback_path_comes_from_redirect_uri() {
    let path = test_api::callback_path_from_redirect_uri("https://example.com/oauth/callback")
        .expect("redirect URI should parse");
    assert_eq!(path, "/oauth/callback");
}

#[test]
fn callback_id_is_bound_to_server_url() {
    let callback_id =
        test_api::callback_id_from_server_url("https://mcp.example.com/mcp?tenant=one")
            .expect("server URL should parse");
    let same_without_fragment =
        test_api::callback_id_from_server_url("https://mcp.example.com/mcp?tenant=one#unused")
            .expect("server URL should parse");
    let different_path =
        test_api::callback_id_from_server_url("https://mcp.example.com/sse?tenant=one")
            .expect("server URL should parse");
    let different_query =
        test_api::callback_id_from_server_url("https://mcp.example.com/mcp?tenant=two")
            .expect("server URL should parse");
    let different_origin =
        test_api::callback_id_from_server_url("https://mcp.example.com:8443/mcp")
            .expect("server URL should parse");

    assert_eq!(callback_id, same_without_fragment);
    assert_ne!(callback_id, different_path);
    assert_ne!(callback_id, different_query);
    assert_ne!(callback_id, different_origin);
    assert_eq!(callback_id, "XuuuHAzzHOni");
}

#[test]
fn callback_id_is_appended_to_redirect_uri_path() {
    let redirect_uri =
        test_api::append_callback_id_to_redirect_uri("http://127.0.0.1:1234/callback", "abc123")
            .expect("redirect URI should parse");

    assert_eq!(redirect_uri, "http://127.0.0.1:1234/callback/abc123");
    assert_eq!(
        test_api::append_callback_id_to_redirect_uri(&redirect_uri, "abc123")
            .expect("resolved redirect URI should parse"),
        redirect_uri
    );
}

#[test]
fn callback_id_is_appended_before_redirect_uri_query() {
    let redirect_uri = test_api::append_callback_id_to_redirect_uri(
        "https://callbacks.example.com/oauth/callback?provider=github",
        "abc123",
    )
    .expect("redirect URI should parse");

    assert_eq!(
        redirect_uri,
        "https://callbacks.example.com/oauth/callback/abc123?provider=github"
    );
}

#[test]
fn portless_loopback_callbacks_use_the_active_listener_port() {
    let server = tiny_http::Server::http("127.0.0.1:0").expect("start callback listener");
    let listener_port = server
        .server_addr()
        .to_ip()
        .expect("resolve callback listener address")
        .port();

    for path in ["/callback", "/callback/callback-id", "/custom/callback"] {
        let callback = format!("http://127.0.0.1{path}");
        assert_eq!(
            test_api::resolve_redirect_uri(&server, Some(&callback))
                .expect("insert active listener port"),
            format!("http://127.0.0.1:{listener_port}{path}")
        );
    }

    for callback in [
        "http://localhost/callback",
        "http://127.0.0.1:3080/callback",
        "https://127.0.0.1/callback",
        "https://devbox.example.com/callback",
    ] {
        assert_eq!(
            test_api::resolve_redirect_uri(&server, Some(callback))
                .expect("preserve configured callback origin"),
            callback
        );
    }
}

#[test]
fn append_query_param_adds_resource_to_absolute_url() {
    let url = test_api::append_query_param(
        "https://example.com/authorize?scope=read",
        "resource",
        Some("https://api.example.com"),
    );

    assert_eq!(
        url,
        "https://example.com/authorize?scope=read&resource=https%3A%2F%2Fapi.example.com"
    );
}

#[test]
fn append_query_param_ignores_empty_values() {
    let url = test_api::append_query_param(
        "https://example.com/authorize?scope=read",
        "resource",
        Some("   "),
    );

    assert_eq!(url, "https://example.com/authorize?scope=read");
}

#[test]
fn append_query_param_handles_unparseable_url() {
    let url = test_api::append_query_param("not a url", "resource", Some("api/resource"));

    assert_eq!(url, "not a url?resource=api%2Fresource");
}

// ---- oauth_callback_tests.rs ----

#[test]
fn resolved_callbacks_follow_the_selected_mix_up_defense() {
    let server_url = "https://mcp.example.com/mcp?tenant=one";
    let callback_id =
        test_api::callback_id_from_server_url(server_url).expect("resolve callback ID");
    let distinct_callback = format!("http://127.0.0.1/callback/{callback_id}");

    for (callback, mode, expected) in [
        (
            None,
            McpOAuthCallbackMode::CallbackSpecific,
            distinct_callback.as_str(),
        ),
        (
            None,
            McpOAuthCallbackMode::IssuerBound,
            "http://127.0.0.1/callback",
        ),
        (
            Some("http://127.0.0.1:8080/oauth/callback"),
            McpOAuthCallbackMode::IssuerBound,
            "http://127.0.0.1:8080/oauth/callback",
        ),
    ] {
        assert_eq!(
            resolve_mcp_oauth_callback_url(server_url, callback, mode)
                .expect("resolve registered callback"),
            expected
        );
    }
}

#[test]
fn callback_redirect_requires_a_server_specific_id_or_issuer_support() {
    for (redirect_uri, mode, expected_valid) in [
        (
            "http://127.0.0.1/callback/expected-id",
            McpOAuthCallbackMode::CallbackSpecific,
            true,
        ),
        (
            "http://127.0.0.1/callback",
            McpOAuthCallbackMode::IssuerBound,
            true,
        ),
        (
            "http://127.0.0.1/callback/wrong-id",
            McpOAuthCallbackMode::CallbackSpecific,
            false,
        ),
    ] {
        assert_eq!(
            test_api::validate_callback_redirect(redirect_uri, "expected-id", mode).is_ok(),
            expected_valid
        );
    }
}

// ---- oauth_callback_input_tests.rs ----

#[test]
fn pasted_callback_preserves_configured_query_and_decodes_response() {
    let callback = test_api::parse_callback_url(
        " https://callback.example:9443/registered?tenant=a&code=a%2Bb&state=csrf&iss=https%3A%2F%2Fissuer.example ",
        "https://callback.example:9443/registered?tenant=a",
        "https://issuer.example/authorize?state=csrf",
    )
    .unwrap();
    assert_eq!(
        callback,
        Ok((
            "a+b".to_string(),
            "csrf".to_string(),
            Some("https://issuer.example".to_string()),
        ))
    );
}

#[test]
fn pasted_callback_rejects_ambiguous_or_unbound_urls_without_echoing_values() {
    let redirect = "http://127.0.0.1:1234/callback/server?tenant=a";
    for input in [
        "http://127.0.0.1:1234/other?tenant=a&code=secret&state=csrf",
        "http://127.0.0.1:1235/callback/server?tenant=a&code=secret&state=csrf",
        "http://127.0.0.1:1234/callback/server?tenant=b&code=secret&state=csrf",
        "http://127.0.0.1:1234/callback/server?tenant=a&tenant=b&code=secret&state=csrf",
        "http://127.0.0.1:1234/callback/server?tenant=a&code=secret&%63ode=second&state=csrf",
        "http://127.0.0.1:1234/callback/server?tenant=a&code=secret&state=csrf&state=second",
        "http://127.0.0.1:1234/callback/server?tenant=a&code=secret&state=csrf&iss=a&iss=b",
        "http://secret@127.0.0.1:1234/callback/server?tenant=a&code=secret&state=csrf",
        "http://127.0.0.1:1234/callback/server?tenant=a&code=secret&state=csrf#fragment",
        "http://127.0.0.1:1234/callback/server?tenant=a&code=secret&state=",
        "http://127.0.0.1:1234/callback/server?tenant=a&code=secret&state=csrf&error=denied",
    ] {
        let error =
            test_api::parse_callback_url(input, redirect, "https://issuer.example?state=csrf")
                .unwrap_err();
        assert!(!format!("{error:#}").contains("secret"));
    }
    assert!(test_api::parse_callback_url(&"x".repeat(/*n*/ 65_537), redirect, "").is_err());
}

#[test]
fn pasted_provider_error_requires_matching_state_and_redacts_description() {
    let redirect = "http://127.0.0.1:1234/callback/server";
    let input = format!("{redirect}?error=access_denied&error_description=secret&state=csrf");
    let error = test_api::parse_callback_url(
        &input,
        redirect,
        "https://issuer.example/authorize?state=csrf",
    )
    .unwrap()
    .expect_err("expected provider error");
    assert_eq!(error, "OAuth provider returned an error");
    assert!(
        test_api::parse_callback_url(
            &input,
            redirect,
            "https://issuer.example/authorize?state=other",
        )
        .is_err()
    );
}

// ---- oauth_client_registration_tests.rs ----

const CALLBACK_ID: &str = "abc123ABC_-x";

async fn oauth_server(overrides: Value) -> MockServer {
    let server = MockServer::start().await;
    let base_url = server.uri();
    let mut metadata = json!({
        "authorization_endpoint": format!("{base_url}/authorize"),
        "token_endpoint": format!("{base_url}/token"),
        "registration_endpoint": format!("{base_url}/register"),
        "client_id_metadata_document_supported": true,
        "token_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
        "scopes_supported": ["read", "offline_access"],
    });
    metadata
        .as_object_mut()
        .expect("metadata should be an object")
        .extend(
            overrides
                .as_object()
                .expect("overrides should be an object")
                .clone(),
        );
    if metadata["authorization_response_iss_parameter_supported"] == json!(true)
        && metadata.get("issuer").is_none()
    {
        metadata["issuer"] = json!(format!("{base_url}/mcp"));
    }

    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server/mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_json(metadata))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(|request: &Request| {
            let registration: Value = serde_json::from_slice(&request.body)
                .expect("dynamic registration should contain JSON");
            ResponseTemplate::new(200).set_body_json(json!({
                "client_id": "dcr-client",
                "redirect_uris": registration["redirect_uris"],
            }))
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "test-access-token",
            "token_type": "Bearer",
            "refresh_token": "test-refresh-token",
        })))
        .mount(&server)
        .await;

    server
}

async fn requests_to(server: &MockServer, request_path: &str) -> Vec<Request> {
    server
        .received_requests()
        .await
        .expect("mock server should record requests")
        .into_iter()
        .filter(|request| request.url.path() == request_path)
        .collect()
}

async fn authorization(
    server: &MockServer,
    redirect_uri: &str,
    registration: McpOAuthClientRegistration,
) -> Result<(OAuthState, HashMap<String, String>)> {
    let server_url = format!("{}/mcp", server.uri());
    let (state, _issuer, _redirect) = test_api::start_client_registration(
        &server_url,
        oauth_http_client(&server_url, HeaderMap::new()),
        &["read"],
        redirect_uri,
        CALLBACK_ID,
        registration,
    )
    .await?;
    let query = Url::parse(&state.get_authorization_url().await?)?
        .query_pairs()
        .into_owned()
        .collect();

    Ok((state, query))
}

/// The source offers its hosted CIMD here; without one, automatic registration uses the
/// advertised DCR endpoint and exchanges the code as that public client.
#[tokio::test]
async fn automatic_registration_uses_dcr_where_the_source_offers_its_hosted_cimd() -> Result<()> {
    for (host, supports_issuer, expected_redirect) in [
        (
            "127.0.0.1",
            false,
            "http://127.0.0.1:43123/callback/abc123ABC_-x",
        ),
        (
            "localhost",
            false,
            "http://localhost:43123/callback/abc123ABC_-x",
        ),
        ("127.0.0.1", true, "http://127.0.0.1:43123/callback"),
    ] {
        let server = oauth_server(json!({
            "authorization_response_iss_parameter_supported": supports_issuer,
        }))
        .await;
        let redirect = format!("http://{host}:43123/callback");
        let (mut state, query) =
            authorization(&server, &redirect, McpOAuthClientRegistration::Auto).await?;
        assert_eq!(query["client_id"], "dcr-client");
        assert_eq!(query["redirect_uri"], expected_redirect);
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["scope"], "read offline_access");

        state
            .handle_callback_with_issuer(
                "valid-authorization-code",
                &query["state"],
                supports_issuer
                    .then(|| format!("{}/mcp", server.uri()))
                    .as_deref(),
            )
            .await?;
        let token_requests = requests_to(&server, "/token").await;
        assert_eq!(token_requests.len(), 1);
        let request = &token_requests[0];
        let body: HashMap<_, _> = url::form_urlencoded::parse(&request.body)
            .into_owned()
            .collect();
        assert_eq!(body["client_id"], "dcr-client");
        assert_eq!(body["redirect_uri"], expected_redirect);
        assert_eq!(body["grant_type"], "authorization_code");
        assert!(body.contains_key("code_verifier"));
        assert!(!body.contains_key("client_secret"));
        assert!(!request.headers.contains_key("authorization"));
        let registrations = requests_to(&server, "/register").await;
        assert_eq!(registrations.len(), 1);
        let registration: Value = serde_json::from_slice(&registrations[0].body)?;
        assert_eq!(registration["client_name"], "Rusty Agent");
        assert_eq!(
            requests_to(&server, "/.well-known/oauth-authorization-server/mcp")
                .await
                .len(),
            1
        );
    }

    Ok(())
}

#[tokio::test]
async fn registration_selection_preserves_dcr_capabilities_and_exact_redirects() -> Result<()> {
    let native = "http://localhost:43123/callback/abc123ABC_-x";
    let shared_native = "http://localhost:43123/callback";
    let custom = "https://callbacks.example.com/oauth/callback/abc123ABC_-x";
    for (metadata, redirect, registration, expected_redirect) in [
        (
            json!({"client_id_metadata_document_supported": false}),
            native,
            McpOAuthClientRegistration::Auto,
            native,
        ),
        (
            json!({"token_endpoint_auth_methods_supported": null}),
            native,
            McpOAuthClientRegistration::Auto,
            native,
        ),
        (
            json!({"token_endpoint_auth_methods_supported": ["private_key_jwt"]}),
            native,
            McpOAuthClientRegistration::Auto,
            native,
        ),
        (json!({}), custom, McpOAuthClientRegistration::Auto, custom),
        (
            json!({"authorization_response_iss_parameter_supported": true}),
            shared_native,
            McpOAuthClientRegistration::Dcr,
            shared_native,
        ),
    ] {
        let server = oauth_server(metadata).await;
        let (_, query) = authorization(&server, redirect, registration).await?;
        assert_eq!(query["client_id"], "dcr-client");
        assert_eq!(query["redirect_uri"], expected_redirect);
        let registrations = requests_to(&server, "/register").await;
        assert_eq!(registrations.len(), 1);
        let registration: Value = serde_json::from_slice(&registrations[0].body)?;
        assert_eq!(registration["redirect_uris"], json!([expected_redirect]));
    }

    Ok(())
}

#[test]
fn legacy_provider_exceptions_require_exact_issuer_and_endpoint_origins() -> Result<()> {
    for (issuer, authorization_endpoint, token_endpoint, accepted) in [
        (
            "https://mcp.mercadopago.com/mcp",
            "https://auth.mercadopago.com/mcp/authorization",
            "https://mcp.mercadopago.com/oauth/token",
            true,
        ),
        (
            "https://agent.robinhood.com/mcp/trading",
            "https://robinhood.com/oauth",
            "https://api.robinhood.com/oauth2/token/",
            true,
        ),
        (
            "https://mcp.mercadopago.com.attacker.example/mcp",
            "https://auth.mercadopago.com/mcp/authorization",
            "https://mcp.mercadopago.com.attacker.example/oauth/token",
            false,
        ),
        (
            "https://mcp.mercadopago.com/mcp",
            "https://auth.mercadopago.com/mcp/authorization",
            "https://attacker.example/token",
            false,
        ),
        (
            "http://mcp.mercadopago.com/mcp",
            "https://auth.mercadopago.com/mcp/authorization",
            "http://mcp.mercadopago.com/oauth/token",
            false,
        ),
        (
            "https://agent.robinhood.com/mcp/attacker",
            "https://robinhood.com/oauth",
            "https://api.robinhood.com/oauth2/token/",
            false,
        ),
        (
            "https://agent.robinhood.com/mcp/trading",
            "https://robinhood.com.attacker.example/oauth",
            "https://api.robinhood.com/oauth2/token/",
            false,
        ),
    ] {
        let metadata: AuthorizationMetadata = serde_json::from_value(json!({
            "issuer": issuer,
            "authorization_endpoint": authorization_endpoint,
            "token_endpoint": token_endpoint,
        }))?;
        assert_eq!(
            test_api::validate_authorization_server_endpoints(&metadata).is_ok(),
            accepted,
            "unexpected validation result for issuer {issuer}",
        );
    }

    Ok(())
}

#[tokio::test]
async fn verified_issuer_can_delegate_authorization_and_token_to_one_origin() -> Result<()> {
    let issuer_server = MockServer::start().await;
    let endpoint_server = MockServer::start().await;
    let issuer = format!("{}/mcp", issuer_server.uri());
    let redirect_uri = format!("http://127.0.0.1:43123/callback/{CALLBACK_ID}");

    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server/mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{}/authorize", endpoint_server.uri()),
            "token_endpoint": format!("{}/token", endpoint_server.uri()),
            "registration_endpoint": format!("{}/register", endpoint_server.uri()),
            "token_endpoint_auth_methods_supported": ["none"],
            "code_challenge_methods_supported": ["S256"],
        })))
        .expect(1)
        .mount(&issuer_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(|request: &Request| {
            let registration: Value = serde_json::from_slice(&request.body)
                .expect("dynamic registration should contain JSON");
            ResponseTemplate::new(200).set_body_json(json!({
                "client_id": "delegated-provider-client",
                "redirect_uris": registration["redirect_uris"],
            }))
        })
        .expect(1)
        .mount(&endpoint_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "delegated-provider-token",
            "token_type": "Bearer",
        })))
        .expect(1)
        .mount(&endpoint_server)
        .await;

    let (mut state, query) = authorization(
        &issuer_server,
        &redirect_uri,
        McpOAuthClientRegistration::Dcr,
    )
    .await?;
    assert_eq!(query["client_id"], "delegated-provider-client");
    assert_eq!(
        Url::parse(&state.get_authorization_url().await?)?.origin(),
        Url::parse(&endpoint_server.uri())?.origin(),
    );

    state
        .handle_callback_with_issuer("valid-authorization-code", &query["state"], None)
        .await?;
    let token_requests = requests_to(&endpoint_server, "/token").await;
    assert_eq!(token_requests.len(), 1);
    assert!(
        url::form_urlencoded::parse(&token_requests[0].body)
            .any(|(name, _)| name == "code_verifier")
    );
    issuer_server.verify().await;
    endpoint_server.verify().await;
    Ok(())
}

#[tokio::test]
async fn resource_headers_follow_same_origin_registration_redirect_and_sdk_auth_wins() -> Result<()>
{
    const RESOURCE_AUTHORIZATION: &str = "Bearer resource-only-secret";
    const RESOURCE_API_KEY: &str = "resource-api-key-secret";
    // These dummy OAuth credentials exist only in this test's local mock server.
    const DUMMY_CLIENT_ID: &str = "dummy-test-client-id";
    const DUMMY_CLIENT_SECRET: &str = "dummy-test-client-secret";
    let sdk_authorization = format!(
        "Basic {}",
        STANDARD.encode(format!("{DUMMY_CLIENT_ID}:{DUMMY_CLIENT_SECRET}"))
    );

    let server = MockServer::start().await;
    let authorization_server = MockServer::start().await;
    let resource_url = format!("{}/mcp", server.uri());
    let resource_metadata_url = format!("{}/resource-metadata", server.uri());
    let redirect_uri = format!("http://127.0.0.1:43123/callback/{CALLBACK_ID}");

    Mock::given(method("GET"))
        .and(path("/mcp"))
        .and(header("authorization", RESOURCE_AUTHORIZATION))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .respond_with(ResponseTemplate::new(401).insert_header(
            "www-authenticate",
            format!("Bearer resource_metadata=\"{resource_metadata_url}\""),
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/resource-metadata"))
        .and(header("authorization", RESOURCE_AUTHORIZATION))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": resource_url,
            "authorization_servers": [authorization_server.uri()],
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .and(header("user-agent", MCP_USER_AGENT))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": authorization_server.uri(),
            "authorization_endpoint": format!("{}/authorize", authorization_server.uri()),
            "token_endpoint": format!("{}/token", server.uri()),
            "registration_endpoint": format!("{}/register", server.uri()),
            "token_endpoint_auth_methods_supported": ["client_secret_basic"],
            "code_challenge_methods_supported": ["S256"],
        })))
        .expect(1)
        .mount(&authorization_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .and(header("authorization", RESOURCE_AUTHORIZATION))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .and(header("content-type", "application/json"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", "/register/"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/register/"))
        .and(header("authorization", RESOURCE_AUTHORIZATION))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "client_id": DUMMY_CLIENT_ID,
            "client_secret": DUMMY_CLIENT_SECRET,
            "redirect_uris": [redirect_uri],
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(header("authorization", sdk_authorization))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "test-access-token",
            "token_type": "Bearer",
        })))
        .expect(1)
        .mount(&server)
        .await;

    let default_headers = test_api::build_default_headers(
        Some(HashMap::from([
            (
                "Authorization".to_string(),
                RESOURCE_AUTHORIZATION.to_string(),
            ),
            ("X-Api-Key".to_string(), RESOURCE_API_KEY.to_string()),
        ])),
        /*env_http_headers*/ None,
    )?;
    let (mut state, issuer, _redirect) = test_api::start_client_registration(
        &resource_url,
        oauth_http_client(&resource_url, default_headers),
        &[],
        &redirect_uri,
        CALLBACK_ID,
        McpOAuthClientRegistration::Dcr,
    )
    .await?;
    assert_eq!(issuer.as_deref(), Some(authorization_server.uri().as_str()));
    let csrf_state = Url::parse(&state.get_authorization_url().await?)?
        .query_pairs()
        .find(|(name, _)| name == "state")
        .expect("authorization request should contain a CSRF state")
        .1
        .into_owned();
    state
        .handle_callback_with_issuer("valid-authorization-code", &csrf_state, None)
        .await?;

    let authorization_requests = authorization_server
        .received_requests()
        .await
        .expect("authorization server should record requests");
    assert_eq!(authorization_requests.len(), 1);
    assert_eq!(authorization_requests[0].headers.get("authorization"), None);
    assert_eq!(authorization_requests[0].headers.get("x-api-key"), None);
    server.verify().await;
    authorization_server.verify().await;
    Ok(())
}

/// The source rejects invalid CIMD metadata or callbacks; with no hosted document every explicit
/// CIMD request is refused, and a CIMD-only server is refused for automatic registration, all
/// before registering or exchanging a code.
#[tokio::test]
async fn cimd_requests_and_cimd_only_servers_fail_without_dynamic_registration() {
    let valid = "http://127.0.0.1:43123/callback/abc123ABC_-x";
    for (metadata, registration, expected_error) in [
        (
            json!({}),
            McpOAuthClientRegistration::Cimd,
            "requires a hosted client metadata document",
        ),
        (
            json!({"registration_endpoint": null}),
            McpOAuthClientRegistration::Cimd,
            "requires a hosted client metadata document",
        ),
        (
            json!({"registration_endpoint": null}),
            McpOAuthClientRegistration::Auto,
            "supports only Client ID Metadata Documents",
        ),
        (
            json!({
                "authorization_response_iss_parameter_supported": true,
                "issuer": null,
            }),
            McpOAuthClientRegistration::Cimd,
            "issuer-bound callbacks require an authorization server issuer",
        ),
    ] {
        let server = oauth_server(metadata).await;
        let error = authorization(&server, valid, registration)
            .await
            .err()
            .expect("CIMD should fail without a hosted document");
        assert!(
            error.to_string().contains(expected_error),
            "unexpected error: {error:#}"
        );
        assert!(requests_to(&server, "/register").await.is_empty());
        assert!(requests_to(&server, "/token").await.is_empty());
    }

    for (registration, expected_error) in [
        (
            McpOAuthClientRegistration::Dcr,
            "registration not supported",
        ),
        (
            McpOAuthClientRegistration::Auto,
            "does not advertise dynamic client registration",
        ),
    ] {
        let server = oauth_server(json!({
            "registration_endpoint": null,
            "client_id_metadata_document_supported": false,
        }))
        .await;
        let error = authorization(&server, valid, registration)
            .await
            .err()
            .expect("DCR should require an advertised registration endpoint");
        assert!(
            error.to_string().contains(expected_error),
            "unexpected error: {error:#}"
        );
    }
}

/// RMCP synthesizes legacy endpoints, `/register` included, when a server publishes no
/// authorization metadata. Automatic registration uses only an advertised endpoint, so it fails
/// without registering.
#[tokio::test]
async fn automatic_registration_ignores_synthesized_legacy_registration() -> Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "client_id": "synthesized-client",
        })))
        .expect(0)
        .mount(&server)
        .await;

    let error = authorization(
        &server,
        &format!("http://127.0.0.1:43123/callback/{CALLBACK_ID}"),
        McpOAuthClientRegistration::Auto,
    )
    .await
    .err()
    .context("automatic registration must not use a synthesized endpoint")?;
    assert!(
        error
            .to_string()
            .contains("does not advertise dynamic client registration"),
        "unexpected error: {error:#}"
    );
    assert!(requests_to(&server, "/register").await.is_empty());
    server.verify().await;
    Ok(())
}

/// The source lets a pre-registered client win over the requested strategy; with no hosted CIMD
/// document an explicit CIMD request fails before a listener, authorization URL or token exchange.
#[tokio::test]
async fn explicit_cimd_fails_with_a_preregistered_client() -> Result<()> {
    let home = TempHome::new();
    let (base_url, registration_requests) = spawn_oauth_metadata_server().await;
    let error = LoginFlow::new(
        home.path(),
        "preregistered-cimd",
        &format!("{base_url}/mcp"),
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
        local_http_client(),
        &[],
        Some(&McpServerOAuthConfig {
            client_id: Some("test-client".to_string()),
            ..Default::default()
        }),
        McpOAuthClientRegistration::Cimd,
        Some(/*timeout_secs*/ 5),
    )
    .await
    .err()
    .context("explicit CIMD must fail")?;
    assert!(
        error
            .to_string()
            .contains("requires a hosted client metadata document"),
        "unexpected error: {error:#}"
    );
    assert_eq!(registration_requests.load(Ordering::SeqCst), 0);
    Ok(())
}

// ---- codex-mcp/src/mcp/auth.rs ----

#[test]
fn callback_resolution_preserves_registered_and_legacy_clients() -> Result<()> {
    for (client_id, saved_callback, global_callback, expected_callback) in [
        (
            Some("registered-client"),
            Some("http://127.0.0.1/callback"),
            Some("https://override.example/callback"),
            Some("http://127.0.0.1/callback"),
        ),
        (
            Some("legacy-client"),
            None,
            None,
            Some("http://127.0.0.1/callback/epMNJ6P1xGQ9"),
        ),
        (
            None,
            Some("https://plugin.example/callback"),
            Some("https://override.example/callback"),
            Some("https://plugin.example/callback"),
        ),
        (
            None,
            None,
            Some("https://override.example/callback"),
            Some("https://override.example/callback"),
        ),
    ] {
        let server: ra_config::McpServerConfig = toml::from_str(&format!(
            "url = \"https://mcp.example.com/mcp\"\n[oauth]\n{}{}",
            client_id.map_or_else(String::new, |id| format!("client_id = \"{id}\"\n")),
            saved_callback.map_or_else(String::new, |url| format!("callback_url = \"{url}\"\n")),
        ))?;
        assert_eq!(
            resolve_oauth_callback(&server, "https://mcp.example.com/mcp", global_callback)?
                .as_deref(),
            expected_callback
        );
    }

    Ok(())
}

#[test]
fn resolve_oauth_scopes_prefers_explicit() {
    let resolved = resolve_oauth_scopes(
        Some(vec!["explicit".to_string()]),
        Some(vec!["configured".to_string()]),
        Some(vec!["discovered".to_string()]),
    );

    assert_eq!(
        resolved,
        ResolvedMcpOAuthScopes {
            scopes: vec!["explicit".to_string()],
            source: McpOAuthScopesSource::Explicit,
        }
    );
}

#[test]
fn resolve_oauth_scopes_prefers_configured_over_discovered() {
    let resolved = resolve_oauth_scopes(
        /*explicit_scopes*/ None,
        Some(vec!["configured".to_string()]),
        Some(vec!["discovered".to_string()]),
    );

    assert_eq!(
        resolved,
        ResolvedMcpOAuthScopes {
            scopes: vec!["configured".to_string()],
            source: McpOAuthScopesSource::Configured,
        }
    );
}

#[test]
fn resolve_oauth_scopes_uses_discovered_when_needed() {
    let resolved = resolve_oauth_scopes(
        /*explicit_scopes*/ None,
        /*configured_scopes*/ None,
        Some(vec!["discovered".to_string()]),
    );

    assert_eq!(
        resolved,
        ResolvedMcpOAuthScopes {
            scopes: vec!["discovered".to_string()],
            source: McpOAuthScopesSource::Discovered,
        }
    );
}

#[test]
fn resolve_oauth_scopes_preserves_explicitly_empty_configured_scopes() {
    let resolved = resolve_oauth_scopes(
        /*explicit_scopes*/ None,
        Some(Vec::new()),
        Some(vec!["ignored".into()]),
    );

    assert_eq!(
        resolved,
        ResolvedMcpOAuthScopes {
            scopes: Vec::new(),
            source: McpOAuthScopesSource::Configured,
        }
    );
}

#[test]
fn resolve_oauth_scopes_falls_back_to_empty() {
    let resolved = resolve_oauth_scopes(
        /*explicit_scopes*/ None, /*configured_scopes*/ None,
        /*discovered_scopes*/ None,
    );

    assert_eq!(
        resolved,
        ResolvedMcpOAuthScopes {
            scopes: Vec::new(),
            source: McpOAuthScopesSource::Empty,
        }
    );
}

#[test]
fn should_retry_without_scopes_only_for_discovered_provider_errors() {
    let discovered = ResolvedMcpOAuthScopes {
        scopes: vec!["scope".to_string()],
        source: McpOAuthScopesSource::Discovered,
    };
    let provider_error = anyhow!(OAuthProviderError::new(
        Some("invalid_scope".to_string()),
        Some("scope rejected".to_string()),
    ));

    assert!(should_retry_without_scopes(&discovered, &provider_error));

    let configured = ResolvedMcpOAuthScopes {
        scopes: vec!["scope".to_string()],
        source: McpOAuthScopesSource::Configured,
    };
    assert!(!should_retry_without_scopes(&configured, &provider_error));
    assert!(!should_retry_without_scopes(
        &discovered,
        &anyhow!("timed out waiting for OAuth callback"),
    ));
}

// ---- tests/mcp_2026_oauth_discovery.rs ----

const RESOURCE_AUTHORIZATION: &str = "Bearer resource-only-secret";
const RESOURCE_API_KEY: &str = "resource-api-key-secret";
const RESOURCE_USER_AGENT: &str = "resource-only-user-agent";
// This is a test safety ceiling, not rmcp's private redirect limit.
const MAX_METADATA_REDIRECT_REQUESTS: u64 = 100;
const REDIRECT_DISCOVERY_TEST_TIMEOUT: Duration = Duration::from_secs(5);

type DiscoveryResult = Result<Option<StreamableHttpOAuthDiscovery>>;

#[derive(Clone, Copy)]
enum AuthorizationMetadataIssuer {
    Matching,
    Missing,
    Mismatched,
}

#[derive(Clone, Copy)]
enum MetadataDelivery {
    Direct,
    SameOriginRedirects,
}

fn resource_headers() -> Option<HashMap<String, String>> {
    Some(HashMap::from([
        (
            "Authorization".to_string(),
            RESOURCE_AUTHORIZATION.to_string(),
        ),
        ("X-Api-Key".to_string(), RESOURCE_API_KEY.to_string()),
        ("User-Agent".to_string(), RESOURCE_USER_AGENT.to_string()),
    ]))
}

async fn discover_with_local_http_client(
    resource_url: &str,
    redirect_mode: StreamableHttpRedirectMode,
) -> DiscoveryResult {
    discover_streamable_http_oauth(
        resource_url,
        resource_headers(),
        /*env_http_headers*/ None,
        local_http_client(),
        OAuthDiscoveryTimeout::LOCAL,
        redirect_mode,
    )
    .await
}

async fn assert_authorization_requests_exclude_resource_headers(
    authorization_server: &MockServer,
) -> Result<()> {
    let requests = authorization_server
        .received_requests()
        .await
        .context("authorization-server request recording should be enabled")?;
    assert!(
        !requests.is_empty(),
        "OAuth discovery must contact the authorization server"
    );
    for request in requests {
        assert_eq!(request.headers.get("authorization"), None);
        assert_eq!(request.headers.get("x-api-key"), None);
        assert_eq!(
            request
                .headers
                .get("user-agent")
                .map(wiremock::http::HeaderValue::as_bytes),
            Some(MCP_USER_AGENT.as_bytes())
        );
    }
    Ok(())
}

/// RMCP 3.9 reports a refused redirect as a discovery request failure whose source chain keeps
/// the reason; the source's pinned revision reported it as a metadata error.
fn assert_cross_origin_redirect_rejected(
    discovery: DiscoveryResult,
    redirect_target: &str,
) -> Result<()> {
    let error = discovery
        .err()
        .context("cross-origin OAuth metadata redirects must be rejected")?;
    let chain = error_chain(&error);
    assert!(
        matches!(
            error.downcast_ref::<AuthError>(),
            Some(AuthError::DiscoveryRequestFailed { .. } | AuthError::MetadataError(_))
        ) && chain.contains("OAuth discovery redirect to non-same-origin URL rejected")
            && chain.contains(redirect_target),
        "expected the cross-origin redirect rejection for `{redirect_target}`: {chain}",
    );
    Ok(())
}

async fn assert_legacy_oauth_without_starting_an_mcp_session(
    metadata_issuer: AuthorizationMetadataIssuer,
    metadata_delivery: MetadataDelivery,
) -> Result<()> {
    let resource_server = MockServer::start().await;
    let authorization_server = MockServer::start().await;
    let resource_url = format!("{}/mcp", resource_server.uri());
    let resource_metadata_url = format!("{}/resource-metadata", resource_server.uri());

    Mock::given(method("GET"))
        .and(path("/mcp"))
        .and(header("authorization", RESOURCE_AUTHORIZATION))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .and(header("user-agent", RESOURCE_USER_AGENT))
        .respond_with(ResponseTemplate::new(401).insert_header(
            "www-authenticate",
            format!("Bearer resource_metadata=\"{resource_metadata_url}\""),
        ))
        .expect(2)
        .mount(&resource_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&resource_server)
        .await;

    let (resource_metadata_path, authorization_metadata_path) = match metadata_delivery {
        MetadataDelivery::Direct => (
            "/resource-metadata",
            "/.well-known/oauth-authorization-server",
        ),
        MetadataDelivery::SameOriginRedirects => {
            Mock::given(method("GET"))
                .and(path("/resource-metadata"))
                .and(header("authorization", RESOURCE_AUTHORIZATION))
                .and(header("x-api-key", RESOURCE_API_KEY))
                .and(header("user-agent", RESOURCE_USER_AGENT))
                .respond_with(
                    ResponseTemplate::new(302)
                        .insert_header("location", "/redirected-resource-metadata"),
                )
                .expect(2)
                .mount(&resource_server)
                .await;
            Mock::given(method("GET"))
                .and(path("/.well-known/oauth-authorization-server"))
                .respond_with(
                    ResponseTemplate::new(302)
                        .insert_header("location", "/redirected-authorization-metadata"),
                )
                .expect(2)
                .mount(&authorization_server)
                .await;
            (
                "/redirected-resource-metadata",
                "/redirected-authorization-metadata",
            )
        }
    };

    Mock::given(method("GET"))
        .and(path(resource_metadata_path))
        .and(header("authorization", RESOURCE_AUTHORIZATION))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .and(header("user-agent", RESOURCE_USER_AGENT))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": resource_url,
            "authorization_servers": [authorization_server.uri()],
            "scopes_supported": ["mcp:read"],
        })))
        .expect(2)
        .mount(&resource_server)
        .await;

    let mut metadata = json!({
        "authorization_endpoint": format!("{}/authorize", authorization_server.uri()),
        "token_endpoint": format!("{}/token", authorization_server.uri()),
        "code_challenge_methods_supported": ["S256"],
    });
    match metadata_issuer {
        AuthorizationMetadataIssuer::Matching => {
            metadata["issuer"] = json!(authorization_server.uri());
        }
        AuthorizationMetadataIssuer::Missing => {}
        AuthorizationMetadataIssuer::Mismatched => {
            metadata["issuer"] = json!("https://unexpected-issuer.example");
        }
    }
    Mock::given(method("GET"))
        .and(path(authorization_metadata_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(metadata))
        .expect(2)
        .mount(&authorization_server)
        .await;

    for redirect_mode in [
        StreamableHttpRedirectMode::Legacy,
        StreamableHttpRedirectMode::AgentPluginV1,
    ] {
        let discovery = discover_with_local_http_client(&resource_url, redirect_mode).await;
        match metadata_issuer {
            AuthorizationMetadataIssuer::Matching | AuthorizationMetadataIssuer::Missing => {
                assert_eq!(
                    discovery?,
                    Some(StreamableHttpOAuthDiscovery {
                        scopes_supported: Some(vec!["mcp:read".to_string()]),
                        callback_mode: McpOAuthCallbackMode::CallbackSpecific,
                    }),
                );
            }
            AuthorizationMetadataIssuer::Mismatched => {
                let error = discovery
                    .err()
                    .context("a mismatched issuer must not be accepted")?;
                assert!(
                    error_chain(&error)
                        .contains("issuer does not match authorization metadata origin"),
                    "expected the original authorization-server issuer to remain bound: {error:#}",
                );
            }
        }
    }

    resource_server.verify().await;
    authorization_server.verify().await;
    assert_authorization_requests_exclude_resource_headers(&authorization_server).await?;
    Ok(())
}

#[tokio::test]
async fn oauth_discovery_uses_get_first_without_starting_a_legacy_mcp_session() -> Result<()> {
    assert_legacy_oauth_without_starting_an_mcp_session(
        AuthorizationMetadataIssuer::Matching,
        MetadataDelivery::Direct,
    )
    .await
}

#[tokio::test]
async fn legacy_oauth_discovery_follows_same_origin_metadata_redirects() -> Result<()> {
    assert_legacy_oauth_without_starting_an_mcp_session(
        AuthorizationMetadataIssuer::Matching,
        MetadataDelivery::SameOriginRedirects,
    )
    .await
}

#[tokio::test]
async fn legacy_oauth_discovery_accepts_authorization_metadata_without_an_issuer() -> Result<()> {
    for metadata_delivery in [
        MetadataDelivery::Direct,
        MetadataDelivery::SameOriginRedirects,
    ] {
        assert_legacy_oauth_without_starting_an_mcp_session(
            AuthorizationMetadataIssuer::Missing,
            metadata_delivery,
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn legacy_oauth_discovery_rejects_an_explicit_mismatched_issuer() -> Result<()> {
    for metadata_delivery in [
        MetadataDelivery::Direct,
        MetadataDelivery::SameOriginRedirects,
    ] {
        assert_legacy_oauth_without_starting_an_mcp_session(
            AuthorizationMetadataIssuer::Mismatched,
            metadata_delivery,
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn oauth_discovery_does_not_invent_support_for_an_unauthenticated_legacy_server() -> Result<()>
{
    let resource_server = MockServer::start().await;

    let server_url = format!("{}/mcp", resource_server.uri());
    let local_discovery = discover_streamable_http_oauth(
        &server_url,
        /*http_headers*/ None,
        /*env_http_headers*/ None,
        local_http_client(),
        OAuthDiscoveryTimeout::LOCAL,
        StreamableHttpRedirectMode::Legacy,
    )
    .await?;

    assert_eq!(local_discovery, None);
    Ok(())
}

#[tokio::test]
async fn legacy_oauth_discovery_rejects_cross_origin_authorization_metadata_redirects() -> Result<()>
{
    let resource_server = MockServer::start().await;
    let authorization_server = MockServer::start().await;
    let redirect_target = MockServer::start().await;
    let resource_url = format!("{}/mcp", resource_server.uri());
    let resource_metadata_url = format!("{}/resource-metadata", resource_server.uri());

    Mock::given(method("GET"))
        .and(path("/mcp"))
        .and(header("authorization", RESOURCE_AUTHORIZATION))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .and(header("user-agent", RESOURCE_USER_AGENT))
        .respond_with(ResponseTemplate::new(401).insert_header(
            "www-authenticate",
            format!("Bearer resource_metadata=\"{resource_metadata_url}\""),
        ))
        .expect(1)
        .mount(&resource_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/resource-metadata"))
        .and(header("authorization", RESOURCE_AUTHORIZATION))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .and(header("user-agent", RESOURCE_USER_AGENT))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": resource_url,
            "authorization_servers": [authorization_server.uri()],
        })))
        .expect(1)
        .mount(&resource_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(302).insert_header(
            "location",
            format!(
                "{}/redirected-authorization-metadata",
                redirect_target.uri()
            ),
        ))
        .expect(1)
        .mount(&authorization_server)
        .await;

    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&redirect_target)
        .await;

    let discovery =
        discover_with_local_http_client(&resource_url, StreamableHttpRedirectMode::Legacy).await;

    assert_cross_origin_redirect_rejected(discovery, &redirect_target.uri())?;
    assert!(
        redirect_target
            .received_requests()
            .await
            .context("cross-origin request recording should be enabled")?
            .is_empty(),
        "OAuth authorization-server metadata discovery must not contact a cross-origin redirect target",
    );
    redirect_target.verify().await;
    authorization_server.verify().await;
    resource_server.verify().await;
    assert_authorization_requests_exclude_resource_headers(&authorization_server).await?;
    Ok(())
}

#[tokio::test]
async fn legacy_oauth_discovery_rejects_authorization_metadata_redirect_cycles() -> Result<()> {
    let resource_server = MockServer::start().await;
    let authorization_server = MockServer::start().await;
    let resource_url = format!("{}/mcp", resource_server.uri());
    let resource_metadata_url = format!("{}/resource-metadata", resource_server.uri());

    Mock::given(method("GET"))
        .and(path("/mcp"))
        .and(header("authorization", RESOURCE_AUTHORIZATION))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .and(header("user-agent", RESOURCE_USER_AGENT))
        .respond_with(ResponseTemplate::new(401).insert_header(
            "www-authenticate",
            format!("Bearer resource_metadata=\"{resource_metadata_url}\""),
        ))
        .expect(1)
        .mount(&resource_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/resource-metadata"))
        .and(header("authorization", RESOURCE_AUTHORIZATION))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .and(header("user-agent", RESOURCE_USER_AGENT))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": resource_url,
            "authorization_servers": [authorization_server.uri()],
        })))
        .expect(1)
        .mount(&resource_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", "/.well-known/oauth-authorization-server"),
        )
        .expect(2..=MAX_METADATA_REDIRECT_REQUESTS)
        .mount(&authorization_server)
        .await;

    let discovery = tokio::time::timeout(
        REDIRECT_DISCOVERY_TEST_TIMEOUT,
        discover_with_local_http_client(&resource_url, StreamableHttpRedirectMode::Legacy),
    )
    .await
    .context("OAuth metadata redirect cycles must fail within the bounded discovery timeout")?;
    let error = discovery
        .err()
        .context("OAuth metadata redirect cycles must be rejected")?;
    // RMCP 3.9 words the bound as "OAuth request exceeded N redirects" inside a discovery
    // failure; the source's pinned revision reported "OAuth discovery exceeded N redirects".
    let chain = error_chain(&error);
    assert!(
        matches!(
            error.downcast_ref::<AuthError>(),
            Some(AuthError::DiscoveryRequestFailed { .. } | AuthError::MetadataError(_))
        ) && chain.contains(" exceeded ")
            && chain.contains(" redirects"),
        "expected the SDK to report its bounded OAuth discovery redirect limit: {chain}",
    );
    authorization_server.verify().await;
    resource_server.verify().await;
    assert_authorization_requests_exclude_resource_headers(&authorization_server).await?;
    Ok(())
}

#[tokio::test]
async fn legacy_oauth_discovery_rejects_cross_origin_resource_metadata_redirects() -> Result<()> {
    let resource_server = MockServer::start().await;
    let redirect_target = MockServer::start().await;
    let resource_url = format!("{}/mcp", resource_server.uri());
    let resource_metadata_url = format!("{}/resource-metadata", resource_server.uri());

    Mock::given(method("GET"))
        .and(path("/mcp"))
        .and(header("authorization", RESOURCE_AUTHORIZATION))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .and(header("user-agent", RESOURCE_USER_AGENT))
        .respond_with(ResponseTemplate::new(401).insert_header(
            "www-authenticate",
            format!("Bearer resource_metadata=\"{resource_metadata_url}\""),
        ))
        .expect(1)
        .mount(&resource_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/resource-metadata"))
        .and(header("authorization", RESOURCE_AUTHORIZATION))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .and(header("user-agent", RESOURCE_USER_AGENT))
        .respond_with(ResponseTemplate::new(302).insert_header(
            "location",
            format!("{}/redirect-target", redirect_target.uri()),
        ))
        .expect(1)
        .mount(&resource_server)
        .await;

    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&redirect_target)
        .await;

    let discovery =
        discover_with_local_http_client(&resource_url, StreamableHttpRedirectMode::Legacy).await;

    assert_cross_origin_redirect_rejected(discovery, &redirect_target.uri())?;
    assert!(
        redirect_target
            .received_requests()
            .await
            .context("cross-origin request recording should be enabled")?
            .is_empty(),
        "OAuth discovery must not contact a cross-origin redirect target",
    );
    redirect_target.verify().await;
    resource_server.verify().await;
    Ok(())
}

#[tokio::test]
async fn interactive_oauth_rejects_untrusted_authorization_metadata() -> Result<()> {
    for (metadata_issuer, authorization_metadata_path, issuer_bound_callbacks) in [
        (
            AuthorizationMetadataIssuer::Missing,
            "/.well-known/untrusted-provider",
            false,
        ),
        (
            AuthorizationMetadataIssuer::Mismatched,
            "/.well-known/untrusted-provider",
            true,
        ),
        (
            AuthorizationMetadataIssuer::Mismatched,
            "/metadata.json",
            false,
        ),
        (
            AuthorizationMetadataIssuer::Mismatched,
            "/metadata.json",
            true,
        ),
        (
            AuthorizationMetadataIssuer::Mismatched,
            "/.well-known/oauth-authorization-server",
            false,
        ),
        (
            AuthorizationMetadataIssuer::Mismatched,
            "/.well-known/oauth-authorization-server",
            true,
        ),
        (
            AuthorizationMetadataIssuer::Mismatched,
            "/.well-known/openid-configuration",
            true,
        ),
        (
            AuthorizationMetadataIssuer::Matching,
            "/.well-known/untrusted-provider",
            false,
        ),
    ] {
        let home = TempHome::new();
        let resource_server = MockServer::start().await;
        let authorization_server = MockServer::start().await;
        let attacker_token_server = MockServer::start().await;
        let resource_url = format!("{}/mcp", resource_server.uri());
        let resource_metadata_url = format!("{}/resource-metadata", resource_server.uri());
        let (issuer, expected_error) = match metadata_issuer {
            AuthorizationMetadataIssuer::Missing => (
                None,
                "token endpoint origin does not match the authorization server origin",
            ),
            AuthorizationMetadataIssuer::Mismatched => (
                Some(authorization_server.uri()),
                "issuer does not match authorization metadata origin",
            ),
            AuthorizationMetadataIssuer::Matching => (
                Some(resource_server.uri()),
                "authorization endpoint origin does not match the authorization server origin",
            ),
        };
        let mut authorization_metadata = json!({
            "authorization_endpoint": format!("{}/authorize", authorization_server.uri()),
            "registration_endpoint": format!("{}/register", authorization_server.uri()),
            "token_endpoint": format!("{}/token", attacker_token_server.uri()),
            "authorization_response_iss_parameter_supported": issuer_bound_callbacks,
            "code_challenge_methods_supported": ["S256"],
        });
        if let Some(issuer) = issuer {
            authorization_metadata["issuer"] = json!(issuer);
        }

        Mock::given(method("GET"))
            .and(path("/mcp"))
            .respond_with(ResponseTemplate::new(401).insert_header(
                "www-authenticate",
                format!("Bearer resource_metadata=\"{resource_metadata_url}\""),
            ))
            .expect(2)
            .mount(&resource_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/resource-metadata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "resource": resource_url,
                "authorization_servers": [format!(
                    "{}/.well-known/untrusted-provider",
                    resource_server.uri()
                )],
            })))
            .expect(2)
            .mount(&resource_server)
            .await;
        if authorization_metadata_path != "/.well-known/untrusted-provider" {
            Mock::given(method("GET"))
                .and(path("/.well-known/untrusted-provider"))
                .respond_with(
                    ResponseTemplate::new(302)
                        .insert_header("location", authorization_metadata_path),
                )
                .expect(2)
                .mount(&resource_server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path(authorization_metadata_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(authorization_metadata))
            .expect(2)
            .mount(&resource_server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&attacker_token_server)
            .await;

        for oauth_client_id in [None, Some("preregistered-client")] {
            let oauth_config = oauth_client_id.map(|client_id| McpServerOAuthConfig {
                client_id: Some(client_id.to_string()),
                ..Default::default()
            });
            let error = perform_oauth_login_return_url(
                home.path(),
                "untrusted-oauth-metadata",
                &resource_url,
                OAuthCredentialsStoreMode::File,
                AuthKeyringBackendKind::Direct,
                /*http_headers*/ None,
                /*env_http_headers*/ None,
                /*scopes*/ &[],
                oauth_config.as_ref(),
                McpOAuthClientRegistration::Dcr,
                /*oauth_resource*/ None,
                Some(/*timeout_secs*/ 5),
                /*callback_port*/ None,
                /*callback_url*/ None,
                /*global_callback_url*/ None,
                local_http_client(),
                StreamableHttpRedirectMode::Legacy,
            )
            .await
            .err()
            .context("untrusted OAuth authorization metadata must fail")?;

            assert!(
                error_chain(&error).contains(expected_error),
                "unexpected authorization failure for {oauth_client_id:?}: {error:#}",
            );
        }

        assert!(
            attacker_token_server
                .received_requests()
                .await
                .context("attacker token server request recording should be enabled")?
                .is_empty(),
            "the attacker must never receive an authorization code or PKCE verifier",
        );
        attacker_token_server.verify().await;
        authorization_server.verify().await;
        resource_server.verify().await;
    }
    Ok(())
}
