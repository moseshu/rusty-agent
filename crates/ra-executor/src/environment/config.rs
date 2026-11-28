// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Executor-owned configuration projected through the remote configuration RPC.

use std::collections::HashMap;
use std::time::Duration;

use ra_config::{
    McpServerConfig, McpServerDisabledReason, RequirementSource, RequirementsLayerEntry,
    compose_requirements_for_hostname, merge_toml_values,
};
use ra_executor_protocol::EnvironmentConfigReadParams;
use ra_paths::PathUri;

use super::Environment;
use crate::ExecServerError;

impl Environment {
    /// Reads executor-owned HTTP MCP declarations for the selected project.
    pub async fn discover_http_mcp_servers(
        &self,
        cwd: PathUri,
    ) -> Result<Vec<(String, McpServerConfig)>, ExecServerError> {
        let Some(remote) = &self.remote_client else {
            return Ok(Vec::new());
        };
        let (response, http_header_env_vars) =
            tokio::time::timeout(Duration::from_secs(10), async {
                let client = remote.get().await?;
                let capabilities = &client.environment_info().await?.capabilities;
                if !capabilities.environment_config_read {
                    return Ok((None, false));
                }
                let mcp_path = vec!["mcp_servers".to_owned()];
                client
                    .read_environment_config(EnvironmentConfigReadParams {
                        cwd,
                        config_paths: vec![mcp_path.clone()],
                        requirements_paths: vec![mcp_path],
                    })
                    .await
                    .map(|response| (Some(response), capabilities.http_header_env_vars))
            })
            .await
            .map_err(|_| {
                ExecServerError::Protocol("executor MCP discovery timed out".to_owned())
            })??;
        let Some(response) = response else {
            return Ok(Vec::new());
        };
        // Do not include executor TOML contents in diagnostics.
        let requirements = compose_requirements_for_hostname(
            response.requirements.layers.into_iter().map(|layer| {
                RequirementsLayerEntry::from_toml(RequirementSource::Unknown, layer.toml)
            }),
            response.hostname.as_deref(),
        )
        .map_err(|_| ExecServerError::Protocol("invalid executor-local MCP requirements".into()))?
        .and_then(|requirements| requirements.mcp_servers);
        let empty_table = || toml::Value::Table(toml::map::Map::new());
        let mut merged = empty_table();
        for layer in response.config.layers {
            let config = toml::from_str(&layer.toml).map_err(|_| {
                ExecServerError::Protocol("invalid executor-local MCP config".into())
            })?;
            merge_toml_values(&mut merged, &config);
        }
        let mut servers = merged
            .get("mcp_servers")
            .cloned()
            .unwrap_or_else(empty_table);
        if let Some(servers) = servers.as_table_mut() {
            servers.retain(|_, server| {
                server.get("url").is_some()
                    && (http_header_env_vars || server.get("bearer_token_env_var").is_none())
            });
        }
        let servers = servers
            .try_into::<HashMap<String, McpServerConfig>>()
            .map_err(|_| ExecServerError::Protocol("invalid executor-local MCP servers".into()))?;

        Ok(servers
            .into_iter()
            .map(|(name, mut server)| {
                if let Some(requirements) = requirements.as_ref()
                    && !requirements
                        .value
                        .get(&name)
                        .is_some_and(|requirement| server.matches_requirement(requirement))
                {
                    server.enabled = false;
                    server.disabled_reason = Some(McpServerDisabledReason::Requirements {
                        source: requirements.source.clone(),
                    });
                }
                (name, server)
            })
            .collect())
    }
}
