//! Shared MCP connection, inventory and startup status types.

pub use ra_mcp_protocol::{
    McpAuthStatus, McpServerConnectionStatus as McpConnectionStatus, McpServerStartupFailureReason,
    McpServerStatus, McpStartupFailureReason, McpStartupStatus,
};
