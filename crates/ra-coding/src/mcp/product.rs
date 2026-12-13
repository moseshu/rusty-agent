// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Coding-specific policy for resolved MCP registrations.

use std::{collections::BTreeMap, path::Path, sync::Arc};

use ra_config::McpServerConfig as ProductServerConfig;
use ra_mcp::{ResolvedMcpCatalog, ResolvedMcpServer, client::http::McpHttpParams};
use ra_mcp_runtime::{McpRegistrationContext, OAuthConnectionPolicy};

use super::McpServerConfig;

pub(super) use ra_mcp_runtime::http_origin;

/// The registrations to install and the catalog servers that could not be built.
pub struct ProductMcpServers {
    /// Runtime registrations in catalog name order.
    pub servers: Vec<McpServerConfig>,
    /// Servers that stay out of the registry, with the reason.
    pub unavailable: Vec<(String, String)>,
}

/// Builds runtime registrations for every winning catalog server.
///
/// `local_process_cwd` is the source's fallback cwd for local stdio servers that omit `cwd`.
#[must_use]
pub fn product_mcp_servers(
    catalog: &ResolvedMcpCatalog,
    local_process_cwd: &Path,
    http_client_factory: &ra_http::HttpClientFactory,
) -> ProductMcpServers {
    product_mcp_servers_with_owner(
        catalog,
        local_process_cwd,
        http_client_factory,
        None,
        None,
        None,
    )
}

pub(crate) fn product_mcp_servers_with_owner(
    catalog: &ResolvedMcpCatalog,
    local_process_cwd: &Path,
    http_client_factory: &ra_http::HttpClientFactory,
    owner: Option<&Arc<super::ElicitationOwner>>,
    remote_mcp: Option<&ra_executor::EnvironmentManager>,
    oauth: Option<&OAuthConnectionPolicy>,
) -> ProductMcpServers {
    let extensions = owner.map(|owner| {
        owner
            .mcp_server_extensions()
            .iter()
            .map(|(name, value)| (name.to_owned(), value.clone()))
            .collect()
    });
    let mut context = McpRegistrationContext::new(local_process_cwd, http_client_factory);
    if let Some(remote_mcp) = remote_mcp {
        context = context.with_environments(remote_mcp);
    }
    if let Some(oauth) = oauth {
        context = context.with_oauth(oauth);
    }
    if let Some(extensions) = &extensions {
        context = context.with_extensions(extensions);
    }
    let mut servers = Vec::new();
    let mut unavailable = Vec::new();
    for (name, server) in catalog.servers() {
        match context.register(
            name,
            server,
            approval_policy(server.config()),
            owner.map(|owner| owner.sender(name)),
        ) {
            Ok(mut config) => {
                config.set_metadata(
                    super::CodingBinding {
                        policy: Some(Arc::new(super::approval::ProductMcpPolicy::new(server))),
                        login: None,
                    }
                    .capture(),
                );
                servers.push(config);
            }
            Err(error) => unavailable.push((name.to_owned(), error.to_string())),
        }
    }
    ProductMcpServers {
        servers,
        unavailable,
    }
}

/// The parameters whose OAuth exchange runs a local server's headers helper for an interactive
/// login, built as the server's connection builds them.
pub(super) fn login_helper_params(
    server: &ResolvedMcpServer,
    local_process_cwd: &Path,
    http_client_factory: &ra_http::HttpClientFactory,
) -> Option<McpHttpParams> {
    ra_mcp_runtime::config_login_helper_params(
        server.config(),
        local_process_cwd,
        http_client_factory,
    )
}

fn approval_policy(config: &ProductServerConfig) -> ra_mcp::approval::RequireApprovalSetting {
    use ra_config::AppToolApproval;
    use ra_mcp::approval::RequireApprovalSetting;
    let default_mode = config.default_tools_approval_mode.unwrap_or_default();
    let overrides = config
        .tools
        .iter()
        .filter_map(|(name, config)| config.approval_mode.map(|mode| (name.clone(), mode)))
        .collect::<BTreeMap<_, _>>();
    if overrides.is_empty() {
        match default_mode {
            AppToolApproval::Prompt => return RequireApprovalSetting::Always,
            AppToolApproval::Approve => return RequireApprovalSetting::Never,
            AppToolApproval::Auto | AppToolApproval::Writes => {}
        }
    }
    RequireApprovalSetting::dynamic_sync(move |_, _, tool| {
        let mode = overrides
            .get(tool.name.as_ref())
            .copied()
            .unwrap_or(default_mode);
        let annotations = tool.annotations.as_ref();
        let read_only = annotations
            .and_then(|value| value.read_only_hint)
            .unwrap_or(false);
        let requires_approval = match mode {
            AppToolApproval::Prompt => true,
            AppToolApproval::Approve => false,
            AppToolApproval::Writes => !read_only,
            AppToolApproval::Auto => {
                let destructive = annotations.and_then(|value| value.destructive_hint);
                if destructive == Some(true) {
                    true
                } else if read_only {
                    false
                } else {
                    destructive.unwrap_or(true)
                        || annotations
                            .and_then(|value| value.open_world_hint)
                            .unwrap_or(true)
                }
            }
        };
        Ok(requires_approval)
    })
}
