//! MCP over `http` with a per-session bearer header: the transport ACP v2
//! keeps after MCP-over-ACP leaves the baseline (plan Step 9, R#36).

use crate::support;

use support::{Places, Plan, Reply, Stub, permission_host as host, text, tool_call};

#[test]
fn acp_mcp_http_bearer_header_reaches_the_loopback_server_through_egress() {
    // catches: the per-session Authorization header dropped between session
    // admission and the wire, or a loopback MCP server refused by egress or
    // by the foreign-call authority, so the replacement for MCP-over-ACP
    // cannot authenticate to the host's MCP endpoint.
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[permissions]\nallow = [\"tool(tuicommander/search_tools)\"]\n\n[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    )
    .expect("isolated profile configuration");
    let stub = Stub::start_mcp_tool(Plan {
        completions: vec![
            Reply::Sse(tool_call("mcp-bearer", "search_tools", "{}")),
            Reply::Sse(text("search done")),
        ],
        ..Plan::default()
    });
    let mut host = host(&places, &stub);
    host.initialize();
    let opened = host.request(
        "session/new",
        serde_json::json!({
            "cwd": places.workspace_path(),
            "mcpServers": [{
                "type": "http",
                "name": "tuicommander",
                "url": format!("http://{}/mcp", stub.address),
                "headers": [{"name": "Authorization", "value": "Bearer session-token"}],
            }],
        }),
    );
    let session = opened["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("the http MCP session was not opened: {opened}"))
        .to_owned();
    let id = host.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session,
            "prompt": [{"type": "text", "text": "Search the tools"}],
        }),
    );
    let mut updates = Vec::new();
    let finished = loop {
        let frame = host.read_frame();
        assert_ne!(
            frame["method"], "session/request_permission",
            "the configured tool rule did not cover the MCP call: {frame}"
        );
        if frame["id"].as_u64() == Some(id) {
            break frame;
        }
        updates.push(frame);
    };
    assert!(finished["result"].is_object(), "{finished}");
    host.finish();

    let mcp: Vec<_> = stub
        .requests()
        .into_iter()
        .filter(|request| request.path == "/mcp")
        .collect();
    assert!(
        !mcp.is_empty(),
        "no MCP request reached the loopback server"
    );
    for request in &mcp {
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer session-token"),
            "an MCP request reached the server without the session bearer: {}",
            request.body
        );
    }
    let report = serde_json::to_string(&updates).expect("ACP updates");
    let calls = mcp
        .iter()
        .filter(|request| {
            serde_json::from_str::<serde_json::Value>(&request.body)
                .is_ok_and(|body| body["method"] == "tools/call")
        })
        .count();
    assert!(
        calls == 1 || report.contains("native resume key is unavailable"),
        "the permitted MCP call neither reached the server nor reported why: {report}"
    );
}
