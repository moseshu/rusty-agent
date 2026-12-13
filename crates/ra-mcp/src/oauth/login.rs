// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Interactive OAuth login for one Streamable HTTP MCP server.
//!
//! A login binds a loopback callback listener, prepares an authorization request with PKCE for
//! either the configured pre-registered client or a dynamically registered one, waits for the
//! callback, exchanges the code and saves the credentials under the server's credential lock.
//!
//! Differences from the source:
//! - The enterprise `IdP` purpose and its callback settings belong to enterprise-managed
//!   authorization, which is not ported because the source scopes it to a `ChatGPT` account.
//! - Credentials are saved under the explicitly passed product home (see the module docs of
//!   `mcp::oauth`).
//! - The source writes callback and completion failures to stderr, including the error chain.
//!   This library reports them through `tracing` with the server name only, because provider
//!   errors can carry credential-bearing URLs. The browser prompts of the interactive entry are
//!   kept.
//! - The source's storage originator scope is `OTel` instrumentation and is omitted with it.
//! - Same-origin discovery and token requests can run through the server's headers helper; the
//!   source decorates its HTTP client with the helper instead.
//! - An explicit CIMD request fails even with a pre-registered client, which the source would use
//!   instead, because this client hosts no CIMD document (see `client_registration.rs`).
#![allow(
    clippy::implicit_hasher,
    reason = "Preserve the source's public login signatures."
)]

#[path = "login_callback_input.rs"]
mod callback_input;

use std::collections::HashMap;
#[cfg(feature = "test-api")]
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::client::http::McpHttpOAuthExchange;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use ra_config::AuthKeyringBackendKind;
use ra_config::McpServerOAuthConfig;
use ra_config::OAuthCredentialsStoreMode;
use ra_executor::HttpClient;
use rmcp::transport::AuthorizationManager;
use rmcp::transport::AuthorizationSession;
use rmcp::transport::auth::AuthorizationMetadata;
use rmcp::transport::auth::OAuthClientConfig;
use rmcp::transport::auth::OAuthHttpClient;
use rmcp::transport::auth::OAuthState;
use tiny_http::Response;
use tiny_http::Server;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tracing::warn;
use url::Url;
use urlencoding::decode;

use super::StoredOAuthTokens;
use super::WrappedOAuthTokenResponse;
use super::callback::McpOAuthCallbackMode;
use super::callback::append_callback_id_to_redirect_uri;
use super::callback::callback_id_from_server_url;
use super::callback::callback_mode;
use super::callback::validate_callback_redirect;
use super::client_credentials::OAuthClientCredentials;
use super::client_registration::CIMD_UNSUPPORTED;
use super::client_registration::McpOAuthClientRegistration;
use super::client_registration::PreparedOAuthLogin;
use super::client_registration::start_authorization as start_client_registration;
use super::compute_expires_at_millis;
use super::discovery::resolve_metadata;
use super::http_client::OAuthHttpClientAdapter;
use super::http_client::StreamableHttpRedirectMode;
use super::http_client::build_default_headers;
use super::issuer_binding::validate_authorization_server_endpoints;
use super::save_oauth_tokens;

pub use self::callback_input::perform_oauth_login_with_callback_input;

const DEFAULT_OAUTH_TIMEOUT_SECS: i64 = 300;

/// Where a login's credentials are stored.
#[derive(Debug, Clone)]
pub(super) struct OAuthLoginStore {
    pub(super) home: PathBuf,
    pub(super) store_mode: OAuthCredentialsStoreMode,
    pub(super) keyring_backend_kind: AuthKeyringBackendKind,
}

/// The HTTP route and resource headers used for discovery, registration and token requests.
pub(super) struct OAuthHttpContext {
    pub(super) http_headers: Option<HashMap<String, String>>,
    pub(super) env_http_headers: Option<HashMap<String, String>>,
    pub(super) http_client: Arc<dyn HttpClient>,
    pub(super) redirect_mode: StreamableHttpRedirectMode,
    /// Sends same-origin requests through the server's headers helper.
    pub(super) helper_exchange: Option<McpHttpOAuthExchange>,
}

/// The callback listener settings of one login.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct OAuthCallbackSettings<'a> {
    pub(super) callback_port: Option<u16>,
    pub(super) callback_url: Option<&'a str>,
    pub(super) global_callback_url: Option<&'a str>,
}

/// What the authorization request asks for.
#[derive(Debug, Clone, Copy)]
pub(super) struct OAuthLoginRequest<'a> {
    pub(super) scopes: &'a [String],
    pub(super) oauth_config: Option<&'a McpServerOAuthConfig>,
    pub(super) client_registration: McpOAuthClientRegistration,
    pub(super) oauth_resource: Option<&'a str>,
}

/// Starts interactive login through a host-selected HTTP route and callback.
pub struct McpOAuthLogin<'a> {
    store: OAuthLoginStore,
    http: OAuthHttpContext,
    request: OAuthLoginRequest<'a>,
    callbacks: OAuthCallbackSettings<'a>,
}

impl<'a> McpOAuthLogin<'a> {
    /// Sets the credential store, HTTP route, and requested scopes.
    #[must_use]
    pub fn new(
        home: PathBuf,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        http_client: Arc<dyn HttpClient>,
        scopes: &'a [String],
    ) -> Self {
        Self {
            store: OAuthLoginStore {
                home,
                store_mode,
                keyring_backend_kind,
            },
            http: OAuthHttpContext {
                http_headers: None,
                env_http_headers: None,
                http_client,
                redirect_mode: StreamableHttpRedirectMode::Legacy,
                helper_exchange: None,
            },
            request: OAuthLoginRequest {
                scopes,
                oauth_config: None,
                client_registration: McpOAuthClientRegistration::Auto,
                oauth_resource: None,
            },
            callbacks: OAuthCallbackSettings::default(),
        }
    }

    /// Adds the resource's configured headers and environment-backed header names.
    #[must_use]
    pub fn with_headers(
        mut self,
        http_headers: Option<HashMap<String, String>>,
        env_http_headers: Option<HashMap<String, String>>,
    ) -> Self {
        self.http.http_headers = http_headers;
        self.http.env_http_headers = env_http_headers;
        self
    }

    /// Selects the redirect policy and the optional same-origin headers helper.
    #[must_use]
    pub fn with_http_policy(
        mut self,
        redirect_mode: StreamableHttpRedirectMode,
        helper_exchange: Option<McpHttpOAuthExchange>,
    ) -> Self {
        self.http.redirect_mode = redirect_mode;
        self.http.helper_exchange = helper_exchange;
        self
    }

    /// Configures client registration and the requested resource identifier.
    #[must_use]
    pub const fn with_client(
        mut self,
        oauth_config: Option<&'a McpServerOAuthConfig>,
        client_registration: McpOAuthClientRegistration,
        oauth_resource: Option<&'a str>,
    ) -> Self {
        self.request.oauth_config = oauth_config;
        self.request.client_registration = client_registration;
        self.request.oauth_resource = oauth_resource;
        self
    }

    /// Sets callback port and URL overrides for the listener.
    #[must_use]
    pub const fn with_callback(
        mut self,
        callback_port: Option<u16>,
        callback_url: Option<&'a str>,
        global_callback_url: Option<&'a str>,
    ) -> Self {
        self.callbacks = OAuthCallbackSettings {
            callback_port,
            callback_url,
            global_callback_url,
        };
        self
    }

    /// Returns the URL for the host to present and a handle for login completion.
    pub async fn start(
        self,
        server_name: &str,
        server_url: &str,
        timeout_secs: Option<i64>,
    ) -> Result<OauthLoginHandle> {
        start_oauth_login(
            &self.store,
            server_name,
            server_url,
            self.http,
            self.request,
            self.callbacks,
            timeout_secs,
        )
        .await
    }

    /// Opens the browser and waits until the login credentials are saved.
    pub async fn launch(self, server_name: &str, server_url: &str) -> Result<()> {
        perform_oauth_login_with_browser_output(
            &self.store,
            server_name,
            server_url,
            self.http,
            self.request,
            self.callbacks,
            /*emit_browser_url*/ false,
        )
        .await
    }
}

struct CallbackServerGuard {
    server: Arc<Server>,
}

impl Drop for CallbackServerGuard {
    fn drop(&mut self) {
        self.server.unblock();
    }
}

/// An error the authorization server returned to the OAuth callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthProviderError {
    error: Option<String>,
    error_description: Option<String>,
}

impl OAuthProviderError {
    /// Wraps the callback's `error` and `error_description` parameters.
    #[must_use]
    pub fn new(error: Option<String>, error_description: Option<String>) -> Self {
        Self {
            error,
            error_description,
        }
    }
}

impl std::fmt::Display for OAuthProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.error.as_deref(), self.error_description.as_deref()) {
            (Some(error), Some(error_description)) => {
                write!(f, "OAuth provider returned `{error}`: {error_description}")
            }
            (Some(error), None) => write!(f, "OAuth provider returned `{error}`"),
            (None, Some(error_description)) => write!(f, "OAuth error: {error_description}"),
            (None, None) => write!(f, "OAuth provider returned an error"),
        }
    }
}

impl std::error::Error for OAuthProviderError {}

/// Logs in interactively: prints the authorization URL, opens the browser and waits for the
/// callback, then saves the credentials.
///
/// # Errors
///
/// Fails when discovery, registration, the callback or the token exchange fails, or when the
/// credentials cannot be saved.
#[expect(
    clippy::too_many_arguments,
    reason = "Keeps the source's login entry parameters, adding the product home."
)]
pub async fn perform_oauth_login(
    home: &Path,
    server_name: &str,
    server_url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
    scopes: &[String],
    oauth_config: Option<&McpServerOAuthConfig>,
    client_registration: McpOAuthClientRegistration,
    oauth_resource: Option<&str>,
    callback_port: Option<u16>,
    callback_url: Option<&str>,
    global_callback_url: Option<&str>,
    http_client: Arc<dyn HttpClient>,
) -> Result<()> {
    perform_oauth_login_with_browser_output(
        &OAuthLoginStore {
            home: home.to_path_buf(),
            store_mode,
            keyring_backend_kind,
        },
        server_name,
        server_url,
        OAuthHttpContext {
            http_headers,
            env_http_headers,
            http_client,
            redirect_mode: StreamableHttpRedirectMode::Legacy,
            helper_exchange: None,
        },
        OAuthLoginRequest {
            scopes,
            oauth_config,
            client_registration,
            oauth_resource,
        },
        OAuthCallbackSettings {
            callback_port,
            callback_url,
            global_callback_url,
        },
        /*emit_browser_url*/ true,
    )
    .await
}

/// Logs in like [`perform_oauth_login`] without printing the authorization URL unless the browser
/// cannot be opened.
///
/// # Errors
///
/// As [`perform_oauth_login`].
#[expect(
    clippy::too_many_arguments,
    reason = "Keeps the source's login entry parameters, adding the product home."
)]
pub async fn perform_oauth_login_silent(
    home: &Path,
    server_name: &str,
    server_url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
    scopes: &[String],
    oauth_config: Option<&McpServerOAuthConfig>,
    client_registration: McpOAuthClientRegistration,
    oauth_resource: Option<&str>,
    callback_port: Option<u16>,
    callback_url: Option<&str>,
    global_callback_url: Option<&str>,
    http_client: Arc<dyn HttpClient>,
    redirect_mode: StreamableHttpRedirectMode,
) -> Result<()> {
    perform_oauth_login_with_browser_output(
        &OAuthLoginStore {
            home: home.to_path_buf(),
            store_mode,
            keyring_backend_kind,
        },
        server_name,
        server_url,
        OAuthHttpContext {
            http_headers,
            env_http_headers,
            http_client,
            redirect_mode,
            helper_exchange: None,
        },
        OAuthLoginRequest {
            scopes,
            oauth_config,
            client_registration,
            oauth_resource,
        },
        OAuthCallbackSettings {
            callback_port,
            callback_url,
            global_callback_url,
        },
        /*emit_browser_url*/ false,
    )
    .await
}

async fn perform_oauth_login_with_browser_output(
    store: &OAuthLoginStore,
    server_name: &str,
    server_url: &str,
    http_context: OAuthHttpContext,
    request: OAuthLoginRequest<'_>,
    callbacks: OAuthCallbackSettings<'_>,
    emit_browser_url: bool,
) -> Result<()> {
    OauthLoginFlow::new(
        store,
        server_name,
        server_url,
        http_context,
        request,
        callbacks,
        /*launch_browser*/ true,
        /*timeout_secs*/ None,
    )
    .await?
    .finish(emit_browser_url)
    .await
}

/// Prepares a login and returns its authorization URL; the returned handle completes once the
/// callback has been handled and the credentials saved.
///
/// # Errors
///
/// Fails when the callback listener cannot be bound or discovery, registration or preparing the
/// authorization request fails.
#[expect(
    clippy::too_many_arguments,
    reason = "Keeps the source's login entry parameters, adding the product home."
)]
pub async fn perform_oauth_login_return_url(
    home: &Path,
    server_name: &str,
    server_url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
    scopes: &[String],
    oauth_config: Option<&McpServerOAuthConfig>,
    client_registration: McpOAuthClientRegistration,
    oauth_resource: Option<&str>,
    timeout_secs: Option<i64>,
    callback_port: Option<u16>,
    callback_url: Option<&str>,
    global_callback_url: Option<&str>,
    http_client: Arc<dyn HttpClient>,
    redirect_mode: StreamableHttpRedirectMode,
) -> Result<OauthLoginHandle> {
    start_oauth_login(
        &OAuthLoginStore {
            home: home.to_path_buf(),
            store_mode,
            keyring_backend_kind,
        },
        server_name,
        server_url,
        OAuthHttpContext {
            http_headers,
            env_http_headers,
            http_client,
            redirect_mode,
            helper_exchange: None,
        },
        OAuthLoginRequest {
            scopes,
            oauth_config,
            client_registration,
            oauth_resource,
        },
        OAuthCallbackSettings {
            callback_port,
            callback_url,
            global_callback_url,
        },
        timeout_secs,
    )
    .await
}

/// The product's return-URL login, which may route requests through a headers helper.
async fn start_oauth_login(
    store: &OAuthLoginStore,
    server_name: &str,
    server_url: &str,
    http_context: OAuthHttpContext,
    request: OAuthLoginRequest<'_>,
    callbacks: OAuthCallbackSettings<'_>,
    timeout_secs: Option<i64>,
) -> Result<OauthLoginHandle> {
    let flow = OauthLoginFlow::new(
        store,
        server_name,
        server_url,
        http_context,
        request,
        callbacks,
        /*launch_browser*/ false,
        timeout_secs,
    )
    .await?;

    let authorization_url = flow.authorization_url();
    let completion = flow.spawn();

    Ok(OauthLoginHandle::new(authorization_url, completion))
}

fn spawn_callback_server(
    server: Arc<Server>,
    tx: oneshot::Sender<CallbackResult>,
    expected_callback_path: String,
    closed: tokio_util::sync::CancellationToken,
) {
    tokio::task::spawn_blocking(move || {
        // Drop the listener before publishing closure, including if this task unwinds.
        let _closed = closed.drop_guard();
        let listener = server;
        while let Ok(request) = listener.recv() {
            let path = request.url().to_string();
            match parse_oauth_callback(&path, &expected_callback_path) {
                CallbackOutcome::Success(callback) => {
                    let response = Response::from_string(
                        "Authentication complete. You may close this window.",
                    );
                    if request.respond(response).is_err() {
                        warn!("failed to respond to an MCP OAuth callback");
                    }
                    if send_oauth_callback(tx, CallbackResult::Success(callback)).is_err() {
                        warn!("MCP OAuth callback receiver closed");
                    }
                    break;
                }
                CallbackOutcome::Error(error) => {
                    let response = Response::from_string(error.to_string()).with_status_code(400);
                    if request.respond(response).is_err() {
                        warn!("failed to respond to an MCP OAuth callback");
                    }
                    if send_oauth_callback(tx, CallbackResult::Error(error)).is_err() {
                        warn!("MCP OAuth callback receiver closed");
                    }
                    break;
                }
                CallbackOutcome::Invalid => {
                    let response =
                        Response::from_string("Invalid OAuth callback").with_status_code(400);
                    if request.respond(response).is_err() {
                        warn!("failed to respond to an MCP OAuth callback");
                    }
                }
            }
        }
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OauthCallbackResult {
    code: String,
    state: String,
    issuer: Option<String>,
}

#[derive(Debug)]
enum CallbackResult {
    Success(OauthCallbackResult),
    Error(OAuthProviderError),
}

fn send_oauth_callback(
    tx: oneshot::Sender<CallbackResult>,
    result: CallbackResult,
) -> std::result::Result<(), CallbackResult> {
    tx.send(result)
}

#[derive(Debug, PartialEq, Eq)]
enum CallbackOutcome {
    Success(OauthCallbackResult),
    Error(OAuthProviderError),
    Invalid,
}

fn parse_oauth_callback(path: &str, expected_callback_path: &str) -> CallbackOutcome {
    let Some((route, query)) = path.split_once('?') else {
        return CallbackOutcome::Invalid;
    };
    if route != expected_callback_path {
        return CallbackOutcome::Invalid;
    }

    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut error_description = None;
    let mut issuer = None;

    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let Ok(decoded) = decode(value) else {
            continue;
        };
        let decoded = decoded.into_owned();
        match key {
            "code" => code = Some(decoded),
            "state" => state = Some(decoded),
            "error" => error = Some(decoded),
            "error_description" => error_description = Some(decoded),
            "iss" => issuer = Some(decoded),
            _ => {}
        }
    }

    if let (Some(code), Some(state)) = (code, state) {
        return CallbackOutcome::Success(OauthCallbackResult {
            code,
            state,
            issuer,
        });
    }

    if error.is_some() || error_description.is_some() {
        return CallbackOutcome::Error(OAuthProviderError::new(error, error_description));
    }

    CallbackOutcome::Invalid
}

/// A prepared login's authorization URL and its pending completion.
pub struct OauthLoginHandle {
    authorization_url: String,
    completion: oneshot::Receiver<Result<()>>,
}

impl OauthLoginHandle {
    fn new(authorization_url: String, completion: oneshot::Receiver<Result<()>>) -> Self {
        Self {
            authorization_url,
            completion,
        }
    }

    /// The URL the user opens to authorize this login.
    #[must_use]
    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }

    /// Splits the handle into its authorization URL and completion receiver.
    #[must_use]
    pub fn into_parts(self) -> (String, oneshot::Receiver<Result<()>>) {
        (self.authorization_url, self.completion)
    }

    /// Waits until the login completes.
    ///
    /// # Errors
    ///
    /// The login's failure, or cancellation of its task.
    pub async fn wait(self) -> Result<()> {
        self.completion
            .await
            .map_err(|err| anyhow!("OAuth login task was cancelled: {err}"))?
    }
}

struct OauthLoginFlow {
    auth_url: String,
    redirect_uri: String,
    oauth_state: OAuthState,
    authorization_server_issuer: Option<String>,
    rx: oneshot::Receiver<CallbackResult>,
    guard: CallbackServerGuard,
    #[cfg(feature = "test-api")]
    callback_closed: tokio_util::sync::CancellationToken,
    server_name: String,
    server_url: String,
    store: OAuthLoginStore,
    launch_browser: bool,
    timeout: Duration,
}

fn resolve_callback_port(callback_port: Option<u16>) -> Result<Option<u16>> {
    if let Some(config_port) = callback_port {
        if config_port == 0 {
            bail!(
                "invalid MCP OAuth callback port `{config_port}`: port must be between 1 and 65535"
            );
        }
        return Ok(Some(config_port));
    }

    Ok(None)
}

// Only a Unix-socket listener can fail; Windows has no such variant, so every arm there succeeds.
#[cfg_attr(not(unix), allow(clippy::unnecessary_wraps))]
fn local_redirect_uri(server: &Server) -> Result<String> {
    match server.server_addr() {
        tiny_http::ListenAddr::IP(SocketAddr::V4(addr)) => {
            let ip = addr.ip();
            let port = addr.port();
            Ok(format!("http://{ip}:{port}/callback"))
        }
        tiny_http::ListenAddr::IP(SocketAddr::V6(addr)) => {
            let ip = addr.ip();
            let port = addr.port();
            Ok(format!("http://[{ip}]:{port}/callback"))
        }
        #[cfg(unix)]
        tiny_http::ListenAddr::Unix(_) => Err(anyhow!("unable to determine callback address")),
    }
}

fn resolve_redirect_uri(server: &Server, callback_url: Option<&str>) -> Result<String> {
    let Some(callback_url) = callback_url else {
        return local_redirect_uri(server);
    };
    let mut parsed = Url::parse(callback_url)
        .with_context(|| format!("invalid MCP OAuth callback URL `{callback_url}`"))?;

    // Registered loopback callbacks omit the temporary listener port because the OS can assign a
    // different port on every login. Add the active port only to this authorization request;
    // RFC 8252 requires authorization servers to accept any request-time port for loopback IP
    // redirects: https://www.rfc-editor.org/rfc/rfc8252#section-7.3
    if parsed.scheme() == "http"
        && parsed.host_str() == Some("127.0.0.1")
        && parsed.port().is_none()
    {
        let listener_port = server
            .server_addr()
            .to_ip()
            .ok_or_else(|| anyhow!("unable to determine OAuth callback listener port"))?
            .port();
        parsed
            .set_port(Some(listener_port))
            .map_err(|()| anyhow!("unable to set OAuth callback listener port"))?;
        return Ok(parsed.to_string());
    }

    Ok(callback_url.to_string())
}

fn callback_path_from_redirect_uri(redirect_uri: &str) -> Result<String> {
    let parsed = Url::parse(redirect_uri)
        .with_context(|| format!("invalid redirect URI `{redirect_uri}`"))?;
    Ok(parsed.path().to_string())
}

fn callback_bind_host(callback_url: Option<&str>) -> &'static str {
    let Some(callback_url) = callback_url else {
        return "127.0.0.1";
    };

    let Ok(parsed) = Url::parse(callback_url) else {
        return "127.0.0.1";
    };

    match parsed.host_str() {
        Some("localhost" | "127.0.0.1" | "::1") | None => "127.0.0.1",
        Some(_) => "0.0.0.0",
    }
}

impl OauthLoginFlow {
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "Ports the source's login constructor in one piece, grouping its inputs by concern."
    )]
    pub(crate) async fn new(
        store: &OAuthLoginStore,
        server_name: &str,
        server_url: &str,
        http_context: OAuthHttpContext,
        request: OAuthLoginRequest<'_>,
        callbacks: OAuthCallbackSettings<'_>,
        launch_browser: bool,
        timeout_secs: Option<i64>,
    ) -> Result<Self> {
        let OAuthLoginRequest {
            scopes,
            oauth_config,
            client_registration,
            oauth_resource,
        } = request;
        let credentials = OAuthClientCredentials::resolve(oauth_config)?;
        let oauth_client_id = credentials.client_id.as_deref();
        let callback_port = resolve_callback_port(callbacks.callback_port)?;
        let callback_id = callback_id_from_server_url(server_url)?;
        let configured_callback = if oauth_client_id.is_some() {
            callbacks
                .callback_url
                .map(|callback_url| {
                    Url::parse(callback_url)
                        .with_context(|| format!("invalid MCP OAuth callback URL `{callback_url}`"))
                })
                .transpose()?
        } else {
            None
        };

        let OAuthHttpContext {
            http_headers,
            env_http_headers,
            http_client,
            redirect_mode,
            helper_exchange,
        } = http_context;
        let has_configured_headers = http_headers
            .as_ref()
            .is_some_and(|headers| !headers.is_empty())
            || env_http_headers
                .as_ref()
                .is_some_and(|headers| !headers.is_empty());
        let default_headers = build_default_headers(http_headers, env_http_headers)?;
        let oauth_http_client: Arc<dyn OAuthHttpClient> = Arc::new(
            OAuthHttpClientAdapter::new_with_redirect_mode(
                http_client,
                default_headers,
                server_url,
                has_configured_headers,
                redirect_mode,
            )?
            .with_helper_exchange(helper_exchange),
        );
        let registered_authorization = if oauth_client_id.is_some() {
            Some(resolve_authorization_manager(server_url, Arc::clone(&oauth_http_client)).await?)
        } else {
            None
        };
        // The source lets a pre-registered client take precedence over the requested strategy.
        // This client hosts no CIMD document, so an explicit CIMD request fails either way.
        if registered_authorization.is_some()
            && client_registration == McpOAuthClientRegistration::Cimd
        {
            bail!(CIMD_UNSUPPORTED);
        }
        let registered_callback_mode = registered_authorization
            .as_ref()
            .map(|(_, metadata)| callback_mode(metadata))
            .transpose()?;
        let use_legacy_fallback = registered_callback_mode
            == Some(McpOAuthCallbackMode::CallbackSpecific)
            && configured_callback.as_ref().is_some_and(|callback_url| {
                callback_url
                    .path_segments()
                    .and_then(|mut segments| segments.next_back())
                    != Some(callback_id.as_str())
            });
        let callback_url = if use_legacy_fallback {
            // Any preregistered client's callback can lack its required ID when the authorization
            // server does not support issuer binding. This especially affects plugins, whose
            // callbacks are configured before metadata discovery. Preserve compatibility and
            // avoid making every login fail by using the global/default callback instead; its
            // required server-specific callback ID is appended below.
            callbacks.global_callback_url
        } else {
            callbacks.callback_url
        };

        let bind_ip = callback_bind_host(callback_url).parse()?;
        // Port zero asks the OS for a free ephemeral port; the resolved redirect receives that
        // port after the listener has been bound.
        let bind_addr = SocketAddr::new(bind_ip, callback_port.unwrap_or(0));
        let server = Arc::new(Server::http(bind_addr).map_err(|err| anyhow!(err))?);
        let guard = CallbackServerGuard {
            server: Arc::clone(&server),
        };
        let redirect_uri = resolve_redirect_uri(&server, callback_url)?;

        let scope_refs: Vec<&str> = scopes.iter().map(String::as_str).collect();
        let PreparedOAuthLogin {
            oauth_state,
            authorization_server_issuer,
            redirect_uri,
        } = if let Some((oauth_client_id, (auth_manager, metadata))) =
            oauth_client_id.zip(registered_authorization)
        {
            let redirect_uri = if callback_url.is_some() && !use_legacy_fallback {
                redirect_uri
            } else {
                append_callback_id_to_redirect_uri(&redirect_uri, &callback_id)?
            };
            start_authorization(
                auth_manager,
                metadata,
                &scope_refs,
                &redirect_uri,
                &callback_id,
                oauth_client_id,
                credentials.client_secret.as_ref(),
            )
            .await?
        } else {
            start_client_registration(
                server_url,
                oauth_http_client,
                &scope_refs,
                &redirect_uri,
                &callback_id,
                client_registration,
            )
            .await?
        };
        let callback_path = callback_path_from_redirect_uri(&redirect_uri)?;
        let auth_url = append_query_param(
            &oauth_state.get_authorization_url().await?,
            "resource",
            oauth_resource,
        );
        let timeout_secs = timeout_secs.unwrap_or(DEFAULT_OAUTH_TIMEOUT_SECS).max(1);
        let timeout = Duration::from_secs(timeout_secs.unsigned_abs());
        // No fallible work or suspension after spawning: every callback worker must be owned by
        // a returned flow, including during constructor cancellation.
        let (tx, rx) = oneshot::channel();
        let callback_closed = tokio_util::sync::CancellationToken::new();
        spawn_callback_server(server, tx, callback_path, callback_closed.clone());

        Ok(Self {
            auth_url,
            redirect_uri,
            oauth_state,
            authorization_server_issuer,
            rx,
            guard,
            #[cfg(feature = "test-api")]
            callback_closed,
            server_name: server_name.to_string(),
            server_url: server_url.to_string(),
            store: store.clone(),
            launch_browser,
            timeout,
        })
    }

    fn authorization_url(&self) -> String {
        self.auth_url.clone()
    }

    /// Resolves once the callback listener has stopped.
    #[cfg(feature = "test-api")]
    fn callback_closed(&self) -> impl Future<Output = ()> + Send + 'static {
        self.callback_closed.clone().cancelled_owned()
    }

    async fn finish(self, emit_browser_url: bool) -> Result<()> {
        let store = self.store.clone();
        let stored = self.complete(emit_browser_url).await?;
        save_oauth_tokens(
            &store.home,
            &stored.server_name,
            &stored,
            store.store_mode,
            store.keyring_backend_kind,
        )
        .await
    }

    pub(crate) async fn complete(mut self, emit_browser_url: bool) -> Result<StoredOAuthTokens> {
        if self.launch_browser {
            let server_name = &self.server_name;
            let auth_url = &self.auth_url;
            if emit_browser_url {
                println!(
                    "Authorize `{server_name}` by opening this URL in your browser:\n{auth_url}\n"
                );
            }

            if webbrowser::open(auth_url).is_err() {
                if !emit_browser_url {
                    eprintln!(
                        "Authorize `{server_name}` by opening this URL in your browser:\n{auth_url}\n"
                    );
                }
                eprintln!("(Browser launch failed; please copy the URL above manually.)");
            }
        }

        let callback = timeout(self.timeout, &mut self.rx)
            .await
            .context("timed out waiting for OAuth callback")?
            .context("OAuth callback was cancelled")?;
        self.complete_callback(callback).await
    }

    async fn complete_callback(mut self, callback: CallbackResult) -> Result<StoredOAuthTokens> {
        let result = async {
            let OauthCallbackResult {
                code,
                state: csrf_state,
                issuer,
            } = match callback {
                CallbackResult::Success(callback) => callback,
                CallbackResult::Error(error) => return Err(anyhow!(error)),
            };

            self.oauth_state
                .handle_callback_with_issuer(&code, &csrf_state, issuer.as_deref())
                .await
                .context("failed to handle OAuth callback")?;

            let (client_id, credentials_opt) = self
                .oauth_state
                .get_credentials()
                .await
                .context("failed to retrieve OAuth credentials")?;
            let credentials = credentials_opt
                .ok_or_else(|| anyhow!("OAuth provider did not return credentials"))?;
            let expires_at = compute_expires_at_millis(&credentials);
            Ok(StoredOAuthTokens {
                server_name: self.server_name.clone(),
                url: self.server_url.clone(),
                issuer: self.authorization_server_issuer.clone(),
                client_id,
                token_response: WrappedOAuthTokenResponse(credentials),
                expires_at,
            })
        }
        .await;

        drop(self.guard);
        result
    }

    fn spawn(self) -> oneshot::Receiver<Result<()>> {
        let server_name = self.server_name.clone();
        let (tx, rx) = oneshot::channel();

        tokio::spawn(async move {
            let result = self.finish(/*emit_browser_url*/ false).await;
            if result.is_err() {
                // Provider and callback errors can contain credential-bearing URLs.
                warn!(server = %server_name, "failed to complete MCP OAuth login");
            }

            let _ = tx.send(result);
        });

        rx
    }
}

async fn resolve_authorization_manager(
    server_url: &str,
    http_client: Arc<dyn OAuthHttpClient>,
) -> Result<(AuthorizationManager, AuthorizationMetadata)> {
    let mut auth_manager =
        AuthorizationManager::new_with_oauth_http_client(server_url, http_client).await?;
    auth_manager.set_allow_missing_issuer(true);
    let metadata = resolve_metadata(&auth_manager).await?.metadata;
    validate_authorization_server_endpoints(&metadata)?;
    Ok((auth_manager, metadata))
}

async fn start_authorization(
    mut auth_manager: AuthorizationManager,
    metadata: AuthorizationMetadata,
    scopes: &[&str],
    redirect_uri: &str,
    callback_id: &str,
    oauth_client_id: &str,
    client_secret: Option<&oauth2::ClientSecret>,
) -> Result<PreparedOAuthLogin> {
    let authorization_server_issuer = metadata.issuer.clone();
    validate_callback_redirect(redirect_uri, callback_id, callback_mode(&metadata)?)?;
    auth_manager.set_metadata(metadata);
    let mut client_config = OAuthClientConfig::new(oauth_client_id, redirect_uri)
        .with_scopes(scopes.iter().map(|scope| (*scope).to_string()).collect());
    if let Some(secret) = client_secret {
        client_config = client_config.with_client_secret(secret.secret());
    }
    auth_manager.configure_client(client_config)?;
    let auth_url = auth_manager.get_authorization_url(scopes).await?;

    Ok(PreparedOAuthLogin {
        oauth_state: OAuthState::Session(AuthorizationSession::for_scope_upgrade(
            auth_manager,
            auth_url,
            redirect_uri,
        )),
        authorization_server_issuer,
        redirect_uri: redirect_uri.to_string(),
    })
}

fn append_query_param(url: &str, key: &str, value: Option<&str>) -> String {
    let Some(value) = value else {
        return url.to_string();
    };
    let value = value.trim();
    if value.is_empty() {
        return url.to_string();
    }
    if let Ok(mut parsed) = Url::parse(url) {
        parsed.query_pairs_mut().append_pair(key, value);
        return parsed.to_string();
    }
    let encoded = urlencoding::encode(value);
    let separator = if url.contains('?') { "&" } else { "?" };
    format!("{url}{separator}{key}={encoded}")
}

#[cfg(feature = "test-api")]
pub(super) mod test_api {
    #![allow(
        missing_docs,
        clippy::missing_errors_doc,
        clippy::must_use_candidate,
        clippy::too_many_arguments,
        reason = "Test-only access to the ported login internals."
    )]
    use std::path::Path;
    use std::sync::Arc;

    use anyhow::Result;
    use ra_config::AuthKeyringBackendKind;
    use ra_config::McpServerOAuthConfig;
    use ra_config::OAuthCredentialsStoreMode;
    use ra_executor::HttpClient;
    use rmcp::transport::auth::OAuthHttpClient;
    use rmcp::transport::auth::OAuthState;

    use super::McpOAuthClientRegistration;
    use super::StreamableHttpRedirectMode;

    pub use super::callback_input::test_api::*;

    /// A parsed loopback callback: `Ok((code, state, issuer))`, `Err(Some(provider error))`, or
    /// `Err(None)` when the request is not this login's callback.
    pub fn parse_oauth_callback(
        path: &str,
        expected_callback_path: &str,
    ) -> std::result::Result<(String, String, Option<String>), Option<String>> {
        match super::parse_oauth_callback(path, expected_callback_path) {
            super::CallbackOutcome::Success(callback) => {
                Ok((callback.code, callback.state, callback.issuer))
            }
            super::CallbackOutcome::Error(error) => Err(Some(error.to_string())),
            super::CallbackOutcome::Invalid => Err(None),
        }
    }
    pub fn callback_path_from_redirect_uri(redirect_uri: &str) -> Result<String> {
        super::callback_path_from_redirect_uri(redirect_uri)
    }
    pub fn resolve_redirect_uri(
        server: &tiny_http::Server,
        callback_url: Option<&str>,
    ) -> Result<String> {
        super::resolve_redirect_uri(server, callback_url)
    }
    pub fn append_query_param(url: &str, key: &str, value: Option<&str>) -> String {
        super::append_query_param(url, key, value)
    }

    /// The prepared state and issuer of a dynamic-registration login.
    pub async fn start_client_registration(
        server_url: &str,
        http_client: Arc<dyn OAuthHttpClient>,
        scopes: &[&str],
        redirect_uri: &str,
        callback_id: &str,
        client_registration: McpOAuthClientRegistration,
    ) -> Result<(OAuthState, Option<String>, String)> {
        let prepared = super::start_client_registration(
            server_url,
            http_client,
            scopes,
            redirect_uri,
            callback_id,
            client_registration,
        )
        .await?;
        Ok((
            prepared.oauth_state,
            prepared.authorization_server_issuer,
            prepared.redirect_uri,
        ))
    }

    /// Resolves validated metadata and prepares a pre-registered client's authorization state.
    pub async fn start_preregistered_authorization(
        server_url: &str,
        http_client: Arc<dyn OAuthHttpClient>,
        scopes: &[&str],
        redirect_uri: &str,
        callback_id: &str,
        oauth_client_id: &str,
    ) -> Result<OAuthState> {
        let (auth_manager, metadata) =
            super::resolve_authorization_manager(server_url, http_client).await?;
        Ok(super::start_authorization(
            auth_manager,
            metadata,
            scopes,
            redirect_uri,
            callback_id,
            oauth_client_id,
            None,
        )
        .await?
        .oauth_state)
    }

    /// Validates authorization endpoints against their issuer.
    pub fn validate_authorization_server_endpoints(
        metadata: &rmcp::transport::auth::AuthorizationMetadata,
    ) -> Result<()> {
        super::validate_authorization_server_endpoints(metadata)
    }

    /// A prepared login flow without a browser.
    pub struct LoginFlow(super::OauthLoginFlow);

    impl LoginFlow {
        pub async fn new(
            home: &Path,
            server_name: &str,
            server_url: &str,
            store_mode: OAuthCredentialsStoreMode,
            keyring_backend_kind: AuthKeyringBackendKind,
            http_client: Arc<dyn HttpClient>,
            scopes: &[String],
            oauth_config: Option<&McpServerOAuthConfig>,
            client_registration: McpOAuthClientRegistration,
            timeout_secs: Option<i64>,
        ) -> Result<Self> {
            super::OauthLoginFlow::new(
                &super::OAuthLoginStore {
                    home: home.to_path_buf(),
                    store_mode,
                    keyring_backend_kind,
                },
                server_name,
                server_url,
                super::OAuthHttpContext {
                    http_headers: None,
                    env_http_headers: None,
                    http_client,
                    redirect_mode: StreamableHttpRedirectMode::Legacy,
                    helper_exchange: None,
                },
                super::OAuthLoginRequest {
                    scopes,
                    oauth_config,
                    client_registration,
                    oauth_resource: None,
                },
                super::OAuthCallbackSettings::default(),
                /*launch_browser*/ false,
                timeout_secs,
            )
            .await
            .map(Self)
        }
        pub fn authorization_url(&self) -> String {
            self.0.authorization_url()
        }
        pub fn callback_closed(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
            self.0.callback_closed()
        }
        pub async fn finish(self) -> Result<()> {
            self.0.finish(/*emit_browser_url*/ false).await
        }
    }
}
