use ra_mcp_protocol::{
    McpAuthState, McpAuthStatus, McpLoginRequirement, McpServerConnectionStatus,
    McpServerStartupFailureReason, McpServerStatus, McpStartupFailureReason, McpStartupStatus,
};
use serde_json::{json, to_value};

#[test]
fn one_status_keeps_both_inventory_and_startup_wire_contracts() {
    let status = McpServerStatus::new("docs", McpServerConnectionStatus::AuthenticationRequired)
        .with_auth_status(McpAuthState::LoggedOut(McpLoginRequirement::Reauthentication).into())
        .with_startup_error("login required")
        .with_startup_failure_reason(McpServerStartupFailureReason::ReauthenticationRequired);

    let inventory = to_value(&status).unwrap();
    assert_eq!(inventory["runtimeStatus"], "authenticationRequired");
    assert_eq!(inventory["authStatus"], "notLoggedIn");
    assert!(inventory.get("startupError").is_none());
    assert!(inventory.get("startupFailureReason").is_none());
    assert_eq!(status.auth_status(), McpAuthStatus::NotLoggedIn);
    assert_eq!(
        to_value(status.startup_status()).unwrap(),
        json!({"state":"failed","error":"login required","reason":"reauthentication_required"})
    );
    assert_eq!(
        status.startup_status(),
        Some(McpStartupStatus::Failed {
            error: "login required".into(),
            reason: Some(McpStartupFailureReason::ReauthenticationRequired)
        })
    );
}
