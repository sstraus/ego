#![cfg(unix)]

//! One model call reaches a collapsed inner tool over HTTP: ego fetches and
//! checks the inner schema itself, and only the tool result reaches the model.

use crate::support;

use serde_json::Value;
use support::{COLLAPSED_SCHEMA_MARKER, Ego, Plan, Reply, Stub, text, tool_call};

fn dispatch(arguments: &str) -> (support::Finished, Vec<Value>, Vec<Value>) {
    let stub = Stub::start_mcp_collapsed(Plan {
        completions: vec![
            Reply::Sse(tool_call("mail", "call_tool", arguments)),
            Reply::Sse(text("MAIL-DONE")),
        ],
        ..Plan::default()
    });
    let ego = Ego::against(&stub).args([
        "--model",
        "ollama/qwen3",
        "--mode",
        "yolo",
        "--sandbox",
        "off",
        "--output",
        "jsonl",
    ]);
    let selector = ego.file(
        "mcp.json",
        &serde_json::json!({
            "name": "tuic",
            "transport": "http",
            "url": format!("http://{}/mcp", stub.address),
            "auth": "none",
            "allow_insecure_loopback": true
        })
        .to_string(),
    );
    let finished = ego
        .arg("--mcp")
        .arg(&format!("@{}", selector.display()))
        .arg("Send the peer a mail")
        .run();
    let calls = stub
        .requests()
        .iter()
        .filter(|request| request.path == "/mcp")
        .filter_map(|request| serde_json::from_str::<Value>(&request.body).ok())
        .filter(|body| body["method"] == "tools/call")
        .map(|body| body["params"].clone())
        .collect();
    (finished, stub.generations(), calls)
}

fn tool_message(generations: &[Value]) -> String {
    generations.last().expect("final generation")["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "mail")
        .and_then(|message| message["content"].as_str())
        .expect("tool result text")
        .to_owned()
}

/// Catches: an unadmitted inner tool still needs a model-visible lookup, or
/// the fetched definition lands in the model context.
#[test]
fn one_call_tool_reaches_an_unadmitted_inner_tool_without_schema_bytes_in_context() {
    let (finished, generations, calls) = dispatch(
        r#"{"tool_name":"agent","arguments":{"action":"send","to":"tuico-5","message":"done"}}"#,
    );
    assert_eq!(finished.code, Some(0), "{finished:?}");
    assert_eq!(
        generations.len(),
        2,
        "one tool call, one answer: {generations:?}"
    );
    assert_eq!(tool_message(&generations), "mail-delivered");
    assert!(
        !format!("{generations:?}").contains(COLLAPSED_SCHEMA_MARKER),
        "the inner schema reached the model: {generations:?}"
    );
    let names: Vec<_> = calls.iter().map(|call| call["name"].clone()).collect();
    assert_eq!(names, ["get_tool_schema", "call_tool"], "{calls:?}");
}

/// Catches: the hidden lookup bypasses argument validation, so an invalid
/// dispatch reaches the server.
#[test]
fn invalid_arguments_still_fail_with_the_validator_error_and_send_no_dispatch() {
    let (finished, generations, calls) =
        dispatch(r#"{"tool_name":"agent","arguments":{"action":"send","to":7,"message":"done"}}"#);
    assert_eq!(finished.code, Some(0), "{finished:?}");
    let message = tool_message(&generations);
    assert!(
        message
            .contains("invalid arguments for MCP tool `agent`: /to: 7 is not of type \"string\""),
        "{message}"
    );
    assert!(message.contains("The request was not sent"), "{message}");
    let names: Vec<_> = calls.iter().map(|call| call["name"].clone()).collect();
    assert_eq!(names, ["get_tool_schema"], "{calls:?}");
}
