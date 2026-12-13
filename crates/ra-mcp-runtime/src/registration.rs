// Adapted from openai/codex (Apache-2.0) @ 815ef9bbc47bef3bde9cfceaaaf3ef74bb43d052, modified.
//! Builds MCP registrations from resolved configuration, as in Codex's connection manager.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ra_config::{McpServerAuth, McpServerConfig as ConfiguredServer, McpServerTransportConfig};
use ra_core::error::{Error, Result};
use ra_mcp::{
    McpCredentialPolicy, McpServerManagerOptions, McpServerSource, ResolvedMcpServer,
    client::{
        McpClientOptions,
        http::{McpHttpParams, McpServerStreamableHttp},
        stdio::{McpServerStdio, McpStdioParams},
    },
    filter::ToolFilter,
};
use sha2::{Digest, Sha256};

use crate::{CacheKey, CatalogListing, McpRuntimeServer, McpServerConfig};
use ra_mcp::approval::RequireApprovalSetting;
use ra_mcp::client::SendElicitation;
use ra_mcp::oauth::{
    OAuthConnectionFactory, OAuthConnectionPolicy, OAuthSnapshotError, StoredOAuthTokens,
    StreamableHttpRedirectMode,
};

mod headers_helper_process;

/// Source default for a server's startup handshake.
const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Source default for one tool call.
const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_mins(5);

/// Certificate-bundle variables the source forwards to local stdio servers as absolute paths.
const CUSTOM_CA_ENV_KEYS: [&str; 11] = [
    "CODEX_CA_CERTIFICATE",
    "SSL_CERT_FILE",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
    "GIT_SSL_CAINFO",
    "CARGO_HTTP_CAINFO",
    "PIP_CERT",
    "BUNDLE_SSL_CA_CERT",
    "npm_config_cafile",
    "NPM_CONFIG_CAFILE",
];

/// Host inputs for materializing connections from resolved MCP configuration.
pub struct McpRegistrationContext<'a> {
    local_process_cwd: &'a Path,
    http_client_factory: &'a ra_http::HttpClientFactory,
    remote_mcp: Option<&'a ra_executor::EnvironmentManager>,
    oauth: Option<&'a OAuthConnectionPolicy>,
    extensions: Option<&'a BTreeMap<String, serde_json::Value>>,
}

impl<'a> McpRegistrationContext<'a> {
    /// Uses the host working directory as the fallback for local stdio servers.
    #[must_use]
    pub const fn new(
        local_process_cwd: &'a Path,
        http_client_factory: &'a ra_http::HttpClientFactory,
    ) -> Self {
        Self {
            local_process_cwd,
            http_client_factory,
            remote_mcp: None,
            oauth: None,
            extensions: None,
        }
    }

    /// Routes executor-owned connections through the supplied environments.
    #[must_use]
    pub const fn with_environments(
        mut self,
        environments: &'a ra_executor::EnvironmentManager,
    ) -> Self {
        self.remote_mcp = Some(environments);
        self
    }

    /// Enables stored OAuth credentials for servers whose configuration selects OAuth.
    #[must_use]
    pub const fn with_oauth(mut self, policy: &'a OAuthConnectionPolicy) -> Self {
        self.oauth = Some(policy);
        self
    }

    /// Supplies extensions negotiated with the host's MCP client.
    #[must_use]
    pub const fn with_extensions(
        mut self,
        extensions: &'a BTreeMap<String, serde_json::Value>,
    ) -> Self {
        self.extensions = Some(extensions);
        self
    }

    /// Builds a registration and its transport recipe without opening the connection.
    pub fn register(
        &self,
        name: &str,
        server: &ResolvedMcpServer,
        approval: RequireApprovalSetting,
        elicitation: Option<SendElicitation>,
    ) -> Result<McpServerConfig> {
        build_registration(name, server, self, approval, elicitation)
    }
}

/// Returns the credential-free origin of an HTTP server.
#[must_use]
pub fn http_origin(config: &ConfiguredServer) -> Option<String> {
    let McpServerTransportConfig::StreamableHttp { url, .. } = &config.transport else {
        return None;
    };
    let url = url::Url::parse(url).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.origin().ascii_serialization())
}

fn build_registration(
    name: &str,
    server: &ResolvedMcpServer,
    context: &McpRegistrationContext<'_>,
    approval: RequireApprovalSetting,
    elicitation: Option<SendElicitation>,
) -> Result<McpServerConfig> {
    let config = server.config();
    let environment = resolve_route(name, server, context.remote_mcp)?;
    let startup_timeout = config
        .startup_timeout_sec
        .unwrap_or(DEFAULT_STARTUP_TIMEOUT);
    let tool_timeout = config.tool_timeout_sec.unwrap_or(DEFAULT_TOOL_TIMEOUT);
    let filter = tool_filter(config);
    // The registry applies the filter per run, so it can change without reconnecting.
    let options = McpClientOptions::default()
        .with_startup_timeout(startup_timeout)
        .with_tool_timeout(tool_timeout)
        .with_require_approval(approval);
    let binding_options = options.clone();
    let mut options = options;
    let elicitation_enabled = elicitation.is_some();
    if let Some(elicitation) = elicitation {
        options = options.with_elicitation(elicitation);
    }
    if let Some(extensions) = context.extensions {
        options =
            options.with_extensions(extensions.iter().map(|(key, value)| (key.as_str(), value)));
    }
    let oauth = context.oauth.and_then(|policy| {
        stored_oauth_url(server).map(|url| RegistrationOAuth::new(name, server, url, policy))
    });
    let identity = connection_identity(
        server,
        context,
        environment.as_ref(),
        elicitation_enabled,
        oauth.as_ref(),
    );
    let catalog_key = tool_catalog_key(
        name,
        config,
        &identity,
        oauth.as_ref(),
        environment.as_ref(),
    );
    let (runtime_server, oauth_factory) = runtime_server(
        name,
        server,
        environment,
        context.local_process_cwd,
        context.http_client_factory,
        options,
        startup_timeout,
        oauth.as_ref(),
    )?;
    let lifecycle =
        McpServerManagerOptions::default().with_connect_timeout(Some(startup_timeout))?;
    let mut registration = McpServerConfig::new(runtime_server)
        .with_enabled(config.enabled)
        .with_filter(filter)
        .with_lifecycle_options(lifecycle)
        .with_binding_options(binding_options)
        .with_connection_identity(identity);
    registration.set_catalog_policy(
        config.startup_readiness,
        CatalogListing {
            timeout: startup_timeout,
            refresh_after_notification: false,
        },
        catalog_key,
    );
    registration.set_oauth(oauth_factory.map(|factory| crate::OAuthReuse {
        factory,
        startup_credentials: oauth.map_or(Ok(None), |oauth| oauth.credentials),
    }));
    if let Some(policy) = context.oauth {
        let local_http_client: Arc<dyn ra_executor::HttpClient> = Arc::new(
            ra_executor::RouteAwareHttpClient::new(context.http_client_factory.clone()),
        );
        registration.set_auth_status(Arc::new(crate::AuthStatusProbe::new(
            policy.home(),
            name,
            server,
            policy.store_mode(),
            policy.keyring_backend_kind(),
            &local_http_client,
            context.remote_mcp,
        )));
    }
    registration.set_metadata(crate::McpBindingMetadata {
        http_origin: http_origin(config),
        executor_owned: !config.is_local_environment(),
        ..crate::McpBindingMetadata::default()
    });
    Ok(registration)
}

fn resolve_route(
    name: &str,
    server: &ResolvedMcpServer,
    environments: Option<&ra_executor::EnvironmentManager>,
) -> Result<Option<Arc<ra_executor::Environment>>> {
    let config = server.config();
    let environment = if config.is_local_environment() {
        None
    } else {
        Some(crate::remote_environment(environments, &config.environment_id)
            .ok_or_else(|| Error::config(format!(
                "MCP server `{name}` belongs to execution environment `{}`, which this registry does not connect",
                config.environment_id,
            )))?)
    };
    let executor_only = server.credential_policy() == McpCredentialPolicy::ExecutorOnly;
    if executor_only
        && (environment.is_none()
            || !matches!(&config.transport,
        McpServerTransportConfig::StreamableHttp { env_http_headers, http_headers_helper: None, .. }
            if env_http_headers.as_ref().is_none_or(HashMap::is_empty)))
    {
        return Err(Error::config(format!(
            "Executor-only MCP server `{name}` requires a remote HTTP transport without host environment credentials or helpers"
        )));
    }
    if matches!(config.auth, McpServerAuth::EmaAuth) {
        return Err(Error::config(format!(
            "MCP server `{name}` requires enterprise-managed authorization, which this registry does not provide"
        )));
    }
    Ok(environment)
}

/// A runtime server and, when stored OAuth authorizes it, its connection factory.
type RuntimeServer = (
    Arc<dyn McpRuntimeServer>,
    Option<Arc<OAuthConnectionFactory>>,
);

#[expect(
    clippy::too_many_arguments,
    reason = "Each input selects part of the source's per-server transport recipe."
)]
fn runtime_server(
    name: &str,
    server: &ResolvedMcpServer,
    environment: Option<Arc<ra_executor::Environment>>,
    local_process_cwd: &Path,
    http_client_factory: &ra_http::HttpClientFactory,
    options: McpClientOptions,
    startup_timeout: Duration,
    oauth: Option<&RegistrationOAuth>,
) -> Result<RuntimeServer> {
    let mut oauth_factory = None;
    let server_runtime: Arc<dyn McpRuntimeServer> = match &server.config().transport {
        McpServerTransportConfig::Stdio {
            command,
            args,
            env,
            env_vars,
            cwd,
        } => {
            if environment.is_some() {
                return Err(Error::config(format!(
                    "MCP server `{name}` requires remote stdio process support"
                )));
            }
            if let Some(remote) = env_vars.iter().find(|var| var.is_remote_source()) {
                return Err(Error::config(format!(
                    "env_vars entry `{}` uses source `remote`, which requires remote MCP stdio",
                    remote.name()
                )));
            }
            let mut params = McpStdioParams::new(command.clone())
                .with_args(args.iter().cloned())
                .with_env(stdio_env(env.as_ref(), env_vars)?);
            params = match cwd {
                Some(cwd) => params.with_cwd(PathBuf::from(cwd.as_str())),
                None => params.with_cwd(local_process_cwd.to_path_buf()),
            };
            Arc::new(
                McpServerStdio::new(params)
                    .with_name(name)
                    .with_options(options),
            )
        }
        McpServerTransportConfig::StreamableHttp {
            url,
            bearer_token_env_var,
            http_headers,
            env_http_headers,
            http_headers_helper,
        } => {
            let (mut params, oauth_http_client): (_, Arc<dyn ra_executor::HttpClient>) =
                if let Some(environment) = environment {
                    if http_headers_helper.is_some() {
                        return Err(Error::config(
                            "HTTP headers helpers require a local MCP environment",
                        ));
                    }
                    // OAuth discovery and refresh use the executor's route, as the server does.
                    let http_client = environment.get_http_client();
                    (
                        crate::executor_http_params(
                            url,
                            http_headers_with_env(http_headers.as_ref(), env_http_headers.as_ref()),
                            environment,
                            bearer_token_env_var.clone(),
                            server.credential_policy(),
                        ),
                        http_client,
                    )
                } else {
                    (
                        http_params(
                            url,
                            bearer_token_env_var.as_deref(),
                            http_headers.as_ref(),
                            env_http_headers.as_ref(),
                            http_headers_helper.as_deref(),
                            local_process_cwd,
                            http_client_factory,
                        ),
                        Arc::new(ra_executor::RouteAwareHttpClient::new(
                            http_client_factory.clone(),
                        )),
                    )
                };
            if let Some(oauth) = oauth {
                let (authorized, factory) = oauth.policy.attach(
                    params,
                    server.config(),
                    &oauth.credential_name,
                    oauth_http_client,
                    if server.source().is_agent_plugin() {
                        StreamableHttpRedirectMode::AgentPluginV1
                    } else {
                        StreamableHttpRedirectMode::Legacy
                    },
                )?;
                params = authorized;
                oauth_factory = Some(factory);
            }
            Arc::new(
                McpServerStreamableHttp::new(params.with_timeout(startup_timeout))
                    .with_name(name)
                    .with_options(options),
            )
        }
    };
    Ok((server_runtime, oauth_factory))
}

/// One server's OAuth inputs when stored credentials authorize its connection.
struct RegistrationOAuth {
    policy: OAuthConnectionPolicy,
    credential_name: String,
    /// The credentials read when the registration was built, as the source's identity holds.
    credentials: std::result::Result<Option<StoredOAuthTokens>, OAuthSnapshotError>,
}

impl RegistrationOAuth {
    fn new(
        name: &str,
        server: &ResolvedMcpServer,
        url: &str,
        policy: &OAuthConnectionPolicy,
    ) -> Self {
        let credential_name = server.config().oauth_credential_name(name).into_owned();
        let credentials = policy.startup_credentials(&credential_name, url);
        if matches!(credentials, Err(OAuthSnapshotError::Unreadable)) {
            tracing::warn!(server = name, "failed to read stored MCP OAuth credentials");
        }
        Self {
            policy: policy.clone(),
            credential_name,
            credentials,
        }
    }
}

/// The URL whose stored OAuth credentials authorize the server, following the source's rule:
/// only an OAuth server without a bearer variable or an effective `Authorization` header.
fn stored_oauth_url(server: &ResolvedMcpServer) -> Option<&str> {
    let config = server.config();
    if !matches!(config.auth, McpServerAuth::OAuth) {
        return None;
    }
    let valid_http_header_value = |value: &str| {
        value
            .bytes()
            .all(|byte| byte == b'\t' || (byte >= b' ' && byte != 0x7f))
    };
    match &config.transport {
        McpServerTransportConfig::StreamableHttp {
            url,
            bearer_token_env_var: None,
            http_headers,
            env_http_headers,
            http_headers_helper: _,
        } if !http_headers.as_ref().is_some_and(|headers| {
            headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("authorization") && valid_http_header_value(value)
            })
        }) && !env_http_headers.as_ref().is_some_and(|headers| {
            server.credential_policy() == McpCredentialPolicy::HostFallbackAllowed
                && headers.iter().any(|(name, env_var)| {
                    name.eq_ignore_ascii_case("authorization")
                        && std::env::var(env_var).is_ok_and(|value| {
                            !value.trim().is_empty() && valid_http_header_value(&value)
                        })
                })
        }) =>
        {
            Some(url)
        }
        McpServerTransportConfig::StreamableHttp { .. }
        | McpServerTransportConfig::Stdio { .. } => None,
    }
}

/// The headers helper a local server's login sends its requests through, if it configures one.
#[must_use]
pub fn config_login_helper_params(
    config: &ConfiguredServer,
    local_process_cwd: &Path,
    http_client_factory: &ra_http::HttpClientFactory,
) -> Option<McpHttpParams> {
    let McpServerTransportConfig::StreamableHttp {
        url,
        bearer_token_env_var,
        http_headers,
        env_http_headers,
        http_headers_helper: Some(helper),
    } = &config.transport
    else {
        return None;
    };
    config.is_local_environment().then(|| {
        http_params(
            url,
            bearer_token_env_var.as_deref(),
            http_headers.as_ref(),
            env_http_headers.as_ref(),
            Some(helper),
            local_process_cwd,
            http_client_factory,
        )
    })
}

fn http_params(
    url: &str,
    bearer_token_env_var: Option<&str>,
    http_headers: Option<&HashMap<String, String>>,
    env_http_headers: Option<&HashMap<String, String>>,
    http_headers_helper: Option<&str>,
    local_process_cwd: &Path,
    http_client_factory: &ra_http::HttpClientFactory,
) -> McpHttpParams {
    let mut params = McpHttpParams::new(url)
        .with_route_factory(http_client_factory.clone())
        .with_headers(http_headers_with_env(http_headers, env_http_headers));
    if let Some(env_var) = bearer_token_env_var {
        params = params.with_bearer_token_env_var(env_var);
    }
    if let Some(command) = http_headers_helper {
        let command: Arc<str> = Arc::from(command);
        let cwd = Arc::new(local_process_cwd.to_path_buf());
        params = params.with_http_headers_helper(move |env, limit| {
            let command = command.clone();
            let cwd = cwd.clone();
            async move { headers_helper_process::run(&command, &cwd, env, limit).await }
        });
    }
    params
}

fn tool_catalog_key(
    name: &str,
    config: &ConfiguredServer,
    identity: &str,
    oauth: Option<&RegistrationOAuth>,
    environment: Option<&Arc<ra_executor::Environment>>,
) -> Option<CacheKey> {
    // Stored OAuth credentials, or an unreadable store, give the catalog a user identity the
    // configuration cannot represent.
    let stored_credentials = oauth.is_some_and(|oauth| !matches!(oauth.credentials, Ok(None)));
    if let McpServerTransportConfig::StreamableHttp {
        http_headers_helper,
        ..
    } = &config.transport
        && (http_headers_helper.is_some()
            || config.oauth.is_some()
            || config.scopes.is_some()
            || config.oauth_resource.is_some()
            || stored_credentials)
    {
        return None;
    }
    Some(CacheKey::new(name, identity, environment))
}

fn tool_filter(config: &ConfiguredServer) -> ToolFilter {
    let enabled = config
        .enabled_tools
        .as_ref()
        .map(|tools| tools.iter().cloned().collect::<HashSet<_>>());
    let disabled = config
        .disabled_tools
        .iter()
        .flatten()
        .cloned()
        .collect::<HashSet<_>>();
    ToolFilter::new(enabled, disabled)
}

/// Variables explicitly forwarded by the config, absolute CA bundle paths, then literal values;
/// the stdio client adds its core allowlist underneath.
fn stdio_env(
    env: Option<&std::collections::HashMap<String, String>>,
    env_vars: &[ra_config::McpServerEnvVar],
) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for var in env_vars
        .iter()
        .map(ra_config::McpServerEnvVar::name)
        .filter(|name| !ra_config::shell_environment::is_non_inheritable_env_var(name))
    {
        if let Some(value) = std::env::var_os(var) {
            values.insert(var.to_owned(), value.to_string_lossy().into_owned());
        }
    }
    for name in CUSTOM_CA_ENV_KEYS {
        let Some(value) = std::env::var_os(name) else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        let value = std::path::absolute(value).map_err(|error| {
            Error::config("failed to resolve a CA bundle path").with_source(error)
        })?;
        if cfg!(windows) {
            values.retain(|key: &String, _| !key.eq_ignore_ascii_case(name));
        }
        values.insert(name.to_owned(), value.to_string_lossy().into_owned());
    }
    for (name, value) in env.into_iter().flatten() {
        if cfg!(windows)
            || CUSTOM_CA_ENV_KEYS
                .iter()
                .any(|ca_name| ca_name.eq_ignore_ascii_case(name))
        {
            values.retain(|key, _| !key.eq_ignore_ascii_case(name));
        }
        values.insert(name.clone(), value.clone());
    }
    values.retain(|name, _| !ra_config::shell_environment::is_non_inheritable_env_var(name));
    Ok(values)
}

/// Static headers, then non-empty values read from the named environment variables.
fn http_headers_with_env(
    http_headers: Option<&std::collections::HashMap<String, String>>,
    env_http_headers: Option<&std::collections::HashMap<String, String>>,
) -> BTreeMap<String, String> {
    let mut headers = http_headers
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect::<BTreeMap<_, _>>();
    for (name, env_var) in env_http_headers.into_iter().flatten() {
        if let Ok(value) = std::env::var(env_var)
            && !value.trim().is_empty()
        {
            headers.insert(name.clone(), value);
        }
    }
    headers
}

/// A digest of the fields whose change requires a new connection in the source.
///
/// With stored OAuth active, the source also compares the store policy, refresh owner and the
/// configured client ID and secret; callback settings only affect a later login. The stored
/// credentials themselves are compared at reuse time against the live connection's credentials.
fn connection_identity(
    server: &ResolvedMcpServer,
    context: &McpRegistrationContext<'_>,
    environment: Option<&Arc<ra_executor::Environment>>,
    elicitation_enabled: bool,
    oauth: Option<&RegistrationOAuth>,
) -> String {
    let config = server.config();
    let host_plugin_root = match server.source() {
        McpServerSource::Plugin(plugin) => plugin.host_root().map(ToString::to_string),
        McpServerSource::SelectedPlugin(_)
        | McpServerSource::Config
        | McpServerSource::Compatibility { .. }
        | McpServerSource::Extension { .. } => None,
    };
    let local_stdio_fallback_cwd = matches!(
        config.transport,
        McpServerTransportConfig::Stdio { cwd: None, .. }
            | McpServerTransportConfig::StreamableHttp {
                http_headers_helper: Some(_),
                ..
            }
    )
    .then(|| context.local_process_cwd.to_string_lossy().into_owned());
    let referenced_environment_variables = match server.credential_policy() {
        McpCredentialPolicy::HostFallbackAllowed => referenced_environment_variables(config),
        McpCredentialPolicy::ExecutorOnly => Vec::new(),
    };
    // Both connection reuse and catalog sharing depend on the capabilities sent at initialize.
    // A new callback with the same capabilities does not require a new handshake.
    let identity = serde_json::json!({
        "elicitation": elicitation_enabled,
        "extensions": context.extensions.filter(|extensions| !extensions.is_empty()),
        "auth": config.auth,
        "credential_policy": format!("{:?}", server.credential_policy()),
        "transport": config.transport,
        "environment_id": config.environment_id,
        "environment_instance": environment.map(|env| Arc::as_ptr(env).addr()),
        "host_plugin_root": host_plugin_root,
        "local_stdio_fallback_cwd": local_stdio_fallback_cwd,
        "referenced_environment_variables": referenced_environment_variables,
        "agent_plugin": server.source().is_agent_plugin(),
        "oauth": oauth.map(|oauth| serde_json::json!({
            "home": oauth.policy.home().as_os_str().as_encoded_bytes(),
            "store_mode": format!("{:?}", oauth.policy.store_mode()),
            "keyring_backend_kind": format!("{:?}", oauth.policy.keyring_backend_kind()),
            "refresh_mode": format!("{:?}", oauth.policy.refresh_mode()),
            "client_id": config.oauth.as_ref().and_then(|oauth| oauth.client_id.as_deref()),
            "client_secret": config
                .oauth
                .as_ref()
                .and_then(|oauth| oauth.client_secret.as_deref().map(String::as_str)),
        })),
    });
    let digest = Sha256::digest(identity.to_string().as_bytes());
    digest
        .iter()
        .fold(String::with_capacity(digest.len() * 2), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

fn referenced_environment_variables(config: &ConfiguredServer) -> Vec<(String, Option<String>)> {
    let mut names = match &config.transport {
        McpServerTransportConfig::Stdio { env_vars, .. } => env_vars
            .iter()
            .filter(|env_var| !env_var.is_remote_source())
            .map(|env_var| env_var.name().to_string())
            .collect::<Vec<_>>(),
        McpServerTransportConfig::StreamableHttp {
            bearer_token_env_var,
            env_http_headers,
            ..
        } => bearer_token_env_var
            .iter()
            .filter(|name| config.is_local_environment() || std::env::var_os(name).is_some())
            .chain(env_http_headers.iter().flat_map(|headers| headers.values()))
            .cloned()
            .collect(),
    };
    names.sort();
    names.dedup();
    names
        .into_iter()
        .map(|name| {
            let value =
                std::env::var_os(&name).map(|value: OsString| value.to_string_lossy().into_owned());
            (name, value)
        })
        .collect()
}
