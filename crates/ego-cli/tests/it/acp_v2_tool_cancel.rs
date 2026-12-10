//! ACP v2 `tool_call/cancel` against a real turn: one exec stops, the turn
//! goes on (story 1217-67cf, R#24).
use std::time::{Duration, Instant};

use crate::support;
use support::{AcpHost, Ego, Places, Plan, Reply, Stub, text, tool_call};

fn host(places: &Places, stub: &Stub) -> AcpHost {
    std::fs::write(
        places.home_path().join("config.toml"),
        format!(
            "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"{}\"\nmode = \"yolo\"\n",
            support::PLATFORM_SANDBOX
        ),
    )
    .unwrap();
    AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(stub))
            .subcommand("acp")
            .spawn_conversing(),
    )
}

fn update(frame: &serde_json::Value) -> Option<&serde_json::Value> {
    (frame["method"] == "session/update").then(|| &frame["params"]["update"])
}

/// Send one request and return its answer, keeping every frame before it.
fn request(
    host: &mut AcpHost,
    frames: &mut Vec<serde_json::Value>,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let id = host.send_request(method, params);
    loop {
        let frame = host.read_frame();
        if frame.get("id").and_then(serde_json::Value::as_u64) == Some(id) {
            return frame;
        }
        frames.push(frame);
    }
}

// Catches: `tool_call/cancel` cancelling the whole turn (idle `cancelled`),
// leaving the exec without a final `cancelled`, or the model never learning
// that the user stopped the call.
#[test]
fn cancelling_one_exec_ends_only_that_call_and_the_turn_ends_normally() {
    let places = Places::new();
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "long-exec",
                "exec",
                if cfg!(windows) {
                    r#"{"argv":["powershell.exe","-NoProfile","-NonInteractive","-Command","Start-Sleep -Seconds 30"]}"#
                } else {
                    r#"{"argv":["sleep","30"]}"#
                },
            )),
            Reply::Sse(text("the user stopped it")),
        ],
        ..Plan::default()
    });
    let mut host = host(&places, &stub);
    let initialized = host.request(
        "initialize",
        serde_json::json!({"protocolVersion": 2, "info": {"name": "v2-test", "version": "0"}, "capabilities": {}}),
    );
    assert_eq!(initialized["result"]["protocolVersion"], 2, "{initialized}");
    let opened = host.request(
        "session/new",
        serde_json::json!({"cwd": places.workspace_path().to_str().unwrap()}),
    );
    let session = opened["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{opened}"))
        .to_owned();
    let mut frames = Vec::new();
    let prompted = request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId": session, "prompt": [{"type": "text", "text": "run it"}]}),
    );
    assert!(prompted["result"]["messageId"].is_string(), "{prompted}");
    let tool_call_id = loop {
        let started = frames.iter().filter_map(update).find(|update| {
            update["sessionUpdate"] == "tool_call_update"
                && update["capabilities"]["cancel"].is_object()
        });
        if let Some(started) = started {
            break started["toolCallId"].clone();
        }
        frames.push(host.read_frame());
    };
    // The call is announced before its process starts; until then the turn
    // refuses to cancel it, as the standard's `-32602` for a call that is not
    // cancellable yet.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let answer = request(
            &mut host,
            &mut frames,
            "tool_call/cancel",
            serde_json::json!({"sessionId": session, "toolCallId": tool_call_id}),
        );
        if answer.get("result").is_some() {
            break;
        }
        assert_eq!(answer["error"]["code"], -32602, "{answer}");
        assert!(
            Instant::now() < deadline,
            "the exec never became cancellable: {answer}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    loop {
        let frame = host.read_frame();
        let idle = update(&frame).is_some_and(|update| {
            update["sessionUpdate"] == "state_update" && update["state"] == "idle"
        });
        frames.push(frame);
        if idle {
            break;
        }
    }
    let finals: Vec<_> = frames
        .iter()
        .filter_map(update)
        .filter(|update| {
            update["sessionUpdate"] == "tool_call_update"
                && update["toolCallId"] == tool_call_id
                && update.get("status").is_some()
        })
        .collect();
    assert_eq!(finals.last().unwrap()["status"], "cancelled", "{finals:#?}");
    let states: Vec<_> = frames
        .iter()
        .filter_map(update)
        .filter(|update| update["sessionUpdate"] == "state_update")
        .collect();
    let idle = states.last().unwrap();
    assert_eq!(idle["stopReason"], "end_turn", "{states:#?}");
    assert_eq!(idle["background"], serde_json::json!([]), "{idle}");
    let generations: Vec<_> = stub
        .requests()
        .into_iter()
        .filter(|request| request.path.ends_with("/chat/completions"))
        .collect();
    assert_eq!(generations.len(), 2, "the turn went on after the cancel");
    assert!(
        generations[1]
            .body
            .contains("The user cancelled this tool call"),
        "{}",
        generations[1].body
    );
    host.finish();
}
