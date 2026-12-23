//! Story 850: an ACP prompt compacts and continues instead of stopping, and
//! the client's next prompt on the same session id reaches the successor.
//!
//! Every test runs `ego acp` as a process against the stub provider. The stub
//! reports a 272000-token window, so the 90% threshold is 244800.

use crate::support;

use serde_json::Value;
use support::{AcpHost, Ego, Places, Plan, Reply, Stub, text, tool_call};

const CHECKPOINT: &str = "# Objective\nCHECKPOINT-850-MARKER\n# Binding constraints and preferences\nNone.\n# Completed work and evidence\nRead notes.md.\n# Work in progress\nFinish the task.\n# Decisions and rationale\nNone.\n# Blockers and uncertainty\nNone.\n# Ordered next steps\nAnswer.\n# Critical references\nnotes.md";

/// A read tool call whose usage reports `prompt_tokens` of measured occupancy.
fn measured_read(prompt_tokens: u64) -> Reply {
    measured_tool(
        "read",
        "{\"files\":[{\"path\":\"notes.md\"}]}",
        prompt_tokens,
    )
}

fn measured_tool(name: &str, args: &str, prompt_tokens: u64) -> Reply {
    Reply::Sse(tool_call("call_850", name, args).replace(
        "\"prompt_tokens\":10,\"completion_tokens\":4,\"total_tokens\":14",
        &format!(
            "\"prompt_tokens\":{prompt_tokens},\"completion_tokens\":4,\"total_tokens\":{}",
            prompt_tokens + 4
        ),
    ))
}

/// The capability a client sends to accept the `_meta["it.straus.ego/compacted"]` update.
fn accepts_transitions() -> Value {
    serde_json::json!({"_meta": {"it.straus.ego/compacted": {"version": 1}}})
}

fn host(places: &Places, completions: Vec<Reply>) -> (AcpHost, Stub, String) {
    host_accepting(places, completions, accepts_transitions())
}

fn host_accepting(
    places: &Places,
    completions: Vec<Reply>,
    client_capabilities: Value,
) -> (AcpHost, Stub, String) {
    let (mut host, stub) = start_host(places, completions);
    let initialized = host.initialize_with(client_capabilities);
    assert_eq!(
        initialized["result"]["agentCapabilities"]["_meta"]["it.straus.ego/compacted"],
        serde_json::json!({"version": 1, "update": "session_info_update", "field": "_meta[it.straus.ego/compacted]"}),
        "{initialized}"
    );
    let session = host.new_session(places.workspace_path().to_str().unwrap());
    (host, stub, session)
}

fn start_host(places: &Places, completions: Vec<Reply>) -> (AcpHost, Stub) {
    let stub = Stub::start(Plan {
        completions,
        context_length: Some(272_000),
        ..Plan::default()
    });
    std::fs::write(
        places.home_path().join("config.toml"),
        format!(
            "model = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"{}\"\nmode = \"default\"\n",
            support::PLATFORM_SANDBOX
        ),
    )
    .unwrap();
    std::fs::write(places.workspace_path().join("notes.md"), "the contents").unwrap();
    (spawn_acp(places, &stub), stub)
}

fn spawn_acp(places: &Places, stub: &Stub) -> AcpHost {
    AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(stub))
            .subcommand("acp")
            .spawn_conversing(),
    )
}

// Catches: replying to a real v2 provider overflow with an idle error instead
// of compacting and continuing the same turn, or leaking the source tool result
// into the successor and replaying the prompt.
#[test]
fn a_v2_provider_overflow_continues_without_a_second_prompt() {
    let places = Places::new();
    let (mut host, stub) = start_host(
        &places,
        vec![
            provider_error("invalid_request_error", "UNRELATED-850-ERROR"),
            measured_tool(
                "write",
                r#"{"files":[{"path":"created.txt","contents":"one effect"}]}"#,
                1000,
            ),
            provider_overflow(),
            Reply::Sse(text(CHECKPOINT)),
            Reply::Sse(text("RECOVERED-850")),
        ],
    );
    let session = open_v2(&mut host, &places);
    let earlier = v2_prompt_to_idle(&mut host, &session, "Earlier bad request");
    assert_eq!(
        earlier.last().unwrap()["params"]["update"]["stopReason"],
        "error"
    );
    let frames = v2_prompt_to_idle(&mut host, &session, "Create created.txt with one effect");
    let idle = &frames.last().unwrap()["params"]["update"];
    assert_eq!(idle["stopReason"], "end_turn", "{frames:?}");
    assert_compaction_progress(&frames, &session, "completed");
    assert_eq!(
        frames
            .iter()
            .filter(|frame| {
                let update = &frame["params"]["update"];
                update["sessionUpdate"] == "tool_call_update" && update["status"] == "completed"
            })
            .count(),
        1,
        "the completed write must not run again: {frames:?}"
    );
    assert_eq!(answered_text(&frames), "RECOVERED-850");
    assert_eq!(
        std::fs::read_to_string(places.workspace_path().join("created.txt")).unwrap(),
        "one effect"
    );
    let requests = stub.generations();
    assert_eq!(
        requests.len(),
        5,
        "prior error, tool call, overflow, checkpoint, continuation"
    );
    assert!(request_contains(&requests[4], "CHECKPOINT-850-MARKER"));
    assert!(request_contains(
        &requests[4],
        "Create created.txt with one effect"
    ));
    host.finish();

    // Reconnect over a new stdio process to the original wire id. Replay must
    // find the successor and must not invoke the provider or rerun the write.
    let mut reconnected = spawn_acp(&places, &stub);
    initialize_v2_with_cards(&mut reconnected);
    let replay = replay_from_start(&mut reconnected, &places, &session);
    let updates: Vec<_> = replay
        .iter()
        .map(|frame| &frame["params"]["update"])
        .collect();
    let error_cards = error_cards(&replay);
    assert!(
        error_cards
            .iter()
            .any(|text| text.contains("UNRELATED-850-ERROR")),
        "{error_cards:?}"
    );
    assert!(
        !error_cards
            .iter()
            .any(|text| text.contains("window exceeded")),
        "{error_cards:?}"
    );
    let matching_message = |kind: &str, text: &str| {
        updates
            .iter()
            .filter(|update| {
                update["sessionUpdate"] == kind && update["content"][0]["text"] == text
            })
            .count()
    };
    assert_eq!(
        matching_message("user_message", "Create created.txt with one effect"),
        1,
        "{replay:?}"
    );
    assert_eq!(
        matching_message("agent_message", "RECOVERED-850"),
        1,
        "{replay:?}"
    );
    assert_eq!(
        updates
            .iter()
            .filter(|update| update["sessionUpdate"] == "replay_complete")
            .count(),
        1,
        "{replay:?}"
    );
    reconnected.finish();
    assert_eq!(
        stub.generations().len(),
        5,
        "reconnect must not recover again"
    );
}

// Catches a failed checkpoint sending the user an internal RPC name or retrying
// a permanent error indefinitely.
#[test]
fn a_v2_failed_checkpoint_settles_once_with_typed_overflow() {
    let places = Places::new();
    let (mut host, stub) = start_host(
        &places,
        vec![measured_read(1000), provider_overflow(), Reply::Status(400)],
    );
    let session = open_v2(&mut host, &places);
    let frames = v2_prompt_to_idle(&mut host, &session, "Read notes.md");
    assert_compaction_progress(&frames, &session, "failed");
    let idle = &frames.last().unwrap()["params"]["update"];
    assert_eq!(idle["stopReason"], "error", "{frames:?}");
    assert_eq!(idle["error"]["code"], 1020);
    assert_eq!(idle["error"]["data"]["kind"], "context_overflow");
    assert!(
        !idle["error"]["message"]
            .as_str()
            .unwrap()
            .contains("_it.straus.ego/")
    );
    assert_eq!(
        stub.generations().len(),
        3,
        "failed checkpoint must not loop"
    );
    host.finish();
    let mut reconnected = spawn_acp(&places, &stub);
    initialize_v2_with_cards(&mut reconnected);
    let replay = replay_from_start(&mut reconnected, &places, &session);
    assert!(
        error_cards(&replay)
            .iter()
            .any(|text| text.contains("window exceeded")),
        "{replay:?}"
    );
    reconnected.finish();
}

// Catches a cancelled checkpoint restarting recovery or resuming generation.
#[test]
fn a_v2_cancelled_checkpoint_does_not_continue_or_loop() {
    use std::time::{Duration, Instant};

    let places = Places::new();
    let gate = support::ReleaseGate::new();
    let (mut host, stub) = start_host(
        &places,
        vec![
            measured_read(1000),
            provider_overflow(),
            Reply::GatedPaced {
                head: String::new(),
                tail: text(CHECKPOINT),
                gate: gate.clone(),
            },
        ],
    );
    // Release the provider thread on assertion failure as well as success.
    let _release = scopeguard(&gate);
    let session = open_v2(&mut host, &places);
    let (answer, mut frames) = prompt(&mut host, &session, "Read notes.md");
    assert!(answer["result"]["messageId"].is_string(), "{answer}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while stub.generations().len() < 3 {
        assert!(
            Instant::now() < deadline,
            "checkpoint request never arrived"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    host.write_frame(serde_json::json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}}));
    loop {
        let frame = host.read_frame_with_deadline(Duration::from_secs(10));
        let update = &frame["params"]["update"];
        let idle = update["sessionUpdate"] == "state_update" && update["state"] == "idle";
        if idle {
            assert_eq!(update["stopReason"], "cancelled", "{frame}");
        }
        frames.push(frame);
        if idle {
            break;
        }
    }
    assert_compaction_progress(&frames, &session, "cancelled");
    assert_eq!(stub.generations().len(), 3);
    host.finish();

    fn scopeguard(gate: &support::ReleaseGate) -> impl Drop + '_ {
        struct Release<'a>(&'a support::ReleaseGate);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.release();
            }
        }
        Release(gate)
    }
}

// Catches a host being told that steering was accepted after the source receiver
// stopped consuming input and before its checkpoint successor can open.
#[test]
fn host_rejects_steering_while_compaction_summary_is_held() {
    use std::time::{Duration, Instant};

    let places = Places::new();
    let gate = support::ReleaseGate::new();
    let (mut host, stub, session) = host(
        &places,
        vec![
            measured_read(280_000),
            Reply::GatedPaced {
                head: String::new(),
                tail: text(CHECKPOINT),
                gate: gate.clone(),
            },
            Reply::Sse(text("RECOVERED-850")),
        ],
    );
    struct ReleaseOnDrop(std::sync::Arc<support::ReleaseGate>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _release = ReleaseOnDrop(gate.clone());
    let prompt = host.send_request(
        "session/prompt",
        serde_json::json!({"sessionId": session,
        "prompt": [{"type":"text", "text":"Read notes.md"}]}),
    );
    let timeout = Duration::from_secs(10);
    let mut frames = Vec::new();
    loop {
        let frame = host.read_frame_with_deadline(timeout);
        assert_ne!(
            frame["id"], prompt,
            "prompt settled before compaction: {frame}"
        );
        if frame["method"] == "session/request_permission" {
            host.write_frame(serde_json::json!({"jsonrpc": "2.0", "id": frame["id"],
                "result": {"outcome": {"outcome": "selected", "optionId": "allow-once"}}}));
        }
        let is_compacting = frame["params"]["update"]["sessionUpdate"] == "tool_call_update"
            && frame["params"]["update"]["status"] == "completed";
        frames.push(frame);
        if is_compacting {
            break;
        }
    }
    let deadline = Instant::now() + timeout;
    while stub.generations().len() < 2 {
        assert!(
            Instant::now() < deadline,
            "summary request did not reach provider"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let steering = host.send_request(
        "_it.straus.ego/steer",
        serde_json::json!({"v":1,"sessionId":session,
        "prompt":[{"type":"text","text":"STEERING-MUST-NOT-BE-ACKNOWLEDGED"}]}),
    );
    loop {
        let frame = host.read_frame_with_deadline(timeout);
        assert_ne!(
            frame["id"], prompt,
            "prompt settled with the provider held: {frame}"
        );
        if frame["id"] == steering {
            assert_eq!(frame["result"]["state"], "not-busy", "{frame}");
            break;
        }
        frames.push(frame);
    }
    gate.release();
    loop {
        let frame = host.read_frame_with_deadline(timeout);
        if frame["id"] == prompt {
            assert_eq!(frame["result"]["stopReason"], "end_turn", "{frame}");
            break;
        }
        frames.push(frame);
    }
    assert_eq!(compacted_updates(&frames).len(), 1, "{frames:?}");
    assert!(answered_text(&frames).contains("RECOVERED-850"));
    assert!(
        !stub
            .generations()
            .iter()
            .any(|request| request_contains(request, "STEERING-MUST-NOT-BE-ACKNOWLEDGED"))
    );
    host.finish();
}

fn assert_compaction_progress(frames: &[Value], session: &str, terminal: &str) {
    let updates: Vec<_> = frames
        .iter()
        .filter(|frame| {
            frame["params"]["sessionId"] == session
                && frame["params"]["update"]["sessionUpdate"] == "compaction_update"
        })
        .map(|frame| &frame["params"]["update"])
        .collect();
    assert_eq!(updates.len(), 2, "{frames:?}");
    assert_eq!(updates[0]["status"], "in_progress", "{updates:?}");
    assert_eq!(updates[1]["status"], terminal, "{updates:?}");
    assert!(updates[0]["compactionId"].is_string(), "{updates:?}");
    assert_eq!(
        updates[0]["compactionId"], updates[1]["compactionId"],
        "{updates:?}"
    );
}

fn provider_overflow() -> Reply {
    provider_error("context_length_exceeded", "window exceeded")
}

fn provider_error(code: &str, message: &str) -> Reply {
    let payload = serde_json::json!({"error": {"code": code, "message": message}});
    Reply::Sse(format!("data: {payload}\n\n"))
}

fn initialize_v2(host: &mut AcpHost) {
    initialize_v2_with(host, serde_json::json!({}));
}

fn initialize_v2_with_cards(host: &mut AcpHost) {
    initialize_v2_with(
        host,
        serde_json::json!({"_meta": {"it.straus.ego/cardReplay": {"version": 1}}}),
    );
}

fn initialize_v2_with(host: &mut AcpHost, capabilities: Value) {
    let initialized = host.request("initialize", serde_json::json!({
        "protocolVersion": 2, "info": {"name":"compaction-test","version":"0"}, "capabilities": capabilities
    }));
    assert_eq!(initialized["result"]["protocolVersion"], 2, "{initialized}");
}

fn replay_from_start(host: &mut AcpHost, places: &Places, session: &str) -> Vec<Value> {
    let id = host.send_request(
        "session/resume",
        serde_json::json!({"sessionId": session, "cwd": places.workspace_path(),
            "replayFrom": {"type": "start"}}),
    );
    let mut replay = Vec::new();
    loop {
        let frame = host.read_frame();
        if frame["id"] == id && frame.get("method").is_none() {
            assert!(frame.get("result").is_some(), "{frame}");
            return replay;
        }
        if frame["params"]["sessionId"] == session {
            replay.push(frame);
        }
    }
}

fn error_cards(replay: &[Value]) -> Vec<&str> {
    replay
        .iter()
        .filter_map(|frame| {
            let update = &frame["params"]["update"];
            (update["sessionUpdate"] == "_it.straus.ego/card" && update["severity"] == "error")
                .then(|| update["text"].as_str().expect("card text"))
        })
        .collect()
}

fn open_v2(host: &mut AcpHost, places: &Places) -> String {
    initialize_v2(host);
    let opened = host.request(
        "session/new",
        serde_json::json!({"cwd": places.workspace_path()}),
    );
    opened["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{opened}"))
        .to_owned()
}

fn v2_prompt_to_idle(host: &mut AcpHost, session: &str, text: &str) -> Vec<Value> {
    let (answer, mut frames) = prompt(host, session, text);
    assert!(answer["result"]["messageId"].is_string(), "{answer}");
    loop {
        if frames.iter().any(|frame| {
            let update = &frame["params"]["update"];
            update["sessionUpdate"] == "state_update" && update["state"] == "idle"
        }) {
            break;
        }
        let frame = host.read_frame();
        if frame["method"] == "session/request_permission" {
            host.write_frame(serde_json::json!({"jsonrpc":"2.0", "id":frame["id"],
                "result":{"outcome":{"outcome":"selected", "optionId":"allow-once"}}}));
        }
        frames.push(frame);
    }
    frames
}

/// Send one prompt and read until its answer, granting any permission asked.
fn prompt(host: &mut AcpHost, session: &str, text: &str) -> (Value, Vec<Value>) {
    let id = host.send_request(
        "session/prompt",
        serde_json::json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
    );
    let mut frames = Vec::new();
    loop {
        let frame = host.read_frame();
        if frame["id"] == id && frame.get("method").is_none() {
            return (frame, frames);
        }
        if frame["method"] == "session/request_permission" {
            host.write_frame(serde_json::json!({"jsonrpc": "2.0", "id": frame["id"],
                "result": {"outcome": {"outcome": "selected", "optionId": "allow-once"}}}));
        }
        frames.push(frame);
    }
}

fn compacted_updates(frames: &[Value]) -> Vec<&Value> {
    frames
        .iter()
        .filter(|frame| frame["method"] == "session/update")
        .filter_map(|frame| {
            frame["params"]["update"]["_meta"]
                .get("it.straus.ego/compacted")
                .map(|compacted| (frame, compacted))
        })
        .map(|(frame, compacted)| {
            assert_eq!(
                frame["params"]["update"]["sessionUpdate"],
                "session_info_update"
            );
            compacted
        })
        .collect()
}

fn request_contains(request: &Value, expected: &str) -> bool {
    request["messages"]
        .as_array()
        .expect("provider request has messages")
        .iter()
        .filter_map(|message| message["content"].as_str())
        .any(|content| content.contains(expected))
}

fn answered_text(frames: &[Value]) -> String {
    frames
        .iter()
        .filter(|frame| frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|frame| frame["params"]["update"]["content"]["text"].as_str())
        .collect()
}

/// Run one prompt past the threshold and return the successor id.
fn compact_through_first_prompt(host: &mut AcpHost, session: &str) -> String {
    let (answer, frames) = prompt(host, session, "Read notes.md");
    assert_eq!(
        answer["result"]["stopReason"], "end_turn",
        "the prompt must continue in the successor: {answer}"
    );
    let compacted = compacted_updates(&frames);
    assert_eq!(compacted.len(), 1, "one transition update: {frames:?}");
    let compacted = compacted[0];
    assert_eq!(compacted["version"], 1);
    assert_eq!(compacted["sourceSessionId"], session);
    assert!(compacted["sourceSeq"].as_u64().is_some(), "{compacted}");
    let target = compacted["targetSessionId"]
        .as_str()
        .expect("target session id")
        .to_owned();
    assert_eq!(target, session);
    // The update names the client's session id, so a client that ignores it
    // still renders the continuation in the conversation it shows.
    let position = frames
        .iter()
        .position(|frame| {
            frame["params"]["update"]["_meta"]
                .get("it.straus.ego/compacted")
                .is_some()
        })
        .unwrap();
    assert!(
        frames[position..]
            .iter()
            .filter(|frame| frame["method"] == "session/update")
            .all(|frame| frame["params"]["sessionId"] == session)
    );
    assert!(
        answered_text(&frames[position..]).contains("RECOVERED-850"),
        "{frames:?}"
    );
    target
}

// Catches: an ACP session that reaches the threshold stops with
// _context_overflow, or the client's next prompt on its session id reaches the
// uncompacted source instead of the successor.
#[test]
fn an_acp_prompt_at_the_threshold_continues_in_the_successor_and_the_next_prompt_follows() {
    let places = Places::new();
    let (mut host, stub, session) = host(
        &places,
        vec![
            measured_read(280_000),
            Reply::Sse(text(CHECKPOINT)),
            Reply::Sse(text("RECOVERED-850")),
            Reply::Sse(text("SECOND-850")),
        ],
    );
    compact_through_first_prompt(&mut host, &session);
    let (answer, frames) = prompt(&mut host, &session, "And now?");
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    assert!(answered_text(&frames).contains("SECOND-850"), "{frames:?}");
    assert!(compacted_updates(&frames).is_empty());
    let requests = stub.generations();
    assert_eq!(
        requests.len(),
        4,
        "tool turn, checkpoint, continuation, next prompt"
    );
    // The source tail (its tool result) must not reach the successor, and the
    // next prompt must carry the checkpoint, not the source conversation.
    for successor in &requests[2..] {
        assert!(request_contains(successor, "CHECKPOINT-850-MARKER"));
        assert!(
            !request_contains(successor, "the contents"),
            "a successor request carries the source tool result"
        );
    }
    host.finish();
}

// Catches: an explicit _it.straus.ego/compact that names the client's session id after
// an automatic compaction compacts the stale source and drops the successor's work.
#[test]
fn explicit_compaction_after_an_automatic_one_compacts_the_successor() {
    let places = Places::new();
    let (mut host, _stub, session) = host(
        &places,
        vec![
            measured_read(280_000),
            Reply::Sse(text(CHECKPOINT)),
            Reply::Sse(text("RECOVERED-850")),
            Reply::Sse(text(CHECKPOINT)),
        ],
    );
    let target = compact_through_first_prompt(&mut host, &session);
    let compacted = host.request(
        "_it.straus.ego/compact",
        serde_json::json!({"v": 1, "sessionId": session,
            "requestId": "0193a7d0-0000-7000-8000-000000000850"}),
    );
    assert_eq!(
        compacted["result"]["sourceSessionId"], target,
        "{compacted}"
    );
    host.finish();
}

// Catches: a failed ACP compaction answers end_turn, spins on the provider,
// or hides the overflow error that the client's explicit fallback reacts to.
#[test]
fn a_failed_acp_compaction_answers_the_typed_overflow() {
    let places = Places::new();
    let (mut host, stub, session) = host(&places, vec![measured_read(280_000), Reply::Status(400)]);
    let (answer, frames) = prompt(&mut host, &session, "Read notes.md");
    // v1 has no overflow stop reason; the client's fallback reads this error.
    assert_overflow_error(&answer);
    assert!(compacted_updates(&frames).is_empty(), "{frames:?}");
    assert_eq!(stub.generations().len(), 2, "failed recovery must not spin");
    host.finish();
}

// Catches: the successor of an automatic compaction forgets the session's
// ceilingProfile, so the next prompt on the client's session id runs at the
// launch confinement (off) instead of the clamped one (workspace).
// Windows has no `workspace` backend, so there is no ceiling below `off` to keep.
#[cfg(not(windows))]
#[test]
fn the_next_prompt_after_an_automatic_compaction_keeps_the_session_ceiling() {
    use ego_core::evidence::{EvidenceLogSource, EvidenceRecord};
    use ego_tools::store::{JsonlStore, OsIo};
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "model='ollama/qwen3'\nthinking='off'\n[profile.machine]\nmode='default'\nsandbox='workspace'\nroots=[]\n[profile.wide]\nmode='yolo'\nsandbox='off'\nroots=[]\n",
    )
    .unwrap();
    std::fs::write(places.workspace_path().join("notes.md"), "the contents").unwrap();
    let stub = Stub::start(Plan {
        context_length: Some(272_000),
        completions: vec![
            measured_read(280_000),
            Reply::Sse(text(CHECKPOINT)),
            Reply::Sse(text("RECOVERED-850")),
            Reply::Sse(text("SECOND-850")),
        ],
        ..Plan::default()
    });
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "wide", "--sandbox", "off"])
            .spawn_conversing(),
    );
    host.initialize_with(accepts_transitions());
    let opened = host.request(
        "session/new",
        serde_json::json!({"cwd": places.workspace_path(), "mcpServers": [],
            "_meta": {"it.straus.ego/profile": "wide","it.straus.ego/ceilingProfile": "machine","it.straus.ego/trust": "trusted"}}),
    );
    let session = opened["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{opened}"))
        .to_owned();
    let target = compact_through_first_prompt(&mut host, &session);
    let (answer, _) = prompt(&mut host, &session, "And now?");
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    host.finish();
    let confinements: Vec<String> = JsonlStore::new(
        places.home_path().join("sessions"),
        places.workspace_path(),
        Box::new(OsIo),
    )
    .evidence_records(&target.parse().unwrap())
    .unwrap()
    .into_iter()
    .filter_map(|record| match record {
        EvidenceRecord::RunContext(context) => {
            Some(context.execution().confinement().as_str().to_owned())
        }
        _ => None,
    })
    .collect();
    assert!(
        !confinements.is_empty(),
        "the successor ran the second prompt"
    );
    assert!(
        confinements
            .iter()
            .all(|confinement| confinement == "workspace"),
        "the successor widened past the session ceiling: {confinements:?}"
    );
}

// Catches: an ACP client that did not accept `_meta["it.straus.ego/compacted"]` is compacted
// behind its back to a session id it cannot follow, instead of receiving the
// typed overflow error that points at explicit `_it.straus.ego/compact` (#878-830f).
#[test]
fn a_client_without_the_transition_capability_keeps_the_typed_overflow() {
    let places = Places::new();
    let (mut host, stub, session) = host_accepting(
        &places,
        vec![measured_read(280_000), Reply::Sse(text(CHECKPOINT))],
        serde_json::json!({}),
    );
    let (answer, frames) = prompt(&mut host, &session, "Read notes.md");
    assert_overflow_error(&answer);
    assert!(compacted_updates(&frames).is_empty(), "{frames:?}");
    assert_eq!(stub.generations().len(), 1, "no automatic compaction ran");
    host.finish();
}

/// The v1 overflow error a host matches by code and `data.kind`, never by
/// the wording of `message`.
fn assert_overflow_error(answer: &serde_json::Value) {
    assert_eq!(answer["error"]["code"], 1020, "{answer}");
    assert_eq!(
        answer["error"]["data"]["kind"], "context_overflow",
        "{answer}"
    );
    assert_eq!(
        answer["error"]["message"],
        "the provider context window is exhausted; invoke _it.straus.ego/compact",
        "{answer}"
    );
}

// Catches: explicit compaction loses the existing registration and requires
// reopening the same durable conversation before its next prompt.
#[test]
fn explicit_compaction_accepts_the_next_prompt_without_reopening_the_session() {
    let places = Places::new();
    let (mut host, stub, session) = host_accepting(
        &places,
        vec![
            Reply::Sse(text("FIRST-1221")),
            Reply::Sse(text(CHECKPOINT)),
            Reply::Sse(text("SUCCESSOR-1221")),
        ],
        serde_json::json!({}),
    );
    let (first, _) = prompt(&mut host, &session, "Say something.");
    assert_eq!(first["result"]["stopReason"], "end_turn", "{first}");
    let compacted = host.request(
        "_it.straus.ego/compact",
        serde_json::json!({"v": 1, "sessionId": session,
            "requestId": "0193a7d0-0000-7000-8000-000000001221"}),
    );
    let target = compacted["result"]["targetSessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{compacted}"))
        .to_owned();
    assert_eq!(target, session);
    let unopened = "0193a7d0-0000-7000-8000-000000001222";
    let (refused, _) = prompt(&mut host, unopened, "Are you there?");
    assert_eq!(refused["error"]["code"], -32002, "{refused}");
    let (answer, frames) = prompt(&mut host, &target, "Are you there?");
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    assert!(
        answered_text(&frames).contains("SUCCESSOR-1221"),
        "{frames:?}"
    );
    let requests = stub.generations();
    assert!(request_contains(&requests[2], "CHECKPOINT-850-MARKER"));
    host.finish();
}

// Catches: same-UUID compaction drops the ACP run attachment, so a new prompt
// takes start instead of continue_run and fails with IdentityCollision.
#[test]
fn a_v2_prompt_after_manual_or_automatic_compaction_continues_the_existing_run() {
    use ego_core::event::domain::EventKind;
    use ego_core::evidence::EvidenceRecord;
    use ego_core::store::session_store::{SessionEntry, SessionStore};
    use ego_tools::store::{JsonlStore, OsIo};
    use futures::TryStreamExt;

    const SEED: &str = "SOURCE-ONLY-1461";
    const FOLLOW: &str = "FOLLOW-UP-1461";
    for automatic in [false, true] {
        let places = Places::new();
        let mut replies = Vec::new();
        if automatic {
            replies.extend([measured_read(280_000), Reply::Sse(text(CHECKPOINT))]);
        }
        replies.push(Reply::Sse(text("SEEDED")));
        if !automatic {
            replies.push(Reply::Sse(text(CHECKPOINT)));
        }
        replies.push(Reply::Sse(text("FOLLOWED")));
        let (mut host, stub) = start_host(&places, replies);
        let wire = open_v2(&mut host, &places);
        let first = v2_prompt_to_idle(&mut host, &wire, SEED);
        assert!(answered_text(&first).contains("SEEDED"), "{first:?}");
        if !automatic {
            let compacted = host.request(
                "_it.straus.ego/compact",
                serde_json::json!({"v": 1, "sessionId": wire,
                    "requestId": "0193a7d0-0000-7000-8000-000000001461"}),
            );
            assert_eq!(compacted["result"]["sessionId"], wire, "{compacted}");
            assert_eq!(
                compacted["result"]["publication"]["kind"], "published_durably",
                "{compacted}"
            );
        }
        let frames = v2_prompt_to_idle(&mut host, &wire, FOLLOW);
        assert!(
            answered_text(&frames).contains("FOLLOWED"),
            "automatic={automatic}: {frames:?}"
        );
        let requests = stub.generations();
        assert_eq!(requests.len(), if automatic { 4 } else { 3 });
        let follow = requests.last().unwrap();
        assert!(request_contains(follow, FOLLOW));
        assert!(request_contains(follow, "CHECKPOINT-850-MARKER"));
        host.finish();

        let store = JsonlStore::new(
            places.home_path().join("sessions"),
            places.workspace_path(),
            Box::new(OsIo),
        );
        let entries = futures::executor::block_on(
            store
                .read(&wire.parse().unwrap())
                .unwrap()
                .try_collect::<Vec<_>>(),
        )
        .unwrap();
        let mut prompts = Vec::new();
        let mut checkpoints = 0;
        let mut contexts = std::collections::HashSet::new();
        let mut generations = 0;
        for entry in entries {
            match entry {
                SessionEntry::Event(event) => match event.kind {
                    EventKind::UserPrompt { text, .. } => prompts.push(text),
                    EventKind::ContextCompacted { .. } => checkpoints += 1,
                    _ => {}
                },
                SessionEntry::Evidence(EvidenceRecord::RunContext(context)) => {
                    assert_eq!(context.session().to_string(), wire);
                    assert!(
                        contexts.insert(context.invocation()),
                        "duplicate durable run context"
                    );
                }
                SessionEntry::Evidence(EvidenceRecord::GenerationAdmission(admission)) => {
                    assert!(
                        contexts.contains(&admission.invocation()),
                        "generation lacks prior durable run context"
                    );
                    generations += 1;
                }
                _ => {}
            }
        }
        assert_eq!(prompts, [SEED, FOLLOW]);
        assert_eq!(checkpoints, 1);
        assert_eq!(generations, if automatic { 4 } else { 3 });
    }
}

#[cfg(unix)]
mod manual;

// Catches: rebinding a compact retry to its own successor (IdentityCollision),
// rewinding on an older retry, or deleting only the hidden source of a v2 conversation.
#[test]
fn v2_compact_retries_and_delete_follow_the_durable_conversation() {
    let places = Places::new();
    let (mut host, stub) = start_host(
        &places,
        vec![
            Reply::Sse(text("history")),
            Reply::Sse(text(CHECKPOINT)),
            Reply::Sse(text(CHECKPOINT)),
        ],
    );
    initialize_v2_with(
        &mut host,
        serde_json::json!({"_meta": {
            "it.straus.ego/sessionFork": {"version": 1}
        }}),
    );
    let opened = host.request(
        "session/new",
        serde_json::json!({"cwd": places.workspace_path()}),
    );
    let session = opened["result"]["sessionId"].as_str().unwrap().to_owned();
    v2_prompt_to_idle(&mut host, &session, "Remember this conversation");
    let first = serde_json::json!({"v": 1, "sessionId": session,
        "requestId": "0193a7d0-0000-7000-8000-000000001423"});
    let compacted = host.request("_it.straus.ego/compact", first.clone());
    assert!(compacted.get("error").is_none(), "{compacted}");
    let first_target = compacted["result"]["compactionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let retry = host.request("_it.straus.ego/compact", first.clone());
    assert_eq!(retry["result"], compacted["result"], "{retry}");
    let fork = host.request(
        "session/fork",
        serde_json::json!({"sessionId": session, "cwd": places.workspace_path()}),
    );
    let fork_id = fork["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{fork}"))
        .to_owned();
    let second = host.request(
        "_it.straus.ego/compact",
        serde_json::json!({"v": 1,
        "sessionId": session, "requestId": "0193a7d0-0000-7000-8000-000000001424"}),
    );
    assert!(second.get("error").is_none(), "{second}");
    let second_target = second["result"]["compactionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let older_retry = host.request("_it.straus.ego/compact", first.clone());
    assert_eq!(older_retry["result"], compacted["result"], "{older_retry}");
    assert_eq!(
        stub.generations().len(),
        3,
        "retries must not generate checkpoints"
    );
    host.finish();

    let mut restarted = spawn_acp(&places, &stub);
    initialize_v2(&mut restarted);
    let retry = restarted.request("_it.straus.ego/compact", first);
    assert_eq!(retry["result"], compacted["result"], "{retry}");
    let deleted = restarted.request("session/delete", serde_json::json!({"sessionId": session}));
    assert_eq!(deleted["result"], serde_json::json!({}), "{deleted}");
    for id in [&session, &first_target, &second_target] {
        let resumed = restarted.request(
            "session/resume",
            serde_json::json!({
            "sessionId": id, "cwd": places.workspace_path()}),
        );
        assert_eq!(resumed["error"]["code"], -32002, "deleted {id}: {resumed}");
    }
    let listed = restarted.request("session/list", serde_json::json!({}));
    let rows = listed["result"]["sessions"].as_array().unwrap();
    assert!(
        rows.iter().any(|row| row["sessionId"] == fork_id),
        "fork is independent: {listed}"
    );
    assert!(
        !rows.iter().any(|row| row["sessionId"] == session),
        "{listed}"
    );
    restarted.finish();
}
