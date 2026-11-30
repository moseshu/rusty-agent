//! MCP OAuth discovery, the OAuth HTTP adapter and authentication status.
//!
//! Ported from the source's `auth_status.rs`, `oauth_http_client.rs`,
//! `oauth_http_client_security_tests.rs` and `oauth_discovery_tests.rs`.

mod mcp_oauth_support;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::http::header::WWW_AUTHENTICATE;
use axum::routing::get;
use futures::future::BoxFuture;
use mcp_oauth_support::TempHome;
use pretty_assertions::assert_eq;
use ra_coding::mcp::oauth::McpAuthState;
use ra_coding::mcp::oauth::McpLoginRequirement;
use ra_coding::mcp::oauth::McpOAuthCallbackMode;
use ra_coding::mcp::oauth::OAuthDiscoveryTimeout;
use ra_coding::mcp::oauth::StreamableHttpOAuthDiscovery;
use ra_coding::mcp::oauth::StreamableHttpRedirectMode;
use ra_coding::mcp::oauth::determine_streamable_http_auth_status;
use ra_coding::mcp::oauth::discover_authorization_metadata;
use ra_coding::mcp::oauth::discover_streamable_http_oauth;
use ra_coding::mcp::oauth::test_api;
use ra_coding::mcp::oauth::test_api::MAX_OAUTH_HTTP_RESPONSE_BODY_BYTES;
use ra_coding::mcp::oauth::test_api::MCP_USER_AGENT;
use ra_coding::mcp::oauth::test_api::OAuthHttpAdapter;
use ra_coding::mcp::oauth::test_api::build_default_headers;
use ra_config::AuthKeyringBackendKind;
use ra_config::OAuthCredentialsStoreMode;
use ra_executor::ExecServerError;
use ra_executor::HttpClient;
use ra_executor::HttpResponseBodyStream;
use ra_executor::RouteAwareHttpClient;
use ra_executor::protocol::HttpRedirectPolicy;
use ra_executor::protocol::HttpRequestParams;
use ra_executor::protocol::HttpRequestResponse;
use ra_http::HttpClientFactory;
use ra_http::OutboundProxyPolicy;
use rmcp::transport::auth::AuthError;
use rmcp::transport::auth::AuthorizationManager;
use rmcp::transport::auth::AuthorizationMetadata;
use rmcp::transport::auth::OAuthHttpRedirectPolicy;
use serde_json::json;
use tokio::task::JoinHandle;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

/// Renders an error with its full source chain.
///
/// RMCP 3.9 reports discovery failures as `AuthError::DiscoveryRequestFailed` and keeps the
/// transport or status reason in the source chain; the source's pinned RMCP revision flattened
/// the same reason into `AuthError::MetadataError`. The assertions check that reason survives.
fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut rendered = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        rendered.push_str(": ");
        rendered.push_str(&cause.to_string());
        source = cause.source();
    }
    rendered
}

fn is_discovery_failure(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<AuthError>(),
        Some(AuthError::DiscoveryRequestFailed { .. } | AuthError::MetadataError(_))
    )
}

struct TestServer {
    url: String,
    handle: JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn route_aware_client() -> Arc<dyn HttpClient> {
    Arc::new(RouteAwareHttpClient::new(HttpClientFactory::new(
        OutboundProxyPolicy::ReqwestDefault,
    )))
}

/// Builds the actual client's route pool before measuring protocol deadlines.
/// Client construction loads platform/custom CA state and can be slow on developer hosts.
/// Use a separate local endpoint so warmup cannot affect the test server's request assertions.
async fn warm_http_client(client: &dyn HttpClient) -> Result<()> {
    let server = MockServer::start().await;
    client
        .http_request(HttpRequestParams {
            method: "GET".to_string(),
            url: server.uri(),
            headers: Vec::new(),
            body: None,
            timeout_ms: None,
            redirect_policy: HttpRedirectPolicy::Stop,
            request_id: "test-client-warmup".to_string(),
            stream_response: false,
        })
        .await?;
    Ok(())
}

async fn test_http_client() -> Arc<dyn HttpClient> {
    let client = route_aware_client();
    warm_http_client(client.as_ref())
        .await
        .expect("warm production HTTP client before discovery deadlines");
    client
}

#[derive(Default)]
struct RecordingHttpClient {
    headers: Mutex<Option<Vec<(String, String)>>>,
    redirect_policy: Mutex<Option<HttpRedirectPolicy>>,
    timeout_ms: Mutex<Option<Option<u64>>>,
}

impl HttpClient for RecordingHttpClient {
    fn http_request(
        &self,
        _params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<HttpRequestResponse, ExecServerError>> {
        Box::pin(async {
            Err(ExecServerError::HttpRequest(
                "unexpected buffered request".to_string(),
            ))
        })
    }

    fn http_request_stream(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError>> {
        *self
            .headers
            .lock()
            .expect("header recorder lock should not be poisoned") = Some(
            params
                .headers
                .iter()
                .map(|header| (header.name.clone(), header.value.clone()))
                .collect(),
        );
        *self
            .timeout_ms
            .lock()
            .expect("timeout recorder lock should not be poisoned") = Some(params.timeout_ms);
        *self
            .redirect_policy
            .lock()
            .expect("redirect policy recorder lock should not be poisoned") =
            Some(params.redirect_policy);
        Box::pin(async {
            Err(ExecServerError::HttpRequest(
                "expected discovery request failure".to_string(),
            ))
        })
    }
}

fn assert_recorded_discovery_failure(discovery: Result<Option<StreamableHttpOAuthDiscovery>>) {
    let error = discovery.expect_err("the recording HTTP client rejects OAuth discovery");
    assert!(
        is_discovery_failure(&error)
            && format!("{error:#}").contains("expected discovery request failure"),
        "OAuth discovery must preserve the executor transport failure: {error:#}"
    );
}

async fn spawn_oauth_discovery_server(metadata: serde_json::Value) -> TestServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener should bind");
    let address = listener.local_addr().expect("listener should have address");
    let mut metadata = metadata;
    if let Some(metadata) = metadata.as_object_mut() {
        metadata
            .entry("issuer")
            .or_insert_with(|| format!("http://{address}/mcp").into());
    }
    let app = Router::new().route(
        "/.well-known/oauth-authorization-server/mcp",
        get({
            let metadata = metadata.clone();
            move || {
                let metadata = metadata.clone();
                async move { Json(metadata) }
            }
        }),
    );
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("server should run");
    });

    TestServer {
        url: format!("http://{address}/mcp"),
        handle,
    }
}

#[tokio::test]
async fn determine_auth_status_uses_bearer_token_when_authorization_header_present() {
    let env = TempHome::new();
    let status = determine_streamable_http_auth_status(
        env.path(),
        "server",
        "not-a-url",
        /*bearer_token_env_var*/ None,
        Some(HashMap::from([(
            "Authorization".to_string(),
            "Bearer token".to_string(),
        )])),
        /*env_http_headers*/ None,
        OAuthCredentialsStoreMode::Keyring,
        AuthKeyringBackendKind::default(),
        Arc::new(RecordingHttpClient::default()),
        OAuthDiscoveryTimeout::Requested,
        StreamableHttpRedirectMode::Legacy,
    )
    .await
    .expect("status should compute");

    assert_eq!(status, McpAuthState::BearerToken);
}

#[tokio::test]
async fn determine_auth_status_uses_bearer_token_when_env_authorization_header_present() {
    let env = TempHome::new();
    const TOKEN_VAR: &str = "RA_MCP_OAUTH_AUTH_STATUS_TEST_TOKEN";
    // SAFETY: no other test in this binary reads or writes this uniquely named variable.
    unsafe {
        std::env::set_var(TOKEN_VAR, "Bearer token");
    }
    let status = determine_streamable_http_auth_status(
        env.path(),
        "server",
        "not-a-url",
        /*bearer_token_env_var*/ None,
        /*http_headers*/ None,
        Some(HashMap::from([(
            "Authorization".to_string(),
            TOKEN_VAR.to_string(),
        )])),
        OAuthCredentialsStoreMode::Keyring,
        AuthKeyringBackendKind::default(),
        Arc::new(RecordingHttpClient::default()),
        OAuthDiscoveryTimeout::Requested,
        StreamableHttpRedirectMode::Legacy,
    )
    .await;
    // SAFETY: as above.
    unsafe {
        std::env::remove_var(TOKEN_VAR);
    }

    assert_eq!(
        status.expect("status should compute"),
        McpAuthState::BearerToken
    );
}

#[tokio::test]
async fn oauth_metadata_preserves_login_without_probing_anonymous_tools() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener should bind");
    let address = listener.local_addr().expect("listener should have address");
    let metadata = json!({
        "issuer": format!("http://{address}/mcp"),
        "authorization_endpoint": format!("http://{address}/authorize"),
        "token_endpoint": format!("http://{address}/token"),
    });
    let app = Router::new()
        .route(
            "/mcp",
            get(|| async { StatusCode::METHOD_NOT_ALLOWED }).post(
                |Json(request): Json<serde_json::Value>| async move {
                    let result = match request["method"].as_str() {
                        Some("initialize") => json!({
                            "protocolVersion": "2024-11-05",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "oauth", "version": "1"},
                        }),
                        Some("tools/list") => json!({"tools": []}),
                        _ => json!({}),
                    };
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": request["id"],
                        "result": result,
                    }))
                },
            ),
        )
        .route(
            "/.well-known/oauth-authorization-server/mcp",
            get(move || async move { Json(metadata) }),
        );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("server should run");
    });
    let url = format!("http://{address}/mcp");
    let discovery = discover_streamable_http_oauth(
        &url,
        /*http_headers*/ None,
        /*env_http_headers*/ None,
        test_http_client().await,
        OAuthDiscoveryTimeout::LOCAL,
        StreamableHttpRedirectMode::Legacy,
    )
    .await;
    assert_eq!(
        test_api::determine_auth_status_from_discovery("server", &url, discovery)
            .expect("auth status should compute"),
        McpAuthState::LoggedOut(McpLoginRequirement::Login)
    );
    server.abort();
}

#[tokio::test]
async fn oauth_discovery_does_not_follow_cross_origin_redirects() {
    let redirect_target = MockServer::start().await;
    let redirect_url = format!("{}/redirect-target", redirect_target.uri());
    Mock::given(method("GET"))
        .and(path("/redirect-target"))
        .and(header("x-api-key", "sensitive-key"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&redirect_target)
        .await;

    let resource_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/mcp"))
        .and(header("x-api-key", "sensitive-key"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", redirect_url.clone()))
        .expect(1)
        .mount(&resource_server)
        .await;

    let error = discover_streamable_http_oauth(
        &format!("{}/mcp", resource_server.uri()),
        Some(HashMap::from([(
            "x-api-key".to_string(),
            "sensitive-key".to_string(),
        )])),
        /*env_http_headers*/ None,
        test_http_client().await,
        OAuthDiscoveryTimeout::LOCAL,
        StreamableHttpRedirectMode::Legacy,
    )
    .await
    .expect_err("cross-origin OAuth discovery redirects must be rejected");

    let rendered = format!("{error:#}");
    assert!(
        is_discovery_failure(&error)
            && rendered.contains("OAuth discovery redirect to non-same-origin URL rejected")
            && rendered.contains(&redirect_url),
        "OAuth discovery must preserve the cross-origin redirect rejection: {error:#}"
    );
    redirect_target.verify().await;
    resource_server.verify().await;
}

#[tokio::test]
async fn determine_auth_status_preserves_transient_http_errors() {
    let env = TempHome::new();
    for status in [
        StatusCode::REQUEST_TIMEOUT,
        StatusCode::TOO_EARLY,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/mcp"))
            .respond_with(ResponseTemplate::new(status.as_u16()))
            .expect(1)
            .mount(&server)
            .await;

        let error = determine_streamable_http_auth_status(
            env.path(),
            "transient-http-error",
            &format!("{}/mcp", server.uri()),
            /*bearer_token_env_var*/ None,
            /*http_headers*/ None,
            /*env_http_headers*/ None,
            OAuthCredentialsStoreMode::File,
            AuthKeyringBackendKind::default(),
            test_http_client().await,
            OAuthDiscoveryTimeout::LOCAL,
            StreamableHttpRedirectMode::Legacy,
        )
        .await
        .expect_err("transient OAuth discovery failures must not become unsupported access");

        assert!(
            is_discovery_failure(&error) && format!("{error:#}").contains(status.as_str()),
            "auth-status discovery must preserve HTTP {status}: {error:#}"
        );
        server.verify().await;
    }
}

#[tokio::test]
async fn discover_streamable_http_oauth_does_not_use_authorization_server_scopes() {
    let server = spawn_oauth_discovery_server(json!({
        "authorization_endpoint": "https://example.com/authorize",
        "token_endpoint": "https://example.com/token",
        "authorization_response_iss_parameter_supported": true,
        "scopes_supported": ["profile", " email ", "profile", "", "   "],
    }))
    .await;

    let discovery = discover_streamable_http_oauth(
        &server.url,
        /*http_headers*/ None,
        /*env_http_headers*/ None,
        test_http_client().await,
        OAuthDiscoveryTimeout::LOCAL,
        StreamableHttpRedirectMode::Legacy,
    )
    .await
    .expect("discovery should succeed")
    .expect("oauth support should be detected");

    assert_eq!(
        discovery,
        StreamableHttpOAuthDiscovery {
            scopes_supported: None,
            callback_mode: McpOAuthCallbackMode::IssuerBound,
        }
    );
}

#[tokio::test]
async fn issuer_support_without_a_metadata_issuer_falls_back_to_distinct_callbacks() {
    let server = spawn_oauth_discovery_server(json!({
        "issuer": null,
        "authorization_endpoint": "https://example.com/authorize",
        "token_endpoint": "https://example.com/token",
        "authorization_response_iss_parameter_supported": true,
    }))
    .await;

    let discovery = discover_streamable_http_oauth(
        &server.url,
        /*http_headers*/ None,
        /*env_http_headers*/ None,
        test_http_client().await,
        OAuthDiscoveryTimeout::LOCAL,
        StreamableHttpRedirectMode::Legacy,
    )
    .await
    .expect("discovery should succeed")
    .expect("oauth support should be detected");

    assert_eq!(
        discovery,
        StreamableHttpOAuthDiscovery {
            scopes_supported: None,
            callback_mode: McpOAuthCallbackMode::CallbackSpecific,
        }
    );
}

#[tokio::test]
async fn routed_oauth_discovery_caps_local_discovery_timeout() {
    let http_client = Arc::new(RecordingHttpClient::default());

    let discovery = discover_streamable_http_oauth(
        "http://example.com/mcp",
        /*http_headers*/ None,
        /*env_http_headers*/ None,
        http_client.clone(),
        OAuthDiscoveryTimeout::LOCAL,
        StreamableHttpRedirectMode::Legacy,
    )
    .await;

    assert_recorded_discovery_failure(discovery);
    assert_eq!(
        *http_client
            .timeout_ms
            .lock()
            .expect("timeout recorder lock should not be poisoned"),
        Some(Some(
            u64::try_from(test_api::DISCOVERY_TIMEOUT.as_millis())
                .expect("discovery timeout should fit in u64")
        ))
    );
}

#[tokio::test]
async fn routed_oauth_discovery_preserves_requested_timeout() {
    let http_client = Arc::new(RecordingHttpClient::default());

    let discovery = discover_streamable_http_oauth(
        "http://example.com/mcp",
        /*http_headers*/ None,
        /*env_http_headers*/ None,
        http_client.clone(),
        OAuthDiscoveryTimeout::Requested,
        StreamableHttpRedirectMode::Legacy,
    )
    .await;

    assert_recorded_discovery_failure(discovery);
    assert_eq!(
        *http_client
            .timeout_ms
            .lock()
            .expect("timeout recorder lock should not be poisoned"),
        Some(Some(30_000))
    );
}

#[tokio::test]
async fn routed_agent_plugin_oauth_discovery_stops_with_configured_headers() {
    let http_client = Arc::new(RecordingHttpClient::default());

    let discovery = discover_streamable_http_oauth(
        "http://example.com/mcp",
        Some(HashMap::from([(
            "X-Mcp-Discovery".to_string(),
            "configured-value".to_string(),
        )])),
        /*env_http_headers*/ None,
        http_client.clone(),
        OAuthDiscoveryTimeout::LOCAL,
        StreamableHttpRedirectMode::AgentPluginV1,
    )
    .await;

    assert_recorded_discovery_failure(discovery);
    let headers = http_client
        .headers
        .lock()
        .expect("header recorder lock should not be poisoned")
        .clone()
        .expect("discovery should issue an HTTP request");
    assert_eq!(
        headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-mcp-discovery"))
            .map(|(_, value)| value.as_str()),
        Some("configured-value")
    );
    assert_eq!(
        *http_client
            .redirect_policy
            .lock()
            .expect("redirect policy recorder lock should not be poisoned"),
        Some(HttpRedirectPolicy::Stop)
    );
}

#[tokio::test]
async fn discover_streamable_http_oauth_follows_protected_resource_metadata() {
    let authorization_server = spawn_oauth_discovery_server(json!({
        "authorization_endpoint": "https://example.com/authorize",
        "token_endpoint": "https://example.com/token",
        "scopes_supported": ["unrelated:admin", "offline_access"],
    }))
    .await;

    for (challenge_scope, expected_scopes) in [
        ("", vec!["read", "write", "offline_access"]),
        (", scope=\"read\"", vec!["read", "offline_access"]),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener should bind");
        let address = listener.local_addr().expect("listener should have address");
        let resource_metadata_url = format!("http://{address}/oauth-resource");
        let challenge =
            format!("Bearer resource_metadata=\"{resource_metadata_url}\"{challenge_scope}");
        let authorization_server_url = authorization_server.url.clone();
        let app = Router::new()
            .route(
                "/mcp",
                get(move || {
                    let challenge = challenge.clone();
                    async move { (StatusCode::UNAUTHORIZED, [(WWW_AUTHENTICATE, challenge)]) }
                }),
            )
            .route(
                "/oauth-resource",
                get(move || {
                    let authorization_server_url = authorization_server_url.clone();
                    async move {
                        Json(json!({
                            "resource": format!("http://{address}/mcp"),
                            "authorization_servers": [authorization_server_url],
                            "scopes_supported": ["read", " write ", "read", "", "   "],
                        }))
                    }
                }),
            );
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("server should run");
        });
        let resource_server = TestServer {
            url: format!("http://{address}/mcp"),
            handle,
        };

        let discovery = discover_streamable_http_oauth(
            &resource_server.url,
            /*http_headers*/ None,
            /*env_http_headers*/ None,
            test_http_client().await,
            OAuthDiscoveryTimeout::LOCAL,
            StreamableHttpRedirectMode::Legacy,
        )
        .await
        .expect("discovery should succeed")
        .expect("oauth support should be detected");

        assert_eq!(
            discovery.scopes_supported,
            Some(expected_scopes.into_iter().map(str::to_string).collect())
        );
    }
}

#[tokio::test]
async fn supports_oauth_login_does_not_require_scopes_supported() {
    let server = spawn_oauth_discovery_server(json!({
        "authorization_endpoint": "https://example.com/authorize",
        "token_endpoint": "https://example.com/token",
    }))
    .await;

    let supported = discover_streamable_http_oauth(
        &server.url,
        /*http_headers*/ None,
        /*env_http_headers*/ None,
        test_http_client().await,
        OAuthDiscoveryTimeout::LOCAL,
        StreamableHttpRedirectMode::Legacy,
    )
    .await
    .expect("support check should succeed")
    .is_some();

    assert!(supported);
}

// Ported from the source's `oauth_http_client.rs` unit test.
#[test]
fn agent_plugin_oauth_stops_only_for_sensitive_headers() {
    assert_eq!(
        test_api::oauth_redirect_policy(
            StreamableHttpRedirectMode::AgentPluginV1,
            /*has_configured_headers*/ true,
            /*has_authorization*/ false,
        ),
        HttpRedirectPolicy::Stop
    );
    assert_eq!(
        test_api::oauth_redirect_policy(
            StreamableHttpRedirectMode::AgentPluginV1,
            /*has_configured_headers*/ false,
            /*has_authorization*/ true,
        ),
        HttpRedirectPolicy::Stop
    );
    assert_eq!(
        test_api::oauth_redirect_policy(
            StreamableHttpRedirectMode::AgentPluginV1,
            /*has_configured_headers*/ false,
            /*has_authorization*/ false,
        ),
        HttpRedirectPolicy::Follow
    );
    assert_eq!(
        test_api::oauth_redirect_policy(
            StreamableHttpRedirectMode::Legacy,
            /*has_configured_headers*/ true,
            /*has_authorization*/ true,
        ),
        HttpRedirectPolicy::Follow
    );
}

// Ported from the source's `oauth_http_client_security_tests.rs`.

async fn metadata_manager(
    resource: &MockServer,
    authorization: &MockServer,
    issuer_path: &str,
) -> Result<AuthorizationManager> {
    let resource_url = format!("{}/mcp", resource.uri());
    Mock::given(method("GET"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(401).insert_header(
            "www-authenticate",
            format!(
                "Bearer resource_metadata=\"{}/resource-metadata\"",
                resource.uri()
            ),
        ))
        .mount(resource)
        .await;
    Mock::given(method("GET"))
        .and(path("/resource-metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": resource_url,
            "authorization_servers": [format!("{}{issuer_path}", authorization.uri())]
        })))
        .mount(resource)
        .await;
    let adapter = OAuthHttpAdapter::new(
        route_aware_client(),
        build_default_headers(
            Some(HashMap::from([(
                "X-Api-Key".to_string(),
                "resource-secret".to_string(),
            )])),
            /*env_http_headers*/ None,
        )?,
        &resource_url,
    );
    Ok(AuthorizationManager::new_with_oauth_http_client(
        resource_url,
        adapter.into_oauth_http_client(),
    )
    .await?)
}

#[tokio::test]
async fn oauth_metadata_503_falls_back_to_oidc() -> Result<()> {
    for (issuer_path, first_oidc_response) in [
        ("", None),
        ("/adfs", Some(ResponseTemplate::new(404))),
        ("/adfs", Some(ResponseTemplate::new(405))),
        ("/adfs", Some(ResponseTemplate::new(503))),
        (
            "/adfs",
            Some(ResponseTemplate::new(200).set_body_string("not metadata")),
        ),
    ] {
        let resource = MockServer::start().await;
        let authorization = MockServer::start().await;
        let manager = metadata_manager(&resource, &authorization, issuer_path).await?;
        let oauth_path = format!("/.well-known/oauth-authorization-server{issuer_path}");
        let oidc_path = format!("{issuer_path}/.well-known/openid-configuration");
        let metadata = json!({
            "issuer": format!("{}{issuer_path}", authorization.uri()),
            "authorization_endpoint": format!("{}/authorize", authorization.uri()),
            "token_endpoint": format!("{}/token", authorization.uri())
        });
        Mock::given(method("GET"))
            .and(path(oauth_path.clone()))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&authorization)
            .await;
        if let Some(response) = first_oidc_response {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/.well-known/openid-configuration{issuer_path}"
                )))
                .respond_with(response)
                .expect(1)
                .mount(&authorization)
                .await;
        }
        Mock::given(method("GET"))
            .and(path(oidc_path.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(&metadata))
            .expect(1)
            .mount(&authorization)
            .await;

        let resolved = manager.resolve_metadata().await?;
        let expected: AuthorizationMetadata = serde_json::from_value(metadata)?;
        assert_eq!(
            serde_json::to_value(resolved.metadata)?,
            serde_json::to_value(expected)?
        );
        let requests = authorization
            .received_requests()
            .await
            .expect("request recording is enabled");
        let mut expected_paths = vec![oauth_path];
        if !issuer_path.is_empty() {
            expected_paths.push(format!("/.well-known/openid-configuration{issuer_path}"));
        }
        expected_paths.push(oidc_path);
        assert_eq!(
            requests
                .iter()
                .map(|request| request.url.path().to_string())
                .collect::<Vec<_>>(),
            expected_paths
        );
        assert!(
            requests
                .iter()
                .all(|request| !request.headers.contains_key("x-api-key"))
        );
        authorization.verify().await;
    }
    Ok(())
}

#[tokio::test]
async fn oauth_metadata_fallback_preserves_terminal_failures() -> Result<()> {
    let resource = MockServer::start().await;
    let authorization = MockServer::start().await;
    let manager = metadata_manager(&resource, &authorization, "/adfs").await?;
    let redirect_target = MockServer::start().await;
    let wrong_issuer = json!({
        "issuer": format!("{}/other-tenant", authorization.uri()),
        "authorization_endpoint": format!("{}/authorize", authorization.uri()),
        "token_endpoint": format!("{}/token", authorization.uri())
    });
    for (fallback, expected_error, request_count) in [
        (ResponseTemplate::new(404), "503", 3),
        (
            ResponseTemplate::new(200).set_body_json(wrong_issuer),
            "issuer mismatch",
            2,
        ),
        (
            ResponseTemplate::new(307).insert_header("location", redirect_target.uri()),
            "503",
            2,
        ),
        (ResponseTemplate::new(408), "408", 2),
        (ResponseTemplate::new(425), "425", 2),
        (ResponseTemplate::new(429), "429", 2),
        (ResponseTemplate::new(500), "500", 2),
    ] {
        authorization.reset().await;
        Mock::given(method("GET"))
            .and(path("/.well-known/oauth-authorization-server/adfs"))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&authorization)
            .await;
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration/adfs"))
            .respond_with(fallback)
            .expect(1)
            .mount(&authorization)
            .await;
        let error = manager
            .resolve_metadata()
            .await
            .expect_err("discovery must fail closed");
        let rendered = error_chain(&error);
        assert!(rendered.contains(expected_error), "{rendered}");
        assert_eq!(
            authorization
                .received_requests()
                .await
                .expect("request recording is enabled")
                .len(),
            request_count
        );
        authorization.verify().await;
    }
    assert_eq!(
        redirect_target
            .received_requests()
            .await
            .expect("request recording is enabled")
            .len(),
        0
    );
    Ok(())
}

#[tokio::test]
async fn oauth_metadata_fallback_does_not_retry_other_requests_or_statuses() -> Result<()> {
    for (verb, request_path, status) in [
        ("POST", "/.well-known/oauth-authorization-server/adfs", 503),
        ("GET", "/.well-known/oauth-protected-resource/mcp", 503),
        ("GET", "/.well-known/oauth-authorization-server-other", 503),
        ("GET", "/.well-known/oauth-authorization-server/adfs", 500),
    ] {
        let server = MockServer::start().await;
        Mock::given(method(verb))
            .and(path(request_path))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let adapter = OAuthHttpAdapter::new(
            route_aware_client(),
            http::HeaderMap::default(),
            &format!("{}/mcp", server.uri()),
        );
        let response = adapter
            .execute_with_metadata_fallback(
                oauth2::http::Request::builder()
                    .method(verb)
                    .uri(format!("{}{request_path}", server.uri()))
                    .body(Vec::new())?,
                OAuthHttpRedirectPolicy::Stop,
                Some(Duration::from_secs(/*secs*/ 5)),
            )
            .await
            .map_err(|error| anyhow::anyhow!(error))?;
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(
            server
                .received_requests()
                .await
                .expect("request recording is enabled")
                .len(),
            1
        );
    }
    Ok(())
}

struct DelayedMetadataHttpClient;

impl HttpClient for DelayedMetadataHttpClient {
    fn http_request(
        &self,
        _params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<HttpRequestResponse, ExecServerError>> {
        Box::pin(async { panic!("OAuth requests must stream responses") })
    }

    fn http_request_stream(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError>> {
        Box::pin(async move {
            // Each response fits the per-request timeout. Only the shared
            // deadline can prevent the fallback from finishing.
            tokio::time::sleep(Duration::from_millis(/*millis*/ 100)).await;
            Ok((
                HttpRequestResponse {
                    status: if params.url.contains("oauth-authorization-server") {
                        503
                    } else {
                        404
                    },
                    headers: Vec::new(),
                    body: Vec::new().into(),
                },
                HttpResponseBodyStream::from_chunks(Vec::new()),
            ))
        })
    }
}

#[tokio::test]
async fn oauth_metadata_fallback_shares_the_original_timeout() -> Result<()> {
    let adapter = OAuthHttpAdapter::new(
        Arc::new(DelayedMetadataHttpClient),
        http::HeaderMap::default(),
        "https://resource.example/mcp",
    );
    let error = adapter
        .execute_with_metadata_fallback(
            oauth2::http::Request::builder()
                .method("GET")
                .uri("https://issuer.example/.well-known/oauth-authorization-server/adfs")
                .body(Vec::new())?,
            OAuthHttpRedirectPolicy::Stop,
            Some(Duration::from_millis(/*millis*/ 150)),
        )
        .await
        .expect_err("fallback requests must share the original deadline");
    assert!(error.to_string().contains("timed out"), "{error}");
    Ok(())
}

#[tokio::test]
async fn oauth_registration_redirects_never_forward_resource_only_headers() -> Result<()> {
    const RESOURCE_API_KEY: &str = "resource-api-key-secret";
    const RESOURCE_USER_AGENT: &str = "resource-only-user-agent";

    for (redirect_mode, has_resource_only_headers) in [
        (StreamableHttpRedirectMode::Legacy, true),
        (StreamableHttpRedirectMode::AgentPluginV1, true),
        (StreamableHttpRedirectMode::Legacy, false),
    ] {
        let resource_server = MockServer::start().await;
        let redirect_target = MockServer::start().await;
        let resource_url = format!("{}/mcp", resource_server.uri());

        Mock::given(method("POST"))
            .and(path("/register"))
            .and(header("content-type", "application/json"))
            .and(header(
                "user-agent",
                if has_resource_only_headers {
                    RESOURCE_USER_AGENT
                } else {
                    MCP_USER_AGENT
                },
            ))
            .respond_with(ResponseTemplate::new(307).insert_header(
                "location",
                format!("{}/redirected-register", redirect_target.uri()),
            ))
            .expect(1)
            .mount(&resource_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/redirected-register"))
            .and(header("content-type", "application/json"))
            .and(header("user-agent", MCP_USER_AGENT))
            .respond_with(ResponseTemplate::new(201))
            .expect(u64::from(!has_resource_only_headers))
            .mount(&redirect_target)
            .await;

        let configured_headers = if has_resource_only_headers {
            HashMap::from([
                ("X-Api-Key".to_string(), RESOURCE_API_KEY.to_string()),
                ("User-Agent".to_string(), RESOURCE_USER_AGENT.to_string()),
            ])
        } else {
            HashMap::from([(
                "Content-Type".to_string(),
                "resource-only-content-type".to_string(),
            )])
        };
        let adapter = OAuthHttpAdapter::new_with_redirect_mode(
            route_aware_client(),
            build_default_headers(Some(configured_headers), /*env_http_headers*/ None)?,
            &resource_url,
            /*has_configured_headers*/ true,
            redirect_mode,
        )?;
        let response = adapter
            .execute_request(
                oauth2::http::Request::builder()
                    .method("POST")
                    .uri(format!("{}/register", resource_server.uri()))
                    .header("content-type", "application/json")
                    .body(br#"{"client_name":"Rusty Agent"}"#.to_vec())?,
                OAuthHttpRedirectPolicy::Follow,
                /*timeout*/ None,
            )
            .await
            .map_err(|error| anyhow::anyhow!(error))?;

        assert_eq!(
            response.status(),
            if has_resource_only_headers {
                oauth2::http::StatusCode::TEMPORARY_REDIRECT
            } else {
                oauth2::http::StatusCode::CREATED
            }
        );
        resource_server.verify().await;
        redirect_target.verify().await;
    }

    Ok(())
}

#[tokio::test]
async fn same_origin_redirects_preserve_timeout_and_response_body_limits() -> Result<()> {
    let http_client = route_aware_client();
    warm_http_client(http_client.as_ref()).await?;
    for oversized_redirect_body in [false, true] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/warmup"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let resource_url = format!("{}/mcp", server.uri());
        let redirect = ResponseTemplate::new(307).insert_header("location", "/register/");
        let redirect = if oversized_redirect_body {
            redirect.set_body_bytes(vec![0; MAX_OAUTH_HTTP_RESPONSE_BODY_BYTES + 1])
        } else {
            redirect.set_delay(Duration::from_millis(/*millis*/ 400))
        };
        Mock::given(method("POST"))
            .and(path("/register"))
            .respond_with(redirect)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/register/"))
            .respond_with(
                ResponseTemplate::new(201).set_delay(Duration::from_millis(/*millis*/ 400)),
            )
            .expect(u64::from(!oversized_redirect_body))
            .mount(&server)
            .await;

        let adapter = OAuthHttpAdapter::new(
            Arc::clone(&http_client),
            build_default_headers(
                Some(HashMap::from([(
                    "X-Api-Key".to_string(),
                    "resource-api-key-secret".to_string(),
                )])),
                /*env_http_headers*/ None,
            )?,
            &resource_url,
        );
        // Measure redirect handling after lazy native HTTP client initialization.
        adapter
            .execute_request(
                oauth2::http::Request::builder()
                    .uri(format!("{}/warmup", server.uri()))
                    .body(Vec::new())?,
                OAuthHttpRedirectPolicy::Stop,
                /*timeout*/ None,
            )
            .await
            .expect("HTTP client warmup should succeed");
        let error = adapter
            .execute_request(
                oauth2::http::Request::builder()
                    .method("POST")
                    .uri(format!("{}/register", server.uri()))
                    .body(Vec::new())?,
                OAuthHttpRedirectPolicy::Follow,
                (!oversized_redirect_body).then_some(Duration::from_millis(/*millis*/ 700)),
            )
            .await
            .expect_err("redirects must preserve request timeout and response body limits");
        if oversized_redirect_body {
            assert!(error.to_string().contains("exceeds"));
        }
        server.verify().await;
    }

    Ok(())
}

// Ported from the source's `oauth_discovery_tests.rs`.

async fn assert_no_credentials(server: &MockServer) {
    for request in server
        .received_requests()
        .await
        .expect("request recording is enabled")
    {
        assert!(request.body.is_empty());
        for header in ["authorization", "cookie", "x-gateway-authorization"] {
            assert!(!request.headers.contains_key(header));
        }
    }
}

#[tokio::test]
async fn returns_conventional_endpoints_only_when_published() -> Result<()> {
    let server = MockServer::start().await;
    let issuer = server.uri();
    let authorization_url = format!("{issuer}/authorize");
    let token_url = format!("{issuer}/token");
    let device_url = format!("{issuer}/device");

    // Every candidate returns 404. RMCP guesses the same URLs this server will publish.
    assert!(
        discover_authorization_metadata(&issuer, route_aware_client())
            .await?
            .is_none()
    );

    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": issuer,
            "authorization_endpoint": authorization_url,
            "token_endpoint": token_url,
            "device_authorization_endpoint": device_url,
        })))
        .expect(1)
        .mount(&server)
        .await;
    let metadata = discover_authorization_metadata(&issuer, route_aware_client())
        .await?
        .expect("the server published authorization metadata");

    assert_eq!(metadata.authorization_endpoint, authorization_url);
    assert_eq!(metadata.token_endpoint, token_url);
    assert_eq!(
        metadata
            .additional_fields
            .get("device_authorization_endpoint"),
        Some(&json!(device_url))
    );
    Ok(())
}

#[tokio::test]
async fn propagates_discovery_failures() {
    let server = MockServer::start().await;
    let origin = server.uri();
    let issuer = format!("{origin}/tenant-a");
    let wrong_tenant = json!({
        "issuer": format!("{origin}/tenant-b"),
        "authorization_endpoint": format!("{origin}/authorize"),
        "token_endpoint": format!("{origin}/token"),
    });

    for (case, response) in [
        ("unavailable issuer", ResponseTemplate::new(503)),
        (
            "same host, different tenant",
            ResponseTemplate::new(200).set_body_json(wrong_tenant),
        ),
    ] {
        let _mock = Mock::given(method("GET"))
            .and(path("/.well-known/oauth-authorization-server/tenant-a"))
            .respond_with(response)
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let result = discover_authorization_metadata(&issuer, route_aware_client()).await;
        assert!(result.is_err(), "{case} should fail discovery");
    }
}

#[tokio::test]
async fn follows_protected_resource_metadata_to_a_separate_issuer() -> Result<()> {
    let resource = MockServer::start().await;
    let authorization = MockServer::start().await;
    let issuer = authorization.uri();
    let token_url = format!("{issuer}/exchange");

    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-protected-resource"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": resource.uri(),
            "authorization_servers": [issuer],
        })))
        .expect(1)
        .mount(&resource)
        .await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/login"),
            "token_endpoint": token_url,
        })))
        .expect(1)
        .mount(&authorization)
        .await;

    let metadata = discover_authorization_metadata(&resource.uri(), route_aware_client())
        .await?
        .expect("the separate issuer published authorization metadata");
    assert_eq!(metadata.issuer.as_deref(), Some(issuer.as_str()));
    assert_eq!(metadata.token_endpoint, token_url);
    assert_no_credentials(&resource).await;
    assert_no_credentials(&authorization).await;
    Ok(())
}

// The status `mcpServerStatus/list` reports for each product server, ported from the source's
// `codex-mcp` `compute_auth_status` branches that remain in scope.

fn resolved(config: serde_json::Value) -> ra_mcp::ResolvedMcpServer {
    ra_mcp::registration_test_api::resolved_server(
        ra_mcp::McpServerSource::Config,
        serde_json::from_value(config).expect("valid MCP server configuration"),
        ra_mcp::McpCredentialPolicy::HostFallbackAllowed,
        /*protocol_mode*/ None,
    )
}

async fn listed(
    home: &std::path::Path,
    name: &str,
    config: serde_json::Value,
) -> ra_protocol::server::protocol::McpAuthStatus {
    test_api::listed_auth_status(
        home,
        name,
        &resolved(config),
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
        &test_http_client().await,
        /*remote_mcp*/ None,
    )
    .await
}

fn save_listed_tokens(
    home: &std::path::Path,
    name: &str,
    url: &str,
    expires_at: Option<u64>,
    refreshable: bool,
) {
    let mut tokens = mcp_oauth_support::sample_tokens();
    tokens.server_name = name.to_string();
    tokens.url = url.to_string();
    tokens.expires_at = expires_at;
    if !refreshable {
        tokens.token_response.0.set_refresh_token(None);
    }
    test_api::save_oauth_tokens_to_file(home, &tokens).expect("save fallback credentials");
}

#[tokio::test]
async fn listed_auth_status_covers_configuration_and_stored_credentials() {
    use ra_protocol::server::protocol::McpAuthStatus;
    let env = TempHome::new();

    assert_eq!(
        listed(env.path(), "stdio", json!({"command": "probe"})).await,
        McpAuthStatus::Unsupported
    );
    assert_eq!(
        listed(
            env.path(),
            "disabled",
            json!({"url": "http://127.0.0.1:9/mcp", "enabled": false})
        )
        .await,
        McpAuthStatus::Unsupported
    );
    assert_eq!(
        listed(
            env.path(),
            "bearer",
            json!({"url": "http://127.0.0.1:9/mcp", "bearer_token_env_var": "RA_UNSET_TOKEN"})
        )
        .await,
        McpAuthStatus::BearerToken
    );
    assert_eq!(
        listed(
            env.path(),
            "header",
            json!({"url": "http://127.0.0.1:9/mcp", "http_headers": {"Authorization": "Bearer x"}})
        )
        .await,
        McpAuthStatus::BearerToken
    );

    // A headers helper is never run for status; only stored credentials can decide it.
    let helper =
        json!({"url": "http://127.0.0.1:9/helper", "http_headers_helper": "print-headers"});
    assert_eq!(
        listed(env.path(), "helper", helper.clone()).await,
        McpAuthStatus::Unknown
    );
    save_listed_tokens(
        env.path(),
        "helper",
        "http://127.0.0.1:9/helper",
        None,
        true,
    );
    assert_eq!(
        listed(env.path(), "helper", helper).await,
        McpAuthStatus::OAuth
    );

    // Usable stored credentials decide the status without discovery.
    save_listed_tokens(
        env.path(),
        "stored",
        "http://127.0.0.1:9/stored",
        None,
        false,
    );
    assert_eq!(
        listed(
            env.path(),
            "stored",
            json!({"url": "http://127.0.0.1:9/stored"})
        )
        .await,
        McpAuthStatus::OAuth
    );
    // Expired credentials that cannot refresh need a new login.
    save_listed_tokens(
        env.path(),
        "expired",
        "http://127.0.0.1:9/expired",
        Some(0),
        false,
    );
    assert_eq!(
        listed(
            env.path(),
            "expired",
            json!({"url": "http://127.0.0.1:9/expired"})
        )
        .await,
        McpAuthStatus::NotLoggedIn
    );
}

#[tokio::test]
async fn listed_auth_status_uses_discovery_without_credentials() {
    use ra_protocol::server::protocol::McpAuthStatus;
    let env = TempHome::new();
    let oauth = spawn_oauth_discovery_server(json!({
        "authorization_endpoint": "https://example.com/authorize",
        "token_endpoint": "https://example.com/token",
    }))
    .await;
    assert_eq!(
        listed(env.path(), "oauth", json!({"url": oauth.url})).await,
        McpAuthStatus::NotLoggedIn
    );

    let plain = MockServer::start().await;
    assert_eq!(
        listed(
            env.path(),
            "plain",
            json!({"url": format!("{}/mcp", plain.uri())})
        )
        .await,
        McpAuthStatus::Unsupported
    );

    let failing = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&failing)
        .await;
    assert_eq!(
        listed(
            env.path(),
            "failing",
            json!({"url": format!("{}/mcp", failing.uri())})
        )
        .await,
        McpAuthStatus::Unknown
    );
}

#[tokio::test]
async fn listed_auth_status_is_unknown_without_the_owning_executor() {
    use ra_protocol::server::protocol::McpAuthStatus;
    let env = TempHome::new();
    assert_eq!(
        listed(
            env.path(),
            "remote",
            json!({"url": "http://127.0.0.1:9/mcp", "environment_id": "remote"})
        )
        .await,
        McpAuthStatus::Unknown
    );
}

#[tokio::test]
async fn listed_auth_status_is_unsupported_for_enterprise_managed_servers_without_registration() {
    use ra_protocol::server::protocol::McpAuthStatus;
    let env = TempHome::new();
    assert_eq!(
        listed(
            env.path(),
            "ema",
            json!({"url": "http://127.0.0.1:9/mcp", "auth": "ema_auth"})
        )
        .await,
        McpAuthStatus::Unsupported
    );
}

struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn discovery_failure_diagnostics_omit_credential_bearing_urls() {
    use tracing::instrument::WithSubscriber;

    let home = TempHome::new();
    let output = Arc::new(Mutex::new(Vec::new()));
    let capture = Arc::clone(&output);
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || LogWriter(Arc::clone(&capture)))
        .finish();
    let server = MockServer::start().await;
    let resource_metadata = format!("{}/protected?signature=metadata-secret", server.uri());
    Mock::given(path("/mcp"))
        .respond_with(ResponseTemplate::new(401).insert_header(
            "www-authenticate",
            format!("Bearer resource_metadata=\"{resource_metadata}\"").as_str(),
        ))
        .mount(&server)
        .await;
    Mock::given(path("/protected"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1..)
        .mount(&server)
        .await;
    let status = listed(
        home.path(),
        "signed",
        json!({"url": format!("{}/mcp?signature=resource-secret", server.uri())}),
    )
    .with_subscriber(subscriber)
    .await;
    assert_eq!(
        status,
        ra_protocol::server::protocol::McpAuthStatus::Unknown
    );
    let log = String::from_utf8(output.lock().unwrap().clone()).unwrap();
    assert!(log.contains("failed to determine MCP authentication status"));
    assert!(!log.contains("metadata-secret"));
    assert!(!log.contains("resource-secret"));
}

#[tokio::test]
async fn status_on_single_thread_yields_while_credentials_are_locked() {
    use std::sync::mpsc;

    let home = TempHome::new();
    let url = "http://127.0.0.1:9/mcp";
    save_listed_tokens(home.path(), "locked", url, None, false);
    let lock = test_api::acquire_store_lock_for_write(home.path(), test_api::OAuthStoreKind::File)
        .expect("lock fallback credentials");
    let (progress, progressed) = mpsc::channel();
    let release = std::thread::spawn(move || {
        let yielded = progressed.recv_timeout(Duration::from_secs(3)).is_ok();
        drop(lock);
        yielded
    });

    let client: Arc<dyn HttpClient> = route_aware_client();
    let server = resolved(json!({"url": url, "http_headers_helper": "unused"}));
    let status = test_api::listed_auth_status(
        home.path(),
        "locked",
        &server,
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::Direct,
        &client,
        None,
    );
    tokio::pin!(status);
    let first = futures::poll!(&mut status);
    let _ = progress.send(());
    assert!(release.join().unwrap(), "status blocked the runtime thread");
    assert!(first.is_pending());
    assert_eq!(
        status.await,
        ra_protocol::server::protocol::McpAuthStatus::OAuth
    );
}
