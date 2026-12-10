use serde_json::{Value, json};

use crate::support::{self, AcpHost, Ego, Places, Plan, Reply, Stub, text, tool_call};

fn connect(places: &Places, stub: &Stub) -> AcpHost {
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(stub))
            .subcommand("acp")
            .spawn_conversing(),
    );
    let initialized = host.request(
        "initialize",
        json!({"protocolVersion": 2, "info": {"name": "replay-test", "version": "0"}, "capabilities": {}}),
    );
    assert_eq!(initialized["result"]["protocolVersion"], 2, "{initialized}");
    host
}

fn updates_until(host: &mut AcpHost, done: impl Fn(&Value) -> bool) -> Vec<Value> {
    let mut updates = Vec::new();
    loop {
        let frame = host.read_frame();
        if done(&frame) {
            return updates;
        }
        if frame["method"] == "session/update" {
            updates.push(frame["params"]["update"].clone());
        }
    }
}

fn write_review(updates: &[Value], tool_id: &Value) -> (Value, Option<Value>) {
    let call = |status| {
        updates
            .iter()
            .find(|update| {
                update["sessionUpdate"] == "tool_call_update"
                    && update["toolCallId"] == *tool_id
                    && update["status"] == status
            })
            .unwrap_or_else(|| panic!("missing {status} write: {updates:#?}"))
    };
    let locations = call("pending")["locations"].clone();
    let diff = call("completed")["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|content| content["type"] == "diff")
        .cloned();
    (locations, diff)
}

// Catches: replay losing the location or diff of a completed write, or
// exposing historical execs as live terminals with cancel capabilities.
#[test]
fn v2_resume_replays_write_locations_and_diff_without_live_terminals() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        format!(
            "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"{}\"\nmode = \"yolo\"\n",
            support::PLATFORM_SANDBOX
        ),
    )
    .unwrap();
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "exec-1",
                "exec",
                if cfg!(windows) {
                    r#"{"argv":["cmd","/c","echo","hello"]}"#
                } else {
                    r#"{"argv":["echo","hello"]}"#
                },
            )),
            Reply::Sse(tool_call(
                "write-1",
                "write",
                r#"{"files":[{"path":"notes.txt","contents":"saved"}]}"#,
            )),
            Reply::Sse(text("done")),
        ],
        ..Plan::default()
    });
    let mut host = connect(&places, &stub);
    let cwd = places.workspace_path();
    let opened = host.request("session/new", json!({"cwd": cwd}));
    let session = opened["result"]["sessionId"].as_str().expect("session id");
    let prompt = host.send_request(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "write a note"}]}),
    );
    let mut live = updates_until(&mut host, |frame| {
        if frame["id"] != prompt {
            return false;
        }
        assert!(frame["result"]["messageId"].is_string(), "{frame}");
        true
    });
    live.extend(updates_until(&mut host, |frame| {
        let update = &frame["params"]["update"];
        if update["sessionUpdate"] != "state_update" || update["state"] != "idle" {
            return false;
        }
        assert_eq!(update["stopReason"], "end_turn", "{frame}");
        true
    }));
    let tool = |name| live.iter().find(|update| update["name"] == name).unwrap();
    let write_id = &tool("write")["toolCallId"];
    let exec_id = &tool("exec")["toolCallId"];
    let path = cwd.canonicalize().unwrap().join("notes.txt");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "saved");
    let expected = write_review(&live, write_id);
    assert_eq!(
        expected,
        (
            json!([{"path": path}]),
            Some(json!({"type": "diff", "changes": [{"operation": "modify", "path": path}]})),
        )
    );
    assert!(tool("exec")["capabilities"]["cancel"].is_object());
    host.finish();

    let mut host = connect(&places, &stub);
    let resume = host.send_request(
        "session/resume",
        json!({"sessionId": session, "cwd": cwd, "replayFrom": {"type": "start"}}),
    );
    let replay = updates_until(&mut host, |frame| {
        if frame["id"] != resume {
            return false;
        }
        assert!(frame.get("result").is_some(), "{frame}");
        true
    });
    assert_eq!(write_review(&replay, write_id), expected);
    assert!(
        replay
            .iter()
            .any(|update| { update["toolCallId"] == *exec_id && update["status"] == "completed" })
    );
    for update in &replay {
        assert!(!matches!(
            update["sessionUpdate"].as_str(),
            Some("terminal_update" | "terminal_output_chunk")
        ));
        if update["toolCallId"] == *exec_id {
            assert!(update["capabilities"]["cancel"].is_null(), "{update}");
            assert!(
                update["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .all(|block| block["type"] != "terminal"),
                "{update}"
            );
        }
    }
    host.finish();
}
