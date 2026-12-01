// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Native HTTP boundary for the SDK worker. Errors never retain requests, URLs or response bodies.

use super::{
    HttpExchangeDiagnostic, McpHttpParams, challenge, headers_helper::HeadersHelper, safe_error,
};
use futures::{StreamExt, stream::BoxStream};
use ra_core::error::{Result, ToolErrorKind};
use reqwest::{
    Method, Request, RequestBuilder, Response, StatusCode,
    header::{
        ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, LOCATION,
        PROXY_AUTHORIZATION,
    },
};
use rmcp::{
    model::{ClientJsonRpcMessage, ClientNotification, ClientRequest, ServerJsonRpcMessage},
    transport::streamable_http_client::{
        AuthRequiredError, InsufficientScopeError, SseError, StreamableHttpClient,
        StreamableHttpError, StreamableHttpPostResponse,
    },
};
use sse_stream::{Sse, SseStream};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use tokio::time::Instant;

mod sse;

type HttpResult<T> = std::result::Result<T, StreamableHttpError<io::Error>>;
type Events = BoxStream<'static, std::result::Result<Sse, SseError>>;
const DEFAULT_MAX_SSE_EVENT_SIZE: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct HttpSession(Mutex<SessionState>);
#[derive(Default)]
struct SessionState {
    id: Option<String>,
    cleanup_id: Option<String>,
    headers: HashMap<HeaderName, HeaderValue>,
    closed: bool,
}
impl HttpSession {
    fn state(&self) -> MutexGuard<'_, SessionState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub(super) fn id(&self) -> Option<String> {
        self.state().id.clone()
    }
    pub(crate) fn clear(&self) {
        let mut state = self.state();
        state.id = None;
        state.closed = true;
    }
    fn capture(&self, response: &Response) {
        let id = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let mut state = self.state();
        state.cleanup_id.clone_from(&id);
        if !state.closed {
            state.id = id;
        }
    }
}

#[derive(Clone)]
pub(super) struct HttpClient {
    client: reqwest::Client,
    routed: Option<ra_http::RouteAwareClientPool>,
    // Validated static headers; the routed pool applies them as the client defaults would.
    default_headers: HeaderMap,
    params: McpHttpParams,
    bearer: Option<String>,
    initialize_deadline: Option<Instant>,
    headers_helper: Option<Arc<HeadersHelper>>,
    pub(super) session: Arc<HttpSession>,
}
impl HttpClient {
    pub(super) fn new(params: &McpHttpParams) -> Result<Self> {
        let url = url::Url::parse(&params.url)
            .map_err(|_| safe_error(ToolErrorKind::InvalidInput, "invalid MCP HTTP URL"))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(safe_error(
                ToolErrorKind::InvalidInput,
                "invalid MCP HTTP URL",
            ));
        }
        if params.exchange.is_some()
            && (params.bearer_token_env_var.is_some()
                || params.auth.is_some()
                || params.headers_helper.is_some()
                || params.client_factory.is_some()
                || params.route_factory.is_some())
        {
            return Err(safe_error(
                ToolErrorKind::InvalidInput,
                "a custom MCP HTTP exchange owns transport and authentication",
            ));
        }
        if params.headers_helper.is_some()
            && params.client_factory.is_some()
            && params.route_factory.is_none()
        {
            return Err(safe_error(
                ToolErrorKind::InvalidInput,
                "MCP HTTP headers helper requires a client with redirects disabled",
            ));
        }
        let mut headers = HeaderMap::new();
        for (name, value) in &params.headers {
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                safe_error(ToolErrorKind::InvalidInput, "invalid MCP HTTP header name")
            })?;
            let mut value = HeaderValue::from_str(value).map_err(|_| {
                safe_error(ToolErrorKind::InvalidInput, "invalid MCP HTTP header value")
            })?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        let bearer = params
            .bearer_token_env_var
            .as_ref()
            .map(|name| {
                let token = std::env::var(name)
                    .ok()
                    .filter(|token| !token.trim().is_empty())
                    .ok_or_else(|| {
                        safe_error(
                            ToolErrorKind::InvalidInput,
                            "MCP bearer token environment variable is missing or empty",
                        )
                    })?;
                HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
                    safe_error(ToolErrorKind::InvalidInput, "invalid MCP bearer token")
                })?;
                Ok::<_, ra_core::error::Error>(token)
            })
            .transpose()?;
        crate::rustls_provider::ensure_rustls_crypto_provider();
        let builder = reqwest::Client::builder()
            .default_headers(headers.clone())
            .connect_timeout(params.timeout)
            .read_timeout(params.sse_read_timeout)
            .redirect(reqwest::redirect::Policy::none());
        let client = match &params.client_factory {
            Some(factory) => factory(builder),
            None => builder.build(),
        }
        .map_err(|_| {
            safe_error(
                ToolErrorKind::ExecutionFailed,
                "MCP HTTP client construction failed",
            )
        })?;
        let routed = params.route_factory.clone().map(|factory| {
            ra_http::RouteAwareClientPool::with_builder(
                factory,
                ra_http::ClientRouteClass::Api,
                ra_http::HttpClientBuilder::new()
                    .without_redirects()
                    .without_request_logging()
                    .connect_timeout(params.timeout)
                    .read_timeout(params.sse_read_timeout),
            )
            .with_legacy_custom_ca_fallback()
        });
        Ok(Self {
            client,
            routed,
            default_headers: headers,
            params: params.clone(),
            bearer,
            initialize_deadline: None,
            headers_helper: params
                .headers_helper
                .clone()
                .map(|helper| Arc::new(HeadersHelper::new(&url, helper))),
            session: Arc::default(),
        })
    }
    pub(super) fn with_initialize_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.initialize_deadline = deadline;
        self
    }

    async fn request(
        &self,
        method: Method,
        uri: &str,
        session: Option<&str>,
        auth: Option<&str>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> HttpResult<RequestBuilder> {
        let mut request = self
            .client
            .request(method, uri)
            .headers(headers.into_iter().collect());
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        // The SDK's authorizing client supplies its OAuth access token per request. Codex adds it
        // after the static headers; explicit credentials below still replace it.
        if let Some(token) = auth {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| failure("invalid MCP OAuth access token"))?;
            value.set_sensitive(true);
            request = request.header(AUTHORIZATION, value);
        }
        if let Some(auth) = &self.params.auth {
            request = auth(request)
                .await
                .map_err(|_| failure("MCP HTTP authentication failed"))?;
        }
        if let Some(token) = &self.bearer {
            // Header setters append. Insert on the built request so explicit credentials replace
            // an auth hook's Authorization rather than sending both values.
            let (client, built) = request.build_split();
            let mut built = built.map_err(http_error)?;
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| failure("invalid MCP bearer token"))?;
            value.set_sensitive(true);
            built.headers_mut().insert(AUTHORIZATION, value);
            request = RequestBuilder::from_parts(client, built);
        }
        Ok(request)
    }
    #[cfg(feature = "oauth")]
    pub(super) fn oauth_exchange(&self) -> Option<super::McpHttpOAuthExchange> {
        self.headers_helper.as_ref()?;
        let mut backend = self.clone();
        // The authorization manager may keep this exchange for the connection's lifetime.
        backend.params.oauth = None;
        Some(Arc::new(move |request| {
            let backend = backend.clone();
            Box::pin(async move {
                if !backend
                    .headers_helper
                    .as_ref()
                    .is_some_and(|helper| helper.matches(request.url()))
                {
                    return Err(io::Error::other(
                        "OAuth helper request must use the MCP server origin",
                    ));
                }
                backend
                    .exchange(&backend.client, request, false)
                    .await
                    .map_err(io::Error::other)
            })
        }))
    }

    async fn send(&self, request: RequestBuilder) -> HttpResult<Response> {
        let (client, request) = request.build_split();
        self.exchange(&client, request.map_err(http_error)?, true)
            .await
    }

    async fn exchange(
        &self,
        client: &reqwest::Client,
        mut request: Request,
        check_proxy_redirect: bool,
    ) -> HttpResult<Response> {
        let Some(helper) = &self.headers_helper else {
            return self.send_request(client, request).await;
        };
        if !helper.matches(request.url()) {
            return self.send_request(client, request).await;
        }
        // Match the source's explicit Authorization precedence, including static headers.
        if !request.headers().contains_key(AUTHORIZATION)
            && let Some(authorization) = self.default_headers.get(AUTHORIZATION)
        {
            request
                .headers_mut()
                .insert(AUTHORIZATION, authorization.clone());
        }
        let deadline = request.timeout().map(|timeout| Instant::now() + *timeout);
        let headers = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, helper.headers())
                .await
                .map_err(|_| request_timeout())?,
            None => helper.headers().await,
        }
        .map_err(|error| StreamableHttpError::Client(io::Error::other(error)))?;
        let original = (request.method() == Method::POST)
            .then(|| request.try_clone())
            .flatten();
        headers.apply(&mut request);
        let response = self
            .send_helper_request(request, deadline, check_proxy_redirect)
            .await?;
        let Some(original) = original else {
            return Ok(response);
        };
        let retry = helper.retry(&original, &headers, &response);
        let retry = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, retry)
                .await
                .ok()
                .flatten(),
            None => retry.await,
        };
        let Some(retry) = retry else {
            return Ok(response);
        };
        drop(response);
        self.send_helper_request(retry, deadline, check_proxy_redirect)
            .await
    }

    async fn send_helper_request(
        &self,
        mut request: Request,
        deadline: Option<Instant>,
        check_proxy_redirect: bool,
    ) -> HttpResult<Response> {
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(request_timeout());
            }
            *request.timeout_mut() = Some(remaining);
        }
        let proxy_authorization = request.url().scheme() == "http"
            && (request.headers().contains_key(PROXY_AUTHORIZATION)
                || self.default_headers.contains_key(PROXY_AUTHORIZATION));
        // Use the configured no-redirect client regardless of the builder returned by an auth hook.
        let response = self.send_request(&self.client, request).await?;
        if check_proxy_redirect
            && proxy_authorization
            && response.status().is_redirection()
            && response.headers().contains_key(LOCATION)
        {
            return Err(failure(
                "MCP HTTP redirect cannot safely replay Proxy-Authorization credentials",
            ));
        }
        Ok(response)
    }

    async fn send_request(
        &self,
        client: &reqwest::Client,
        request: Request,
    ) -> HttpResult<Response> {
        if self.params.exchange.is_none() && self.routed.is_none() {
            return client.execute(request).await.map_err(http_error);
        }
        // External transports do not see the request builder's client defaults.
        let mut request = request;
        let headers = request.headers_mut();
        for (name, value) in &self.default_headers {
            if !headers.contains_key(name) {
                headers.insert(name.clone(), value.clone());
            }
        }
        if let Some(exchange) = &self.params.exchange {
            // The exchange owns connection setup, so the connect timeout does not bound it.
            // As with the native client's read timeout, the read timeout bounds the wait for
            // headers; handshake requests also carry their remaining initialization budget.
            let header_timeout = request
                .timeout()
                .map_or(self.params.sse_read_timeout, |timeout| {
                    (*timeout).min(self.params.sse_read_timeout)
                });
            let response = tokio::time::timeout(header_timeout, exchange(request))
                .await
                .map_err(|_| request_timeout())?
                .map_err(exchange_error)?;
            return exchange_response_with_read_timeout(response, self.params.sse_read_timeout);
        }
        let Some(pool) = &self.routed else {
            return Err(failure("MCP HTTP route is unavailable"));
        };
        let mut routed = pool
            .request(request.method().clone(), request.url().as_str())
            .headers(request.headers().clone());
        if let Some(body) = request.body() {
            let body = body
                .as_bytes()
                .ok_or_else(|| failure("routed MCP requests require a buffered body"))?;
            routed = routed.body(body.to_vec());
        }
        if let Some(timeout) = request.timeout() {
            routed = routed.timeout(*timeout);
        }
        let response = routed
            .send()
            .await
            .map_err(|_| failure("MCP HTTP request failed"))?;
        let mut builder = http::Response::builder().status(response.status());
        if let Some(headers) = builder.headers_mut() {
            headers.clone_from(response.headers());
        }
        let body = reqwest::Body::wrap_stream(response.bytes_stream());
        let response = builder
            .body(body)
            .map_err(|_| failure("MCP HTTP response adaptation failed"))?;
        Ok(reqwest::Response::from(response))
    }

    async fn post(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        max_event_size: usize,
    ) -> HttpResult<StreamableHttpPostResponse> {
        let is_initialize = matches!(&message, ClientJsonRpcMessage::Request(request)
            if matches!(request.request, ClientRequest::InitializeRequest(_)));
        let is_discover = matches!(&message, ClientJsonRpcMessage::Request(request)
            if matches!(request.request, ClientRequest::DiscoverRequest(_)));
        let is_initialized = matches!(&message, ClientJsonRpcMessage::Notification(notification)
            if matches!(notification.notification, ClientNotification::InitializedNotification(_)));
        if is_initialized {
            self.session.state().headers.clone_from(&headers);
        }
        let send = async {
            let mut request = self
                .request(
                    Method::POST,
                    &uri,
                    session.as_deref(),
                    auth.as_deref(),
                    headers,
                )
                .await?
                .header(ACCEPT, "application/json, text/event-stream");
            if self.params.exchange.is_some()
                && (is_initialize || is_initialized || is_discover)
                && let Some(deadline) = self.initialize_deadline
            {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(request_timeout());
                }
                request = request.timeout(remaining);
            }
            let response = self.send(request.json(&message)).await?;
            let status = response.status();
            let session_id = response
                .headers()
                .get("mcp-session-id")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            // An OAuth handler sees the response before the transport reads it, as Python's
            // `httpx.Auth` flow does, so a challenge to a sent token can trigger its refresh.
            if let Some(challenge) = auth.as_ref().and_then(|_| auth_challenge(&response)) {
                return Err(challenge);
            }
            if status.is_client_error() || status.is_server_error() {
                let challenge = auth_challenge(&response);
                // As in the MCP Python SDK, a request's non-2xx JSON body may be the server's
                // JSON-RPC error. It is a protocol answer, so only other bodies are discarded.
                if let ClientJsonRpcMessage::Request(request) = &message
                    && media_type(&response).as_deref() == Some("application/json")
                    && let Ok(body) = response.bytes().await
                    && let Ok(ServerJsonRpcMessage::Error(mut error)) =
                        serde_json::from_slice::<ServerJsonRpcMessage>(&body)
                {
                    // The server may omit the ID when it rejects a request before reading it.
                    error.id = Some(request.id.clone());
                    return Ok(StreamableHttpPostResponse::Json(
                        ServerJsonRpcMessage::Error(error),
                        session_id,
                    ));
                }
                if status == StatusCode::NOT_FOUND && session.is_some() {
                    return Err(StreamableHttpError::SessionExpired);
                }
                return Err(challenge.unwrap_or_else(|| status_error(status)));
            }
            check_status(status)?;
            if is_initialize {
                self.session.capture(&response);
            }
            if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT) {
                return Ok(StreamableHttpPostResponse::Accepted);
            }
            let no_reply = !matches!(message, ClientJsonRpcMessage::Request(_));
            if no_reply && response.content_length() == Some(0) {
                return Ok(StreamableHttpPostResponse::Accepted);
            }
            match media_type(&response).as_deref() {
                Some("text/event-stream") => {
                    let stream = events(response, max_event_size, is_initialize);
                    if is_initialize {
                        initialize_response(stream, session_id).await
                    } else {
                        Ok(StreamableHttpPostResponse::Sse(stream, session_id))
                    }
                }
                Some("application/json") => {
                    let body = response.bytes().await.map_err(http_error)?;
                    match serde_json::from_slice::<ServerJsonRpcMessage>(&body) {
                        Ok(message) => Ok(StreamableHttpPostResponse::Json(message, session_id)),
                        Err(_) if no_reply => Ok(StreamableHttpPostResponse::Accepted),
                        Err(_) => Err(failure("invalid MCP HTTP JSON response")),
                    }
                }
                _ => Err(failure("unexpected MCP HTTP content type")),
            }
        }
        .await;
        match send {
            Err(_) if is_initialized && self.params.ignore_initialized_notification_failure => {
                tracing::warn!("Ignoring initialized notification HTTP failure");
                Ok(StreamableHttpPostResponse::Accepted)
            }
            result => result,
        }
    }
}

impl StreamableHttpClient for HttpClient {
    type Error = io::Error;
    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> HttpResult<StreamableHttpPostResponse> {
        self.post(
            uri,
            message,
            session,
            auth,
            headers,
            DEFAULT_MAX_SSE_EVENT_SIZE,
        )
        .await
    }
    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        max_event_size: usize,
    ) -> HttpResult<StreamableHttpPostResponse> {
        self.post(uri, message, session, auth, headers, max_event_size)
            .await
    }
    async fn get_stream(
        &self,
        uri: Arc<str>,
        session: Option<Arc<str>>,
        last_id: Option<String>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> HttpResult<Events> {
        self.get_stream_with_max_sse_event_size(
            uri,
            session,
            last_id,
            auth,
            headers,
            DEFAULT_MAX_SSE_EVENT_SIZE,
        )
        .await
    }
    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session: Option<Arc<str>>,
        last_id: Option<String>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        max_event_size: usize,
    ) -> HttpResult<Events> {
        let mut request = self
            .request(
                Method::GET,
                &uri,
                session.as_deref(),
                auth.as_deref(),
                headers,
            )
            .await?
            .header(ACCEPT, "text/event-stream");
        if let Some(last_id) = last_id {
            request = request.header("last-event-id", last_id);
        }
        let response = self.send(request).await?;
        if response.status() == StatusCode::METHOD_NOT_ALLOWED {
            return Err(StreamableHttpError::ServerDoesNotSupportSse);
        }
        if let Some(challenge) = auth_challenge(&response) {
            return Err(challenge);
        }
        check_status(response.status())?;
        if media_type(&response).as_deref() != Some("text/event-stream") {
            return Err(failure("unexpected MCP HTTP stream content type"));
        }
        Ok(events(response, max_event_size, false))
    }
    async fn delete_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> HttpResult<()> {
        // Claim deletion before awaiting: failed initialization and SDK shutdown share ownership.
        self.session.state().cleanup_id = None;
        if !self.params.terminate_on_close {
            return Ok(());
        }
        let request = self
            .request(
                Method::DELETE,
                &uri,
                Some(&session),
                auth.as_deref(),
                headers,
            )
            .await?;
        let response = self.send(request).await?;
        if response.status() == StatusCode::METHOD_NOT_ALLOWED {
            return Ok(());
        }
        check_status(response.status())
    }
}

// Media types are case-insensitive; Python lower-cases the header before matching.
fn media_type(response: &Response) -> Option<String> {
    response
        .headers()
        .get(CONTENT_TYPE)?
        .to_str()
        .ok()?
        .split(';')
        .next()
        .map(|media_type| media_type.trim().to_ascii_lowercase())
}
fn exchange_error(error: io::Error) -> StreamableHttpError<io::Error> {
    if error.kind() == io::ErrorKind::TimedOut {
        return request_timeout();
    }
    if let Some(diagnostic) = error
        .into_inner()
        .and_then(|source| source.downcast::<HttpExchangeDiagnostic>().ok())
    {
        return StreamableHttpError::Client(io::Error::other(*diagnostic));
    }
    failure("MCP HTTP exchange failed")
}

fn exchange_response_with_read_timeout(
    response: Response,
    inactivity: Duration,
) -> HttpResult<Response> {
    let mut builder = http::Response::builder()
        .status(response.status())
        .version(response.version());
    if let Some(headers) = builder.headers_mut() {
        headers.clone_from(response.headers());
    }
    let chunks = futures::stream::try_unfold(
        response.bytes_stream().boxed(),
        move |mut chunks| async move {
            match tokio::time::timeout(inactivity, chunks.next()).await {
                Ok(Some(Ok(chunk))) => Ok(Some((chunk, chunks))),
                Ok(Some(Err(_))) => Err(io::Error::other("MCP HTTP exchange response failed")),
                Ok(None) => Ok(None),
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "MCP HTTP response read timed out",
                )),
            }
        },
    );
    builder
        .body(reqwest::Body::wrap_stream(chunks))
        .map(Response::from)
        .map_err(|_| failure("MCP HTTP response adaptation failed"))
}

fn request_timeout() -> StreamableHttpError<io::Error> {
    StreamableHttpError::Client(io::Error::new(
        io::ErrorKind::TimedOut,
        "MCP HTTP request timed out",
    ))
}
fn failure(message: &'static str) -> StreamableHttpError<io::Error> {
    StreamableHttpError::Client(io::Error::other(message))
}
// Consume the original error so no credential-bearing request survives in its mapped source.
#[allow(clippy::needless_pass_by_value)]
fn http_error(error: reqwest::Error) -> StreamableHttpError<io::Error> {
    let (kind, message) = if error.is_timeout() {
        (io::ErrorKind::TimedOut, "MCP HTTP request timed out")
    } else if error.is_connect() {
        (
            io::ErrorKind::ConnectionRefused,
            "MCP HTTP connection failed",
        )
    } else {
        (io::ErrorKind::Other, "MCP HTTP request failed")
    };
    StreamableHttpError::Client(io::Error::new(kind, message))
}
fn check_status(status: StatusCode) -> HttpResult<()> {
    if status.is_success() {
        Ok(())
    } else {
        Err(status_error(status))
    }
}
// Codex returns structured challenges so an authorizing client can refresh and a host can tell
// an authentication failure from other HTTP errors. The SDK error keeps only the challenge
// schemes and required scope; framework diagnostics only report the category.
fn auth_challenge(response: &Response) -> Option<StreamableHttpError<io::Error>> {
    match response.status() {
        StatusCode::UNAUTHORIZED => challenge::authenticate_schemes(response.headers())
            .map(|header| StreamableHttpError::AuthRequired(AuthRequiredError::new(header))),
        StatusCode::FORBIDDEN => {
            challenge::insufficient_scope_challenge(response.headers()).map(|challenge| {
                StreamableHttpError::InsufficientScope(InsufficientScopeError::new(
                    challenge.www_authenticate_header,
                    challenge.required_scope,
                ))
            })
        }
        _ => None,
    }
}
fn status_error(status: StatusCode) -> StreamableHttpError<io::Error> {
    StreamableHttpError::Client(io::Error::other(format!(
        "MCP HTTP request failed with status {}",
        status.as_u16()
    )))
}

// Adapt the SDK's initialize SSE reader to accept error responses as Python does. The SDK only
// returns success responses here and otherwise drains protocol errors until the stream closes.
async fn initialize_response(
    mut stream: Events,
    session_id: Option<String>,
) -> HttpResult<StreamableHttpPostResponse> {
    while let Some(event) = stream.next().await {
        let event = event.map_err(StreamableHttpError::Sse)?;
        let payload = event.data.unwrap_or_default();
        if payload.trim().is_empty() {
            continue;
        }
        let message = serde_json::from_str::<ServerJsonRpcMessage>(&payload)
            .map_err(|_| failure("invalid MCP HTTP SSE message"))?;
        if matches!(
            message,
            ServerJsonRpcMessage::Response(_) | ServerJsonRpcMessage::Error(_)
        ) {
            return Ok(StreamableHttpPostResponse::Json(message, session_id));
        }
    }
    Err(failure(
        "MCP HTTP initialize stream ended without a response",
    ))
}

fn events(response: Response, maximum: usize, initializing: bool) -> Events {
    let bytes = response.bytes_stream().scan(
        (sse::EventSizeLimit::new(maximum), false),
        |(limit, failed), chunk| {
            if *failed {
                return futures::future::ready(None);
            }
            let chunk = match chunk {
                Ok(chunk) if limit.observe(&chunk).is_ok() => Ok(chunk),
                Ok(_) => Err(io::Error::other(
                    "MCP HTTP SSE event exceeded its size limit",
                )),
                Err(_) => Err(io::Error::other("MCP HTTP stream read failed")),
            };
            *failed = chunk.is_err();
            futures::future::ready(Some(chunk))
        },
    );
    SseStream::from_bytes_stream(bytes)
        .map(|event| {
            let event = event.map_err(|_| {
                SseError::Body(Box::new(io::Error::other(
                    "MCP HTTP stream read or parse failed",
                )))
            })?;
            // The SDK parses message events too; reject invalid payloads here so its parser cannot
            // attach credential-bearing server data to a transport diagnostic.
            if is_message_event(&event)
                && let Some(data) = &event.data
                && !data.trim().is_empty()
                && serde_json::from_str::<ServerJsonRpcMessage>(data).is_err()
            {
                return Err(SseError::Body(Box::new(io::Error::other(
                    "invalid MCP HTTP SSE message",
                ))));
            }
            Ok(event)
        })
        .filter(move |event| {
            // The SDK's initialize reader parses every nonempty data field without checking the
            // event type. Established streams have a connector that consumes control frames.
            futures::future::ready(!initializing || event.as_ref().map_or(true, is_message_event))
        })
        .boxed()
}

fn is_message_event(event: &Sse) -> bool {
    matches!(event.event.as_deref(), None | Some("" | "message"))
}

// The SDK's worker returns before its normal DELETE block when initialization fails. Python's
// transport context still terminates that session. Keep the same ownership on error or drop.
pub(super) struct ConnectGuard {
    client: Option<HttpClient>,
    runtime: Option<tokio::runtime::Handle>,
    #[cfg(feature = "oauth")]
    authorization: Option<super::oauth::CleanupAuthorization>,
}
impl ConnectGuard {
    pub(super) fn new(client: HttpClient) -> Self {
        Self {
            client: Some(client),
            runtime: tokio::runtime::Handle::try_current().ok(),
            #[cfg(feature = "oauth")]
            authorization: None,
        }
    }
    /// Authorizes the cleanup DELETE as the failed session's requests were.
    #[cfg(feature = "oauth")]
    pub(super) fn set_authorization(&mut self, authorization: super::oauth::CleanupAuthorization) {
        self.authorization = Some(authorization);
    }
    pub(super) fn disarm(&mut self) {
        self.client = None;
    }
    // Python's transport logs a failed DELETE and keeps the connection error, so this only
    // reports cleanup failure through the log.
    pub(super) async fn cleanup(&mut self) {
        if let Some(cleanup) = self.start_cleanup()
            && cleanup.await.is_err()
        {
            tracing::warn!("MCP HTTP initialize cleanup task failed");
        }
    }
    fn start_cleanup(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let client = self.client.take()?;
        client.session.clear();
        let (id, headers) = {
            let mut state = client.session.state();
            (state.cleanup_id.take(), state.headers.clone())
        };
        let id = id?;
        let Some(runtime) = &self.runtime else {
            tracing::warn!("MCP HTTP initialize cleanup requires an active runtime");
            return None;
        };
        #[cfg(feature = "oauth")]
        let authorization = self.authorization.take();
        // Transfer ownership before awaiting. Dropping the JoinHandle detaches this bounded task,
        // so cancellation of connect cannot interrupt an auth hook or abandon its session.
        Some(runtime.spawn(async move {
            let cleanup = async {
                #[cfg(feature = "oauth")]
                let auth = match &authorization {
                    Some(authorization) => super::oauth::cleanup_token(authorization).await,
                    None => None,
                };
                #[cfg(not(feature = "oauth"))]
                let auth = None;
                client
                    .delete_session(client.params.url.clone().into(), id.into(), auth, headers)
                    .await
            };
            if !matches!(
                tokio::time::timeout(Duration::from_secs(5), cleanup).await,
                Ok(Ok(()))
            ) {
                tracing::warn!("MCP HTTP initialize cleanup failed");
            }
        }))
    }
}
impl Drop for ConnectGuard {
    fn drop(&mut self) {
        drop(self.start_cleanup());
    }
}
