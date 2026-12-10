// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! MCP client-side elicitation and the connection-wide active clock.

use std::{future::Future, sync::Arc, time::Duration};

use futures::future::BoxFuture;
use rmcp::{
    ErrorData, RoleClient,
    model::{
        ClientConfig, ClientResult, CustomRequest, CustomResult, ElicitRequestParams, ElicitResult,
        ElicitationAction, ElicitationCapability, ExtensionCapabilities, FormElicitationCapability,
        MetaObject, ProtocolVersion, RequestMetaObject, RequestParamsMeta, ServerNotification,
        ServerRequest, UrlElicitationCapability,
    },
    service::{NotificationContext, RequestContext, Service},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::{sync::watch, time::Instant};

const MCP_ELICITATION_CREATE_METHOD: &str = "elicitation/create";
const OPENAI_FORM_METHOD: &str = "openai/form";
const OPENAI_ELICITATION_METHOD: &str = "openai/elicitation/create";
const OPENAI_ELICITATION_EXTENSION_ID: &str = "openai/elicitation";

/// Handles a server-originated request on an MCP connection.
pub type SendElicitation =
    Arc<dyn Fn(Elicitation) -> BoxFuture<'static, ElicitationResponse> + Send + Sync>;

/// A server-originated request for user input: Codex's `Elicitation`.
///
/// Codex's `UserVerification` request belongs to its host-owned Apps service and is not carried.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Elicitation {
    /// A standard MCP `elicitation/create` request.
    Mcp(ElicitRequestParams),
    /// A legacy `openai/form` request, received only after advertising that extension.
    OpenAiForm {
        /// Optional request metadata.
        meta: Option<Value>,
        /// Question shown to the user.
        message: String,
        /// The schema for the requested input.
        requested_schema: Value,
    },
    /// An `openai/elicitation/create` form request, received only after advertising the
    /// extension's `form` mode.
    OpenAiElicitationForm {
        /// Optional request metadata.
        meta: Option<Value>,
        /// Question shown to the user.
        message: String,
        /// The schema for the requested input.
        requested_schema: Value,
    },
}

impl Elicitation {
    /// The request's `_meta` object, if it has one.
    #[must_use]
    pub fn meta(&self) -> Option<&Map<String, Value>> {
        match self {
            Self::Mcp(request) => request.meta().map(|meta| &meta.0.0),
            Self::OpenAiForm { meta, .. } | Self::OpenAiElicitationForm { meta, .. } => {
                meta.as_ref().and_then(Value::as_object)
            }
        }
    }

    // RMCP lifts JSON-RPC `_meta` into the request context before invoking services.
    fn restore_context_meta(&mut self, mut context_meta: RequestMetaObject) {
        context_meta.remove("progressToken");
        if context_meta.is_empty() {
            return;
        }
        match self {
            Self::Mcp(request) => request
                .meta_mut()
                .get_or_insert_default()
                .extend(context_meta),
            Self::OpenAiForm { meta, .. } | Self::OpenAiElicitationForm { meta, .. } => {
                if let Some(meta) = meta
                    .get_or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                {
                    meta.extend(context_meta.0.0);
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "mode")]
enum OpenAiElicitationRequestParams {
    #[serde(rename = "form")]
    Form(OpenAiFormRequestParams),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenAiFormRequestParams {
    #[serde(rename = "_meta")]
    meta: Option<Value>,
    message: String,
    requested_schema: Value,
}

fn request_params<T: serde::de::DeserializeOwned>(request: &CustomRequest) -> Result<T, ErrorData> {
    request
        .params_as::<T>()
        .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?
        .ok_or_else(|| ErrorData::invalid_params("missing params", None))
}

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
    info: ClientConfig,
    send: Option<SendElicitation>,
    pause: Option<PauseState>,
    supports_openai_form: bool,
    supports_openai_elicitation_form: bool,
}

impl ElicitationClientService {
    pub(super) fn new(
        info: ClientConfig,
        send: Option<SendElicitation>,
        pause: Option<PauseState>,
    ) -> Self {
        let extensions = info.capabilities.extensions.as_ref();
        let supports_openai_form =
            extensions.is_some_and(|extensions| extensions.contains_key(OPENAI_FORM_METHOD));
        let supports_openai_elicitation_form = extensions
            .and_then(|extensions| extensions.get(OPENAI_ELICITATION_EXTENSION_ID))
            .and_then(|settings| settings.get("form"))
            .is_some_and(Value::is_object);
        Self {
            info,
            send,
            pause,
            supports_openai_form,
            supports_openai_elicitation_form,
        }
    }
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
        // Codex's extension methods always answer with the untyped result.
        let (mut elicitation, typed) = match request {
            ServerRequest::ElicitRequest(request) => (Elicitation::Mcp(request.params), true),
            ServerRequest::CustomRequest(request)
                if request.method == MCP_ELICITATION_CREATE_METHOD =>
            {
                (Elicitation::Mcp(request_params(&request)?), true)
            }
            ServerRequest::CustomRequest(request)
                if request.method == OPENAI_FORM_METHOD && self.supports_openai_form =>
            {
                let params: OpenAiFormRequestParams = request_params(&request)?;
                let elicitation = Elicitation::OpenAiForm {
                    meta: params.meta,
                    message: params.message,
                    requested_schema: params.requested_schema,
                };
                (elicitation, false)
            }
            ServerRequest::CustomRequest(request)
                if request.method == OPENAI_ELICITATION_METHOD
                    && self.supports_openai_elicitation_form =>
            {
                let OpenAiElicitationRequestParams::Form(params) = request_params(&request)?;
                let elicitation = Elicitation::OpenAiElicitationForm {
                    meta: params.meta,
                    message: params.message,
                    requested_schema: params.requested_schema,
                };
                (elicitation, false)
            }
            request => {
                return Service::<RoleClient>::handle_request(&self.info, request, context).await;
            }
        };
        elicitation.restore_context_meta(std::mem::take(&mut context.meta));
        let _prompt = pause.enter();
        let response = tokio::select! {
            biased;
            () = context.ct.cancelled() => ElicitationResponse::new(ElicitationAction::Cancel),
            response = send(elicitation) => response,
        };
        if typed
            && context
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

/// Codex's `mcp_initialize_request_params`: the elicitation capability, when a handler is bound,
/// and the client's extensions whose settings are objects.
///
/// Codex always binds an elicitation handler. Without one, the form extensions are not advertised,
/// because their requests would have nowhere to go.
pub(super) fn client_config(enabled: bool, extensions: &ExtensionCapabilities) -> ClientConfig {
    let mut config = ClientConfig::default();
    if enabled {
        config.capabilities.elicitation = Some(
            ElicitationCapability::new()
                .with_form(FormElicitationCapability::default())
                .with_url(UrlElicitationCapability::default()),
        );
    }
    // Form extensions are advertised only when a handler will answer their requests, and only
    // the `form` mode of `openai/elicitation` has one here.
    let extensions = extensions
        .iter()
        .filter_map(|(id, settings)| match id.as_str() {
            OPENAI_FORM_METHOD if !enabled => None,
            OPENAI_ELICITATION_EXTENSION_ID => {
                let form = settings.get("form").filter(|form| form.is_object())?;
                enabled.then(|| {
                    let mut settings = Map::new();
                    settings.insert("form".to_owned(), form.clone());
                    (id.clone(), settings)
                })
            }
            _ => Some((id.clone(), settings.clone())),
        })
        .collect::<ExtensionCapabilities>();
    if !extensions.is_empty() {
        config.capabilities.extensions = Some(extensions);
    }
    config
}
