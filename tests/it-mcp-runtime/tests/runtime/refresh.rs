// Adapted from openai/codex (Apache-2.0) @ e58bf8f5233b51e7cd1679d947e3028c1ed91b06, modified.
use super::*;
use ra_mcp_runtime::status::McpStartupStatus;

fn registration(server: &Arc<Probe>, identity: &str) -> McpServerConfig {
    McpServerConfig::new(server.clone()).with_connection_identity(identity)
}

#[tokio::test]
async fn an_unpublished_refresh_leaves_the_current_connection_available_for_retry() {
    let original = Probe::new("docs");
    let current = McpRuntime::new(
        vec![registration(&original, "old")],
        McpDiscoveryOptions::new(),
    )
    .unwrap();
    current.connect_all().await.unwrap();

    let replacement = Probe::new("docs");
    let plan = || RuntimeMcpPlan {
        servers: vec![registration(&replacement, "new")],
        ..RuntimeMcpPlan::default()
    };
    assert!(
        !current
            .replace_mcp_servers_with(plan(), |_| false)
            .await
            .unwrap()
    );
    assert!(original.current_client().is_ok());
    assert_eq!(replacement.connects.load(Ordering::SeqCst), 0);

    assert!(
        current
            .replace_mcp_servers_with(plan(), |publish| {
                publish();
                true
            })
            .await
            .unwrap()
    );
    assert!(original.current_client().is_err());
    current.connect_all().await.unwrap();
    assert!(replacement.current_client().is_ok());
    current.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_clean_refresh_keeps_the_connection_and_replacement_cancels_discovery() {
    let original = Probe::new("docs");
    let runtime = McpRuntime::new(
        vec![registration(&original, "first")],
        McpDiscoveryOptions::new(),
    )
    .unwrap();
    runtime.connect_all().await.unwrap();
    runtime
        .replace_mcp_servers(vec![registration(&original, "first")])
        .await
        .unwrap();
    assert_eq!(original.connects.load(Ordering::SeqCst), 1);
    assert_eq!(original.cleanups.load(Ordering::SeqCst), 0);
    assert_eq!(
        runtime.get_mcp_status()[0].startup_status(),
        Some(McpStartupStatus::Ready)
    );

    original
        .inventory_gate
        .blocked
        .store(true, Ordering::SeqCst);
    let discovery = tokio::spawn({
        let runtime = Arc::clone(&runtime);
        async move { names(&runtime).await }
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        original.inventory_gate.started.notified(),
    )
    .await
    .unwrap();

    let replacement = Probe::new("docs");
    runtime
        .replace_mcp_servers(vec![registration(&replacement, "second")])
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), discovery)
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    assert!(original.current_client().is_err());
    runtime.shutdown().await.unwrap();
}
