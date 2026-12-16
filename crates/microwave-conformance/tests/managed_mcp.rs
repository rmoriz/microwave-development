//! Managed MCP pilot suite: auth, initialize, tools, secret rotation and restart.

use microwave_conformance::{unique_name, HarnessError, ManagedServer, McpClient};
use serde_json::{json, Value};

fn initialize_jsonrpc() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "microwave-conformance", "version": "0.1" }
        }
    })
}

fn tool_text(result: &Value) -> String {
    result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| content.first())
        .and_then(|part| part.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("tool result is missing content[0].text: {result}"))
        .to_string()
}

#[expect(
    clippy::too_many_lines,
    reason = "one linear end-to-end MCP lifecycle: auth, secret rotation, tool calls and restart"
)]
#[tokio::test(flavor = "multi_thread")]
async fn mcp_secret_rotation_and_restart_flow() {
    let org_name = unique_name("mcp");
    let token1 = "token-one";
    let token2 = "token-two";

    // No inline token, so the server must read the token from the `mcp`
    // secret group on every request.
    let mut server = ManagedServer::start(|c| {
        c.set_bool("mcp.enabled", true);
        c.set_str(
            &format!("mcp.organizations.{org_name}.principal"),
            "pivotal",
        );
    })
    .await
    .unwrap();

    server.world().create_org(&org_name).await.unwrap();

    let wrong = McpClient::new(server.base_url(), &org_name, "wrong");
    let response = wrong.post_raw(&initialize_jsonrpc()).await.unwrap();
    assert_eq!(response.status, 401);
    let www_authenticate = response
        .headers
        .get("www-authenticate")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        www_authenticate.contains("Bearer"),
        "www-authenticate header: {www_authenticate:?}"
    );

    server
        .ctl()
        .set_secret("mcp", &org_name, token1)
        .await
        .unwrap();

    let client1 = McpClient::new(server.base_url(), &org_name, token1);
    let initialized = client1.initialize().await.unwrap();
    assert!(initialized.is_object(), "initialize result: {initialized}");
    assert!(
        initialized.get("serverInfo").is_some(),
        "initialize result: {initialized}"
    );

    let tools = client1.list_tools().await.unwrap();
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    assert!(names.contains(&"list_nodes"), "tools: {names:?}");
    assert!(names.contains(&"create_node"), "tools: {names:?}");

    let created = client1
        .call_tool(
            "create_node",
            json!({"name": "web1", "environment": "_default"}),
        )
        .await
        .unwrap();
    assert_ne!(
        created.get("isError"),
        Some(&Value::Bool(true)),
        "create_node result: {created}"
    );

    let signed = server
        .world()
        .superuser()
        .get(&format!("/organizations/{org_name}/nodes/web1"))
        .await
        .unwrap();
    assert_eq!(
        signed.status,
        200,
        "signed node GET failed: {}",
        signed.text().unwrap_or_default()
    );

    let listed = client1
        .call_tool("list_nodes", json!({"query": "web"}))
        .await
        .unwrap();
    assert_ne!(
        listed.get("isError"),
        Some(&Value::Bool(true)),
        "list_nodes result: {listed}"
    );
    let listed_text = tool_text(&listed);
    assert!(
        listed_text.contains("web1"),
        "list_nodes text: {listed_text}"
    );

    server
        .ctl()
        .set_secret("mcp", &org_name, token2)
        .await
        .unwrap();

    let error = client1
        .initialize()
        .await
        .expect_err("token1 must be rejected after rotation");
    let message = match error {
        HarnessError::Protocol(message) | HarnessError::Server(message) => message,
        other => panic!("expected HarnessError::Protocol or Server, got {other:?}"),
    };
    assert!(message.contains("401"), "error message: {message}");

    let client2 = McpClient::new(server.base_url(), &org_name, token2);
    let initialized = client2.initialize().await.unwrap();
    assert!(initialized.is_object(), "initialize result: {initialized}");

    server.restart().await.unwrap();

    let initialized = client2.initialize().await.unwrap();
    assert!(initialized.is_object(), "initialize result: {initialized}");
}
