//! Compile-time coverage for the product's unchanged MCP runtime entry points.

use std::sync::Arc;

use ra_coding::mcp::{CodingMcpRuntime, McpRuntimeServer, McpServerConfig, oauth};
use ra_core::{error::Result, tool::ToolResolver};
use ra_mcp::tool::McpDiscoveryOptions;
use ra_protocol::server::{
    McpRuntimeControl,
    protocol::{McpAuthStatus, McpServerStatus},
};

const fn configure(config: McpServerConfig) -> McpServerConfig {
    config
        .with_enabled(true)
        .with_lazy_startup(true)
        .with_automatic_retry(true)
}

#[test]
fn original_constructor_and_status_types_still_compile() {
    let _: fn(Vec<McpServerConfig>, McpDiscoveryOptions) -> Result<Arc<CodingMcpRuntime>> =
        CodingMcpRuntime::new;
    let _: fn(Arc<dyn McpRuntimeServer>) -> McpServerConfig = McpServerConfig::new;
    let _: fn(McpServerConfig) -> McpServerConfig = configure;
    let _: fn(&CodingMcpRuntime) -> Vec<McpServerStatus> = CodingMcpRuntime::get_mcp_status;
    let _: fn(&CodingMcpRuntime) -> tokio::sync::broadcast::Receiver<McpServerStatus> =
        McpRuntimeControl::subscribe;

    fn implements_runtime_contract<T: ToolResolver + McpRuntimeControl>() {}
    implements_runtime_contract::<CodingMcpRuntime>();

    let auth: ra_mcp::oauth::McpAuthState =
        oauth::McpAuthState::LoggedOut(oauth::McpLoginRequirement::Login);
    let wire: McpAuthStatus = auth.into();
    assert_eq!(wire, McpAuthStatus::NotLoggedIn);
}
