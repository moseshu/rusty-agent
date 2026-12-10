// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Wire requests for MCP server elicitation and product MCP tool approval.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Correlation and contents of `mcpServer/elicitation/request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "camelCase")]
pub struct McpServerElicitationRequestParams {
    thread_id: String,
    turn_id: Option<String>,
    server_name: String,
    #[serde(flatten)]
    request: McpServerElicitationRequest,
}

/// The MCP interaction the client presents to the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum McpServerElicitationRequest {
    /// Requests input through a standard MCP form.
    #[serde(rename_all = "camelCase")]
    Form {
        /// Optional request metadata.
        #[serde(rename = "_meta")]
        meta: Option<Value>,
        /// Question shown to the client.
        message: String,
        /// The schema for the requested input.
        requested_schema: Value,
    },
    /// Requests input through the legacy `openai/form` MCP extension. Codex plans to retire it
    /// in favor of `openai/elicitation/create`.
    #[serde(rename = "openai/form", rename_all = "camelCase")]
    OpenAiForm {
        /// Optional request metadata.
        #[serde(rename = "_meta")]
        meta: Option<Value>,
        /// Question shown to the client.
        message: String,
        /// The schema for the requested input, which may use extension field types such as
        /// `openai/imagePicker`.
        requested_schema: Value,
    },
    /// Requests input through the form mode of the `openai/elicitation` MCP extension.
    #[serde(rename = "openaiForm", rename_all = "camelCase")]
    OpenAiElicitationForm {
        /// Optional request metadata.
        #[serde(rename = "_meta")]
        meta: Option<Value>,
        /// Question shown to the client.
        message: String,
        /// The schema for the requested input, which may use extension field types such as
        /// `openai/imagePicker`.
        requested_schema: Value,
    },
    /// Requests an interaction at a server-provided URL.
    #[serde(rename_all = "camelCase")]
    Url {
        /// Optional request metadata.
        #[serde(rename = "_meta")]
        meta: Option<Value>,
        /// Question shown to the client.
        message: String,
        /// URL where the interaction takes place.
        url: String,
        /// Server-assigned ID for the URL interaction.
        elicitation_id: String,
    },
}

impl McpServerElicitationRequestParams {
    /// Correlates an elicitation with its thread, turn and MCP server.
    #[must_use]
    pub fn new(
        thread_id: String,
        turn_id: Option<String>,
        server_name: String,
        request: McpServerElicitationRequest,
    ) -> Self {
        Self {
            thread_id,
            turn_id,
            server_name,
            request,
        }
    }
    /// The elicitation payload.
    #[must_use]
    pub const fn request(&self) -> &McpServerElicitationRequest {
        &self.request
    }
    /// The thread that owns the request.
    #[must_use]
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }
    /// The correlated turn, when the producer has one.
    #[must_use]
    pub fn turn_id(&self) -> Option<&str> {
        self.turn_id.as_deref()
    }
    /// The original MCP server identity.
    #[must_use]
    pub fn server_name(&self) -> &str {
        &self.server_name
    }
}

/// Client decision for an MCP elicitation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "camelCase")]
pub enum McpServerElicitationAction {
    /// Accept the request.
    Accept,
    /// Refuse this invocation.
    Decline,
    /// Cancel the interaction.
    Cancel,
}

/// The source response fields; decline and cancel normally carry null content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "camelCase")]
pub struct McpServerElicitationRequestResponse {
    pub(crate) action: McpServerElicitationAction,
    pub(crate) content: Option<Value>,
    #[serde(rename = "_meta")]
    pub(crate) meta: Option<Value>,
}

impl McpServerElicitationRequestResponse {
    /// Constructs a decision with null content and metadata, as in the source wire record.
    #[must_use]
    pub const fn new(action: McpServerElicitationAction) -> Self {
        Self {
            action,
            content: None,
            meta: None,
        }
    }
    /// Supplies structured form input.
    #[must_use]
    pub fn with_content(mut self, content: Value) -> Self {
        self.content = Some(content);
        self
    }
    /// Supplies optional action metadata such as the requested persistence scope.
    #[must_use]
    pub fn with_meta(mut self, meta: Value) -> Self {
        self.meta = Some(meta);
        self
    }
    /// The client's decision.
    #[must_use]
    pub const fn action(&self) -> McpServerElicitationAction {
        self.action
    }
    /// Structured form input, if supplied.
    #[must_use]
    pub fn content(&self) -> Option<&Value> {
        self.content.as_ref()
    }
    /// Action metadata, if supplied.
    #[must_use]
    pub fn meta(&self) -> Option<&Value> {
        self.meta.as_ref()
    }
}
