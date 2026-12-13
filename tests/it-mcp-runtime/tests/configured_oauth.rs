use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
};
use ra_config::{AuthKeyringBackendKind, McpServerConfig, OAuthCredentialsStoreMode};
use ra_http::{HttpClientFactory, OutboundProxyPolicy};
use ra_mcp::{
    McpServerRegistration, ResolvedMcpCatalog,
    approval::RequireApprovalSetting,
    client::{ElicitationResponse, SendElicitation},
    oauth::{McpOAuthRefreshMode, StoredOAuthTokens, WrappedOAuthTokenResponse, save_oauth_tokens},
    rmcp::model::ElicitationAction,
    tool::McpDiscoveryOptions,
};
use ra_mcp_runtime::{
    McpRegistrationContext, McpRuntime, OAuthConnectionPolicy,
    status::{McpAuthStatus, McpConnectionStatus},
};
use serde_json::{Value, json};

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

type Handshakes = Arc<Mutex<Vec<Value>>>;

#[tokio::test]
async fn configured_oauth_connects_through_the_shared_runtime() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let handshakes = Handshakes::default();
    let app = Router::new()
        .route("/mcp", any(mcp))
        .with_state(handshakes.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let home = tempfile::tempdir().unwrap();
    let store = OAuthCredentialsStoreMode::File;
    let keyring = AuthKeyringBackendKind::Direct;
    let name = "docs";
    save_oauth_tokens(
        home.path(),
        name,
        &StoredOAuthTokens {
            server_name: name.into(),
            url: url.clone(),
            issuer: Some(url.clone()),
            client_id: "test-client".into(),
            token_response: WrappedOAuthTokenResponse(oauth2::StandardTokenResponse::new(
                oauth2::AccessToken::new("test-access".into()),
                oauth2::basic::BasicTokenType::Bearer,
                Default::default(),
            )),
            expires_at: None,
        },
        store,
        keyring,
    )
    .await
    .unwrap();

    let config: McpServerConfig = serde_json::from_value(json!({
        "url": url,
        "startup_timeout_sec": 5,
    }))
    .unwrap();
    let mut catalog = ResolvedMcpCatalog::builder();
    catalog.register(McpServerRegistration::from_config(name.into(), config));
    let catalog = catalog.build();
    let policy = OAuthConnectionPolicy::new(
        home.path().into(),
        store,
        keyring,
        McpOAuthRefreshMode::Legacy,
    );
    let http = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
    let context = McpRegistrationContext::new(home.path(), &http).with_oauth(&policy);
    let register = |context: &McpRegistrationContext<'_>, sender| {
        context
            .register(
                name,
                catalog.server(name).unwrap(),
                RequireApprovalSetting::Never,
                sender,
            )
            .unwrap()
    };
    let runtime =
        McpRuntime::new(vec![register(&context, None)], McpDiscoveryOptions::new()).unwrap();
    let connected = runtime.connect_all().await.unwrap();
    assert_eq!(
        connected[0].runtime_status(),
        Some(McpConnectionStatus::Connected)
    );
    let inventory = runtime.inventory(name, false).await;
    assert_eq!(inventory.auth_status(), McpAuthStatus::OAuth);
    assert!(serde_json::to_value(inventory).unwrap()["tools"]["echo"].is_object());
    let extensions = BTreeMap::from([("example/feature".to_owned(), json!({}))]);
    let extended = McpRegistrationContext::new(home.path(), &http)
        .with_oauth(&policy)
        .with_extensions(&extensions);
    for (enabled, expected) in [(false, 2), (true, 3), (true, 3), (false, 4)] {
        let sender = enabled.then(|| -> SendElicitation {
            Arc::new(|_| Box::pin(async { ElicitationResponse::new(ElicitationAction::Decline) }))
        });
        runtime
            .replace_mcp_servers(vec![register(&extended, sender)])
            .await
            .unwrap();
        runtime.connect_all().await.unwrap();
        let seen = handshakes.lock().unwrap();
        assert_eq!(seen.len(), expected);
        let capabilities = seen.last().unwrap();
        assert_eq!(capabilities["extensions"]["example/feature"], json!({}));
        assert_eq!(capabilities["elicitation"].is_object(), enabled);
    }
    runtime.shutdown().await.unwrap();
    server.abort();
}

async fn mcp(
    State(handshakes): State<Handshakes>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        != Some("Bearer test-access")
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match method {
        Method::GET => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
        Method::DELETE => return StatusCode::OK.into_response(),
        _ => {}
    }
    let request: Value = serde_json::from_slice(&body).unwrap();
    let result = match request["method"].as_str().unwrap_or_default() {
        "initialize" => {
            handshakes
                .lock()
                .unwrap()
                .push(request["params"]["capabilities"].clone());
            json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}},
            "serverInfo":{"name":"configured-oauth","version":"1"}})
        }
        "tools/list" => json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
        "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
        _ => json!({}),
    };
    Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result})).into_response()
}
