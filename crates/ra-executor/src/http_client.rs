// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Environment-owned HTTP capability shared by local and remote environments.
//!
//! [`RouteAwareHttpClient`] runs requests in this process through the shared route-aware
//! transport, while [`crate::ExecServerClient`] forwards them to a remote executor. Callers hold
//! an `Arc<dyn HttpClient>` and do not depend on which one sends the request.
//!
//! The source runs the same request runner on the executor side of `http/request`. This crate
//! ports only the orchestrator, so the runner serves the local capability alone. The source's
//! request span and W3C trace propagation are omitted with the rest of its `OTel` instrumentation,
//! and the `ChatGPT` Cloudflare-cookie pools map to ordinary pools under the account exclusion.

use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::Method;
use ra_http::ClientRouteClass;
use ra_http::HttpClientFactory;
use ra_http::RouteAwareClientPool;
use url::Url;

use crate::ExecServerClient;
use crate::ExecServerError;
use crate::HttpResponseBodyStream;
use crate::client::LazyRemoteExecServerClient;
use crate::protocol::HttpHeader;
use crate::protocol::HttpRedirectPolicy;
use crate::protocol::HttpRequestParams;
use crate::protocol::HttpRequestResponse;

const HTTP_HEADER_ENV_DENYLIST: &[&str] = &[
    "CODEX_EXEC_SERVER_NOISE_AUTH_TOKEN",
    "OPENAI_FEDERATION_RULE_ID",
    "OPENAI_IDENTITY_TOKEN_FILE",
    "OPENAI_WORKLOAD_IDENTITY_CONTEXT",
    "OPENAI_API_KEY",
    "CODEX_GUARDIAN_DECISIONS_API_KEY",
    "CODEX_API_KEY",
    "CODEX_ACCESS_TOKEN",
    "CODEX_CONNECTORS_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AZURE_CLIENT_SECRET",
    "AZURE_FEDERATED_TOKEN_FILE",
    "GOOGLE_APPLICATION_CREDENTIALS",
];

/// Sends HTTP requests through a runtime-selected transport.
///
/// This is the HTTP capability counterpart to the environment's filesystem. Callers use it when
/// they need environment-owned network requests but should not depend on the concrete connection
/// type or how that connection is established.
pub trait HttpClient: Send + Sync {
    /// Performs an HTTP request and buffers the response body.
    fn http_request(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<HttpRequestResponse, ExecServerError>>;

    /// Performs an HTTP request and returns a streamed body handle.
    fn http_request_stream(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError>>;
}

/// HTTP capability implementation backed by the shared route-aware transport.
#[derive(Clone)]
pub struct RouteAwareHttpClient {
    follow_redirects: RouteAwareClientPool,
    stop_redirects: RouteAwareClientPool,
}

impl std::fmt::Debug for RouteAwareHttpClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RouteAwareHttpClient")
            .finish_non_exhaustive()
    }
}

impl RouteAwareHttpClient {
    /// Creates a client whose redirect pools share the factory's proxy and destination policy.
    #[must_use]
    pub fn new(http_client_factory: HttpClientFactory) -> Self {
        Self {
            follow_redirects: RouteAwareClientPool::new_without_request_logging(
                http_client_factory.clone(),
                // Delegated HTTP targets arbitrary endpoints; route class only labels diagnostics.
                ClientRouteClass::Other,
            ),
            stop_redirects: RouteAwareClientPool::new_without_redirects_or_request_logging(
                http_client_factory,
                // Proxy routing comes from the factory, not this diagnostic-only route class.
                ClientRouteClass::Other,
            ),
        }
    }

    /// Enables narrowly scoped TLS-backend fallback for both redirect policies.
    #[must_use]
    pub fn with_tls_backend_fallback(mut self) -> Self {
        self.follow_redirects = self.follow_redirects.with_tls_backend_fallback();
        self.stop_redirects = self.stop_redirects.with_tls_backend_fallback();
        self
    }

    fn runner(&self, redirect_policy: HttpRedirectPolicy) -> &RouteAwareClientPool {
        match redirect_policy {
            HttpRedirectPolicy::Follow => &self.follow_redirects,
            HttpRedirectPolicy::Stop => &self.stop_redirects,
        }
    }

    async fn run(
        &self,
        params: HttpRequestParams,
    ) -> Result<(HttpRequestResponse, ra_http::HttpResponse), ExecServerError> {
        let method = Method::from_bytes(params.method.as_bytes()).map_err(|error| {
            ExecServerError::HttpRequest(format!("http/request method is invalid: {error}"))
        })?;
        let url = Url::parse(&params.url).map_err(|error| {
            ExecServerError::HttpRequest(format!("http/request url is invalid: {error}"))
        })?;
        match url.scheme() {
            "http" | "https" => {}
            scheme => {
                return Err(ExecServerError::HttpRequest(format!(
                    "http/request only supports http and https URLs, got {scheme}"
                )));
            }
        }

        let headers = build_headers(params.headers)?;
        let mut request = self
            .runner(params.redirect_policy)
            .request(method.clone(), url)
            .headers(headers);
        if let Some(body) = params.body {
            request = request.body(body.into_inner());
        }
        if let Some(timeout_ms) = params.timeout_ms {
            request = request.timeout(Duration::from_millis(timeout_ms));
        }

        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                let error_message = error.without_url().to_string();
                tracing::warn!(
                    http_method = method.as_str(),
                    error = %error_message,
                    "http/request send failed"
                );
                return Err(ExecServerError::HttpRequest(format!(
                    "http/request failed: {error_message}"
                )));
            }
        };
        let status = response.status().as_u16();
        let headers = response_headers(response.headers());
        Ok((
            HttpRequestResponse {
                status,
                headers,
                body: Vec::new().into(),
            },
            response,
        ))
    }
}

impl HttpClient for RouteAwareHttpClient {
    fn http_request(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<HttpRequestResponse, ExecServerError>> {
        async move {
            let (mut response, body) = self.run(params).await?;
            let body = body.bytes().await.map_err(|error| {
                ExecServerError::HttpRequest(format!(
                    "failed to read http/request response body: {}",
                    error.without_url()
                ))
            })?;
            response.body = body.to_vec().into();
            Ok(response)
        }
        .boxed()
    }

    fn http_request_stream(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError>> {
        async move {
            let (response, body) = self.run(params).await?;
            Ok((response, HttpResponseBodyStream::local(body)))
        }
        .boxed()
    }
}

impl HttpClient for ExecServerClient {
    /// Forwards buffered HTTP requests to the remote runtime over the shared connection.
    fn http_request(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<HttpRequestResponse, ExecServerError>> {
        async move { ExecServerClient::http_request(self, params).await }.boxed()
    }

    /// Forwards streamed HTTP requests and exposes body deltas as a byte stream.
    fn http_request_stream(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError>> {
        async move { ExecServerClient::http_request_stream(self, params).await }.boxed()
    }
}

impl HttpClient for LazyRemoteExecServerClient {
    fn http_request(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<HttpRequestResponse, ExecServerError>> {
        async move { self.get().await?.http_request(params).await }.boxed()
    }

    fn http_request_stream(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError>> {
        async move { self.get().await?.http_request_stream(params).await }.boxed()
    }
}

fn build_headers(headers: Vec<HttpHeader>) -> Result<HeaderMap, ExecServerError> {
    let mut header_map = HeaderMap::new();
    for header in headers {
        let name = HeaderName::from_bytes(header.name.as_bytes()).map_err(|error| {
            ExecServerError::HttpRequest(format!("http/request header name is invalid: {error}"))
        })?;
        let value = match header.value_env_var {
            Some(env_var) => {
                if HTTP_HEADER_ENV_DENYLIST
                    .iter()
                    .any(|denied| denied.eq_ignore_ascii_case(&env_var))
                {
                    return Err(ExecServerError::HttpRequest(format!(
                        "http/request header {} cannot use executor environment variable {env_var}",
                        header.name
                    )));
                }
                let env_value = std::env::var(&env_var).map_err(|_| {
                    ExecServerError::HttpRequest(format!(
                        "http/request header {} requires executor environment variable {env_var}",
                        header.name
                    ))
                })?;
                if env_value.is_empty() {
                    return Err(ExecServerError::HttpRequest(format!(
                        "http/request header {} requires a non-empty executor environment variable {env_var}",
                        header.name
                    )));
                }
                format!("{}{env_value}", header.value)
            }
            None => header.value,
        };
        let value = HeaderValue::from_str(&value).map_err(|error| {
            ExecServerError::HttpRequest(format!(
                "http/request header value is invalid for {}: {error}",
                header.name
            ))
        })?;
        header_map.append(name, value);
    }
    Ok(header_map)
}

fn response_headers(headers: &HeaderMap) -> Vec<HttpHeader> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            Some(HttpHeader {
                name: name.as_str().to_string(),
                value: value.to_str().ok()?.to_string(),
                value_env_var: None,
            })
        })
        .collect()
}
