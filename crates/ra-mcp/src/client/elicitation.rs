// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! MCP client-side elicitation and the connection-wide active clock.

use std::{future::Future, sync::Arc, time::Duration};

use futures::future::BoxFuture;
use rmcp::{
    ErrorData, RoleClient,
    model::{
        ClientConfig, ClientResult, CustomResult, ElicitRequestParams, ElicitResult,
        ElicitationAction, ElicitationCapability, FormElicitationCapability, MetaObject,
        ProtocolVersion, RequestParamsMeta, ServerNotification, ServerRequest,
        UrlElicitationCapability,
    },
    service::{NotificationContext, RequestContext, Service},
};
use serde::Serialize;
use serde_json::Value;
use tokio::{sync::watch, time::Instant};

/// Handles a server-originated request on an MCP connection.
pub type SendElicitation =
    Arc<dyn Fn(ElicitRequestParams) -> BoxFuture<'static, ElicitationResponse> + Send + Sync>;

/// The action and optional form content and metadata returned to an MCP server.
#[derive(Serialize)]
pub struct ElicitationResponse {
    /// The client's decision.
    action: ElicitationAction,
    /// Structured form input.
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<Value>,
    /// Optional MCP result metadata.
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    meta: Option<Value>,
}

impl ElicitationResponse {
    /// Creates a response with no content or metadata.
    #[must_use]
    pub const fn new(action: ElicitationAction) -> Self {
        Self::from_parts(action, None, None)
    }

    /// Creates a complete response from the host's action, content, and metadata.
    #[must_use]
    pub const fn from_parts(
        action: ElicitationAction,
        content: Option<Value>,
        meta: Option<Value>,
    ) -> Self {
        Self {
            action,
            content,
            meta,
        }
    }
}

#[derive(Clone)]
pub(super) struct PauseState(watch::Sender<ActiveTime>);

struct ActiveTime {
    running_since: Instant,
    elapsed: Duration,
    prompts: usize,
}

impl ActiveTime {
    fn elapsed(&self) -> Duration {
        if self.prompts == 0 {
            self.elapsed + self.running_since.elapsed()
        } else {
            self.elapsed
        }
    }
}

impl PauseState {
    pub(super) fn new() -> Self {
        Self(
            watch::channel(ActiveTime {
                running_since: Instant::now(),
                elapsed: Duration::ZERO,
                prompts: 0,
            })
            .0,
        )
    }

    fn enter(&self) -> PromptGuard<'_> {
        self.0.send_modify(|time| {
            time.elapsed = time.elapsed();
            time.prompts += 1;
        });
        PromptGuard(&self.0)
    }

    pub(super) async fn with_timeout<T>(
        &self,
        duration: Duration,
        operation: impl Future<Output = T>,
    ) -> Option<T> {
        let mut clock = self.0.subscribe();
        let limit = clock.borrow().elapsed().saturating_add(duration);
        tokio::pin!(operation);
        loop {
            let deadline = {
                let time = clock.borrow_and_update();
                let remaining = limit.saturating_sub(time.elapsed());
                if remaining.is_zero() {
                    return None;
                }
                (time.prompts == 0).then(|| Instant::now() + remaining)
            };
            let timeout = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                result = &mut operation => return Some(result),
                _ = clock.changed() => {}
                () = timeout => return None,
            }
        }
    }
}

struct PromptGuard<'a>(&'a watch::Sender<ActiveTime>);

impl Drop for PromptGuard<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|time| {
            time.prompts -= 1;
            if time.prompts == 0 {
                time.running_since = Instant::now();
            }
        });
    }
}

pub(super) struct ElicitationClientService {
    pub(super) info: ClientConfig,
    pub(super) send: Option<SendElicitation>,
    pub(super) pause: Option<PauseState>,
}

impl Service<RoleClient> for ElicitationClientService {
    fn get_info(&self) -> ClientConfig {
        self.info.clone()
    }

    async fn handle_notification(
        &self,
        notification: ServerNotification,
        context: NotificationContext<RoleClient>,
    ) -> Result<(), ErrorData> {
        Service::<RoleClient>::handle_notification(&self.info, notification, context).await
    }

    async fn handle_request(
        &self,
        request: ServerRequest,
        mut context: RequestContext<RoleClient>,
    ) -> Result<ClientResult, ErrorData> {
        let (Some(send), Some(pause)) = (&self.send, &self.pause) else {
            return Service::<RoleClient>::handle_request(&self.info, request, context).await;
        };
        let mut params = match request {
            ServerRequest::ElicitRequest(request) => request.params,
            ServerRequest::CustomRequest(request) if request.method == "elicitation/create" => {
                let params = request
                    .params
                    .ok_or_else(|| ErrorData::invalid_params("missing params", None))?;
                serde_json::from_value(params)
                    .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?
            }
            request => {
                return Service::<RoleClient>::handle_request(&self.info, request, context).await;
            }
        };
        context.meta.remove("progressToken");
        if !context.meta.is_empty() {
            params
                .meta_mut()
                .get_or_insert_default()
                .extend(context.meta);
        }
        let _prompt = pause.enter();
        let response = tokio::select! {
            biased;
            () = context.ct.cancelled() => ElicitationResponse::new(ElicitationAction::Cancel),
            response = send(params) => response,
        };
        if context
            .peer
            .peer_info()
            .is_some_and(|info| info.protocol_version >= ProtocolVersion::V_2026_07_28)
        {
            let mut result = ElicitResult::new(response.action);
            result.content = response.content;
            result.meta = match response.meta {
                None => None,
                Some(Value::Object(meta)) => Some(MetaObject::from(meta)),
                Some(_) => {
                    return Err(ErrorData::invalid_params(
                        "MCP elicitation response _meta must be an object",
                        None,
                    ));
                }
            };
            Ok(ClientResult::ElicitResult(result))
        } else {
            serde_json::to_value(response)
                .map(|result| ClientResult::CustomResult(CustomResult(result)))
                .map_err(|error| ErrorData::internal_error(error.to_string(), None))
        }
    }
}

pub(super) fn client_config(enabled: bool) -> ClientConfig {
    let mut config = ClientConfig::default();
    if enabled {
        config.capabilities.elicitation = Some(
            ElicitationCapability::new()
                .with_form(FormElicitationCapability::default())
                .with_url(UrlElicitationCapability::default()),
        );
    }
    config
}
