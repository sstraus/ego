//! Story 850: a headless run compacts and continues instead of exiting 4.
//!
//! Every test runs `ego run` as a process against the stub provider. The
//! stub reports a 272000-token window, so the 90% threshold is 244800.
//! Compaction is opt-in (`compaction.headless`, Boss 2026-11-02, story 853-a59c).

use crate::support;

use serde_json::Value;
use support::{Ego, Plan, Reply, Stub, text, tool_call};

const CHECKPOINT: &str = "# Objective\nCHECKPOINT-850-MARKER\n# Binding constraints and preferences\nNone.\n# Completed work and evidence\nRead notes.md.\n# Work in progress\nFinish the task.\n# Decisions and rationale\nNone.\n# Blockers and uncertainty\nNone.\n# Ordered next steps\nAnswer.\n# Critical references\nnotes.md";

/// A read tool call whose usage reports `prompt_tokens` of measured occupancy.
fn measured_read(prompt_tokens: u64) -> Reply {
    Reply::Sse(
        tool_call("call_850", "read", "{\"files\":[{\"path\":\"notes.md\"}]}").replace(
            "\"prompt_tokens\":10,\"completion_tokens\":4,\"total_tokens\":14",
            &format!(
                "\"prompt_tokens\":{prompt_tokens},\"completion_tokens\":4,\"total_tokens\":{}",
                prompt_tokens + 4
            ),
        ),
    )
}

fn run(completions: Vec<Reply>) -> (support::Finished, Stub) {
    run_with(completions, true)
}

fn run_with(completions: Vec<Reply>, headless: bool) -> (support::Finished, Stub) {
    run_with_notes(completions, headless, "the contents")
}

fn run_with_notes(
    completions: Vec<Reply>,
    headless: bool,
    notes: &str,
) -> (support::Finished, Stub) {
    let stub = Stub::start(Plan {
        completions,
        context_length: Some(272_000),
        ..Plan::default()
    });
    let ego = Ego::against(&stub).args(["--sandbox", "off"]);
    ego.file("notes.md", notes);
    if headless {
        ego.home_file("config.toml", "[compaction]\nheadless = true\n");
    }
    let finished = ego
        .args([
            "--model",
            "ollama/qwen3",
            "--session-id",
            support::FIXTURE_SESSION_ID,
            "--retry",
            "0",
            "--output",
            "jsonl",
            "Read notes.md",
        ])
        .run();
    (finished, stub)
}

fn of_type<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|event| event["type"] == kind)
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

fn assert_recovered(finished: &support::Finished, stub: &Stub) {
    assert_eq!(finished.code, Some(0), "stderr: {}", finished.stderr);
    let events = finished.events();
    let compacted = of_type(&events, "session_compacted");
    assert_eq!(compacted.len(), 1, "one lineage event: {events:?}");
    let compacted = compacted[0];
    assert_eq!(compacted["source"], support::FIXTURE_SESSION_ID);
    let target = compacted["target"].as_str().expect("target session id");
    assert_eq!(target, support::FIXTURE_SESSION_ID);
    assert!(compacted["source_seq"].as_u64().is_some(), "{compacted}");
    let started = of_type(&events, "session_started");
    assert_eq!(started.len(), 1, "one same-session header: {events:?}");
    assert_eq!(started[0]["session"], target);
    let answer = of_type(&events, "item_completed")
        .into_iter()
        .rev()
        .find(|event| event["kind"] == "agent_message")
        .expect("a final answer");
    assert_eq!(answer["text"], "RECOVERED-850");
    let completed = of_type(&events, "turn_completed");
    assert_eq!(completed.last().expect("a final turn")["ok"], true);
    let requests = stub.generations();
    assert_eq!(requests.len(), 3, "tool turn, checkpoint, continuation");
    // The seed keeps the latest user request by design; the tool result of the
    // source tail must not cross into the successor.
    assert!(
        !request_contains(&requests[2], "the contents"),
        "the successor must not copy the source conversation tail"
    );
    assert!(request_contains(&requests[2], "CHECKPOINT-850-MARKER"));
}

// Catches: a headless run whose window is exhausted stops with exit 4 instead of compacting.
#[test]
fn an_exhausted_headless_run_compacts_and_continues_in_the_successor() {
    let (finished, stub) = run(vec![
        measured_read(280_000),
        Reply::Sse(text(CHECKPOINT)),
        Reply::Sse(text("RECOVERED-850")),
    ]);
    assert_recovered(&finished, &stub);
}

// Catches: a headless tool turn sends another generation past the 90% threshold instead of yielding.
#[test]
fn a_headless_tool_turn_at_the_threshold_compacts_before_the_next_generation() {
    let (finished, stub) = run(vec![
        measured_read(244_800),
        Reply::Sse(text(CHECKPOINT)),
        Reply::Sse(text("RECOVERED-850")),
    ]);
    assert_recovered(&finished, &stub);
}

// Catches: the pre-send check using only the last measurement: 240000 measured
// tokens are below the 244800 threshold, but the unsent read result (about 10000
// estimated tokens) pushes the next request over it. Without the projection the
// run sends that request and answers with the checkpoint text instead of
// compacting first and continuing in the successor.
#[test]
fn a_projected_overflow_compacts_before_sending_and_continues_in_the_successor() {
    let notes = "PROJECTED-1208 unsent result line\n".repeat(900);
    let (finished, stub) = run_with_notes(
        vec![
            measured_read(240_000),
            Reply::Sse(text(CHECKPOINT)),
            Reply::Sse(text("RECOVERED-850")),
        ],
        true,
        &notes,
    );
    assert_recovered(&finished, &stub);
    let requests = stub.generations();
    assert!(
        !request_contains(&requests[2], "PROJECTED-1208"),
        "the over-window tool result must not reach the successor"
    );
}

// Catches: a failed headless compaction exits 0, spins on the provider, or loses its typed error.
#[test]
fn a_failed_headless_compaction_keeps_the_typed_overflow_and_exit_four() {
    let (finished, stub) = run(vec![measured_read(280_000), Reply::Status(400)]);
    assert_eq!(finished.code, Some(4), "stderr: {}", finished.stderr);
    let events = finished.events();
    assert!(
        of_type(&events, "session_compacted").is_empty(),
        "{events:?}"
    );
    let settled = of_type(&events, "turn_completed");
    assert!(
        settled
            .iter()
            .any(|turn| turn["exit_reason"] == "ContextOverflow"),
        "the source turn keeps its typed overflow: {settled:?}"
    );
    assert!(
        finished
            .stderr
            .contains("compaction could not be completed:"),
        "stderr: {}",
        finished.stderr
    );
    assert_eq!(stub.generations().len(), 2, "failed recovery must not spin");
}

// Catches: a headless run compacts without the user's opt-in, spending paid requests unasked.
#[test]
fn without_the_opt_in_an_exhausted_headless_run_ends_with_exit_four_and_no_compaction() {
    let (finished, stub) = run_with(
        vec![measured_read(280_000), Reply::Sse(text(CHECKPOINT))],
        false,
    );
    assert_eq!(finished.code, Some(4), "stderr: {}", finished.stderr);
    let events = finished.events();
    assert!(
        of_type(&events, "session_compacted").is_empty(),
        "{events:?}"
    );
    assert!(
        of_type(&events, "turn_completed")
            .iter()
            .any(|turn| turn["exit_reason"] == "ContextOverflow"),
        "{events:?}"
    );
    assert_eq!(stub.generations().len(), 1, "no summarizer request is sent");
}

fn journal_of(
    places: &support::Places,
    session: &str,
) -> Vec<ego_core::event::domain::DomainEvent> {
    journal_at(places.home_path(), session)
}

fn journal_at(home: &std::path::Path, session: &str) -> Vec<ego_core::event::domain::DomainEvent> {
    use ego_core::store::session_store::SessionEntry;
    std::fs::read_to_string(home.join("sessions").join(session).join("events.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter_map(|record| record.get("payload").cloned())
        .filter_map(
            |payload| match serde_json::from_value::<SessionEntry>(payload).unwrap() {
                SessionEntry::Event(event) => Some(event),
                _ => None,
            },
        )
        .collect()
}

// Catches: automatic headless compaction is disabled for a session with session
// roots (exit 4, unrecoverable), or its successor starts without the source's
// durable root receipt and would need a new prompt.
#[test]
fn a_headless_run_with_session_roots_compacts_and_the_successor_journals_them() {
    use ego_core::event::domain::{DomainEvent, Envelope, EventKind};
    use ego_core::event::id::{EventId, Producer, Seq, SessionId, TurnId};
    use ego_core::event::time::Timestamp;
    use ego_core::permit::{CanonPath, ProfileRoot, RootAccess};
    use ego_core::store::session_store::SessionStore;
    use std::str::FromStr;

    let places = support::Places::new();
    places.file("notes.md", "the contents");
    let outside = tempfile::tempdir().unwrap();
    let outside = std::fs::canonicalize(outside.path()).unwrap();
    let seeded = Stub::start(Plan {
        completions: vec![Reply::Sse(text("SEEDED-1199"))],
        context_length: Some(272_000),
        ..Plan::default()
    });
    places
        .ego(&seeded)
        .home_file("config.toml", "[compaction]\nheadless = true\n");
    let first = places
        .ego(&seeded)
        .args([
            "--sandbox",
            "off",
            "--model",
            "ollama/qwen3",
            "--session-id",
            support::FIXTURE_SESSION_ID,
            "--retry",
            "0",
            "Seed the session",
        ])
        .run();
    assert_eq!(first.code, Some(0), "stderr: {}", first.stderr);
    let granted = ProfileRoot::new(CanonPath::new(outside.to_str().unwrap()), RootAccess::Read);
    let store = ego_tools::store::JsonlStore::new(
        places.home_path().join("sessions"),
        std::fs::canonicalize(places.workspace_path()).unwrap(),
        Box::new(ego_tools::store::OsIo),
    );
    store
        .append(
            &SessionId::from_str(support::FIXTURE_SESSION_ID).unwrap(),
            &DomainEvent {
                env: Envelope {
                    seq: Seq::default(),
                    id: EventId::new(),
                    turn: TurnId::new(),
                    item: None,
                    parent: None,
                    ts: Timestamp::from_millis(1_000),
                    producer: Producer::Main,
                },
                kind: EventKind::SessionRootGranted {
                    root: granted.clone(),
                },
            },
        )
        .expect("owner root receipt is durable");

    let stub = Stub::start(Plan {
        completions: vec![
            measured_read(280_000),
            Reply::Sse(text(CHECKPOINT)),
            Reply::Sse(text("RECOVERED-850")),
        ],
        context_length: Some(272_000),
        ..Plan::default()
    });
    let finished = places
        .ego(&stub)
        .subcommand("resume")
        .args([
            support::FIXTURE_SESSION_ID,
            "--sandbox",
            "off",
            "--model",
            "ollama/qwen3",
            "--retry",
            "0",
            "--output",
            "jsonl",
            "Read notes.md",
        ])
        .run();
    assert_eq!(finished.code, Some(0), "stderr: {}", finished.stderr);
    let events = finished.events();
    let compacted = of_type(&events, "session_compacted");
    assert_eq!(compacted.len(), 1, "one lineage event: {events:?}");
    let target = compacted[0]["target"].as_str().expect("target session id");
    let carried = journal_of(&places, target)
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::SessionRootGranted { root } => Some(root),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(carried, vec![granted], "successor journals the source root");
}

mod parity;

// Catches: a background task child that reaches the window settles as a context
// overflow and its parent receives nothing, although a headless run compacts and
// continues (1261-f404). The child compacts without `compaction.headless`: no host
// follows it. The child's requests are routed by its prompt; the parent's and the
// successor's requests share the remaining replies, so those replies are identical.
#[test]
fn a_background_task_child_that_reaches_the_threshold_compacts_instead_of_failing() {
    let child_prompt = "Read notes.md and answer CHILD-1261";
    let stub = Stub::start_concurrent(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "child_1261",
                "task",
                &serde_json::json!({"name": "Read notes", "prompt": child_prompt, "background": true})
                    .to_string(),
            )),
            Reply::Sse(text("DONE-1261")),
        ],
        prompt_completions: vec![(
            child_prompt.into(),
            vec![measured_read(280_000), Reply::Sse(text(CHECKPOINT))],
        )],
        context_length: Some(272_000),
        ..Plan::default()
    });
    let ego = Ego::against(&stub).args(["--sandbox", "off"]);
    ego.file("notes.md", "the contents");
    let finished = ego
        .args([
            "--model",
            "ollama/qwen3",
            "--retry",
            "0",
            "--output",
            "jsonl",
            "Delegate the reading",
        ])
        .run();
    assert_eq!(finished.code, Some(0), "stderr: {}", finished.stderr);
    let requests = stub.generations();
    let bodies: Vec<String> = requests.iter().map(Value::to_string).collect();
    assert!(
        bodies
            .iter()
            .any(|body| body.contains("CHECKPOINT-850-MARKER")),
        "the child never compacted: {} requests",
        bodies.len()
    );
    assert!(
        !bodies.iter().any(|body| body.contains("ContextOverflow")),
        "the parent was told the child overflowed"
    );
}

// Catches: the parent losing track of a background child once compaction gives it a
// new session id: the child's one task invocation must settle as returned with the
// run id the parent journaled at spawn, and its worklist must reach the successor
// journal (1261-f404).
#[test]
fn a_compacted_background_child_keeps_its_task_identity_and_worklist() {
    use ego_core::event::domain::{EventKind, SubagentTerminal};
    let child_prompt = "Read notes.md and answer CHILD-1261";
    let worklist = Reply::Sse(tool_call(
        "child_worklist",
        "worklist",
        &serde_json::json!({"operation":"replace", "id":null, "status":null, "reason":null,
            "steps":[{"id":"keep-me", "text":"Survive compaction", "status":"pending", "reason":null}]})
        .to_string(),
    ));
    let stub = Stub::start_concurrent(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "child_1261",
                "task",
                &serde_json::json!({"name": "Read notes", "prompt": child_prompt, "background": true})
                    .to_string(),
            )),
            Reply::Sse(text("DONE-1261")),
        ],
        prompt_completions: vec![(
            child_prompt.into(),
            vec![worklist, measured_read(280_000), Reply::Sse(text(CHECKPOINT))],
        )],
        context_length: Some(272_000),
        ..Plan::default()
    });
    let ego = Ego::against(&stub).args(["--sandbox", "off"]);
    ego.file("notes.md", "the contents");
    let home = ego.home_path().to_path_buf();
    let finished = ego
        .args([
            "--model",
            "ollama/qwen3",
            "--retry",
            "0",
            "--output",
            "jsonl",
            "Delegate the reading",
        ])
        .run();
    assert_eq!(finished.code, Some(0), "stderr: {}", finished.stderr);
    let home = home.as_path();
    let journals: Vec<(String, Vec<_>)> = std::fs::read_dir(home.join("sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|session| {
            home.join("sessions")
                .join(session)
                .join("events.jsonl")
                .is_file()
        })
        .map(|session| {
            let events = journal_at(home, &session);
            (session, events)
        })
        .collect();
    let (parent, parent_events) = journals
        .iter()
        .find(|(_, events)| {
            events
                .iter()
                .any(|e| matches!(e.kind, EventKind::SubagentSpawned { .. }))
        })
        .expect("the parent journal records the spawn");
    let spawned: Vec<_> = parent_events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::SubagentSpawned { invocation, child } => Some((*invocation, *child)),
            _ => None,
        })
        .collect();
    assert_eq!(spawned.len(), 1, "one task, one spawn: {spawned:?}");
    let settled: Vec<_> = parent_events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::SubagentSettled {
                invocation,
                child,
                terminal,
            } => Some((*invocation, *child, terminal.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(settled.len(), 1, "one task, one settlement: {settled:?}");
    assert_eq!(
        settled[0].0, spawned[0].0,
        "settled under the original invocation id"
    );
    assert_eq!(
        settled[0].1.as_ref(),
        Some(&spawned[0].1),
        "settled by the spawned run id"
    );
    assert!(
        matches!(settled[0].2, SubagentTerminal::Returned { .. }),
        "{:?}",
        settled[0].2
    );
    let source = spawned[0].1.session_id().to_string();
    assert_eq!(journals.len(), 2, "parent and one stable child journal");
    let successor = journals
        .iter()
        .find(|(session, _)| *session == source)
        .expect("compaction retained the spawned child's journal");
    assert_ne!(
        &successor.0, parent,
        "the child keeps its independent identity"
    );
    assert_eq!(
        successor
            .1
            .iter()
            .filter(|event| matches!(event.kind, EventKind::ContextCompacted { .. }))
            .count(),
        1,
        "the child committed one checkpoint",
    );
    assert!(
        successor
            .1
            .iter()
            .any(|e| matches!(&e.kind, EventKind::PlanUpdated { update }
            if format!("{update:?}").contains("keep-me"))),
        "the child's worklist did not reach its successor journal"
    );
}

// Catches: a foreground task child that overflows returns an uninformative result:
// the parent must learn how long it ran and what partial evidence exists (1261-f404).
// Foreground children share the parent's journal and do not compact (documented contract).
#[test]
fn a_foreground_task_child_that_overflows_reports_its_elapsed_time_and_partial_text() {
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "child_1261",
                "task",
                &serde_json::json!({"name": "Read notes", "prompt": "Read notes.md and answer"})
                    .to_string(),
            )),
            measured_read(280_000),
            Reply::Sse(text("PARENT-1261-DONE")),
        ],
        context_length: Some(272_000),
        ..Plan::default()
    });
    let ego = Ego::against(&stub).args(["--sandbox", "off"]);
    ego.file("notes.md", "the contents");
    let finished = ego
        .args([
            "--model",
            "ollama/qwen3",
            "--retry",
            "0",
            "--output",
            "jsonl",
            "Delegate",
        ])
        .run();
    assert_eq!(finished.code, Some(0), "stderr: {}", finished.stderr);
    let last = stub
        .generations()
        .last()
        .expect("parent request")
        .to_string();
    assert!(
        last.contains("Child ended: context window exhausted after")
            && last.contains("no assistant text"),
        "{last}"
    );
}
