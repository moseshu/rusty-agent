// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Streamable HTTP configuration, authentication hooks, and reusable server lifecycle.

use super::{McpClient, McpClientOptions, safe_error};
use futures::future::BoxFuture;
use ra_core::error::{Result, ToolErrorKind};
use rmcp::transport::{
    StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
};
use std::{collections::BTreeMap, ffi::OsString, sync::Arc, time::Duration};

mod challenge;
mod headers_helper;
#[cfg(feature = "oauth")]
mod oauth;
mod transport;

#[cfg(feature = "oauth")]
pub use oauth::{McpHttpOAuthConnection, McpHttpOAuthExchange, McpHttpOAuthHooks};

/// The reqwest version used by authentication hooks and client factories. Use this re-export
/// so hook types always match the adapter's HTTP stack.
pub use reqwest;

/// Safe process diagnostics a headers helper launcher can attach to its callback error.
/// Other callback errors are redacted, including any command, output or credential text.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum HttpHeadersHelperProcessError {
    /// The launcher could not start the process.
    Start(std::io::ErrorKind),
    /// The process returned a non-success exit status.
    Exit(std::process::ExitStatus),
}

impl std::fmt::Display for HttpHeadersHelperProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Start(kind) => write!(
                f,
                "MCP HTTP headers helper failed to start: {}",
                std::io::Error::from(*kind)
            ),
            Self::Exit(status) => match status.code() {
                Some(code) => write!(f, "MCP HTTP headers helper exited with status {code}"),
                None => write!(f, "MCP HTTP headers helper exited: {status}"),
            },
        }
    }
}

impl std::error::Error for HttpHeadersHelperProcessError {}

/// Fixed diagnostics a custom exchange can surface without including transport secrets.
#[non_exhaustive]
#[derive(Clone, Copy, Debug)]
pub enum HttpExchangeDiagnostic {
    /// The executor cannot resolve credentials in its own environment.
    ExecutorCredentialsUnsupported,
    /// The configured host bearer variable is unset or empty.
    MissingBearerToken,
    /// The bearer token cannot be used as an HTTP header.
    InvalidBearerToken,
    /// The remote executor connection was lost.
    ExecutorDisconnected,
}

impl std::fmt::Display for HttpExchangeDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ExecutorCredentialsUnsupported =>
                "MCP server requires executor-side environment credential resolution; update the executor to a version that supports it (host fallback is disabled)",
            Self::MissingBearerToken => "MCP bearer token environment variable is missing or empty",
            Self::InvalidBearerToken => "invalid MCP bearer token",
            Self::ExecutorDisconnected => "MCP HTTP executor connection was lost",
        })
    }
}

impl std::error::Error for HttpExchangeDiagnostic {}

/// Authentication failures a host can read from an MCP error's source chain.
///
/// Codex classifies a startup failure from the transport's structured challenge or RMCP's
/// authorization error. These categories keep that distinction without carrying the challenge,
/// URLs or provider text, which may contain credentials.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpHttpAuthFailure {
    /// The server or the stored credentials require a new authorization.
    AuthenticationRequired,
    /// The server requires a scope the current authorization does not have.
    InsufficientScope,
    /// Authorization could not be prepared, for example because a refresh or credential store
    /// failed; retrying may succeed without a new authorization.
    AuthorizationFailed,
}

impl McpHttpAuthFailure {
    /// Finds the classification in an error's source chain.
    #[must_use]
    pub fn find(error: &(dyn std::error::Error + 'static)) -> Option<Self> {
        let mut source = Some(error);
        while let Some(error) = source {
            if let Some(failure) = error.downcast_ref::<Self>() {
                return Some(*failure);
            }
            source = error.source();
        }
        None
    }
}

impl std::fmt::Display for McpHttpAuthFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AuthenticationRequired => "MCP HTTP authentication required",
            Self::InsufficientScope => "MCP HTTP authorization has insufficient scope",
            Self::AuthorizationFailed => "MCP HTTP authorization failed",
        })
    }
}

impl std::error::Error for McpHttpAuthFailure {}

fn auth_failure(failure: McpHttpAuthFailure) -> ra_core::error::Error {
    ra_core::error::Error::tool(ToolErrorKind::ExecutionFailed, "mcp", failure.to_string())
        .with_source(failure)
}

pub(super) fn transport_diagnostic(
    error: &rmcp::transport::DynamicTransportError,
) -> Option<ra_core::error::Error> {
    use rmcp::transport::streamable_http_client::StreamableHttpError;

    let error = match error
        .error
        .downcast_ref::<StreamableHttpError<std::io::Error>>()?
    {
        StreamableHttpError::Client(error) => error,
        StreamableHttpError::AuthRequired(_) => {
            return Some(auth_failure(McpHttpAuthFailure::AuthenticationRequired));
        }
        StreamableHttpError::InsufficientScope(_) => {
            return Some(auth_failure(McpHttpAuthFailure::InsufficientScope));
        }
        #[cfg(feature = "oauth")]
        StreamableHttpError::Auth(error) => {
            // Only the category survives: RMCP's text can carry provider responses and URLs.
            return Some(auth_failure(match error {
                rmcp::transport::auth::AuthError::AuthorizationRequired
                | rmcp::transport::auth::AuthError::TokenExpired => {
                    McpHttpAuthFailure::AuthenticationRequired
                }
                _ => McpHttpAuthFailure::AuthorizationFailed,
            }));
        }
        _ => return None,
    };
    if error.kind() == std::io::ErrorKind::TimedOut {
        return Some(safe_error(
            ToolErrorKind::Timeout,
            "MCP HTTP request timed out",
        ));
    }
    let source = error.get_ref()?;
    if let Some(diagnostic) = source.downcast_ref::<HttpExchangeDiagnostic>() {
        let kind = match diagnostic {
            HttpExchangeDiagnostic::MissingBearerToken
            | HttpExchangeDiagnostic::InvalidBearerToken => ToolErrorKind::InvalidInput,
            _ => ToolErrorKind::ExecutionFailed,
        };
        return Some(ra_core::error::Error::tool(
            kind,
            "mcp",
            diagnostic.to_string(),
        ));
    }
    let diagnostic = source.downcast_ref::<headers_helper::HelperFailure>()?;
    Some(ra_core::error::Error::tool(
        ToolErrorKind::ExecutionFailed,
        "mcp",
        diagnostic.to_string(),
    ))
}

// Reqwest configures authentication on requests rather than on its client. Keep this native
// representation inside the adapter; OAuth challenge handling and storage are separate concerns.
type Auth = Arc<
    dyn Fn(reqwest::RequestBuilder) -> BoxFuture<'static, Result<reqwest::RequestBuilder>>
        + Send
        + Sync,
>;
type ClientFactory = Arc<
    dyn Fn(reqwest::ClientBuilder) -> std::result::Result<reqwest::Client, reqwest::Error>
        + Send
        + Sync,
>;

type HttpExchange = Arc<
    dyn Fn(reqwest::Request) -> BoxFuture<'static, std::io::Result<reqwest::Response>>
        + Send
        + Sync,
>;

/// Remote parameters corresponding to Python's `MCPServerStreamableHttpParams`.
/// Secrets and user-supplied callbacks are deliberately absent from Debug output.
#[derive(Clone)]
pub struct McpHttpParams {
    url: String,
    headers: BTreeMap<String, String>,
    bearer_token_env_var: Option<String>,
    timeout: Duration,
    sse_read_timeout: Duration,
    terminate_on_close: bool,
    ignore_initialized_notification_failure: bool,
    auth: Option<Auth>,
    client_factory: Option<ClientFactory>,
    route_factory: Option<ra_http::HttpClientFactory>,
    headers_helper: Option<headers_helper::RunHelper>,
    exchange: Option<HttpExchange>,
    #[cfg(feature = "oauth")]
    oauth: Option<oauth::OAuthConnect>,
}
impl McpHttpParams {
    /// Selects an MCP endpoint. HTTP connect and stream read timeouts default to 5 and 300 seconds.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            headers: BTreeMap::new(),
            bearer_token_env_var: None,
            timeout: Duration::from_secs(5),
            sse_read_timeout: Duration::from_mins(5),
            terminate_on_close: true,
            ignore_initialized_notification_failure: false,
            auth: None,
            client_factory: None,
            route_factory: None,
            headers_helper: None,
            exchange: None,
            #[cfg(feature = "oauth")]
            oauth: None,
        }
    }

    #[cfg(feature = "oauth")]
    pub(crate) fn endpoint(&self) -> &str {
        &self.url
    }

    /// Explicitly routes product requests through the owner's destination and proxy policy.
    /// Authentication callbacks still prepare each request; the selected factory owns transport.
    #[must_use]
    pub fn with_route_factory(mut self, factory: ra_http::HttpClientFactory) -> Self {
        self.route_factory = Some(factory);
        self
    }

    /// Sends every HTTP request through the supplied transport, including SSE and session cleanup.
    /// Static headers still apply. Host authentication, helpers, and HTTP factories are incompatible.
    /// The stream read timeout bounds the wait for headers and inactivity while reading the
    /// response. When initialization has a deadline, handshake requests also carry and observe
    /// their remaining time. The exchange owns connection setup, so the connect timeout does not
    /// apply. Raw error messages from the exchange are redacted.
    #[must_use]
    pub fn with_http_exchange<F, Fut>(mut self, exchange: F) -> Self
    where
        F: Fn(reqwest::Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = std::io::Result<reqwest::Response>> + Send + 'static,
    {
        self.exchange = Some(Arc::new(move |request| Box::pin(exchange(request))));
        self
    }

    /// Supplies static headers.
    #[must_use]
    pub fn with_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.headers = headers;
        self
    }
    /// Loads the token at connection time; it overrides static Authorization and the auth hook.
    #[must_use]
    pub fn with_bearer_token_env_var(mut self, name: impl Into<String>) -> Self {
        self.bearer_token_env_var = Some(name.into());
        self
    }
    /// Sets the HTTP connection timeout. Reqwest has no separate write or pool timeout;
    /// the shared session deadline still bounds complete MCP requests.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
    /// Sets the inactivity timeout for HTTP reads, including each SSE body chunk.
    #[must_use]
    pub const fn with_sse_read_timeout(mut self, timeout: Duration) -> Self {
        self.sse_read_timeout = timeout;
        self
    }
    /// Selects whether cleanup sends DELETE for a stateful session. Defaults to true.
    #[must_use]
    pub const fn with_terminate_on_close(mut self, terminate: bool) -> Self {
        self.terminate_on_close = terminate;
        self
    }
    /// Opts into ignoring HTTP failures only for `notifications/initialized`.
    /// Defaults to false. Other notifications and all requests retain their errors.
    #[must_use]
    pub const fn with_ignore_initialized_notification_failure(mut self, ignore: bool) -> Self {
        self.ignore_initialized_notification_failure = ignore;
        self
    }
    /// Applies native request authentication to every POST, GET and DELETE after static headers.
    /// The callback can asynchronously obtain credentials; its errors are redacted.
    /// Multi-request challenge flows and OAuth token storage are outside this hook.
    #[must_use]
    pub fn with_auth<F, Fut>(mut self, auth: F) -> Self
    where
        F: Fn(reqwest::RequestBuilder) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<reqwest::RequestBuilder>> + Send + 'static,
    {
        self.auth = Some(Arc::new(move |request| Box::pin(auth(request))));
        self
    }
    /// Sets a connection-scoped Codex headers helper. The launcher receives the MCP subprocess
    /// environment and maximum stdout size, and returns the command's JSON output. The transport
    /// applies the decoded headers to the configured origin and refreshes them after rejected POSTs.
    /// A launcher can attach [`HttpHeadersHelperProcessError`] as a safe error source.
    #[must_use]
    pub fn with_http_headers_helper<F, Fut>(mut self, helper: F) -> Self
    where
        F: Fn(Vec<(OsString, OsString)>, usize) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<u8>>> + Send + 'static,
    {
        self.headers_helper = Some(Arc::new(move |env, limit| Box::pin(helper(env, limit))));
        self
    }
    /// Builds a client at each connection from a builder containing the configured headers,
    /// timeouts and disabled redirects. A factory may replace these defaults, as in Python.
    /// Authentication remains a request hook because reqwest has no client-level auth handler.
    #[must_use]
    pub fn with_http_client_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn(reqwest::ClientBuilder) -> std::result::Result<reqwest::Client, reqwest::Error>
            + Send
            + Sync
            + 'static,
    {
        self.client_factory = Some(Arc::new(factory));
        self
    }

    /// Prepares OAuth authorization at each connection, corresponding to passing the MCP SDK's
    /// OAuth `httpx.Auth` provider in Python. The callback returns `None` to connect without it.
    ///
    /// Explicit credentials take precedence, as in Codex: with a bearer token variable, an auth
    /// hook or a static `Authorization` header, the callback is not invoked. A headers helper
    /// still applies its headers after the token. Requests through a custom exchange carry the
    /// token in their headers. Callback errors fail the connection. When a headers helper is
    /// configured, the callback receives an exchange for same-origin OAuth discovery and token
    /// requests, sharing the helper's cache with the MCP session.
    #[cfg(feature = "oauth")]
    #[must_use]
    pub fn with_oauth<F, Fut>(mut self, connect: F) -> Self
    where
        F: Fn(Option<McpHttpOAuthExchange>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<McpHttpOAuthConnection>>> + Send + 'static,
    {
        self.oauth = Some(Arc::new(move |exchange| Box::pin(connect(exchange))));
        self
    }

    /// Returns the same-origin OAuth exchange a connection would pass to its
    /// [`with_oauth`](Self::with_oauth) callback, for OAuth requests made outside a connection
    /// such as an interactive login. It is `None` without a headers helper. The exchange keeps
    /// its own helper header cache and never invokes the OAuth callback.
    ///
    /// # Errors
    ///
    /// Fails when the configured URL, headers or HTTP client cannot be built.
    #[cfg(feature = "oauth")]
    pub fn oauth_exchange(&self) -> Result<Option<McpHttpOAuthExchange>> {
        Ok(transport::HttpClient::new(self)?.oauth_exchange())
    }

    #[cfg(feature = "oauth")]
    fn has_explicit_authorization(&self) -> bool {
        self.bearer_token_env_var.is_some()
            || self.auth.is_some()
            || self
                .headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("authorization"))
    }
}

impl McpClient {
    /// Initializes a Streamable HTTP session using the SDK's protocol handling and shutdown.
    pub async fn connect_http(
        server_name: impl Into<String>,
        params: McpHttpParams,
        options: McpClientOptions,
    ) -> Result<Self> {
        let name = server_name.into();
        super::validate_server_name(&name)?;
        let deadline = options
            .startup_timeout
            .or(options.session_timeout)
            .and_then(|timeout| tokio::time::Instant::now().checked_add(timeout));
        let backend = transport::HttpClient::new(&params)?.with_initialize_deadline(deadline);
        let session = backend.session.clone();
        let mut guard = transport::ConnectGuard::new(backend.clone());
        // Python's initialized-session path does not transparently reinitialize or replay a
        // tools/call after a 404. Codex recovery is a separately selected product mechanism.
        let config = StreamableHttpClientTransportConfig::with_uri(params.url.clone())
            .reinit_on_expired_session(false);
        #[cfg(feature = "oauth")]
        let authorization = match &params.oauth {
            Some(connect) if !params.has_explicit_authorization() => {
                connect(backend.oauth_exchange()).await?
            }
            _ => None,
        };
        #[cfg(feature = "oauth")]
        let connected = match authorization.map(oauth::McpHttpOAuthConnection::into_authorization) {
            Some(oauth::Authorization::Manager(manager, hooks)) => {
                let client = oauth::OAuthHttpClient::new(backend, manager, hooks);
                guard.set_authorization(oauth::CleanupAuthorization::Manager(client.clone()));
                Self::connect(
                    name,
                    StreamableHttpClientTransport::with_client(client, config),
                    options,
                )
                .await
            }
            Some(oauth::Authorization::AccessToken(token)) => {
                guard.set_authorization(oauth::CleanupAuthorization::AccessToken(token.clone()));
                Self::connect(
                    name,
                    StreamableHttpClientTransport::with_client(backend, config.auth_header(token)),
                    options,
                )
                .await
            }
            None => {
                Self::connect(
                    name,
                    StreamableHttpClientTransport::with_client(backend, config),
                    options,
                )
                .await
            }
        };
        #[cfg(not(feature = "oauth"))]
        let connected = Self::connect(
            name,
            StreamableHttpClientTransport::with_client(backend, config),
            options,
        )
        .await;
        let mut client = match connected {
            Ok(client) => client,
            Err(error) => {
                // Python's transport logs a failed DELETE, so the connection error is returned.
                // Only cancellation needs the guard's detached fallback; Drop cannot await.
                guard.cleanup().await;
                return Err(error);
            }
        };
        let state = Arc::get_mut(&mut client.session).ok_or_else(|| {
            safe_error(ToolErrorKind::ExecutionFailed, "MCP session setup failed")
        })?;
        state.request_lock = Some(tokio::sync::Mutex::new(()));
        state.http_session = Some(session);
        guard.disarm();
        Ok(client)
    }
    /// Current HTTP session ID, or None for a stateless, non-HTTP or cleaned-up session.
    #[must_use]
    pub fn session_id(&self) -> Option<String> {
        self.session.http_session.as_ref()?.id()
    }
}

pub(crate) use transport::HttpSession;

/// A reusable configured server, corresponding to Python's `MCPServerStreamableHttp`.
/// All protocol operations use the same shared client as stdio and in-process transports.
pub struct McpServerStreamableHttp {
    name: String,
    params: McpHttpParams,
    options: McpClientOptions,
    connection: crate::server::ServerConnection,
}
impl McpServerStreamableHttp {
    /// Configures a disconnected server. The default name is `streamable_http: <url>`.
    #[must_use]
    pub fn new(params: McpHttpParams) -> Self {
        Self {
            name: format!("streamable_http: {}", params.url),
            params,
            options: McpClientOptions::default(),
            connection: crate::server::ServerConnection::default(),
        }
    }
    /// Sets the host-assigned name before connecting.
    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }
    /// Sets shared session options before connecting.
    #[must_use]
    pub fn with_options(mut self, options: McpClientOptions) -> Self {
        self.connection
            .tools
            .configure(options.cache_tools_list, options.tool_filter.clone());
        self.options = options;
        self
    }
    /// Replaces the active filter, including before connection and across reconnects.
    pub fn set_tool_filter(&self, filter: crate::filter::ToolFilter) {
        self.connection.tools.set_filter(filter);
    }
    /// Changes cache reuse without invalidating the last successful listing.
    pub fn set_cache_tools_list(&self, enabled: bool) {
        self.connection.tools.set_cache_tools_list(enabled);
    }
    /// Returns the connected snapshot used by discovery. A reconnect never retargets it.
    pub fn client(&self) -> Result<McpClient> {
        self.connection.client()
    }
    /// Reports the current session's liveness without connecting.
    pub async fn is_connected(&self) -> bool {
        self.connection.is_connected().await
    }
    /// Returns the server-assigned session ID, or None before connect and after cleanup.
    #[must_use]
    pub fn session_id(&self) -> Option<String> {
        self.client().ok()?.session_id()
    }
}
#[async_trait::async_trait]
impl crate::server::McpServer for McpServerStreamableHttp {
    fn name(&self) -> &str {
        &self.name
    }
    async fn connect(&self) -> Result<()> {
        self.connection
            .connect(
                &self.name,
                Box::pin(McpClient::connect_http(
                    &self.name,
                    self.params.clone(),
                    self.options.clone(),
                )),
            )
            .await
    }
    async fn cleanup(&self) -> Result<()> {
        self.connection.cleanup(&self.name).await
    }
    async fn list_tools(&self) -> Result<Vec<rmcp::model::Tool>> {
        self.client()?.list_tools().await
    }
    async fn list_tools_with_context(
        &self,
        run_context: Option<&ra_core::context::RunContext>,
        agent: Option<&ra_core::context::RunAgent>,
    ) -> Result<Vec<rmcp::model::Tool>> {
        self.client()?
            .list_tools_with_context(run_context, agent)
            .await
    }
    fn cached_tools(&self) -> Option<Vec<rmcp::model::Tool>> {
        self.connection.tools.snapshot()
    }
    fn invalidate_tools_cache(&self) {
        self.connection.tools.invalidate();
    }
    async fn call_tool(
        &self,
        name: &str,
        arguments: Option<serde_json::Value>,
        meta: Option<rmcp::model::JsonObject>,
    ) -> Result<rmcp::model::CallToolResult> {
        self.client()?.call_tool(name, arguments, meta).await
    }
    async fn list_prompts(&self) -> Result<rmcp::model::ListPromptsResult> {
        self.client()?.list_prompts().await
    }
    async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<rmcp::model::JsonObject>,
    ) -> Result<rmcp::model::GetPromptResult> {
        self.client()?.get_prompt(name, arguments).await
    }
    async fn list_resources(
        &self,
        cursor: Option<String>,
    ) -> Result<rmcp::model::ListResourcesResult> {
        self.client()?.list_resources(cursor).await
    }
    async fn list_resource_templates(
        &self,
        cursor: Option<String>,
    ) -> Result<rmcp::model::ListResourceTemplatesResult> {
        self.client()?.list_resource_templates(cursor).await
    }
    async fn read_resource(&self, uri: &str) -> Result<rmcp::model::ReadResourceResult> {
        self.client()?.read_resource(uri).await
    }
}

/// Access to the request transport for tests that need overlapping requests on one connection.
#[cfg(feature = "test-api")]
#[doc(hidden)]
pub fn transport_for_test(
    params: &McpHttpParams,
) -> Result<
    impl rmcp::transport::streamable_http_client::StreamableHttpClient<Error = std::io::Error> + use<>,
> {
    transport::HttpClient::new(params)
}

/// Parses `WWW-Authenticate` values as a response's headers, returning whether an
/// insufficient-scope challenge was found and its required scope.
#[cfg(feature = "test-api")]
#[doc(hidden)]
#[must_use]
pub fn insufficient_scope_for_test(values: &[&str]) -> Option<Option<String>> {
    let mut headers = reqwest::header::HeaderMap::new();
    for value in values {
        headers.append(
            reqwest::header::WWW_AUTHENTICATE,
            reqwest::header::HeaderValue::from_str(value).ok()?,
        );
    }
    challenge::insufficient_scope_challenge(&headers).map(|challenge| challenge.required_scope)
}
