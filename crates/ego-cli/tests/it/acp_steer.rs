//! Durable steering at the ACP host boundary.
use crate::support;
use support::{AcpHost, Ego, Places, Plan, Reply, Stub, text, tool_call};

fn host(places: &Places, stub: &Stub) -> AcpHost {
    std::fs::write(
        places.home_path().join("config.toml"),
        format!(
            "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"{}\"\nmode = \"default\"\n",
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
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
const STEER_TEXT: &str = "Use this screenshot";

fn image(data: &str) -> serde_json::Value {
    serde_json::json!({"type":"image", "mimeType":"image/png", "data":data})
}

fn image_host(places: &Places, stub: &Stub, image_input: &str) -> AcpHost {
    let ego = Ego::at(places.home_path(), places.workspace_path(), Some(stub));
    ego.home_file("models.toml", &support::vision_model_facts(image_input));
    ego.home_file(
        "config.toml",
        &format!(
            "model = \"anthropic/fixture-vision\"\nthinking = \"off\"\nsandbox = \"{}\"\nmode = \"default\"\n",
            support::PLATFORM_SANDBOX
        ),
    );
    AcpHost::adopt(
        ego.subcommand("acp")
            .env("ANTHROPIC_API_KEY", "test-key")
            .spawn_conversing(),
    )
}

fn steer_blocks(host: &mut AcpHost, session: &str, prompt: serde_json::Value) -> serde_json::Value {
    host.request(
        "_it.straus.ego/steer",
        serde_json::json!({"v":1,"sessionId":session,"prompt":prompt}),
    )
}

fn steer(host: &mut AcpHost, session: &str) -> serde_json::Value {
    host.request(
        "_it.straus.ego/steer",
        serde_json::json!({"v":1,"sessionId":session,
        "prompt":[{"type":"text","text":"Prioritize the steering instruction"}]}),
    )
}
fn start_tool(host: &mut AcpHost, session: &str) -> (u64, serde_json::Value) {
    let id = host.send_request(
        "session/prompt",
        serde_json::json!({"sessionId":session,
        "prompt":[{"type":"text","text":"Run ls"}]}),
    );
    loop {
        let frame = host.read_frame();
        assert_ne!(frame["id"], id, "turn ended before permission: {frame}");
        if frame["method"] == "session/request_permission" {
            return (id, frame);
        }
    }
}
fn finish_turn(host: &mut AcpHost, id: u64) -> Vec<serde_json::Value> {
    let mut frames = Vec::new();
    loop {
        let frame = host.read_frame();
        if frame["id"] == id {
            assert!(frame.get("result").is_some(), "{frame}");
            return frames;
        }
        frames.push(frame);
    }
}
fn tool_stub() -> Stub {
    Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "steering-exec",
                "exec",
                r#"{"argv":["touch","permission-fixture"]}"#,
            )),
            Reply::Sse(text("finished")),
        ],
        ..Plan::default()
    })
}

// Catches: steering is held until the running tool batch's turn ends.
#[test]
fn steer_during_tool_batch_reaches_next_provider_request() {
    let places = Places::new();
    let stub = tool_stub();
    let mut host = host(&places, &stub);
    let initialized = host.initialize();
    assert_eq!(
        initialized["result"]["agentCapabilities"]["_meta"]["it.straus.ego/steer"]["method"],
        "_it.straus.ego/steer"
    );
    let session = host.new_session(places.workspace_path().to_str().unwrap());
    let (id, permission) = start_tool(&mut host, &session);
    assert_eq!(steer(&mut host, &session)["result"]["state"], "accepted");
    host.write_frame(serde_json::json!({"jsonrpc":"2.0","id":permission["id"],
        "result":{"outcome":{"outcome":"selected","optionId":"allow-once"}}}));
    let frames = finish_turn(&mut host, id);
    assert!(
        frames
            .iter()
            .any(
                |frame| frame["params"]["update"]["sessionUpdate"] == "user_message_chunk"
                    && frame["params"]["update"]["content"]["text"]
                        == "Prioritize the steering instruction"
            )
    );
    let requests = stub.requests();
    let generations: Vec<_> = requests
        .iter()
        .filter(|request| request.path.ends_with("/chat/completions"))
        .collect();
    assert_eq!(generations.len(), 2);
    let next: serde_json::Value = serde_json::from_str(&generations[1].body).unwrap();
    assert!(
        next["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "user"
                && message["content"] == "Prioritize the steering instruction")
    );
    host.finish();
}

// Catches: idle steering starts an extra turn and the host's fallback duplicates it.
#[test]
fn idle_steer_returns_not_busy_without_starting_turn() {
    let places = Places::new();
    let stub = tool_stub();
    let mut host = host(&places, &stub);
    host.initialize();
    let session = host.new_session(places.workspace_path().to_str().unwrap());
    assert_eq!(steer(&mut host, &session)["result"]["state"], "not-busy");
    assert!(
        !stub
            .requests()
            .iter()
            .any(|request| request.path.ends_with("/chat/completions"))
    );
    host.finish();
}

// Catches: the handler acknowledges text alone, or the queue splits a mixed prompt.
#[test]
fn steer_image_and_text_are_durable_and_reach_the_provider_together() {
    let places = Places::new();
    let stub = tool_stub();
    let mut host = image_host(&places, &stub, support::READS_PICTURES);
    let initialized = host.initialize();
    assert_eq!(
        initialized["result"]["agentCapabilities"]["_meta"]["it.straus.ego/steer"],
        serde_json::json!({"version":1,"method":"_it.straus.ego/steer","contentTypes":["text","image"]})
    );
    let session = host.new_session(places.workspace_path().to_str().unwrap());
    let (id, permission) = start_tool(&mut host, &session);
    let prompt = serde_json::json!([
        {"type":"text", "text":STEER_TEXT},
        image(PNG_BASE64)
    ]);
    assert_eq!(
        steer_blocks(&mut host, &session, prompt)["result"]["state"],
        "accepted"
    );
    // Admission is durable before the running tool can settle.
    let journal = std::fs::read_to_string(
        places
            .home_path()
            .join("sessions")
            .join(&session)
            .join("events.jsonl"),
    )
    .unwrap();
    let queued: Vec<_> = journal
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .map(|record| record["payload"]["event"]["kind"].clone())
        .filter(|event| event["kind"] == "PromptQueued")
        .collect();
    assert_eq!(queued.len(), 1, "{journal}");
    let event = &queued[0];
    assert_eq!(event["text"], STEER_TEXT, "{event}");
    assert_eq!(event["images"].as_array().unwrap().len(), 1, "{event}");
    assert!(
        !journal.contains(PNG_BASE64),
        "image bytes must not be in the journal"
    );
    host.write_frame(serde_json::json!({"jsonrpc":"2.0","id":permission["id"],
        "result":{"outcome":{"outcome":"selected","optionId":"allow-once"}}}));
    finish_turn(&mut host, id);
    host.finish();
    let generations = stub.generations();
    assert_eq!(generations.len(), 2);
    assert!(
        generations[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["role"] == "user"
                    && message["content"].as_array().is_some_and(|blocks| {
                        blocks.windows(2).any(|pair| {
                            pair[0]["type"] == "text"
                                && pair[0]["text"] == STEER_TEXT
                                && pair[1]["type"] == "image"
                                && pair[1]["source"]["media_type"] == "image/png"
                                && pair[1]["source"]["data"] == PNG_BASE64
                        })
                    })
            }),
        "{}",
        generations[1]
    );
}

// Catches: a rejected attachment leaves its text queued, or idle images start a turn.
#[test]
fn steer_image_rejection_does_not_queue_partial_input_and_idle_allows_fallback() {
    let places = Places::new();
    let stub = tool_stub();
    let mut host = image_host(&places, &stub, support::READS_NO_PICTURES);
    host.initialize();
    let session = host.new_session(places.workspace_path().to_str().unwrap());
    let image_only = serde_json::json!([image(PNG_BASE64)]);
    assert_eq!(
        steer_blocks(&mut host, &session, image_only)["result"]["state"],
        "not-busy"
    );
    assert!(stub.generations().is_empty());
    let (id, permission) = start_tool(&mut host, &session);
    for (attachment, reason) in [
        (image(PNG_BASE64), "does not support image"),
        (image("not base64"), "not valid base64"),
        (
            serde_json::json!({"type":"audio","mimeType":"audio/wav","data":"AA=="}),
            "only text and image",
        ),
        (
            serde_json::json!({"type":"resource_link","name":"fixture","uri":"file:///fixture"}),
            "only text and image",
        ),
    ] {
        let response = steer_blocks(
            &mut host,
            &session,
            serde_json::json!([
                {"type":"text", "text":STEER_TEXT}, attachment
            ]),
        );
        assert_eq!(response["result"]["state"], "rejected", "{response}");
        assert!(
            response["result"]["reason"]
                .as_str()
                .unwrap()
                .contains(reason),
            "{response}"
        );
    }
    host.write_frame(serde_json::json!({"jsonrpc":"2.0","id":permission["id"],
        "result":{"outcome":{"outcome":"selected","optionId":"allow-once"}}}));
    finish_turn(&mut host, id);
    host.finish();
    let generations = stub.generations();
    assert_eq!(generations.len(), 2);
    assert!(!generations[1].to_string().contains(STEER_TEXT));
    let journal = std::fs::read_to_string(
        places
            .home_path()
            .join("sessions")
            .join(&session)
            .join("events.jsonl"),
    )
    .unwrap();
    assert!(!journal.contains(STEER_TEXT), "{journal}");
}

// Catches: cancellation discards steering after acknowledging durable acceptance.
#[test]
fn cancel_after_steer_preserves_pending_text_in_durable_journal() {
    let places = Places::new();
    let stub = tool_stub();
    let mut host = host(&places, &stub);
    host.initialize();
    let session = host.new_session(places.workspace_path().to_str().unwrap());
    let (id, _) = start_tool(&mut host, &session);
    assert_eq!(steer(&mut host, &session)["result"]["state"], "accepted");
    host.write_frame(serde_json::json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}));
    finish_turn(&mut host, id);
    host.finish();
    let journal = std::fs::read_to_string(
        places
            .home_path()
            .join("sessions")
            .join(&session)
            .join("events.jsonl"),
    )
    .unwrap();
    assert!(
        journal.lines().any(|line| line.contains("PromptQueued")
            && line.contains("Prioritize the steering instruction")),
        "{journal}"
    );
    assert!(
        !journal.lines().any(|line| line.contains("UserPrompt")
            && line.contains("Prioritize the steering instruction")),
        "cancelled input was consumed: {journal}"
    );
}
