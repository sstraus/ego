//! ACP v2 standard updates (plan Step 8, R#14 #15 #16 #17 #24 #25 #7):
//! notices, plans, child tasks, compaction in the same session, tool diffs,
//! exec terminals, per-tool cancellation and the background snapshot.

use std::sync::Arc;
use std::time::Duration;

use ego_acp_durable::project::{AcpNotice, NoticeAction, project_notice_v2};
use ego_acp_durable::serve::AcpNotices;
use ego_core::event::id::{ItemId, Seq, SessionId, TurnId};
use ego_core::generator::types::ErrorKind;
use ego_core::plan::{PlanStep, PlanUpdate, StepStatus};
use ego_core::public::{ChildIdentity, ChildPhase, ItemKind, PublicEvent};
use ego_core::run::{RunController, RunRetention};
use serde_json::{Value, json};

use crate::support::{Connected, DurableAcpFixture};

const ROOT: &str = crate::support::WORKSPACE;
const WAIT: Duration = Duration::from_secs(5);

async fn initialized(connection: &mut Connected) {
    let (answer, _) = connection
        .request(
            "initialize",
            json!({"protocolVersion": 2, "info": {"name": "v2-test", "version": "0"}, "capabilities": {}}),
        )
        .await;
    assert_eq!(answer["result"]["protocolVersion"], 2, "{answer}");
}

async fn opened(connection: &mut Connected) -> String {
    initialized(connection).await;
    let (answer, _) = connection
        .request("session/new", json!({"cwd": ROOT}))
        .await;
    answer["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("v2 session/new opens a session: {answer}"))
        .to_owned()
}

fn prompt(session: &str) -> Value {
    json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]})
}

fn update(frame: &Value) -> Option<&Value> {
    (frame["method"] == "session/update").then(|| &frame["params"]["update"])
}

fn updates<'a>(frames: &'a [Value], kind: &str) -> Vec<&'a Value> {
    frames
        .iter()
        .filter_map(update)
        .filter(|update| update["sessionUpdate"] == kind)
        .collect()
}

async fn until_idle(connection: &mut Connected) -> Vec<Value> {
    let mut frames = Vec::new();
    loop {
        let frame = tokio::time::timeout(WAIT, connection.frame())
            .await
            .unwrap_or_else(|_| panic!("the turn never went idle; saw {frames:#?}"));
        let idle = update(&frame).is_some_and(|update| {
            update["sessionUpdate"] == "state_update" && update["state"] == "idle"
        });
        frames.push(frame);
        if idle {
            return frames;
        }
    }
}

/// One turn that publishes `events`, every frame up to its `idle`.
async fn turn_with(events: Vec<PublicEvent>) -> Vec<Value> {
    let fixture = DurableAcpFixture::new();
    *fixture.executor.child_events.lock().unwrap() = events;
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    connection
        .send_request("session/prompt", prompt(&session))
        .await;
    let frames = until_idle(&mut connection).await;
    connection.abort().await;
    frames
}

fn tool_started(item: ItemId, name: &str, input: Value) -> PublicEvent {
    PublicEvent::ItemStarted {
        turn: TurnId::new(),
        item,
        kind: ItemKind::Tool,
        name: Some(name.to_owned()),
        text: Some(input.to_string()),
    }
}

fn tool_completed(item: ItemId) -> PublicEvent {
    PublicEvent::ItemCompleted {
        turn: TurnId::new(),
        item,
        kind: ItemKind::Tool,
        ok: true,
        text: Some("done".to_owned()),
    }
}

fn id(item: ItemId) -> Value {
    serde_json::to_value(item).unwrap()
}

// catches: a v2 notice still sent as v1's session_info_update metadata, or
// its action under a bare `_meta.ego` key.
#[tokio::test]
async fn a_notice_is_a_standard_notice_with_its_action_in_the_namespace() {
    let frames = turn_with(vec![PublicEvent::Error {
        turn: TurnId::new(),
        item: None,
        message: "the post-tool hook failed".to_owned(),
        kind: ErrorKind::Unclassified,
    }])
    .await;
    let notices = updates(&frames, "notice");
    assert_eq!(notices.len(), 1, "{frames:#?}");
    assert_eq!(notices[0]["title"], "the post-tool hook failed");
    assert_eq!(notices[0]["severity"], "error");
    assert!(
        updates(&frames, "session_info_update").is_empty(),
        "{frames:#?}"
    );

    let card = serde_json::to_value(project_notice_v2(&AcpNotice {
        id: "card-1".to_owned(),
        text: "Results are ready".to_owned(),
        action: NoticeAction::Answer {
            question_id: "q-1".to_owned(),
        },
    }))
    .unwrap();
    assert_eq!(card["sessionUpdate"], "notice", "{card}");
    assert_eq!(card["title"], "Results are ready");
    assert_eq!(card["severity"], "info");
    assert_eq!(
        card["_meta"]["it.straus.ego/action"],
        json!({"kind": "answer", "question_id": "q-1"}),
        "{card}"
    );
    assert_eq!(card["_meta"]["it.straus.ego/noticeId"], "card-1");
    assert!(card["_meta"].get("ego").is_none(), "{card}");
}

// catches: the worklist sent as v1's `plan`, or a blocked step reported with
// no trace of why it is not progressing.
#[tokio::test]
async fn a_plan_is_a_plan_update_with_the_blocked_status_in_meta() {
    let step = |id: &str, status| PlanStep {
        id: id.to_owned(),
        text: format!("step {id}"),
        status,
        reason: None,
    };
    let frames = turn_with(vec![PublicEvent::PlanUpdated {
        turn: TurnId::new(),
        update: PlanUpdate::Replace {
            steps: vec![
                step("a", StepStatus::Blocked),
                step("b", StepStatus::InProgress),
            ],
        },
    }])
    .await;
    let plans = updates(&frames, "plan_update");
    assert_eq!(plans.len(), 1, "{frames:#?}");
    let plan = &plans[0]["plan"];
    assert_eq!(plan["type"], "items", "{plan}");
    assert_eq!(plan["planId"], "worklist");
    assert_eq!(plan["entries"][0]["status"], "pending");
    assert_eq!(
        plan["entries"][0]["_meta"]["it.straus.ego/status"],
        "blocked"
    );
    assert_eq!(plan["entries"][1]["status"], "in_progress");
    assert!(updates(&frames, "plan").is_empty(), "{frames:#?}");
}

// catches: child work invisible to a v2 host, which must understand
// `subagent_update`, or missing from the background snapshot.
#[tokio::test]
async fn a_child_task_is_a_subagent_update_and_background_work() {
    let child = ChildIdentity::Foreground {
        turn: TurnId::new(),
    };
    let child_id = id_of_turn(&child);
    let fixture = DurableAcpFixture::new();
    *fixture.executor.child_events.lock().unwrap() = vec![PublicEvent::ChildLifecycle {
        turn: TurnId::new(),
        item: ItemId::new(),
        child,
        phase: ChildPhase::Started,
    }];
    fixture.block_next_turn();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    connection
        .send_request("session/prompt", prompt(&session))
        .await;
    fixture.turn_began().await;
    fixture.release_turn();
    let frames = until_idle(&mut connection).await;
    let children = updates(&frames, "subagent_update");
    assert_eq!(children.len(), 1, "{frames:#?}");
    assert_eq!(children[0]["sessionId"], child_id);
    assert_eq!(children[0]["state"]["state"], "running");
    assert!(
        updates(&frames, "state_update").iter().any(|state| {
            state["state"] == "running"
                && state["background"].as_array().is_some_and(|work| {
                    work.contains(&json!({"type": "subagent", "sessionId": child_id}))
                })
        }),
        "the running child is background work: {frames:#?}"
    );
    let idle = updates(&frames, "state_update").pop().unwrap();
    assert_eq!(
        idle["background"],
        json!([]),
        "a foreground child ends with its turn: {idle}"
    );
    connection.abort().await;
}

fn id_of_turn(child: &ChildIdentity) -> Value {
    match child {
        ChildIdentity::Foreground { turn } => serde_json::to_value(turn).unwrap(),
        ChildIdentity::Durable { run, .. } => json!(run.session_id().to_string()),
    }
}

// catches: a child's own session listed beside its parent, or resumable
// behind the parent's back.
#[tokio::test]
async fn children_are_not_listed_and_cannot_be_resumed() {
    let fixture = DurableAcpFixture::new();
    let parent = fixture.seed_running_session(ROOT);
    let child = fixture.seed_child_session(ROOT, &parent);
    let mut connection = Connected::new(fixture.router());
    initialized(&mut connection).await;
    let (listed, _) = connection.request("session/list", json!({})).await;
    let ids: Vec<&str> = listed["result"]["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("v2 session/list answers sessions: {listed}"))
        .iter()
        .filter_map(|session| session["sessionId"].as_str())
        .collect();
    assert!(ids.contains(&parent.as_str()), "{listed}");
    assert!(!ids.contains(&child.as_str()), "{listed}");
    let (resumed, _) = connection
        .request("session/resume", json!({"sessionId": child, "cwd": ROOT}))
        .await;
    assert_eq!(resumed["error"]["code"], -32602, "{resumed}");
    connection.abort().await;
}

// catches: a compaction that moves a v2 client to a new session id, or a
// successor binding that lives only in memory and is lost on restart.
#[tokio::test]
async fn compaction_stays_in_the_same_session_and_its_binding_survives_a_restart() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    let successor = fixture.seed_compaction_child(&session);
    *fixture.executor.child_events.lock().unwrap() = vec![PublicEvent::SessionCompacted {
        source: session.parse().unwrap(),
        source_seq: Seq::ZERO,
        target: successor.parse().unwrap(),
    }];
    connection
        .send_request("session/prompt", prompt(&session))
        .await;
    let frames = until_idle(&mut connection).await;
    let compactions: Vec<_> = frames
        .iter()
        .filter(|frame| {
            update(frame).is_some_and(|update| update["sessionUpdate"] == "compaction_update")
        })
        .collect();
    assert_eq!(compactions.len(), 1, "{frames:#?}");
    assert_eq!(compactions[0]["params"]["sessionId"], session);
    assert_eq!(compactions[0]["params"]["update"]["status"], "completed");
    assert!(
        frames
            .iter()
            .all(|frame| frame["params"]["sessionId"] != successor),
        "the successor id never reaches the wire: {frames:#?}"
    );
    connection.abort().await;

    // A new server: nothing in memory names the successor.
    fixture.executor.child_events.lock().unwrap().clear();
    let successor_id: SessionId = successor.parse().unwrap();
    let runs = || {
        RunController::new(
            Arc::clone(&fixture.store),
            Arc::clone(&fixture.executor),
            Arc::new(crate::support::TestClock),
            Arc::new(crate::support::TestIds::default()),
            RunRetention::new(std::num::NonZeroUsize::new(2).unwrap()).unwrap(),
        )
    };
    assert!(
        futures::executor::block_on(runs().status_by_session(successor_id)).is_err(),
        "no turn ran in the successor before the restart"
    );
    let mut restarted = Connected::new(fixture.router());
    initialized(&mut restarted).await;
    let (resumed, _) = restarted
        .request("session/resume", json!({"sessionId": session, "cwd": ROOT}))
        .await;
    assert!(resumed.get("error").is_none(), "{resumed}");
    restarted
        .send_request("session/prompt", prompt(&session))
        .await;
    let frames = until_idle(&mut restarted).await;
    assert!(
        frames
            .iter()
            .all(|frame| frame["params"]["sessionId"] != successor),
        "{frames:#?}"
    );
    assert!(
        futures::executor::block_on(runs().status_by_session(successor_id)).is_ok(),
        "after the restart the session id drives the successor"
    );
    restarted.abort().await;
}

// catches: an edit reported as plain text, so a client cannot offer the
// changed files for review.
#[tokio::test]
async fn an_edit_reports_the_changed_files_as_diff_changes() {
    let item = ItemId::new();
    let frames = turn_with(vec![
        tool_started(
            item,
            "edit",
            json!({"files": [{"path": "src/lib.rs", "edits": []}]}),
        ),
        tool_completed(item),
    ])
    .await;
    let calls = updates(&frames, "tool_call_update");
    assert_eq!(calls[0]["kind"], "edit", "{calls:#?}");
    let last = calls.last().unwrap();
    assert_eq!(last["status"], "completed");
    let diff = last["content"]
        .as_array()
        .and_then(|content| content.iter().find(|block| block["type"] == "diff"))
        .unwrap_or_else(|| panic!("the edit carries a diff: {last}"));
    assert_eq!(
        diff["changes"],
        json!([{"operation": "modify", "path": std::path::Path::new(ROOT).join("src/lib.rs")}]),
        "{diff}"
    );
}

// catches: exec output folded into the tool result instead of a live
// terminal, or a terminal the tool call does not point at.
#[tokio::test]
async fn an_exec_is_a_terminal_with_output_chunks() {
    let item = ItemId::new();
    let frames = turn_with(vec![
        tool_started(item, "exec", json!({"argv": ["echo", "hi"]})),
        PublicEvent::ItemDelta {
            turn: TurnId::new(),
            item,
            kind: ItemKind::Tool,
            text: "hi\n".to_owned(),
        },
        tool_completed(item),
    ])
    .await;
    let started = &updates(&frames, "tool_call_update")[0];
    assert_eq!(started["kind"], "execute", "{started}");
    assert_eq!(
        started["content"],
        json!([{"type": "terminal", "terminalId": id(item)}])
    );
    assert!(started["capabilities"]["cancel"].is_object(), "{started}");
    let terminals = updates(&frames, "terminal_update");
    assert_eq!(terminals[0]["terminalId"], id(item), "{terminals:#?}");
    assert_eq!(terminals[0]["command"], "echo hi");
    let chunks = updates(&frames, "terminal_output_chunk");
    assert_eq!(chunks.len(), 1, "{frames:#?}");
    assert_eq!(chunks[0]["data"], "aGkK", "base64 of the output");
    assert!(terminals.last().unwrap()["exitStatus"].is_object());
}

// catches: `tool_call/cancel` cancelling the whole turn, or reporting the
// exec `cancelled` although the turn never accepted the cancellation. This
// double runs no turn coordinator, so nothing can accept it: the request is
// refused and the turn ends normally. The accepted path, where the exec alone
// ends `cancelled` and the turn goes on, runs against a real turn in
// ego-cli's `acp_v2_tool_cancel`.
#[tokio::test]
async fn a_tool_cancel_the_turn_does_not_accept_is_refused_and_the_turn_goes_on() {
    let item = ItemId::new();
    let fixture = DurableAcpFixture::new();
    *fixture.executor.child_events.lock().unwrap() =
        vec![tool_started(item, "exec", json!({"argv": ["sleep", "9"]}))];
    fixture.block_next_turn();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    connection
        .send_request("session/prompt", prompt(&session))
        .await;
    fixture.turn_began().await;
    let (unknown, mut frames) = connection
        .request(
            "tool_call/cancel",
            json!({"sessionId": session, "toolCallId": "not-a-call"}),
        )
        .await;
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
    let cancel = connection
        .send_request(
            "tool_call/cancel",
            json!({"sessionId": session, "toolCallId": id(item)}),
        )
        .await;
    fixture.release_turn();
    frames.extend(until_idle(&mut connection).await);
    let answer = loop {
        if let Some(answer) = frames.iter().find(|frame| frame["id"] == cancel) {
            break answer.clone();
        }
        frames.push(
            tokio::time::timeout(WAIT, connection.frame())
                .await
                .expect("the cancellation is answered"),
        );
    };
    assert_eq!(answer["error"]["code"], -32602, "{answer}");
    assert!(
        updates(&frames, "state_update").iter().any(|state| {
            state["background"] == json!([{"type": "terminal", "terminalId": id(item)}])
        }),
        "the running exec is background work: {frames:#?}"
    );
    assert!(
        updates(&frames, "tool_call_update")
            .iter()
            .all(|call| call["status"] != "cancelled"),
        "{frames:#?}"
    );
    let idle = updates(&frames, "state_update").pop().unwrap();
    assert_eq!(idle["stopReason"], "end_turn", "{idle}");
    connection.abort().await;
}

// catches: an out-of-turn card never reaching a v2 connection, reaching it in
// v1's `session_info_update` shape, or a v2 seat accepting a result-resume
// prompt that only a v1 turn reply can serve.
#[tokio::test]
async fn an_out_of_turn_card_reaches_a_v2_session_as_a_standard_notice() {
    let notices = AcpNotices::default();
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router_with_notices(notices.clone()));
    let session = opened(&mut connection).await;
    let card = AcpNotice {
        id: "card-7".to_owned(),
        text: "Worker finished: RESULT".to_owned(),
        action: NoticeAction::OpenResult {
            path: "/workspace/results/worker.md".into(),
        },
    };
    let wire = session.clone().into();
    notices
        .publish(&wire, &card)
        .expect("a v2 session receives a notice between turns");
    let frames = connection.announced(ROOT).await;
    assert_eq!(frames.len(), 1, "exactly one notice: {frames:#?}");
    assert_eq!(frames[0]["params"]["sessionId"], session);
    let notice = update(&frames[0]).expect("a session update");
    assert_eq!(notice["sessionUpdate"], "notice", "{notice}");
    assert_eq!(notice["title"], "Worker finished: RESULT");
    assert_eq!(notice["severity"], "info");
    assert_eq!(
        notice["_meta"]["it.straus.ego/action"],
        json!({"kind": "open_result", "path": "/workspace/results/worker.md"}),
        "{notice}"
    );
    assert!(
        notices
            .resume(&wire, "card-7".to_owned(), "resume".to_owned())
            .is_err(),
        "a v2 seat serves live notices only"
    );
    connection.abort().await;
}
