// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
//! Resolves published OAuth metadata through RMCP and the product's HTTP adapter.
//! The caller supplies network policy and an overall discovery deadline.

use std::sync::Arc;

use anyhow::Result;
use http::HeaderMap;
use ra_executor::HttpClient;
use rmcp::transport::AuthorizationManager;
use rmcp::transport::auth::AuthError;
use rmcp::transport::auth::AuthorizationMetadata;
use rmcp::transport::auth::AuthorizationMetadataResolution;
use tracing::instrument::WithSubscriber;

use super::http_client::OAuthHttpClientAdapter;
use super::http_client::StreamableHttpRedirectMode;

/// Discovers published authorization-server metadata with browser and token endpoints.
///
/// Returns `Ok(None)` when RMCP finds no usable document, for example when a
/// direct issuer publishes only device and token endpoints. Discards synthesized
/// legacy endpoints and propagates discovery errors.
pub async fn discover_authorization_metadata(
    url: &str,
    http_client: Arc<dyn HttpClient>,
) -> Result<Option<AuthorizationMetadata>> {
    let client = OAuthHttpClientAdapter::new_with_redirect_mode(
        http_client,
        HeaderMap::new(),
        url,
        /*has_configured_headers*/ false,
        StreamableHttpRedirectMode::Legacy,
    )?;
    let manager = AuthorizationManager::new_with_oauth_http_client(url, Arc::new(client)).await?;
    match resolve_metadata(&manager).await {
        Ok(resolution) if !resolution.source.is_discovered() => Ok(None),
        Ok(resolution) => Ok(Some(resolution.metadata)),
        Err(AuthError::NoAuthorizationSupport) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// RMCP logs raw metadata URLs and upstream challenge values. Keep discovery's diagnostics
/// at the product boundary, where both can be omitted without changing the returned error.
pub(super) async fn resolve_metadata(
    manager: &AuthorizationManager,
) -> Result<AuthorizationMetadataResolution, AuthError> {
    manager
        .resolve_metadata()
        .with_subscriber(tracing::subscriber::NoSubscriber::default())
        .await
}
