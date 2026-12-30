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
// that the user stopped the call, idle usage reports only the last generation,
// or the completed session's retained owner prevents delete or survives it.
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
            ).replace(
                "\"total_tokens\":14",
                "\"total_tokens\":14,\"prompt_tokens_details\":{\"cached_tokens\":2,\"cache_write_tokens\":1},\"completion_tokens_details\":{\"reasoning_tokens\":1}",
            )),
            Reply::Sse(support::costing("the user stopped it", 27, 9).replace(
                "\"total_tokens\":36",
                "\"total_tokens\":36,\"prompt_tokens_details\":{\"cached_tokens\":5,\"cache_write_tokens\":3},\"completion_tokens_details\":{\"reasoning_tokens\":3}",
            )),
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
    assert_eq!(
        idle["usage"],
        serde_json::json!({
            "totalTokens": 50,
            "inputTokens": 37,
            "outputTokens": 13,
            "thoughtTokens": 4,
            "cachedReadTokens": 7,
            "cachedWriteTokens": 4,
        }),
        "the completed foreground turn includes both billed generations: {idle}"
    );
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
    let deleted = host.request("session/delete", serde_json::json!({"sessionId": session}));
    assert_eq!(deleted["result"], serde_json::json!({}), "{deleted}");
    let resumed = host.request(
        "session/resume",
        serde_json::json!({"sessionId": session, "cwd": places.workspace_path().to_str().unwrap()}),
    );
    assert_eq!(
        resumed["error"]["code"], -32002,
        "deleted session: {resumed}"
    );

    // Probe from a different store while ACP is still alive: deletion must
    // drop the retained native owner, not merely remove its host registration.
    use ego_core::session_lifecycle::SessionLifecycleStore;
    let store = ego_tools::store::JsonlStore::new(
        places.home_path().join("sessions"),
        places.workspace_path(),
        Box::new(ego_tools::store::OsIo),
    );
    let released = store
        .acquire_inactive_lease(session.parse().unwrap())
        .unwrap();
    drop(released);
    let next = host.request(
        "session/new",
        serde_json::json!({"cwd": places.workspace_path().to_str().unwrap()}),
    );
    assert!(next["result"]["sessionId"].is_string(), "{next}");
    assert_ne!(next["result"]["sessionId"], session);
    host.finish();
}

// Catches: a durable background child settles after ACP has reported idle,
// but the host never sees the continuation that consumes its result.
#[test]
fn a_background_task_wakes_the_idle_acp_v2_session() {
    let places = Places::new();
    let gate = support::ReleaseGate::new();
    let child_prompt = "Return CHILD-1561";
    let stub = Stub::start_concurrent(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "child-1561",
                "task",
                &serde_json::json!({"name":"child", "prompt":child_prompt, "background":true})
                    .to_string(),
            )),
            Reply::Sse(text("PARENT-IDLE-1561")),
            Reply::Sse(text("CONTINUED-1561")),
        ],
        prompt_completions: vec![(
            child_prompt.into(),
            vec![Reply::GatedPaced {
                head: String::new(),
                tail: text("CHILD-1561"),
                gate: gate.clone(),
            }],
        )],
        ..Plan::default()
    });
    let mut host = host(&places, &stub);
    let initialized = host.request("initialize", serde_json::json!({"protocolVersion":2,"info":{"name":"wake-test","version":"0"},"capabilities":{}}));
    assert_eq!(initialized["result"]["protocolVersion"], 2);
    let opened = host.request(
        "session/new",
        serde_json::json!({"cwd":places.workspace_path().to_str().unwrap()}),
    );
    let session = opened["result"]["sessionId"].as_str().unwrap().to_owned();
    let mut frames = Vec::new();
    let prompted = request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"delegate then end this turn"}]}),
    );
    assert!(prompted["result"]["messageId"].is_string(), "{prompted}");
    loop {
        let frame = host.read_frame();
        let idle = update(&frame)
            .is_some_and(|u| u["sessionUpdate"] == "state_update" && u["state"] == "idle");
        frames.push(frame);
        if idle {
            break;
        }
    }
    eprintln!("ACP initial turn settled idle; releasing the real background child");
    gate.release();
    wait_for_children(&places, 1);
    loop {
        let frame = host.read_frame_with_deadline(Duration::from_secs(10));
        let running = update(&frame)
            .is_some_and(|u| u["sessionUpdate"] == "state_update" && u["state"] == "running");
        eprintln!("post-idle ACP frame: {frame}");
        frames.push(frame);
        if running {
            break;
        }
    }
    loop {
        let frame = host.read_frame();
        let idle = update(&frame)
            .is_some_and(|u| u["sessionUpdate"] == "state_update" && u["state"] == "idle");
        frames.push(frame);
        if idle {
            break;
        }
    }
    let generations: Vec<_> = stub
        .requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/chat/completions"))
        .collect();
    assert_eq!(
        generations.len(),
        4,
        "one child and three parent generations"
    );
    assert!(
        generations[0]
            .body
            .contains("Background completion wakes this session: yes")
    );
    assert!(
        generations.last().unwrap().body.contains("CHILD-1561"),
        "{}",
        generations.last().unwrap().body
    );
    host.finish();
}

fn open_background_host(places: &Places, stub: &Stub) -> (AcpHost, String) {
    let mut host = host(places, stub);
    let initialized = host.request("initialize", serde_json::json!({"protocolVersion":2,"info":{"name":"background-test","version":"0"},"capabilities":{}}));
    assert_eq!(initialized["result"]["protocolVersion"], 2);
    let opened = host.request(
        "session/new",
        serde_json::json!({"cwd":places.workspace_path().to_str().unwrap()}),
    );
    let session = opened["result"]["sessionId"].as_str().unwrap().to_owned();
    (host, session)
}

fn until_update(
    host: &mut AcpHost,
    frames: &mut Vec<serde_json::Value>,
    predicate: impl Fn(&serde_json::Value) -> bool,
) {
    loop {
        let frame = host.read_frame();
        let done = update(&frame).is_some_and(&predicate);
        frames.push(frame);
        if done {
            return;
        }
    }
}

fn until_idle(host: &mut AcpHost, frames: &mut Vec<serde_json::Value>) {
    until_update(host, frames, |u| {
        u["sessionUpdate"] == "state_update" && u["state"] == "idle"
    });
}

fn background_call(id: &str, prompt: &str) -> Reply {
    Reply::Sse(tool_call(
        id,
        "task",
        &serde_json::json!({"name":id,"prompt":prompt,"background":true}).to_string(),
    ))
}

fn gated_answer(marker: &str) -> (Reply, std::sync::Arc<support::ReleaseGate>) {
    let Reply::Paced { head, tail, .. } = support::paced(&format!("{marker}\n"), Duration::ZERO)
    else {
        unreachable!()
    };
    let gate = support::ReleaseGate::new();
    (
        Reply::GatedPaced {
            head,
            tail,
            gate: gate.clone(),
        },
        gate,
    )
}

fn generations(stub: &Stub) -> Vec<support::Recorded> {
    stub.requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/chat/completions"))
        .collect()
}

// Catches: overlapping child settlements duplicate a result in the parent conversation.
#[test]
fn background_tasks_that_settle_together_deliver_each_result_once() {
    let places = Places::new();
    let children = support::ReleaseGate::new();
    let (parent, parent_gate) = gated_answer("PARENT-BARRIER-1561");
    let stub = Stub::start_concurrent(Plan {
        completions: vec![
            background_call("child-a", "child A"),
            background_call("child-b", "child B"),
            parent,
            Reply::Sse(text("BOTH-CONSUMED")),
        ],
        prompt_completions: vec![
            (
                "child A".into(),
                vec![Reply::GatedPaced {
                    head: String::new(),
                    tail: text("RESULT-A-1561"),
                    gate: children.clone(),
                }],
            ),
            (
                "child B".into(),
                vec![Reply::GatedPaced {
                    head: String::new(),
                    tail: text("RESULT-B-1561"),
                    gate: children.clone(),
                }],
            ),
        ],
        ..Plan::default()
    });
    let (mut host, session) = open_background_host(&places, &stub);
    let mut frames = Vec::new();
    let inserted = request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"delegate twice"}]}),
    );
    assert!(inserted["result"]["messageId"].is_string());
    until_update(&mut host, &mut frames, |u| {
        u.to_string().contains("PARENT-BARRIER-1561")
    });
    children.release();
    wait_for_children(&places, 2);
    parent_gate.release();
    until_idle(&mut host, &mut frames);
    let requests = generations(&stub);
    let body = &requests.last().unwrap().body;
    for result in ["RESULT-A-1561", "RESULT-B-1561"] {
        assert_eq!(body.matches(result).count(), 1, "{body}");
    }
    host.finish();
}

// Catches: a callback starts an unnecessary turn after the active generation
// consumed the result, or completion tickets repeatedly jump ahead of a user.
#[test]
fn background_completion_consumed_in_a_turn_does_not_overtake_a_queued_user() {
    let places = Places::new();
    std::fs::write(places.workspace_path().join("boundary.txt"), "boundary").unwrap();
    let child = support::ReleaseGate::new();
    let (read, parent_gate) = support::gated_paced_tool_call_line(
        "boundary-read",
        "read",
        r#"{"files":[{"path":"boundary.txt"}]}"#,
    );
    let stub = Stub::start_concurrent(Plan {
        completions: vec![
            background_call("child", "child boundary"),
            read,
            Reply::Sse(text("RESULT-READ")),
            Reply::Sse(text("HUMAN-READ")),
        ],
        prompt_completions: vec![(
            "child boundary".into(),
            vec![Reply::GatedPaced {
                head: String::new(),
                tail: text("BOUNDARY-RESULT-1561"),
                gate: child.clone(),
            }],
        )],
        ..Plan::default()
    });
    let (mut host, session) = open_background_host(&places, &stub);
    let mut frames = Vec::new();
    request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"delegate and read"}]}),
    );
    until_update(&mut host, &mut frames, |u| {
        u.to_string().contains("STREAMED-BEFORE-TOOL")
    });
    let queued = host.send_request("session/prompt", serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"QUEUED-HUMAN-1561"}]}));
    child.release();
    wait_for_children(&places, 1);
    parent_gate.release();
    until_idle(&mut host, &mut frames);
    loop {
        let frame = host.read_frame();
        let acknowledged = frame["id"] == queued;
        if acknowledged {
            assert!(frame["result"]["messageId"].is_string(), "{frame}");
        }
        frames.push(frame);
        if acknowledged {
            break;
        }
    }
    until_idle(&mut host, &mut frames);
    let turns_ended = frames
        .iter()
        .filter_map(update)
        .filter(|u| u["sessionUpdate"] == "state_update" && u["state"] == "idle")
        .count();
    assert_eq!(turns_ended, 2, "no completion turn ran before the human");
    let requests = generations(&stub);
    let request_summary: Vec<_> = requests
        .iter()
        .map(|request| {
            let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| !matches!(message["role"].as_str(), Some("system" | "developer")))
                .cloned()
                .collect::<Vec<_>>()
        })
        .collect();
    let last = requests.last().unwrap();
    assert_eq!(
        last.body.matches("BOUNDARY-RESULT-1561").count(),
        1,
        "{request_summary:#?}"
    );
    assert_eq!(
        requests
            .iter()
            .position(|request| request.body.contains("QUEUED-HUMAN-1561")),
        Some(requests.len() - 1),
        "the queued human prompt is the last request: {request_summary:#?}"
    );
    host.finish();
}

// Catches: cancelling turn N cancels the execution or wake owned by the
// already completed turn N-1 instead of only the interrupted generation.
#[test]
fn cancelling_a_later_acp_turn_keeps_the_earlier_background_task_wake() {
    let places = Places::new();
    let child = support::ReleaseGate::new();
    let (later, later_gate) = gated_answer("LATER-TURN-1561");
    let stub = Stub::start_concurrent(Plan {
        completions: vec![
            background_call("child", "earlier child"),
            Reply::Sse(text("FIRST-IDLE")),
            later,
            Reply::Sse(text("EARLIER-CONSUMED")),
        ],
        prompt_completions: vec![(
            "earlier child".into(),
            vec![Reply::GatedPaced {
                head: String::new(),
                tail: text("EARLIER-RESULT-1561"),
                gate: child.clone(),
            }],
        )],
        ..Plan::default()
    });
    let (mut host, session) = open_background_host(&places, &stub);
    let mut frames = Vec::new();
    request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"delegate then finish"}]}),
    );
    until_idle(&mut host, &mut frames);
    request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"later work"}]}),
    );
    until_update(&mut host, &mut frames, |u| {
        u.to_string().contains("LATER-TURN-1561")
    });
    host.write_frame(serde_json::json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}));
    until_idle(&mut host, &mut frames);
    later_gate.release();
    child.release();
    until_idle(&mut host, &mut frames);
    let requests = generations(&stub);
    assert_eq!(requests.len(), 5);
    assert!(
        requests
            .last()
            .unwrap()
            .body
            .contains("EARLIER-RESULT-1561")
    );
    host.finish();
}

// Catches: pause discards a completion or starts a provider turn before the
// host explicitly resumes; releasing the hold must consume the retained result.
#[test]
fn a_paused_acp_session_retains_its_background_result_until_resume() {
    let places = Places::new();
    let child = support::ReleaseGate::new();
    let stub = Stub::start_concurrent(Plan {
        completions: vec![
            background_call("child", "paused child"),
            Reply::Sse(text("FIRST-IDLE")),
            Reply::Sse(text("RESUMED-CONSUMED")),
        ],
        prompt_completions: vec![(
            "paused child".into(),
            vec![Reply::GatedPaced {
                head: String::new(),
                tail: text("PAUSED-RESULT-1561"),
                gate: child.clone(),
            }],
        )],
        ..Plan::default()
    });
    let (mut host, session) = open_background_host(&places, &stub);
    let mut frames = Vec::new();
    request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"delegate then finish"}]}),
    );
    until_idle(&mut host, &mut frames);
    let paused = request(
        &mut host,
        &mut frames,
        ego_acp::ns::PAUSE,
        serde_json::json!({"v":1,"sessionId":session,"requestId":uuid::Uuid::now_v7().to_string()}),
    );
    assert!(paused.get("result").is_some(), "{paused}");
    child.release();
    wait_for_children(&places, 1);
    assert_eq!(
        generations(&stub).len(),
        3,
        "paused completion buys no generation"
    );
    let resumed = request(
        &mut host,
        &mut frames,
        ego_acp::ns::RESUME,
        serde_json::json!({"v":1,"sessionId":session,"requestId":uuid::Uuid::now_v7().to_string()}),
    );
    assert!(resumed.get("result").is_some(), "{resumed}");
    until_idle(&mut host, &mut frames);
    let requests = generations(&stub);
    assert_eq!(requests.len(), 4);
    assert!(requests.last().unwrap().body.contains("PAUSED-RESULT-1561"));
    host.finish();
}

// Catches: close leaves a detached execution alive and its late callback
// revives the removed registration. The close reply must follow cancellation/join.
#[test]
fn closing_an_acp_session_joins_its_background_child_without_a_wake() {
    let places = Places::new();
    let child = support::ReleaseGate::new();
    let stub = Stub::start_concurrent(Plan {
        completions: vec![
            background_call("child", "closed child"),
            Reply::Sse(text("FIRST-IDLE")),
        ],
        prompt_completions: vec![(
            "closed child".into(),
            vec![Reply::GatedPaced {
                head: String::new(),
                tail: text("CLOSED-RESULT-1561"),
                gate: child.clone(),
            }],
        )],
        ..Plan::default()
    });
    let (mut host, session) = open_background_host(&places, &stub);
    let mut frames = Vec::new();
    request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"delegate then finish"}]}),
    );
    until_idle(&mut host, &mut frames);
    let closed = request(
        &mut host,
        &mut frames,
        "session/close",
        serde_json::json!({"sessionId":session}),
    );
    assert!(closed.get("result").is_some(), "{closed}");
    child.release();
    let refused = request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"must not reopen"}]}),
    );
    assert_eq!(refused["error"]["code"], -32002, "{refused}");
    let parent_generations = generations(&stub)
        .into_iter()
        .filter(|request| {
            let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|message| message["role"] == "user")
                .is_some_and(|message| message["content"] == "delegate then finish")
        })
        .count();
    assert_eq!(
        parent_generations, 2,
        "close buys no continuation or replacement child"
    );
    host.finish();
}

/// Observe durable child settlement in this test's isolated store. Child
/// updates on the parent are journaled only at collection, so they cannot be
/// the barrier for a test deliberately holding that collection boundary.
fn wait_for_children(places: &Places, expected: usize) {
    use ego_core::run::{RunOrigin, RunStatus};
    use ego_core::store::session_store::{SessionEntry, SessionStore};
    use ego_tools::store::{JsonlStore, OsIo};
    use futures::TryStreamExt;
    let store = JsonlStore::new(
        places.home_path().join("sessions"),
        places.workspace_path(),
        Box::new(OsIo),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let settled = store
            .list()
            .unwrap()
            .into_iter()
            .filter(|meta| {
                let entries: Vec<_> =
                    futures::executor::block_on(store.read(&meta.id).unwrap().try_collect())
                        .unwrap();
                entries
                    .iter()
                    .rev()
                    .find_map(|entry| match entry {
                        SessionEntry::RunTransaction(transaction) => Some(transaction),
                        _ => None,
                    })
                    .is_some_and(|transaction| {
                        matches!(transaction.origin(), RunOrigin::Subagent { .. })
                            && transaction.status() == RunStatus::Settled
                    })
            })
            .count();
        if settled == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected {expected} settled child runs, observed {settled}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

// Catches: forced context compaction during a later prompt forgets a live
// background child's original request and authority, or launches it again.
#[test]
fn forced_acp_compaction_keeps_the_live_background_child() {
    let places = Places::new();
    std::fs::write(places.workspace_path().join("notes.md"), "compaction input").unwrap();
    let child = support::ReleaseGate::new();
    let measured = tool_call(
        "read-for-compaction",
        "read",
        r#"{"files":[{"path":"notes.md"}]}"#,
    )
    .replace(
        "\"prompt_tokens\":10,\"completion_tokens\":4,\"total_tokens\":14",
        "\"prompt_tokens\":280000,\"completion_tokens\":4,\"total_tokens\":280004",
    );
    let checkpoint = "# Objective\nKeep background work.\n# Binding constraints and preferences\nNone.\n# Completed work and evidence\nCHECKPOINT-1561\n# Work in progress\nConsume the child result.\n# Decisions and rationale\nNone.\n# Blockers and uncertainty\nNone.\n# Ordered next steps\nAnswer.\n# Critical references\nnotes.md";
    let stub = Stub::start_concurrent(Plan {
        context_length: Some(272_000),
        completions: vec![
            background_call("child", "compaction child"),
            Reply::Sse(text("FIRST-IDLE")),
            Reply::Sse(measured),
            Reply::Sse(text(checkpoint)),
            Reply::Sse(text("COMPACTED-IDLE")),
            Reply::Sse(text("COMPACTED-CHILD-CONSUMED")),
        ],
        prompt_completions: vec![(
            "compaction child".into(),
            vec![Reply::GatedPaced {
                head: String::new(),
                tail: text("COMPACTED-CHILD-RESULT"),
                gate: child.clone(),
            }],
        )],
        ..Plan::default()
    });
    let (mut host, session) = open_background_host(&places, &stub);
    let mut frames = Vec::new();
    request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"delegate then finish"}]}),
    );
    until_idle(&mut host, &mut frames);
    request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"force context compaction"}]}),
    );
    until_idle(&mut host, &mut frames);
    assert!(
        frames
            .iter()
            .filter_map(update)
            .any(|u| u["sessionUpdate"] == "compaction_update" && u["status"] == "completed"),
        "{frames:#?}"
    );
    child.release();
    until_idle(&mut host, &mut frames);
    let requests = generations(&stub);
    assert_eq!(
        requests.len(),
        7,
        "one child execution and six parent generations"
    );
    assert!(
        requests
            .last()
            .unwrap()
            .body
            .contains("COMPACTED-CHILD-RESULT")
    );
    assert!(
        requests
            .last()
            .unwrap()
            .body
            .contains("Keep background work.")
    );
    host.finish();
}

// Catches: the cancelled origin turn's completion is later treated as
// fresh automatic authority after a new human prompt has completed.
#[test]
fn cancelling_the_origin_turn_revokes_its_background_wake() {
    let places = Places::new();
    let child = support::ReleaseGate::new();
    let (parent, parent_gate) = gated_answer("CANCEL-ORIGIN-BARRIER");
    let stub = Stub::start_concurrent(Plan {
        completions: vec![
            background_call("child", "cancelled origin child"),
            parent,
            Reply::Sse(text("FRESH-HUMAN-ANSWER")),
        ],
        prompt_completions: vec![(
            "cancelled origin child".into(),
            vec![Reply::GatedPaced {
                head: String::new(),
                tail: text("CANCELLED-ORIGIN-RESULT"),
                gate: child.clone(),
            }],
        )],
        ..Plan::default()
    });
    let (mut host, session) = open_background_host(&places, &stub);
    let mut frames = Vec::new();
    request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"delegate then hold"}]}),
    );
    until_update(&mut host, &mut frames, |u| {
        u.to_string().contains("CANCEL-ORIGIN-BARRIER")
    });
    host.write_frame(serde_json::json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}));
    until_idle(&mut host, &mut frames);
    parent_gate.release();
    child.release();
    wait_for_children(&places, 1);
    request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"fresh human prompt"}]}),
    );
    until_idle(&mut host, &mut frames);
    assert_eq!(
        generations(&stub).len(),
        4,
        "one child, origin calls and one fresh human generation; no wake"
    );
    host.finish();
}

// Catches: close asks to cancel a child that has already settled but whose
// result no turn collected, and reports the stale cancel as a failed close.
#[test]
fn closing_an_acp_session_with_an_uncollected_settled_child_succeeds() {
    let places = Places::new();
    let child = support::ReleaseGate::new();
    let (parent, parent_gate) = gated_answer("CANCEL-BEFORE-CLOSE");
    let stub = Stub::start_concurrent(Plan {
        completions: vec![background_call("child", "uncollected child"), parent],
        prompt_completions: vec![(
            "uncollected child".into(),
            vec![Reply::GatedPaced {
                head: String::new(),
                tail: text("UNCOLLECTED-RESULT"),
                gate: child.clone(),
            }],
        )],
        ..Plan::default()
    });
    let (mut host, session) = open_background_host(&places, &stub);
    let mut frames = Vec::new();
    request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"delegate then hold"}]}),
    );
    until_update(&mut host, &mut frames, |u| {
        u.to_string().contains("CANCEL-BEFORE-CLOSE")
    });
    host.write_frame(serde_json::json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}));
    until_idle(&mut host, &mut frames);
    parent_gate.release();
    child.release();
    wait_for_children(&places, 1);
    let closed = request(
        &mut host,
        &mut frames,
        "session/close",
        serde_json::json!({"sessionId":session}),
    );
    assert!(closed.get("result").is_some(), "{closed}");
    host.finish();
}

// Catches: cancelling turn N drops the completion ticket that an earlier
// turn's child already queued behind it, so the result waits for a new prompt.
#[test]
fn cancelling_a_turn_keeps_an_earlier_completion_already_queued_behind_it() {
    let places = Places::new();
    let child = support::ReleaseGate::new();
    let (later, later_gate) = gated_answer("LATER-TURN-QUEUED");
    let stub = Stub::start_concurrent(Plan {
        completions: vec![
            background_call("child", "queued child"),
            Reply::Sse(text("FIRST-IDLE")),
            later,
            Reply::Sse(text("QUEUED-CONSUMED")),
        ],
        prompt_completions: vec![(
            "queued child".into(),
            vec![Reply::GatedPaced {
                head: String::new(),
                tail: text("QUEUED-RESULT-1561"),
                gate: child.clone(),
            }],
        )],
        ..Plan::default()
    });
    let (mut host, session) = open_background_host(&places, &stub);
    let mut frames = Vec::new();
    request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"delegate then finish"}]}),
    );
    until_idle(&mut host, &mut frames);
    request(
        &mut host,
        &mut frames,
        "session/prompt",
        serde_json::json!({"sessionId":session,"prompt":[{"type":"text","text":"later work"}]}),
    );
    until_update(&mut host, &mut frames, |u| {
        u.to_string().contains("LATER-TURN-QUEUED")
    });
    child.release();
    wait_for_children(&places, 1);
    // The queued ticket has no host-visible sign. A short grace lets it join
    // the queue; a late one weakens this case but cannot fail correct code.
    std::thread::sleep(Duration::from_millis(500));
    host.write_frame(serde_json::json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}));
    until_idle(&mut host, &mut frames);
    later_gate.release();
    until_idle(&mut host, &mut frames);
    let requests = generations(&stub);
    assert_eq!(requests.len(), 5, "one child and four parent generations");
    assert!(requests.last().unwrap().body.contains("QUEUED-RESULT-1561"));
    host.finish();
}
