// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Executor-owned MCP HTTP and bearer header resolution.

use std::{collections::BTreeMap, io, sync::Arc};

use ra_executor::{
    Environment, ExecServerError, HttpResponseBodyStream,
    protocol::{HttpHeader, HttpRedirectPolicy, HttpRequestParams, HttpRequestResponse},
};
use ra_mcp::{
    McpCredentialPolicy,
    client::http::{HttpExchangeDiagnostic, McpHttpParams, reqwest},
};

/// Builds MCP HTTP parameters for requests owned by a remote executor.
#[must_use]
pub(super) fn executor_http_params(
    url: &str,
    headers: BTreeMap<String, String>,
    environment: Arc<Environment>,
    bearer_var: Option<String>,
    credential_policy: McpCredentialPolicy,
) -> McpHttpParams {
    McpHttpParams::new(url)
        .with_headers(headers)
        .with_http_exchange(move |request| {
            let environment = Arc::clone(&environment);
            let bearer_var = bearer_var.clone();
            async move {
                exchange(
                    &environment,
                    request,
                    bearer_var.as_deref(),
                    credential_policy,
                )
                .await
            }
        })
}

async fn exchange(
    environment: &Environment,
    request: reqwest::Request,
    bearer_var: Option<&str>,
    credential_policy: McpCredentialPolicy,
) -> io::Result<reqwest::Response> {
    let mut headers = request
        .headers()
        .iter()
        .map(|(name, value)| {
            Ok(HttpHeader {
                name: name.to_string(),
                value: value
                    .to_str()
                    .map_err(|_| io::Error::other("invalid executor HTTP header"))?
                    .to_owned(),
                value_env_var: None,
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    if let Some(bearer_var) = bearer_var {
        headers.retain(|header| !header.name.eq_ignore_ascii_case("authorization"));
        headers.push(HttpHeader {
            name: "authorization".to_owned(),
            value: "Bearer ".to_owned(),
            value_env_var: Some(bearer_var.to_owned()),
        });
    }
    let body = request
        .body()
        .map(|body| {
            body.as_bytes()
                .map(|bytes| bytes.to_vec().into())
                .ok_or_else(|| {
                    io::Error::other("executor MCP requires a buffered HTTP request body")
                })
        })
        .transpose()?;
    let mut params = HttpRequestParams {
        method: request.method().to_string(),
        url: request.url().to_string(),
        headers,
        body,
        timeout_ms: request.timeout().map(|timeout| {
            u64::try_from(timeout.as_millis())
                .unwrap_or(u64::MAX)
                .max(1)
        }),
        redirect_policy: HttpRedirectPolicy::Stop,
        request_id: String::new(),
        stream_response: true,
    };
    let result = if credential_policy == McpCredentialPolicy::HostFallbackAllowed
        && let Some(bearer_var) = bearer_var
    {
        match environment.http_request_stream(params.clone()).await {
            Err(ExecServerError::HttpHeaderEnvVarsUnsupported) => {
                let token = std::env::var(bearer_var)
                    .ok()
                    .filter(|token| !token.trim().is_empty())
                    .ok_or_else(|| io::Error::other(HttpExchangeDiagnostic::MissingBearerToken))?;
                let value = format!("Bearer {token}");
                http::HeaderValue::from_str(&value)
                    .map_err(|_| io::Error::other(HttpExchangeDiagnostic::InvalidBearerToken))?;
                if let Some(header) = params.headers.last_mut() {
                    header.value = value;
                    header.value_env_var = None;
                }
                environment.http_request_stream(params).await
            }
            result => result,
        }
    } else {
        environment.http_request_stream(params).await
    };
    let (response, body) = result.map_err(|error| match error {
        ExecServerError::HttpHeaderEnvVarsUnsupported => {
            io::Error::other(HttpExchangeDiagnostic::ExecutorCredentialsUnsupported)
        }
        ExecServerError::Closed | ExecServerError::Disconnected(_) => {
            io::Error::other(HttpExchangeDiagnostic::ExecutorDisconnected)
        }
        ExecServerError::RpcTimedOut { .. }
        | ExecServerError::WebSocketConnectTimeout { .. }
        | ExecServerError::InitializeTimedOut { .. } => io::Error::from(io::ErrorKind::TimedOut),
        _ => io::Error::other("executor MCP HTTP request failed"),
    })?;
    response_from_executor(response, body)
}

fn response_from_executor(
    response: HttpRequestResponse,
    body: HttpResponseBodyStream,
) -> io::Result<reqwest::Response> {
    let mut builder = http::Response::builder().status(response.status);
    for header in response.headers {
        builder = builder.header(header.name, header.value);
    }
    let chunks = futures::stream::try_unfold(body, |mut body| async move {
        let chunk = body
            .recv()
            .await
            .map_err(|_| io::Error::other("executor MCP HTTP response failed"))?;
        Ok::<_, io::Error>(chunk.map(|chunk| (chunk, body)))
    });
    let response = builder
        .body(reqwest::Body::wrap_stream(chunks))
        .map_err(|_| io::Error::other("invalid executor MCP HTTP response"))?;
    Ok(reqwest::Response::from(response))
}
