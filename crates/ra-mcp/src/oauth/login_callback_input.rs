// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Accepts a pasted OAuth redirect without navigating to it. The prepared callback address is
//! checked before the existing OAuth flow validates state/issuer and exchanges the code.
#![allow(
    clippy::implicit_hasher,
    reason = "Preserve the source's public login signatures."
)]

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use ra_config::AuthKeyringBackendKind;
use ra_config::McpServerOAuthConfig;
use ra_config::OAuthCredentialsStoreMode;
use ra_executor::HttpClient;
use tokio::time::timeout;
use url::Url;

use super::CallbackResult;
use super::McpOAuthClientRegistration;
use super::OAuthCallbackSettings;
use super::OAuthHttpContext;
use super::OAuthLoginRequest;
use super::OAuthLoginStore;
use super::OAuthProviderError;
use super::OauthCallbackResult;
use super::OauthLoginFlow;
use super::StreamableHttpRedirectMode;
use super::save_oauth_tokens;

/// Runs MCP OAuth without opening a browser, accepting either the HTTP callback or a full
/// redirect URL returned by `read_callback`. The reader receives the authorization URL and must
/// release terminal state when its future is dropped (callback or timeout).
///
/// # Errors
///
/// Fails when the login cannot be prepared, the pasted URL does not belong to this login, the
/// callback times out or fails, or the credentials cannot be saved.
#[expect(
    clippy::too_many_arguments,
    reason = "Keeps the source's login entry parameters, adding the product home."
)]
pub async fn perform_oauth_login_with_callback_input<F>(
    home: &Path,
    server_name: &str,
    server_url: &str,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    http_headers: Option<HashMap<String, String>>,
    env_http_headers: Option<HashMap<String, String>>,
    scopes: &[String],
    oauth_config: Option<&McpServerOAuthConfig>,
    client_registration: McpOAuthClientRegistration,
    oauth_resource: Option<&str>,
    callback_port: Option<u16>,
    callback_url: Option<&str>,
    global_callback_url: Option<&str>,
    http_client: Arc<dyn HttpClient>,
    read_callback: impl FnOnce(String) -> F,
) -> Result<()>
where
    F: Future<Output = Result<String>>,
{
    let store = OAuthLoginStore {
        home: home.to_path_buf(),
        store_mode,
        keyring_backend_kind,
    };
    let mut flow = OauthLoginFlow::new(
        &store,
        server_name,
        server_url,
        OAuthHttpContext {
            http_headers,
            env_http_headers,
            http_client,
            redirect_mode: StreamableHttpRedirectMode::Legacy,
            helper_exchange: None,
        },
        OAuthLoginRequest {
            scopes,
            oauth_config,
            client_registration,
            oauth_resource,
        },
        OAuthCallbackSettings {
            callback_port,
            callback_url,
            global_callback_url,
        },
        /*launch_browser*/ false,
        /*timeout_secs*/ None,
    )
    .await?;
    let authorization_url = flow.authorization_url();
    let callback = timeout(flow.timeout, async {
        tokio::select! {
            callback = &mut flow.rx => callback.context("OAuth callback was cancelled"),
            input = read_callback(authorization_url.clone()) => {
                parse_callback_url(&input?, &flow.redirect_uri, &authorization_url)
            }
        }
    })
    .await
    .context("timed out waiting for OAuth callback")??;
    // RMCP's issuer-mismatch error includes the received value. Reject it here without echoing
    // any part of a pasted callback into terminal diagnostics.
    if let CallbackResult::Success(callback) = &callback
        && callback
            .issuer
            .as_deref()
            .is_some_and(|issuer| Some(issuer) != flow.authorization_server_issuer.as_deref())
    {
        bail!("OAuth callback issuer does not match this login");
    }
    let stored = flow.complete_callback(callback).await?;
    save_oauth_tokens(
        &store.home,
        server_name,
        &stored,
        store.store_mode,
        store.keyring_backend_kind,
    )
    .await
}

fn parse_callback_url(
    input: &str,
    redirect_uri: &str,
    authorization_url: &str,
) -> Result<CallbackResult> {
    if input.len() > 64 * 1024 {
        bail!("OAuth callback URL exceeds 64 KiB");
    }
    let mut callback = Url::parse(input.trim()).context("Invalid OAuth callback URL")?;
    let mut expected = Url::parse(redirect_uri).context("Invalid OAuth redirect URI")?;
    if callback.fragment().is_some()
        || !callback.username().is_empty()
        || callback.password().is_some()
    {
        bail!("OAuth callback URL must not contain credentials or a fragment");
    }
    let mut response_params: Vec<_> = callback.query_pairs().into_owned().collect();
    // Configured redirect query parameters must survive unchanged. OAuth response parameters are
    // appended by the authorization server, not part of that address.
    let expected_params: Vec<_> = expected.query_pairs().into_owned().collect();
    for expected_param in &expected_params {
        let position = response_params
            .iter()
            .position(|param| param == expected_param)
            .ok_or_else(|| {
                anyhow!("OAuth callback URL does not match this login's redirect URI")
            })?;
        response_params.remove(position);
    }
    if response_params
        .iter()
        .any(|(name, _)| expected_params.iter().any(|(key, _)| key == name))
    {
        bail!("OAuth callback URL changes this login's redirect query parameters");
    }
    callback.set_query(/*query*/ None);
    expected.set_query(/*query*/ None);
    if callback != expected {
        bail!("OAuth callback URL does not match this login's redirect URI");
    }

    let mut params = HashMap::new();
    for (name, value) in response_params {
        if params.insert(name, value).is_some() {
            bail!("OAuth callback URL contains duplicate parameters");
        }
    }
    let state = params
        .remove("state")
        .filter(|state| !state.is_empty())
        .ok_or_else(|| anyhow!("OAuth callback URL is missing state"))?;
    if params.contains_key("error") {
        if params.contains_key("code") {
            bail!("OAuth callback URL contains both a code and an error");
        }
        let authorization = Url::parse(authorization_url)?;
        if !authorization
            .query_pairs()
            .any(|(key, value)| key == "state" && value == state)
        {
            bail!("OAuth callback state does not match this login");
        }
        // Do not print arbitrary pasted error descriptions or other callback values.
        return Ok(CallbackResult::Error(OAuthProviderError::new(
            /*error*/ None, /*error_description*/ None,
        )));
    }
    let code = params
        .remove("code")
        .filter(|code| !code.is_empty())
        .ok_or_else(|| anyhow!("OAuth callback URL is missing an authorization code"))?;
    Ok(CallbackResult::Success(OauthCallbackResult {
        code,
        state,
        issuer: params.remove("iss"),
    }))
}

#[cfg(feature = "test-api")]
pub(super) mod test_api {
    #![allow(missing_docs, reason = "Test-only access to pasted callback parsing.")]

    /// A parsed pasted callback: `Ok(Ok((code, state, issuer)))` or `Ok(Err(provider error))`.
    #[allow(
        clippy::type_complexity,
        clippy::missing_errors_doc,
        reason = "Mirrors the private callback result."
    )]
    pub fn parse_callback_url(
        input: &str,
        redirect_uri: &str,
        authorization_url: &str,
    ) -> anyhow::Result<std::result::Result<(String, String, Option<String>), String>> {
        Ok(
            match super::parse_callback_url(input, redirect_uri, authorization_url)? {
                super::CallbackResult::Success(callback) => {
                    Ok((callback.code, callback.state, callback.issuer))
                }
                super::CallbackResult::Error(error) => Err(error.to_string()),
            },
        )
    }
}
