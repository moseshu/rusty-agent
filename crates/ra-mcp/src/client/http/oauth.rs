// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! OAuth authorization for one Streamable HTTP connection.
//!
//! The Python framework passes an `httpx.Auth` handler to the MCP SDK, whose OAuth provider sees
//! each response before the transport and refreshes on a challenge. The Rust SDK's equivalent is
//! RMCP's `AuthClient`, which attaches the manager's access token to each request and retries
//! once after refreshing a rejected token. This transport ports that challenge flow so it can
//! keep the refresh and write-back alive independently of the MCP request.
//!
//! Codex prepares and persists credentials around each RMCP client operation. The native client
//! owns operations here, so the host's hooks run around each HTTP request instead. Preparation
//! therefore shares the operation's deadline; the host keeps refresh persistence in an owned task
//! so that deadline cannot interrupt it.

use super::transport::HttpClient;
use futures::{future::BoxFuture, stream::BoxStream};
use oauth2::TokenResponse as _;
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::{
    model::ClientJsonRpcMessage,
    transport::{
        auth::{AuthError, AuthorizationManager},
        streamable_http_client::{
            SseError, StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
        },
    },
};
use sse_stream::Sse;
use std::{collections::HashMap, io, sync::Arc};
use tokio::sync::Mutex;
use tracing::instrument::WithSubscriber;

/// Host callbacks that prepare and persist credentials for an OAuth-authorized connection.
///
/// Implementations must keep credential material out of diagnostics.
pub trait McpHttpOAuthHooks: Send + Sync {
    /// Refreshes credentials that are close to expiry before a request is sent.
    ///
    /// An error fails the request. Return [`AuthError::AuthorizationRequired`] or
    /// [`AuthError::TokenExpired`] when a new authorization is needed, so the failure is
    /// reported as [`super::McpHttpAuthFailure::AuthenticationRequired`].
    fn prepare(&self) -> BoxFuture<'_, std::result::Result<(), AuthError>>;

    /// Lets a host refresh a rejected token through its own credential transaction.
    /// Once the provider exchange starts, the host must ensure the write survives cancellation.
    ///
    /// Return `None` to let RMCP refresh through the manager's credential store.
    fn refresh_rejected<'a>(
        &'a self,
        _rejected: &'a str,
    ) -> Option<BoxFuture<'a, std::result::Result<Option<String>, AuthError>>> {
        None
    }

    /// Persists credentials the authorization manager may have refreshed during a request.
    /// The transport waits for a successful write before sending a refreshed token.
    fn persist(&self) -> BoxFuture<'_, std::result::Result<(), AuthError>>;
}

/// The authorization a host prepared for one connection.
///
/// A connection either uses an RMCP authorization manager, which refreshes and retries after a
/// challenge, or sends a stored access token without refresh when the server publishes no
/// OAuth metadata. Debug output never includes the token.
pub struct McpHttpOAuthConnection {
    authorization: Authorization,
}

/// Builds a connection's hooks from the manager shared with its authorizing client.
type HooksFactory =
    Box<dyn FnOnce(Arc<Mutex<AuthorizationManager>>) -> Arc<dyn McpHttpOAuthHooks> + Send>;

pub(super) enum Authorization {
    Manager(Box<AuthorizationManager>, Option<HooksFactory>),
    AccessToken(String),
}

impl McpHttpOAuthConnection {
    /// Authorizes requests with the manager's access token and lets it refresh after a challenge.
    #[must_use]
    pub fn new(manager: AuthorizationManager) -> Self {
        Self {
            authorization: Authorization::Manager(Box::new(manager), None),
        }
    }

    /// Sends a stored access token without refresh or challenge handling.
    #[must_use]
    pub fn with_access_token(access_token: impl Into<String>) -> Self {
        Self {
            authorization: Authorization::AccessToken(access_token.into()),
        }
    }

    /// Runs host callbacks around each request authorized by a manager. The factory receives
    /// the same manager the authorizing client uses, so the host can coordinate refresh and
    /// persistence with the client's own credential access.
    /// An access-token connection ignores the hooks.
    #[must_use]
    pub fn with_hooks<F>(mut self, hooks: F) -> Self
    where
        F: FnOnce(Arc<Mutex<AuthorizationManager>>) -> Arc<dyn McpHttpOAuthHooks> + Send + 'static,
    {
        if let Authorization::Manager(_, factory) = &mut self.authorization {
            *factory = Some(Box::new(hooks));
        }
        self
    }

    pub(super) fn into_authorization(self) -> Authorization {
        self.authorization
    }
}

impl std::fmt::Debug for McpHttpOAuthConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (authorization, hooks) = match &self.authorization {
            Authorization::Manager(_, hooks) => ("manager", hooks.is_some()),
            Authorization::AccessToken(_) => ("access_token", false),
        };
        f.debug_struct("McpHttpOAuthConnection")
            .field("authorization", &authorization)
            .field("hooks", &hooks)
            .finish()
    }
}

/// Credentials the cleanup DELETE of a failed initialization sends.
#[derive(Clone)]
pub(super) enum CleanupAuthorization {
    Manager(OAuthHttpClient),
    AccessToken(String),
}

/// Sends a same-origin OAuth request through the connection's configured headers helper.
pub type McpHttpOAuthExchange = Arc<
    dyn Fn(reqwest::Request) -> BoxFuture<'static, io::Result<reqwest::Response>> + Send + Sync,
>;

/// The per-connection OAuth callback stored on the parameters.
pub(super) type OAuthConnect = Arc<
    dyn Fn(
            Option<McpHttpOAuthExchange>,
        ) -> BoxFuture<'static, ra_core::error::Result<Option<McpHttpOAuthConnection>>>
        + Send
        + Sync,
>;

type HttpResult<T> = std::result::Result<T, StreamableHttpError<io::Error>>;
type Events = BoxStream<'static, std::result::Result<Sse, SseError>>;

/// Ports RMCP's challenge loop, with an owned refresh and a persistence step before retry.
#[derive(Clone)]
pub(super) struct OAuthHttpClient {
    client: Arc<HttpClient>,
    manager: Arc<Mutex<AuthorizationManager>>,
    hooks: Option<Arc<dyn McpHttpOAuthHooks>>,
}

impl OAuthHttpClient {
    pub(super) fn new(
        client: HttpClient,
        manager: Box<AuthorizationManager>,
        hooks: Option<HooksFactory>,
    ) -> Self {
        let manager = Arc::new(Mutex::new(*manager));
        let hooks = hooks.map(|factory| factory(Arc::clone(&manager)));
        Self {
            client: Arc::new(client),
            manager,
            hooks,
        }
    }

    fn manager(&self) -> Arc<Mutex<AuthorizationManager>> {
        Arc::clone(&self.manager)
    }

    async fn token(&self, rejected: Option<String>) -> HttpResult<Option<String>> {
        if let (Some(hooks), Some(rejected)) = (&self.hooks, rejected.as_deref())
            && let Some(refresh) = hooks.refresh_rejected(rejected)
        {
            return match refresh.await {
                Err(AuthError::AuthorizationRequired) => Ok(None),
                result => result.map_err(safe_auth_error),
            };
        }
        let manager = self.manager();
        let hooks = self.hooks.clone();
        // The provider may rotate credentials before sending its response. Own the exchange and
        // write-back together once started, while keeping the MCP request and retry cancellable.
        tokio::spawn(async move {
            let result = async {
                let manager = manager.lock().await;
                let Some(rejected) = rejected else {
                    return manager.get_access_token().await;
                };
                if let (_, Some(current)) = manager.get_credentials().await?
                    && current.access_token().secret() != &rejected
                {
                    return Ok(current.access_token().secret().clone());
                }
                match manager.refresh_token().await {
                    Ok(tokens) => Ok(tokens.access_token().secret().clone()),
                    Err(AuthError::TokenRefreshRejected(_)) => {
                        Err(AuthError::AuthorizationRequired)
                    }
                    Err(error) => Err(error),
                }
            }
            .with_subscriber(tracing::subscriber::NoSubscriber::default())
            .await;
            match result {
                Ok(token) => {
                    if let Some(hooks) = hooks {
                        hooks.persist().await.map_err(safe_auth_error)?;
                    }
                    Ok(Some(token))
                }
                Err(AuthError::AuthorizationRequired) => Ok(None),
                Err(error) => Err(safe_auth_error(error)),
            }
        })
        .await
        .map_err(|_| {
            StreamableHttpError::Auth(AuthError::AuthorizationFailed(
                "MCP OAuth credential task failed".to_owned(),
            ))
        })?
    }

    async fn run<T, Fut>(
        &self,
        explicit: Option<String>,
        request: impl Fn(Option<String>) -> Fut,
    ) -> HttpResult<T>
    where
        Fut: Future<Output = HttpResult<T>>,
    {
        if let Some(hooks) = &self.hooks {
            hooks.prepare().await.map_err(safe_auth_error)?;
        }
        let token = match explicit {
            Some(token) => Some(token),
            None => self.token(None).await?,
        };
        match request(token.clone()).await {
            Err(StreamableHttpError::AuthRequired(challenge)) if token.is_some() => {
                let refreshed = self.token(token.clone()).await?;
                if refreshed.is_some() && refreshed != token {
                    request(refreshed).await
                } else {
                    Err(StreamableHttpError::AuthRequired(challenge))
                }
            }
            result => result,
        }
    }
}

fn safe_auth_error(error: AuthError) -> StreamableHttpError<io::Error> {
    StreamableHttpError::Auth(match error {
        AuthError::AuthorizationRequired | AuthError::TokenExpired => error,
        _ => AuthError::AuthorizationFailed("MCP OAuth credential preparation failed".to_owned()),
    })
}

impl StreamableHttpClient for OAuthHttpClient {
    type Error = io::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> HttpResult<StreamableHttpPostResponse> {
        self.run(auth, |token| {
            Box::pin(self.client.post_message(
                uri.clone(),
                message.clone(),
                session.clone(),
                token,
                headers.clone(),
            ))
        })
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
        self.run(auth, |token| {
            Box::pin(self.client.post_message_with_max_sse_event_size(
                uri.clone(),
                message.clone(),
                session.clone(),
                token,
                headers.clone(),
                max_event_size,
            ))
        })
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
        self.run(auth, |token| {
            Box::pin(self.client.get_stream(
                uri.clone(),
                session.clone(),
                last_id.clone(),
                token,
                headers.clone(),
            ))
        })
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
        self.run(auth, |token| {
            Box::pin(self.client.get_stream_with_max_sse_event_size(
                uri.clone(),
                session.clone(),
                last_id.clone(),
                token,
                headers.clone(),
                max_event_size,
            ))
        })
        .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> HttpResult<()> {
        let token = match auth {
            Some(token) => Some(token),
            None => self.token(None).await?,
        };
        self.client
            .delete_session(uri, session, token, headers)
            .await
    }
}

/// Reads the token a cleanup request sends after a failed initialization.
pub(super) async fn cleanup_token(authorization: &CleanupAuthorization) -> Option<String> {
    match authorization {
        CleanupAuthorization::Manager(client) => client.token(None).await.ok().flatten(),
        CleanupAuthorization::AccessToken(token) => Some(token.clone()),
    }
}
