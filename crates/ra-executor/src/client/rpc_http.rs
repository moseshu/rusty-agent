// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Forwards HTTP to the executor and demultiplexes streamed bodies on its RPC connection.

use std::{
    collections::HashMap,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

use bytes::Bytes;
use futures::{Stream, StreamExt};

use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use super::{ENVIRONMENT_INFO_TIMEOUT, ExecServerClient, ExecServerError, Inner, RpcClient};
use crate::protocol::{
    ENVIRONMENT_INFO_METHOD, EnvironmentInfo, HTTP_REQUEST_METHOD,
    HttpRequestBodyDeltaNotification, HttpRequestParams, HttpRequestResponse,
    MAX_HTTP_BODY_DELTA_BYTES,
};

const BODY_CHANNEL_CAPACITY: usize = 256;
const MAX_QUEUED_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENCODED_DELTA_BYTES: usize = MAX_HTTP_BODY_DELTA_BYTES.div_ceil(3) * 4;

pub(super) struct HttpBodyRoutes {
    routes: Mutex<HashMap<String, BodyRoute>>,
    budget: Arc<Semaphore>,
}

impl Default for HttpBodyRoutes {
    fn default() -> Self {
        Self {
            routes: Mutex::default(),
            budget: Arc::new(Semaphore::new(MAX_QUEUED_BODY_BYTES)),
        }
    }
}

struct BodyRoute {
    connection: Weak<RpcClient>,
    sender: mpsc::Sender<BodyDelta>,
}

struct BodyDelta {
    delta: HttpRequestBodyDeltaNotification,
    _budget: OwnedSemaphorePermit,
}

impl HttpBodyRoutes {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, BodyRoute>> {
        self.routes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn deliver(&self, connection: &Arc<RpcClient>, params: Option<Value>) {
        let Some(params) = params else { return };
        let Some(id) = params
            .get("requestId")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        let mut routes = self.lock();
        let Some(route) = routes.get(&id) else { return };
        if !route.connection.ptr_eq(&Arc::downgrade(connection)) {
            return;
        }
        let queued = || {
            if params.get("deltaBase64")?.as_str()?.len() > MAX_ENCODED_DELTA_BYTES {
                return None;
            }
            let delta: HttpRequestBodyDeltaNotification = serde_json::from_value(params).ok()?;
            let len = delta.delta.as_ref().len();
            if len > MAX_HTTP_BODY_DELTA_BYTES {
                return None;
            }
            let size = len.saturating_add(delta.error.as_deref().map_or(0, str::len));
            let permit = Arc::clone(&self.budget)
                .try_acquire_many_owned(u32::try_from(size).ok()?)
                .ok()?;
            let terminal = delta.done || delta.error.is_some();
            route
                .sender
                .try_send(BodyDelta {
                    delta,
                    _budget: permit,
                })
                .ok()?;
            Some(terminal)
        };
        // Dropping the sender on overflow or a malformed frame wakes the receiver with an error.
        if queued() != Some(false) {
            routes.remove(&id);
        }
    }

    pub(super) fn disconnect(&self, connection: &Arc<RpcClient>) {
        let connection = Arc::downgrade(connection);
        self.lock()
            .retain(|_, route| !route.connection.ptr_eq(&connection));
    }
}

/// Request-scoped body returned by an HTTP request.
///
/// Remote bodies arrive as ordered executor notifications; local bodies read the response
/// directly. Both expose the same chunk API, as in the source `HttpClient` capability.
pub struct HttpResponseBodyStream(BodySource);

enum BodySource {
    Remote(RemoteBody),
    Local(Pin<Box<dyn Stream<Item = Result<Bytes, ra_http::HttpError>> + Send>>),
}

struct RemoteBody {
    inner: Arc<Inner>,
    request_id: String,
    receiver: mpsc::Receiver<BodyDelta>,
    next_seq: u64,
    finished: bool,
}

impl HttpResponseBodyStream {
    /// Creates an in-memory response stream from pre-buffered chunks.
    ///
    /// This is useful for [`crate::HttpClient`] implementations that already own the response
    /// bytes, including lightweight test clients.
    #[doc(hidden)]
    #[must_use]
    pub fn from_chunks(chunks: Vec<Vec<u8>>) -> Self {
        let body = futures::stream::iter(
            chunks
                .into_iter()
                .map(|chunk| Ok::<Bytes, ra_http::HttpError>(chunk.into())),
        );
        Self(BodySource::Local(Box::pin(body)))
    }

    pub(crate) fn local(response: ra_http::HttpResponse) -> Self {
        Self(BodySource::Local(Box::pin(response.bytes_stream())))
    }

    /// Receives the next body chunk or EOF. A truncated or invalid body returns an error.
    pub async fn recv(&mut self) -> Result<Option<Vec<u8>>, ExecServerError> {
        match &mut self.0 {
            BodySource::Local(body) => match body.next().await {
                Some(Ok(bytes)) => Ok(Some(bytes.to_vec())),
                Some(Err(error)) => Err(ExecServerError::HttpRequest(
                    error.without_url().to_string(),
                )),
                None => Ok(None),
            },
            BodySource::Remote(body) => body.recv().await,
        }
    }
}

impl RemoteBody {
    async fn recv(&mut self) -> Result<Option<Vec<u8>>, ExecServerError> {
        if self.finished {
            return Ok(None);
        }
        let frame = tokio::select! {
            biased;
            () = self.inner.retired.cancelled() => None,
            frame = self.receiver.recv() => frame,
        };
        if let Some(BodyDelta { delta, _budget }) = frame
            && delta.seq == self.next_seq
            && delta.error.is_none()
        {
            self.next_seq += 1;
            if delta.done {
                self.finish();
            }
            let bytes = delta.delta.into_inner();
            return Ok((!delta.done || !bytes.is_empty()).then_some(bytes));
        }
        self.finish();
        Err(ExecServerError::HttpRequest(
            "executor HTTP response body ended unexpectedly".to_owned(),
        ))
    }

    fn finish(&mut self) {
        self.finished = true;
        self.receiver.close();
        self.inner.http_bodies.lock().remove(&self.request_id);
        while self.receiver.try_recv().is_ok() {}
    }
}

impl Drop for RemoteBody {
    fn drop(&mut self) {
        if !self.finished {
            self.finish();
        }
    }
}

impl ExecServerClient {
    /// Sends a buffered HTTP request through the executor.
    pub async fn http_request(
        &self,
        mut params: HttpRequestParams,
    ) -> Result<HttpRequestResponse, ExecServerError> {
        let connection = self.rpc_client().await?;
        params.stream_response = false;
        self.call_http_request(&connection, &params).await
    }

    /// Sends an HTTP request through the executor and streams its body.
    pub async fn http_request_stream(
        &self,
        mut params: HttpRequestParams,
    ) -> Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError> {
        let connection = self.rpc_client().await?;
        let request_id = format!("http-{}", uuid::Uuid::new_v4());
        params.request_id.clone_from(&request_id);
        params.stream_response = true;
        let (sender, receiver) = mpsc::channel(BODY_CHANNEL_CAPACITY);
        self.inner.http_bodies.lock().insert(
            request_id.clone(),
            BodyRoute {
                connection: Arc::downgrade(&connection),
                sender,
            },
        );
        // Own the route even while awaiting headers, so cancellation releases it.
        let body = HttpResponseBodyStream(BodySource::Remote(RemoteBody {
            inner: Arc::clone(&self.inner),
            request_id,
            receiver,
            next_seq: 1,
            finished: false,
        }));
        let response = self.call_http_request(&connection, &params).await?;
        Ok((response, body))
    }

    async fn call_http_request(
        &self,
        connection: &RpcClient,
        params: &HttpRequestParams,
    ) -> Result<HttpRequestResponse, ExecServerError> {
        if params
            .headers
            .iter()
            .any(|header| header.value_env_var.is_some())
        {
            // Capability and dispatch must use this exact RPC transport. Session-wide
            // environment info can still contain the old executor's capabilities after recovery.
            let supported = connection
                .http_header_env_vars
                .get_or_try_init(|| async {
                    self.map_rpc_call_result(
                        connection
                            .call_with_timeout::<_, EnvironmentInfo>(
                                ENVIRONMENT_INFO_METHOD,
                                &(),
                                ENVIRONMENT_INFO_TIMEOUT,
                            )
                            .await,
                    )
                    .map(|info| info.capabilities.http_header_env_vars)
                })
                .await?;
            if !supported {
                return Err(ExecServerError::HttpHeaderEnvVarsUnsupported);
            }
        }
        self.map_rpc_call_result(connection.call(HTTP_REQUEST_METHOD, params).await)
    }
}
