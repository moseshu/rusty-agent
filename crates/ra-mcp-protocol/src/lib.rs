// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Connection, startup and authentication records shared across MCP hosts.
//!
//! **Stability**: Evolving. App-server re-exports the wire-compatible inventory types.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Current connection state, independent of inventory discovery.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum McpServerConnectionStatus {
    /// Configured but not connected yet.
    NotStarted,
    /// Connection is in progress.
    Starting,
    /// An initialized session is available.
    Connected,
    /// The server requires authentication.
    AuthenticationRequired,
    /// The latest operation failed.
    Failed,
    /// Connection was cancelled.
    Cancelled,
    /// Disabled by product configuration.
    Disabled,
}

/// Authentication state reported for one MCP server.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum McpAuthStatus {
    /// Status could not be determined, for example because discovery failed.
    Unknown,
    /// The server does not use OAuth, or the transport cannot authenticate.
    Unsupported,
    /// The server supports OAuth and no usable credentials are stored.
    NotLoggedIn,
    /// An explicit bearer token or `Authorization` header is configured.
    BearerToken,
    /// Usable OAuth credentials are stored.
    OAuth,
}

/// Why a server failed to start, when the client can act on it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum McpServerStartupFailureReason {
    /// Stored OAuth credentials were rejected; the user must sign in again.
    ReauthenticationRequired,
}

/// Why a logged-out server needs an interactive login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpLoginRequirement {
    /// No usable credentials have been stored.
    Login,
    /// Previously stored credentials need to be replaced.
    Reauthentication,
}

/// Authentication state of one MCP server before it is reported on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpAuthState {
    /// The server does not support OAuth.
    Unsupported,
    /// The authentication state could not be determined.
    Unknown,
    /// An interactive login is required.
    LoggedOut(McpLoginRequirement),
    /// A bearer credential is configured.
    BearerToken,
    /// Usable OAuth credentials are available.
    OAuth,
}

impl From<McpAuthState> for McpAuthStatus {
    fn from(value: McpAuthState) -> Self {
        match value {
            McpAuthState::Unsupported => Self::Unsupported,
            McpAuthState::Unknown => Self::Unknown,
            McpAuthState::LoggedOut(_) => Self::NotLoggedIn,
            McpAuthState::BearerToken => Self::BearerToken,
            McpAuthState::OAuth => Self::OAuth,
        }
    }
}

/// Why a server failed to start, when the client can act on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpStartupFailureReason {
    /// Stored OAuth credentials were rejected; the user must sign in again.
    ReauthenticationRequired,
}

/// Startup transition reported by Codex's MCP connection manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum McpStartupStatus {
    /// The server is connecting.
    Starting,
    /// The connection is ready.
    Ready,
    /// Startup ended with a user-facing error.
    Failed {
        /// The credential-safe diagnostic.
        error: String,
        /// An actionable authentication failure, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<McpStartupFailureReason>,
    },
    /// The startup attempt was cancelled.
    Cancelled,
}

/// One server's detached status. Protocol inventory stays wire-shaped JSON, as in Codex.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStatus {
    name: String,
    runtime_status: Option<McpServerConnectionStatus>,
    plugin_id: Option<String>,
    http_origin: Option<String>,
    server_info: Option<Value>,
    server_capabilities: Option<Value>,
    tools: BTreeMap<String, Value>,
    tools_error: Option<String>,
    resources: Vec<Value>,
    resource_templates: Vec<Value>,
    auth_status: McpAuthStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    lifecycle_phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lifecycle_error_code: Option<String>,
    #[serde(skip)]
    startup_error: Option<String>,
    #[serde(skip)]
    startup_failure_reason: Option<McpServerStartupFailureReason>,
}

impl McpServerStatus {
    /// Creates an inventory-free status for a host-owned connection.
    #[must_use]
    pub fn new(name: impl Into<String>, status: McpServerConnectionStatus) -> Self {
        Self {
            name: name.into(),
            runtime_status: Some(status),
            plugin_id: None,
            http_origin: None,
            server_info: None,
            server_capabilities: None,
            tools: BTreeMap::new(),
            tools_error: None,
            resources: Vec::new(),
            resource_templates: Vec::new(),
            auth_status: McpAuthStatus::Unsupported,
            lifecycle_phase: None,
            lifecycle_error_code: None,
            startup_error: None,
            startup_failure_reason: None,
        }
    }

    /// The configured registry identity.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Current runtime state.
    #[must_use]
    pub const fn runtime_status(&self) -> Option<McpServerConnectionStatus> {
        self.runtime_status
    }

    /// Reports the startup transition of the current connection, if one has run.
    #[must_use]
    pub fn startup_status(&self) -> Option<McpStartupStatus> {
        match self.runtime_status? {
            McpServerConnectionStatus::Starting => Some(McpStartupStatus::Starting),
            McpServerConnectionStatus::Connected => Some(McpStartupStatus::Ready),
            McpServerConnectionStatus::Cancelled => Some(McpStartupStatus::Cancelled),
            McpServerConnectionStatus::Failed
            | McpServerConnectionStatus::AuthenticationRequired => {
                self.startup_error
                    .clone()
                    .map(|error| McpStartupStatus::Failed {
                        error,
                        reason: self.startup_failure_reason.map(|reason| match reason {
                            McpServerStartupFailureReason::ReauthenticationRequired => {
                                McpStartupFailureReason::ReauthenticationRequired
                            }
                        }),
                    })
            }
            McpServerConnectionStatus::NotStarted | McpServerConnectionStatus::Disabled => None,
        }
    }

    /// User-facing diagnostic carried to the startup notification, outside inventory JSON.
    #[must_use]
    pub fn startup_error(&self) -> Option<&str> {
        self.startup_error.as_deref()
    }

    /// Supplies the formatted startup error. The host retains the original error separately.
    #[must_use]
    pub fn with_startup_error(mut self, error: impl Into<String>) -> Self {
        self.startup_error = Some(error.into());
        self
    }

    /// Actionable startup failure reason carried to the startup notification.
    #[must_use]
    pub const fn startup_failure_reason(&self) -> Option<McpServerStartupFailureReason> {
        self.startup_failure_reason
    }

    /// Supplies the startup failure reason computed by the host.
    #[must_use]
    pub const fn with_startup_failure_reason(
        mut self,
        reason: McpServerStartupFailureReason,
    ) -> Self {
        self.startup_failure_reason = Some(reason);
        self
    }

    /// Adds credential-safe lifecycle diagnostics, an explicit product extension.
    #[must_use]
    pub fn with_lifecycle_failure(
        mut self,
        phase: impl Into<String>,
        code: impl Into<String>,
    ) -> Self {
        self.lifecycle_phase = Some(phase.into());
        self.lifecycle_error_code = Some(code.into());
        self
    }

    /// Reported authentication state.
    #[must_use]
    pub const fn auth_status(&self) -> McpAuthStatus {
        self.auth_status
    }

    /// Supplies the computed authentication state.
    #[must_use]
    pub const fn with_auth_status(mut self, auth_status: McpAuthStatus) -> Self {
        self.auth_status = auth_status;
        self
    }

    /// Records the plugin that contributed this MCP server.
    #[must_use]
    pub fn with_plugin_id(mut self, plugin_id: String) -> Self {
        self.plugin_id = Some(plugin_id);
        self
    }

    /// Sets the connection state observed in the loaded thread, if any.
    #[must_use]
    pub const fn with_runtime_status(mut self, status: Option<McpServerConnectionStatus>) -> Self {
        self.runtime_status = status;
        self
    }

    /// Sets the configured HTTP origin, without URL credentials, path or query.
    #[must_use]
    pub fn with_http_origin(mut self, origin: Option<String>) -> Self {
        self.http_origin = origin;
        self
    }

    /// Adds initialized server identity and capabilities.
    #[must_use]
    pub fn with_server_info(mut self, info: Value, capabilities: Value) -> Self {
        self.server_info = Some(info);
        self.server_capabilities = Some(capabilities);
        self
    }

    /// Adds a complete tool catalog or an explicit discovery error.
    #[must_use]
    pub fn with_tools(mut self, tools: BTreeMap<String, Value>, error: Option<String>) -> Self {
        self.tools = tools;
        self.tools_error = error;
        self
    }

    /// Adds complete resource and template catalogs.
    #[must_use]
    pub fn with_resources(mut self, resources: Vec<Value>, templates: Vec<Value>) -> Self {
        self.resources = resources;
        self.resource_templates = templates;
        self
    }
}
