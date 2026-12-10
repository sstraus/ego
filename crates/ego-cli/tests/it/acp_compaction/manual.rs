use super::*;

// Catches the explicit ACP request ignoring the same veto as the CLI.
#[test]
fn cold_compaction_acp_honors_the_pre_hook_veto() {
    let places = Places::new();
    let (mut host, stub, session) = host(
        &places,
        vec![
            Reply::Sse(text("source answer")),
            Reply::Sse(text(CHECKPOINT)),
        ],
    );
    let (first, _) = prompt(&mut host, &session, "Seed the session");
    assert_eq!(first["result"]["stopReason"], "end_turn", "{first}");
    let path = places.home_path().join("config.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    std::fs::write(path, format!("{config}\n[permissions]\nallow = ['exec(bash *)']\n[[hooks]]\nevent = 'PreCompact'\n[hooks.handler]\ntype = 'command'\nshell = 'bash'\ncommand = 'exit 2'\n")).unwrap();
    let compacted = host.request(
        "_it.straus.ego/compact",
        serde_json::json!({"v": 1, "sessionId": session,
            "requestId": "0193a7d0-0000-7000-8000-000000001270"}),
    );
    assert!(
        compacted["error"]["data"]
            .as_str()
            .unwrap_or_default()
            .contains("PreCompact"),
        "{compacted}"
    );
    assert_eq!(stub.generations().len(), 1);
    host.finish();
}

// Catches MCP taking its own compact path around the shared blocking lifecycle.
#[test]
fn cold_compaction_mcp_honors_the_pre_hook_veto() {
    use serde_json::json;
    use std::time::{Duration, Instant};

    let places = Places::new();
    let stub = Stub::start(Plan {
        completions: vec![
            measured_read(1_000),
            provider_overflow(),
            Reply::Sse(text(CHECKPOINT)),
        ],
        context_length: Some(272_000),
        ..Plan::default()
    });
    places.file("notes.md", "the contents");
    let config = r#"
model = 'ollama/qwen3'
thinking = 'off'
sandbox = 'off'
budget = '1m'

[permissions]
allow = ['exec(bash *)']

[[hooks]]
event = 'PreCompact'
[hooks.handler]
type = 'command'
shell = 'bash'
command = 'exit 2'
"#;
    let ego = places.ego(&stub);
    ego.home_file("config.toml", config);
    let mut mcp = AcpHost::adopt(
        ego.subcommand("mcp-server")
            .args(["--allow-model", "ollama/qwen3"])
            .spawn_conversing(),
    );
    let initialized = mcp.request(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "compaction-test", "version": "1"}
        }),
    );
    assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
    mcp.write_frame(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let mut call = |name, arguments| {
        let reply = mcp.request("tools/call", json!({"name": name, "arguments": arguments}));
        let body = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{reply}"));
        (
            reply["result"]["isError"] == true,
            serde_json::from_str::<Value>(body).unwrap(),
        )
    };
    let (error, run) = call(
        "run",
        json!({
            "request_id": "0193a7d0-0000-7000-8000-000000002270",
            "root": places.workspace_path(),
            "prompt": "Read notes.md",
            "model": "ollama/qwen3",
            "thinking": "off"
        }),
    );
    assert!(!error, "{run}");
    let run_id = run["run_id"].as_str().expect("a run ID");
    let deadline = Instant::now() + Duration::from_secs(10);
    let settled = loop {
        let (error, status) = call("status", json!({"run_id": run_id}));
        assert!(!error, "{status}");
        if !status["settlement"].is_null() {
            break status;
        }
        assert!(Instant::now() < deadline, "{status}");
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(
        settled["settlement"]["outcome"], "context_overflow",
        "{settled}"
    );
    let (error, reply) = call(
        "compact",
        json!({
            "request_id": "0193a7d0-0000-7000-8000-000000001270",
            "run_id": run_id,
            "expected_revision": settled["revision"]
        }),
    );
    assert!(error, "{reply}");
    assert!(
        reply["error"]
            .as_str()
            .unwrap_or_default()
            .contains("PreCompact"),
        "{reply}"
    );
    assert_eq!(stub.generations().len(), 2, "veto prevents summarization");
    mcp.finish();
}
