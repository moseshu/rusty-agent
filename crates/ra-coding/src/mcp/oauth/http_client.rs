// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! OAuth HTTP client for RMCP discovery, registration and token requests.
//!
//! Requests travel through the environment's HTTP capability, so discovery and token exchange
//! use the same routing, proxy and executor ownership as the MCP server itself. Credentialed
//! resource-origin headers never follow a cross-origin redirect.
#![allow(
    clippy::implicit_hasher,
    clippy::unnecessary_wraps,
    clippy::too_many_lines,
    reason = "Preserve the source's adapter flow and fallible header construction."
)]
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use futures::StreamExt;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::Method;
use http::StatusCode;
use http::header::AUTHORIZATION;
use http::header::CONTENT_ENCODING;
use http::header::CONTENT_LENGTH;
use http::header::CONTENT_TYPE;
use http::header::LOCATION;
use http::header::TRANSFER_ENCODING;
use http::header::USER_AGENT;
use oauth2::HttpRequest;
use oauth2::HttpResponse;
use ra_executor::HttpClient;
use ra_executor::protocol::HttpHeader;
use ra_executor::protocol::HttpRedirectPolicy;
use ra_executor::protocol::HttpRequestParams;
use ra_mcp::client::http::{McpHttpOAuthExchange, reqwest};
use rmcp::transport::auth::AuthorizationMetadata;
use rmcp::transport::auth::OAuthHttpClient;
use rmcp::transport::auth::OAuthHttpClientError;
use rmcp::transport::auth::OAuthHttpClientFuture;
use rmcp::transport::auth::OAuthHttpRedirectPolicy;
use rmcp::transport::auth::OAuthHttpRequest;
use url::Origin;
use url::Url;

use super::auth_status::OAuthDiscoveryTimeout;

const MAX_OAUTH_HTTP_RESPONSE_BODY_BYTES: usize = 1024 * 1024;
const MAX_OAUTH_HTTP_REDIRECTS: usize = 10;
static NEXT_OAUTH_REQUEST_ID: AtomicU64 = AtomicU64::new(0);

tokio::task_local! {
    /// Bounds provider HTTP work during preparation, excluding credential lock waits and saves.
    pub(crate) static PROACTIVE_REFRESH_TIMEOUT: Duration;
}

/// User agent sent on MCP OAuth requests outside the resource origin.
pub(crate) const MCP_USER_AGENT: &str =
    concat!("rusty-agent-mcp-client/", env!("CARGO_PKG_VERSION"));

/// Redirect policy family for a Streamable HTTP MCP server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamableHttpRedirectMode {
    /// Keep the existing redirect behavior.
    Legacy,
    /// Stop credentialed redirects for agent plugin servers.
    AgentPluginV1,
}

/// Builds resource-origin default headers from static and environment-sourced values.
/// Invalid names, invalid values and empty environment values are skipped with a warning.
pub(crate) fn build_default_headers(
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
) -> anyhow::Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(MCP_USER_AGENT));

    if let Some(static_headers) = http_headers {
        for (name, value) in static_headers {
            let header_name = match HeaderName::from_bytes(name.as_bytes()) {
                Ok(name) => name,
                Err(err) => {
                    tracing::warn!("invalid HTTP header name `{name}`: {err}");
                    continue;
                }
            };
            let header_value = match HeaderValue::from_str(value.as_str()) {
                Ok(value) => value,
                Err(err) => {
                    tracing::warn!("invalid HTTP header value for `{name}`: {err}");
                    continue;
                }
            };
            headers.insert(header_name, header_value);
        }
    }

    if let Some(env_headers) = env_http_headers {
        for (name, env_var) in env_headers {
            if let Ok(value) = std::env::var(&env_var) {
                if value.trim().is_empty() {
                    continue;
                }

                let header_name = match HeaderName::from_bytes(name.as_bytes()) {
                    Ok(name) => name,
                    Err(err) => {
                        tracing::warn!("invalid HTTP header name `{name}`: {err}");
                        continue;
                    }
                };

                let header_value = match HeaderValue::from_str(value.as_str()) {
                    Ok(value) => value,
                    Err(err) => {
                        tracing::warn!(
                            "invalid HTTP header value read from {env_var} for `{name}`: {err}"
                        );
                        continue;
                    }
                };
                headers.insert(header_name, header_value);
            }
        }
    }

    Ok(headers)
}

#[derive(Debug, thiserror::Error)]
enum OAuthHttpClientAdapterError {
    #[error("unsupported OAuth HTTP redirect policy")]
    UnsupportedRedirectPolicy,
    #[error("OAuth HTTP request timed out")]
    TimedOut,
    #[error("OAuth HTTP request exceeded {MAX_OAUTH_HTTP_REDIRECTS} redirects")]
    TooManyRedirects,
    #[error("OAuth HTTP response body exceeds {maximum_bytes} bytes")]
    ResponseBodyTooLarge { maximum_bytes: usize },
    #[error("OAuth authorization server issuer does not match authorization metadata origin")]
    AuthorizationMetadataIssuerOriginMismatch,
}

fn oauth_http_client_error(
    error: impl std::error::Error + Send + Sync + 'static,
) -> OAuthHttpClientError {
    Box::new(error)
}

#[derive(Clone)]
pub(crate) struct OAuthHttpClientAdapter {
    helper_exchange: Option<McpHttpOAuthExchange>,
    http_client: Arc<dyn HttpClient>,
    default_headers: HeaderMap,
    resource_origin: Origin,
    timeout: OAuthDiscoveryTimeout,
    has_configured_headers: bool,
    redirect_mode: StreamableHttpRedirectMode,
}

impl OAuthHttpClientAdapter {
    /// Recover only a candidate-local 503 without turning failed discovery into
    /// missing metadata (which would enable RMCP's legacy endpoint fallback).
    async fn execute_with_metadata_fallback(
        &self,
        request: HttpRequest,
        redirect_policy: OAuthHttpRedirectPolicy,
        timeout: Option<Duration>,
    ) -> Result<HttpResponse, OAuthHttpClientError> {
        let issuer_path = request
            .uri()
            .path()
            .strip_prefix("/.well-known/oauth-authorization-server")
            .filter(|suffix| suffix.is_empty() || suffix.starts_with('/'));
        let Some(issuer_path) = issuer_path.filter(|_| {
            request.method() == Method::GET
                && matches!(redirect_policy, OAuthHttpRedirectPolicy::Stop)
        }) else {
            return self
                .execute_request(request, redirect_policy, timeout)
                .await;
        };
        let mut candidates = vec![format!("/.well-known/openid-configuration{issuer_path}")];
        if !issuer_path.is_empty() {
            candidates.push(format!("{issuer_path}/.well-known/openid-configuration"));
        }
        let mut candidate_url =
            Url::parse(&request.uri().to_string()).map_err(oauth_http_client_error)?;
        candidate_url.set_query(None);
        candidate_url.set_fragment(None);
        let operation = async {
            let original = self
                .execute_request(request.clone(), redirect_policy, timeout)
                .await?;
            if original.status() != StatusCode::SERVICE_UNAVAILABLE {
                return Ok(original);
            }
            // These are the same issuer's OIDC candidates, in RMCP's discovery
            // order. Reuse the adapter's header, origin and body-size checks.
            // Do not follow redirects here: RMCP owns discovery redirect policy.
            for path in candidates {
                candidate_url.set_path(&path);
                let mut candidate = request.clone();
                *candidate.uri_mut() = candidate_url
                    .as_str()
                    .parse()
                    .map_err(oauth_http_client_error)?;
                let response = self
                    .execute_request(candidate, OAuthHttpRedirectPolicy::Stop, timeout)
                    .await?;
                match response.status() {
                    StatusCode::OK => {
                        if serde_json::from_slice::<AuthorizationMetadata>(response.body()).is_ok()
                        {
                            // RMCP still validates the exact expected issuer
                            // before using these endpoints or saved credentials.
                            return Ok(response);
                        }
                    }
                    StatusCode::NOT_FOUND
                    | StatusCode::METHOD_NOT_ALLOWED
                    | StatusCode::SERVICE_UNAVAILABLE => {}
                    StatusCode::REQUEST_TIMEOUT
                    | StatusCode::TOO_EARLY
                    | StatusCode::TOO_MANY_REQUESTS => return Ok(response),
                    status if status.is_server_error() => return Ok(response),
                    _ => return Ok(original),
                }
            }
            Ok(original)
        };
        // Additional candidates share the original request's time budget.
        let timeout = match self.timeout {
            OAuthDiscoveryTimeout::Requested => timeout,
            OAuthDiscoveryTimeout::Capped(cap) => {
                Some(timeout.map_or(cap, |timeout| timeout.min(cap)))
            }
        };
        match timeout {
            Some(timeout) => tokio::time::timeout(timeout, operation)
                .await
                .map_err(|_| oauth_http_client_error(OAuthHttpClientAdapterError::TimedOut))?,
            None => operation.await,
        }
    }

    #[cfg(feature = "test-api")]
    #[allow(
        clippy::expect_used,
        reason = "Test-only constructor, as in the source."
    )]
    pub(crate) fn new(
        http_client: Arc<dyn HttpClient>,
        default_headers: HeaderMap,
        resource_url: &str,
    ) -> Self {
        Self::new_with_redirect_mode(
            http_client,
            default_headers,
            resource_url,
            /*has_configured_headers*/ false,
            StreamableHttpRedirectMode::Legacy,
        )
        .expect("OAuth resource URL should be valid")
    }

    pub(crate) fn new_with_redirect_mode(
        http_client: Arc<dyn HttpClient>,
        default_headers: HeaderMap,
        resource_url: &str,
        has_configured_headers: bool,
        redirect_mode: StreamableHttpRedirectMode,
    ) -> Result<Self, url::ParseError> {
        Ok(Self {
            helper_exchange: None,
            http_client,
            default_headers,
            resource_origin: Url::parse(resource_url)?.origin(),
            timeout: OAuthDiscoveryTimeout::Requested,
            has_configured_headers,
            redirect_mode,
        })
    }

    pub(crate) fn new_with_max_timeout_and_redirect_mode(
        http_client: Arc<dyn HttpClient>,
        default_headers: HeaderMap,
        resource_url: &str,
        max_timeout: Duration,
        has_configured_headers: bool,
        redirect_mode: StreamableHttpRedirectMode,
    ) -> Result<Self, url::ParseError> {
        Ok(Self {
            helper_exchange: None,
            http_client,
            default_headers,
            resource_origin: Url::parse(resource_url)?.origin(),
            timeout: OAuthDiscoveryTimeout::Capped(max_timeout),
            has_configured_headers,
            redirect_mode,
        })
    }

    pub(super) fn with_helper_exchange(mut self, exchange: Option<McpHttpOAuthExchange>) -> Self {
        self.helper_exchange = exchange;
        self
    }

    async fn send_with_helper(
        exchange: &McpHttpOAuthExchange,
        method: Method,
        url: Url,
        headers: HeaderMap,
        body: Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<(u16, Vec<HttpHeader>, Vec<u8>), OAuthHttpClientError> {
        let mut request = reqwest::Request::new(method, url);
        *request.headers_mut() = headers;
        *request.timeout_mut() = timeout;
        if !body.is_empty() {
            *request.body_mut() = Some(body.into());
        }
        let response = exchange(request).await.map_err(oauth_http_client_error)?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                Some(HttpHeader {
                    name: name.to_string(),
                    value: value.to_str().ok()?.to_owned(),
                    value_env_var: None,
                })
            })
            .collect();
        let mut stream = response.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            append_oauth_body(&mut body, &chunk.map_err(oauth_http_client_error)?)?;
        }
        Ok((status, headers, body))
    }

    pub(crate) async fn execute_request(
        &self,
        request: HttpRequest,
        redirect_policy: OAuthHttpRedirectPolicy,
        timeout: Option<Duration>,
    ) -> Result<HttpResponse, OAuthHttpClientError> {
        let redirect_policy = match redirect_policy {
            OAuthHttpRedirectPolicy::Follow => HttpRedirectPolicy::Follow,
            OAuthHttpRedirectPolicy::Stop => HttpRedirectPolicy::Stop,
            _ => {
                return Err(oauth_http_client_error(
                    OAuthHttpClientAdapterError::UnsupportedRedirectPolicy,
                ));
            }
        };
        let (parts, body) = request.into_parts();
        let mut request_url =
            Url::parse(&parts.uri.to_string()).map_err(oauth_http_client_error)?;
        let is_resource_origin = request_url.origin() == self.resource_origin;
        let mut headers = if is_resource_origin {
            self.default_headers.clone()
        } else {
            HeaderMap::new()
        };
        for name in parts.headers.keys() {
            headers.remove(name);
        }
        let has_resource_only_headers = is_resource_origin
            && headers.iter().any(|(name, value)| {
                name != USER_AGENT || value != HeaderValue::from_static(MCP_USER_AGENT)
            });
        headers.extend(parts.headers);
        if !is_resource_origin {
            headers.insert(USER_AGENT, HeaderValue::from_static(MCP_USER_AGENT));
        }
        let redirect_policy = oauth_redirect_policy(
            self.redirect_mode,
            &headers,
            self.has_configured_headers,
            redirect_policy,
        );
        // The executor can only follow every redirect or none, so replay credentialed
        // requests ourselves after checking that each destination stays on the resource origin.
        let follow_same_origin_redirects =
            has_resource_only_headers && redirect_policy == HttpRedirectPolicy::Follow;

        let timeout = match self.timeout {
            OAuthDiscoveryTimeout::Requested => timeout,
            OAuthDiscoveryTimeout::Capped(max_timeout) => {
                Some(timeout.map_or(max_timeout, |timeout| timeout.min(max_timeout)))
            }
        };
        if let Some(exchange) = self.helper_exchange.as_ref().filter(|_| is_resource_origin) {
            // A helper request stops at redirects, so a later hop cannot replay helper headers.
            let (status, headers, body) = Self::send_with_helper(
                exchange,
                parts.method,
                request_url.clone(),
                headers,
                body,
                timeout,
            )
            .await?;
            return validate_oauth_response(status, headers, body, &request_url);
        }
        let headers = headers
            .iter()
            .map(|(name, value)| {
                Ok(HttpHeader {
                    name: name.as_str().to_string(),
                    value: value.to_str().map_err(oauth_http_client_error)?.to_string(),
                    value_env_var: None,
                })
            })
            .collect::<Result<Vec<_>, OAuthHttpClientError>>()?;
        let timeout_ms = timeout.map(|timeout| {
            u64::try_from(timeout.as_millis())
                .unwrap_or(u64::MAX)
                .max(1)
        });
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let mut params = HttpRequestParams {
            method: parts.method.to_string(),
            url: parts.uri.to_string(),
            headers,
            body: (!body.is_empty()).then_some(body.into()),
            timeout_ms,
            redirect_policy: if follow_same_origin_redirects {
                HttpRedirectPolicy::Stop
            } else {
                redirect_policy
            },
            request_id: String::new(),
            stream_response: true,
        };
        let mut redirects = 0;
        let (response, body) = loop {
            let request_id = NEXT_OAUTH_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
            params.request_id = format!("oauth-request-{request_id}");
            let (response, mut body_stream) = self
                .http_client
                .http_request_stream(params.clone())
                .await
                .map_err(oauth_http_client_error)?;
            let mut body = Vec::new();
            while let Some(chunk) = body_stream.recv().await.map_err(oauth_http_client_error)? {
                append_oauth_body(&mut body, &chunk)?;
            }
            let Ok(status) = StatusCode::from_u16(response.status) else {
                break (response, body);
            };
            if !follow_same_origin_redirects
                || !matches!(
                    status,
                    StatusCode::MOVED_PERMANENTLY
                        | StatusCode::FOUND
                        | StatusCode::SEE_OTHER
                        | StatusCode::TEMPORARY_REDIRECT
                        | StatusCode::PERMANENT_REDIRECT
                )
            {
                break (response, body);
            }
            let Some(next_url) = response
                .headers
                .iter()
                .find(|header| header.name.eq_ignore_ascii_case(LOCATION.as_str()))
                .and_then(|header| request_url.join(&header.value).ok())
                .filter(|url| url.origin() == self.resource_origin)
            else {
                break (response, body);
            };
            if redirects >= MAX_OAUTH_HTTP_REDIRECTS {
                return Err(oauth_http_client_error(
                    OAuthHttpClientAdapterError::TooManyRedirects,
                ));
            }
            if status == StatusCode::SEE_OTHER
                || matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND)
                    && params.method == Method::POST.as_str()
            {
                if params.method != Method::HEAD.as_str() {
                    params.method = Method::GET.to_string();
                }
                params.body = None;
                params.headers.retain(|header| {
                    ![
                        CONTENT_TYPE,
                        CONTENT_LENGTH,
                        CONTENT_ENCODING,
                        TRANSFER_ENCODING,
                    ]
                    .iter()
                    .any(|name| header.name.eq_ignore_ascii_case(name.as_str()))
                });
            }
            params.url = next_url.to_string();
            if let Some(deadline) = deadline {
                let remaining =
                    deadline
                        .checked_duration_since(Instant::now())
                        .ok_or_else(|| {
                            oauth_http_client_error(OAuthHttpClientAdapterError::TimedOut)
                        })?;
                params.timeout_ms = Some(
                    u64::try_from(remaining.as_millis())
                        .unwrap_or(u64::MAX)
                        .max(1),
                );
            }
            request_url = next_url;
            redirects += 1;
        };
        validate_oauth_response(response.status, response.headers, body, &request_url)
    }
}

fn append_oauth_body(body: &mut Vec<u8>, chunk: &[u8]) -> Result<(), OAuthHttpClientError> {
    if chunk.len() > MAX_OAUTH_HTTP_RESPONSE_BODY_BYTES - body.len() {
        return Err(oauth_http_client_error(
            OAuthHttpClientAdapterError::ResponseBodyTooLarge {
                maximum_bytes: MAX_OAUTH_HTTP_RESPONSE_BODY_BYTES,
            },
        ));
    }
    body.extend_from_slice(chunk);
    Ok(())
}

fn validate_oauth_response(
    status: u16,
    headers: Vec<HttpHeader>,
    body: Vec<u8>,
    url: &Url,
) -> Result<HttpResponse, OAuthHttpClientError> {
    if status == StatusCode::OK.as_u16()
        && let Ok(metadata) = serde_json::from_slice::<AuthorizationMetadata>(&body)
        && let Some(issuer) = metadata.issuer.as_deref()
        && Url::parse(issuer)
            .map_err(oauth_http_client_error)?
            .origin()
            != url.origin()
    {
        return Err(oauth_http_client_error(
            OAuthHttpClientAdapterError::AuthorizationMetadataIssuerOriginMismatch,
        ));
    }
    let mut builder = oauth2::http::Response::builder().status(status);
    for header in headers {
        builder = builder.header(header.name, header.value);
    }
    builder.body(body).map_err(oauth_http_client_error)
}

fn oauth_redirect_policy(
    mode: StreamableHttpRedirectMode,
    headers: &HeaderMap,
    has_configured_headers: bool,
    requested_policy: HttpRedirectPolicy,
) -> HttpRedirectPolicy {
    if mode == StreamableHttpRedirectMode::AgentPluginV1
        && (has_configured_headers || headers.contains_key(AUTHORIZATION))
    {
        HttpRedirectPolicy::Stop
    } else {
        requested_policy
    }
}

impl OAuthHttpClient for OAuthHttpClientAdapter {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(async move {
            let operation = self.execute_with_metadata_fallback(
                request.request,
                request.redirect_policy,
                request.timeout,
            );
            match PROACTIVE_REFRESH_TIMEOUT.try_with(|duration| *duration) {
                Ok(duration) => tokio::time::timeout(duration, operation)
                    .await
                    .map_err(|_| oauth_http_client_error(OAuthHttpClientAdapterError::TimedOut))?,
                Err(_) => operation.await,
            }
        })
    }
}

/// Adapter operations exposed to the separate test workspace.
#[cfg(feature = "test-api")]
pub(super) mod test_api {
    #![allow(missing_docs, reason = "Test-only access to the OAuth HTTP adapter.")]
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;

    use ra_executor::HttpClient;
    use rmcp::transport::auth::OAuthHttpClient;
    use rmcp::transport::auth::OAuthHttpRedirectPolicy;

    pub const MCP_USER_AGENT: &str = super::MCP_USER_AGENT;
    pub use super::StreamableHttpRedirectMode;
    pub const MAX_OAUTH_HTTP_RESPONSE_BODY_BYTES: usize = super::MAX_OAUTH_HTTP_RESPONSE_BODY_BYTES;

    /// OAuth HTTP adapter under test.
    #[derive(Clone)]
    pub struct OAuthHttpAdapter(super::OAuthHttpClientAdapter);

    pub fn build_default_headers(
        http_headers: Option<HashMap<String, String>>,
        env_http_headers: Option<HashMap<String, String>>,
    ) -> anyhow::Result<http::HeaderMap> {
        super::build_default_headers(http_headers, env_http_headers)
    }

    impl OAuthHttpAdapter {
        #[must_use]
        pub fn new(
            http_client: Arc<dyn HttpClient>,
            default_headers: http::HeaderMap,
            resource_url: &str,
        ) -> Self {
            Self(super::OAuthHttpClientAdapter::new(
                http_client,
                default_headers,
                resource_url,
            ))
        }

        pub fn new_with_redirect_mode(
            http_client: Arc<dyn HttpClient>,
            default_headers: http::HeaderMap,
            resource_url: &str,
            has_configured_headers: bool,
            redirect_mode: StreamableHttpRedirectMode,
        ) -> anyhow::Result<Self> {
            Ok(Self(super::OAuthHttpClientAdapter::new_with_redirect_mode(
                http_client,
                default_headers,
                resource_url,
                has_configured_headers,
                redirect_mode,
            )?))
        }

        /// Returns the adapter as RMCP's OAuth HTTP client.
        #[must_use]
        pub fn into_oauth_http_client(self) -> Arc<dyn OAuthHttpClient> {
            Arc::new(self.0)
        }

        pub async fn execute_request(
            &self,
            request: oauth2::HttpRequest,
            redirect_policy: OAuthHttpRedirectPolicy,
            timeout: Option<Duration>,
        ) -> Result<oauth2::HttpResponse, rmcp::transport::auth::OAuthHttpClientError> {
            self.0
                .execute_request(request, redirect_policy, timeout)
                .await
        }

        pub async fn execute_with_metadata_fallback(
            &self,
            request: oauth2::HttpRequest,
            redirect_policy: OAuthHttpRedirectPolicy,
            timeout: Option<Duration>,
        ) -> Result<oauth2::HttpResponse, rmcp::transport::auth::OAuthHttpClientError> {
            self.0
                .execute_with_metadata_fallback(request, redirect_policy, timeout)
                .await
        }
    }

    /// Selects the redirect policy for a request, as the adapter does before sending it.
    #[must_use]
    pub fn oauth_redirect_policy(
        mode: StreamableHttpRedirectMode,
        has_configured_headers: bool,
        has_authorization: bool,
    ) -> ra_executor::protocol::HttpRedirectPolicy {
        let mut headers = http::HeaderMap::new();
        if has_authorization {
            headers.insert(
                http::header::AUTHORIZATION,
                http::HeaderValue::from_static("Bearer secret"),
            );
        }
        super::oauth_redirect_policy(
            mode,
            &headers,
            has_configured_headers,
            ra_executor::protocol::HttpRedirectPolicy::Follow,
        )
    }
}
