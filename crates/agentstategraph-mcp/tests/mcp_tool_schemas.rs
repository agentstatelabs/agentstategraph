//! What a client sees around a tool call: arguments that don't fit the
//! tool's input schema answer an error result.
//!
//! Apart from `mcp_tool_errors.rs` on purpose: its span assertions use a
//! thread-local subscriber, and a test running beside it without one would
//! register the same span callsites first, so tracing would skip them there.

use std::sync::Arc;

use agentstategraph::Repository;
use agentstategraph_mcp::server::AgentStateGraphServer;
use agentstategraph_storage::SqliteStorage;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::{RoleClient, RunningService, ServiceExt};

fn call(tool: &'static str, arguments: serde_json::Value) -> CallToolRequestParams {
    let serde_json::Value::Object(arguments) = arguments else {
        panic!("arguments are an object")
    };
    CallToolRequestParams::new(tool).with_arguments(arguments)
}

fn text(result: &CallToolResult) -> &str {
    result
        .content
        .first()
        .and_then(|content| content.as_text())
        .map(|text| text.text.as_str())
        .unwrap_or("")
}

/// Serve `repo` as `main` does, instrumented, to a client over a pipe.
async fn connect(
    repo: Arc<Repository>,
) -> (RunningService<RoleClient, ()>, tokio::task::JoinHandle<()>) {
    let (server_io, client_io) = tokio::io::duplex(1 << 20);
    let server = tokio::spawn(async move {
        let running = oxtel_rmcp::Instrumented::new(AgentStateGraphServer::new(repo))
            .with_transport("pipe")
            .serve(server_io)
            .await
            .expect("server starts");
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.expect("client connects");
    (client, server)
}

/// Arguments that don't fit a tool's input schema answer an error result the
/// model can read, as MCP 2025-11-25 asks (rmcp 3), not a JSON-RPC error.
#[tokio::test(flavor = "current_thread")]
async fn bad_arguments_are_error_results() {
    let repo = Arc::new(Repository::new(Box::new(
        SqliteStorage::in_memory().unwrap(),
    )));
    repo.init().unwrap();
    let (client, server) = connect(repo).await;

    let result = client
        .call_tool(call("agentstategraph_get", serde_json::json!({})))
        .await
        .expect("an error result, not a JSON-RPC error");
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).starts_with("failed to deserialize parameters: missing field `path`"),
        "{}",
        text(&result)
    );
    client.cancel().await.unwrap();
    server.await.unwrap();
}
