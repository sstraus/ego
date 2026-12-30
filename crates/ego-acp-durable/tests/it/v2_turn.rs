//! The ACP v2 turn model (plan Step 6, R#1 #2 #4 #6 #27 #31): `session/prompt`
//! answers `messageId` at insertion, the turn reports `running`,
//! `requires_action` and `idle` on `state_update`, a busy prompt is inserted
//! instead of refused, an `idempotencyKey` names one submission, and every
//! failure after insertion is `idle` with `stopReason: error`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ego_acp_durable::project::idle_v2;
use ego_acp_durable::serve::{SessionConfinementAdmission, SessionConfinementFuture};
use ego_core::control::ControlError;
use ego_core::event::domain::ExitReason;
use ego_core::event::id::{ItemId, SessionId, TurnId};
use ego_core::permit::{Confinement, ExecObservation};
use ego_core::public::{ItemKind, PublicEvent};
use ego_core::run::{RunRoot, RunSettlement};
use serde_json::{Value, json};

use crate::support::{Connected, DurableAcpFixture};

const ROOT: &str = crate::support::WORKSPACE;
#[cfg(not(windows))]
const UPLOADS: &str = "/uploads";
#[cfg(windows)]
const UPLOADS: &str = r"C:\uploads";
const WAIT: Duration = Duration::from_secs(5);

async fn initialized(connection: &mut Connected) -> Value {
    connection
        .request(
            "initialize",
            json!({"protocolVersion": 2, "info": {"name": "v2-test", "version": "0"}, "capabilities": {}}),
        )
        .await
        .0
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

fn prompt(session: &str, text: &str, key: Option<&str>) -> Value {
    let mut params = json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]});
    if let Some(key) = key {
        params["idempotencyKey"] = json!(key);
    }
    params
}

fn state(frame: &Value) -> Option<&Value> {
    let update = &frame["params"]["update"];
    (frame["method"] == "session/update" && update["sessionUpdate"] == "state_update")
        .then_some(update)
}

/// Every frame up to and including the `idle` that ends the turn.
async fn until_idle(connection: &mut Connected) -> Vec<Value> {
    let mut frames = Vec::new();
    loop {
        let frame = tokio::time::timeout(WAIT, connection.frame())
            .await
            .unwrap_or_else(|_| panic!("the turn never went idle; saw {frames:#?}"));
        let idle = state(&frame).is_some_and(|update| update["state"] == "idle");
        frames.push(frame);
        if idle {
            return frames;
        }
    }
}

fn states(frames: &[Value]) -> Vec<String> {
    frames
        .iter()
        .filter_map(state)
        .map(|update| update["state"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn response(frames: &[Value], id: u64) -> (usize, &Value) {
    frames
        .iter()
        .enumerate()
        .find(|(_, frame)| frame["id"] == id && frame.get("method").is_none())
        .unwrap_or_else(|| panic!("request {id} was never answered: {frames:#?}"))
}

fn user_message(item: ItemId, text: &str) -> PublicEvent {
    PublicEvent::ItemCompleted {
        turn: TurnId::new(),
        item,
        kind: ItemKind::UserMessage,
        ok: true,
        text: Some(text.to_owned()),
    }
}

// catches: the v2 turn end still riding the prompt response, so a host waits
// for the whole turn before it learns the message was inserted.
#[tokio::test]
async fn prompt_answers_message_id_at_insertion_before_the_turn_goes_idle() {
    let fixture = DurableAcpFixture::new();
    let item = ItemId::new();
    fixture
        .executor
        .child_events
        .lock()
        .unwrap()
        .push(user_message(item, "hello"));
    fixture.block_next_turn();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    let id = connection
        .send_request("session/prompt", prompt(&session, "hello", Some("k-1")))
        .await;
    fixture.turn_began().await;
    let (answer, before) = tokio::time::timeout(WAIT, connection.response(id))
        .await
        .expect("the prompt is answered while its turn still runs");
    let message = serde_json::to_value(item).unwrap();
    assert_eq!(answer["result"]["messageId"], message, "{answer}");
    assert_eq!(states(&before), ["running"], "{before:#?}");
    fixture.release_turn();
    let after = until_idle(&mut connection).await;
    assert!(
        after.iter().any(|frame| {
            frame["params"]["update"]["sessionUpdate"] == "user_message"
                && frame["params"]["update"]["messageId"] == message
        }),
        "the user message carries the answered messageId: {after:#?}"
    );
    let idle = after.iter().rev().find_map(state).unwrap();
    assert_eq!(idle["stopReason"], "end_turn", "{idle}");
    connection.abort().await;
}

// catches: a permission wait invisible on v2, so a host shows a busy agent
// that is in fact waiting for the user.
#[tokio::test]
async fn a_permission_wait_reports_requires_action_then_running_then_idle() {
    let fixture = DurableAcpFixture::new();
    fixture.ask_permission_next_turn();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    let id = connection
        .send_request("session/prompt", prompt(&session, "run it", Some("k-1")))
        .await;
    let mut frames = Vec::new();
    let permission = loop {
        let frame = tokio::time::timeout(WAIT, connection.frame())
            .await
            .expect("permission request");
        if frame["method"] == "session/request_permission" {
            break frame;
        }
        frames.push(frame);
    };
    connection
        .answer(
            &permission,
            json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}}),
        )
        .await;
    frames.extend(until_idle(&mut connection).await);
    assert_eq!(
        states(&frames),
        ["running", "requires_action", "running", "idle"],
        "{frames:#?}"
    );
    let (at, answer) = response(&frames, id);
    assert!(answer["result"]["messageId"].is_string(), "{answer}");
    let idle_at = frames
        .iter()
        .rposition(|frame| state(frame).is_some())
        .unwrap();
    assert!(at < idle_at, "the response precedes idle: {frames:#?}");
    assert_eq!(state(&frames[idle_at]).unwrap()["stopReason"], "end_turn");
    connection.abort().await;
}

// catches: v2 still refusing a prompt sent while a turn runs (v1's -32600),
// which the standard forbids.
#[tokio::test]
async fn a_prompt_during_a_running_turn_is_inserted_not_refused() {
    let fixture = DurableAcpFixture::new();
    fixture.block_next_turn();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    let first = connection
        .send_request("session/prompt", prompt(&session, "first", Some("k-1")))
        .await;
    fixture.turn_began().await;
    let second = connection
        .send_request("session/prompt", prompt(&session, "second", Some("k-2")))
        .await;
    fixture.release_turn();
    let mut frames = until_idle(&mut connection).await;
    frames.extend(until_idle(&mut connection).await);
    let (_, first) = response(&frames, first);
    let (_, second) = response(&frames, second);
    assert!(second.get("error").is_none(), "{second}");
    assert!(second["result"]["messageId"].is_string(), "{second}");
    assert_ne!(first["result"]["messageId"], second["result"]["messageId"]);
    assert_eq!(
        fixture.executor_effect_counts().1,
        2,
        "the queued prompt ran"
    );
    connection.abort().await;
}

// Catches: a durable hold consuming a refused key, a later busy prompt
// overtaking it after release, or a concurrent retry submitting it twice.
#[tokio::test]
async fn busy_prompts_after_release_run_in_wire_order_and_retries_keep_their_message() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    let (paused, _) = connection
        .request(
            "_it.straus.ego/pause",
            json!({"v": 1, "sessionId": session, "requestId": "00000000-0000-0000-0000-000000001255"}),
        )
        .await;
    assert_eq!(paused["result"]["state"], "paused", "{paused}");
    let (refused, _) = connection
        .request("session/prompt", prompt(&session, "second", Some("k-2")))
        .await;
    assert_eq!(refused["error"]["code"], 1011, "{refused}");
    assert!(!fixture.has_run(&session), "a held prompt starts no run");
    let (released, _) = connection
        .request(
            "_it.straus.ego/resume",
            json!({"v": 1, "sessionId": session, "requestId": "00000000-0000-0000-0000-000000001256"}),
        )
        .await;
    assert_eq!(released["result"]["state"], "running", "{released}");

    fixture.block_next_turn();
    let first = connection
        .send_request("session/prompt", prompt(&session, "first", Some("k-1")))
        .await;
    fixture.turn_began().await;
    let second = connection
        .send_request("session/prompt", prompt(&session, "second", Some("k-2")))
        .await;
    let retry = connection
        .send_request("session/prompt", prompt(&session, "second", Some("k-2")))
        .await;
    let third = connection
        .send_request("session/prompt", prompt(&session, "third", Some("k-3")))
        .await;
    // A list response is an event-loop barrier while the first turn is blocked.
    let (listed, mut frames) =
        tokio::time::timeout(WAIT, connection.request("session/list", json!({})))
            .await
            .expect("a held prompt does not block the ACP connection");
    assert!(listed.get("result").is_some(), "{listed}");
    assert_eq!(fixture.executor_effect_counts().1, 1);
    fixture.release_turn();
    for _ in 0..3 {
        frames.extend(until_idle(&mut connection).await);
    }
    let (first_at, first) = response(&frames, first);
    let (second_at, second) = response(&frames, second);
    let (third_at, third) = response(&frames, third);
    let (_, retry) = response(&frames, retry);
    assert!(first_at < second_at && second_at < third_at, "{frames:#?}");
    assert_eq!(
        states(&frames),
        ["running", "idle", "running", "idle", "running", "idle"],
        "each distinct submission owns its turn: {frames:#?}"
    );
    let original = &second["result"]["messageId"];
    assert!(original.is_string(), "{second}");
    assert_eq!(&retry["result"]["messageId"], original, "{retry}");
    assert_ne!(&first["result"]["messageId"], original);
    assert_ne!(&third["result"]["messageId"], original);
    assert_eq!(fixture.executor_effect_counts().1, 3);
    connection.abort().await;
}

// ACP-LIST-002. Catches: a cwd filter naming a directory that does not exist
// refused as invalid params instead of listing no session.
#[tokio::test]
async fn acp_list_002_a_cwd_filter_no_session_uses_lists_an_empty_array() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    opened(&mut connection).await;
    let unused = format!("{}/no-session-here", crate::support::MISSING_ROOT);
    let (answer, _) = connection
        .request("session/list", json!({"cwd": unused}))
        .await;
    assert_eq!(answer["result"]["sessions"], json!([]), "{answer}");
    let (relative, _) = connection
        .request("session/list", json!({"cwd": "relative/dir"}))
        .await;
    assert_eq!(relative["error"]["code"], -32602, "{relative}");
    connection.abort().await;
}

// ACP-CANCEL-214. Catches: a prompt held behind a running turn answered with
// an internal error, or run as a new turn, after `session/cancel` covered it.
#[tokio::test]
async fn acp_cancel_214_a_prompt_held_when_session_cancel_arrives_is_request_cancelled() {
    let fixture = DurableAcpFixture::new();
    fixture.block_next_turn();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    let first = connection
        .send_request("session/prompt", prompt(&session, "first", Some("k-1")))
        .await;
    fixture.turn_began().await;
    let second = connection
        .send_request("session/prompt", prompt(&session, "second", Some("k-2")))
        .await;
    connection
        .notify("session/cancel", json!({"sessionId": session}))
        .await;
    fixture.release_turn();
    let mut frames = until_idle(&mut connection).await;
    if !frames
        .iter()
        .any(|frame| frame["id"] == second && frame.get("method").is_none())
    {
        let (answer, between) = tokio::time::timeout(WAIT, connection.response(second))
            .await
            .expect("the held prompt is answered");
        frames.extend(between);
        frames.push(answer);
    }
    let (_, first) = response(&frames, first);
    assert!(first["result"]["messageId"].is_string(), "{first}");
    let (_, second) = response(&frames, second);
    assert_eq!(second["error"]["code"], -32800, "{second}");
    assert_eq!(
        fixture.executor_effect_counts().1,
        1,
        "the cancelled prompt started no turn"
    );
    connection.abort().await;
}

// Catches: a client that believes a turn runs waits for ever after Stop, because a
// cancel with nothing in flight reports no state.
#[tokio::test]
async fn session_cancel_on_an_idle_session_reports_the_idle_state() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    connection
        .send_request("session/prompt", prompt(&session, "once", Some("k-1")))
        .await;
    until_idle(&mut connection).await;
    connection
        .notify("session/cancel", json!({"sessionId": session}))
        .await;
    let frames = until_idle(&mut connection).await;
    assert_eq!(states(&frames), ["idle"], "{frames:#?}");
    let idle = frames.last().and_then(state).expect("the idle state");
    // The state is a snapshot: this cancel stopped nothing.
    assert_eq!(idle.get("stopReason"), None, "{idle}");
    connection.abort().await;
}

// Catches: a cancel during a turn, with a prompt held behind it, reports a second idle.
#[tokio::test]
async fn session_cancel_during_a_turn_reports_one_idle() {
    let fixture = DurableAcpFixture::new();
    fixture.block_next_turn();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    connection
        .send_request("session/prompt", prompt(&session, "first", Some("k-1")))
        .await;
    fixture.turn_began().await;
    connection
        .send_request("session/prompt", prompt(&session, "held", Some("k-2")))
        .await;
    connection
        .notify("session/cancel", json!({"sessionId": session}))
        .await;
    // Its answer proves that the cancel before it was read while the turn still ran.
    let (listed, during) = connection.request("session/list", json!({})).await;
    assert!(listed["result"]["sessions"].is_array(), "{listed}");
    assert!(
        !states(&during).iter().any(|state| state == "idle"),
        "{during:#?}"
    );
    fixture.release_turn();
    until_idle(&mut connection).await;
    let (listed, after) = connection.request("session/list", json!({})).await;
    assert!(listed["result"]["sessions"].is_array(), "{listed}");
    assert!(states(&after).is_empty(), "{after:#?}");
    connection.abort().await;
}

// Catches: closing a session lets a held prompt reach durable admission.
#[tokio::test]
async fn closing_a_running_session_drops_held_prompts_before_admission() {
    let fixture = DurableAcpFixture::new();
    fixture.block_next_turn();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    connection
        .send_request("session/prompt", prompt(&session, "first", Some("k-1")))
        .await;
    fixture.turn_began().await;
    let held = connection
        .send_request("session/prompt", prompt(&session, "held", Some("k-2")))
        .await;
    let close = connection
        .send_request("session/close", json!({"sessionId": session}))
        .await;
    let (answer, _) = tokio::time::timeout(WAIT, connection.response(held))
        .await
        .expect("closing drops held prompts while the first turn winds down");
    assert_eq!(answer["error"]["code"], -32800, "{answer}");
    fixture.release_turn();
    let (closed, before) = tokio::time::timeout(WAIT, connection.response(close))
        .await
        .expect("close is answered after the first turn settles");
    assert!(closed.get("result").is_some(), "{closed}");
    assert_eq!(states(&before), ["idle"], "{before:#?}");
    assert_eq!(fixture.executor_effect_counts().1, 1);
    connection.abort().await;
}

// catches: a retried submission inserting a second message, or answering a
// different messageId than the original.
#[tokio::test]
async fn the_same_idempotency_key_answers_the_same_message_without_a_second_turn() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    let id = connection
        .send_request("session/prompt", prompt(&session, "once", Some("k-1")))
        .await;
    let frames = until_idle(&mut connection).await;
    let original = response(&frames, id).1["result"]["messageId"].clone();
    let (retry, between) = connection
        .request("session/prompt", prompt(&session, "once", Some("k-1")))
        .await;
    assert_eq!(retry["result"]["messageId"], original, "{retry}");
    assert!(
        states(&between).is_empty(),
        "a retry starts no turn: {between:#?}"
    );
    assert_eq!(fixture.executor_effect_counts().1, 1);
    connection.abort().await;
}

// catches: a client that lost the first answer opened a turn for its retry, and no
// `idle` ever ends that turn.
#[tokio::test]
async fn a_repeated_key_with_nothing_in_flight_is_answered_and_then_reports_idle() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    connection
        .send_request("session/prompt", prompt(&session, "once", Some("k-1")))
        .await;
    until_idle(&mut connection).await;
    let retry = connection
        .send_request("session/prompt", prompt(&session, "once", Some("k-1")))
        .await;
    let frames = until_idle(&mut connection).await;
    // `response` panics when the answer did not come before the idle.
    let (_, answer) = response(&frames, retry);
    assert!(answer["result"]["messageId"].is_string(), "{answer}");
    assert_eq!(states(&frames), ["idle"], "{frames:#?}");
    let idle = frames.last().and_then(state).expect("the idle state");
    assert_eq!(idle["stopReason"], "end_turn", "{idle}");
    connection.abort().await;
}

// catches: a repeated key reports the session idle while its original turn still runs.
#[tokio::test]
async fn a_repeated_key_reports_no_idle_while_its_original_turn_runs() {
    let fixture = DurableAcpFixture::new();
    fixture.block_next_turn();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    connection
        .send_request("session/prompt", prompt(&session, "once", Some("k-1")))
        .await;
    fixture.turn_began().await;
    connection
        .send_request("session/prompt", prompt(&session, "once", Some("k-1")))
        .await;
    let (_, before) = connection.request("session/list", json!({})).await;
    assert!(!states(&before).contains(&"idle".to_owned()), "{before:#?}");
    fixture.release_turn();
    until_idle(&mut connection).await;
    assert_eq!(fixture.executor_effect_counts().1, 1);
    connection.abort().await;
}

// catches: a keyed prompt whose retained receipts cannot be read starts its command anyway,
// so a retry after a store error repeats the command's effect.
#[tokio::test]
async fn a_keyed_prompt_is_refused_when_the_retained_receipts_cannot_be_read() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    // The run status read before it succeeds; the receipt read after it fails.
    fixture.fail_reads_after(1);
    let (answer, _) = connection
        .request("session/prompt", prompt(&session, "once", Some("k-err")))
        .await;
    assert_eq!(answer["error"]["code"], -32603, "{answer}");
    assert!(
        answer["error"]["data"]
            .as_str()
            .is_some_and(|data| data.contains("idempotency key")),
        "{answer}"
    );
    assert_eq!(fixture.executor_effect_counts().1, 0, "no command started");
    connection.abort().await;
}

// catches: an idempotency key forgotten with the connection: after a restart
// the run's retained receipt is the only place a retry can find its command.
#[test]
fn a_retained_receipt_is_found_by_its_digest_after_a_restart() {
    use ego_core::run::{RequestDigest, RunController, RunRetention};
    let fixture = DurableAcpFixture::new();
    let session: SessionId = fixture.seed_running_session(ROOT).parse().unwrap();
    let restarted = RunController::new(
        Arc::clone(&fixture.store),
        Arc::clone(&fixture.executor),
        Arc::new(crate::support::TEST_CLOCK),
        Arc::new(crate::support::TestIds::default()),
        RunRetention::new(std::num::NonZeroUsize::new(2).unwrap()).unwrap(),
    );
    let known = futures::executor::block_on(
        restarted.retained_request(session, &RequestDigest::parse("seed-running").unwrap()),
    )
    .unwrap();
    assert!(known.is_some(), "the seeded command is retained");
    let other = futures::executor::block_on(
        restarted.retained_request(session, &RequestDigest::parse("other").unwrap()),
    )
    .unwrap();
    assert_eq!(other, None);
}

// ACP-ERROR-003. Catches: a prompt naming an id that is no ego session id
// refused as invalid params instead of the standard -32002 with sessionId.
#[tokio::test]
async fn acp_error_003_a_prompt_naming_no_session_is_resource_not_found() {
    for v2 in [false, true] {
        let fixture = DurableAcpFixture::new();
        let mut connection = Connected::new(fixture.router());
        if v2 {
            initialized(&mut connection).await;
        } else {
            connection.initialize().await;
        }
        for missing in [
            "tck-never-created-session",
            "00000000-0000-4000-8000-000000000001",
        ] {
            let (answer, _) = connection
                .request("session/prompt", prompt(missing, "x", None))
                .await;
            assert_eq!(answer["error"]["code"], -32002, "v2={v2}: {answer}");
            assert_eq!(
                answer["error"]["data"]["sessionId"], missing,
                "v2={v2}: {answer}"
            );
        }
        connection.abort().await;
    }
}

// catches: an invalid key treated as omitted instead of refused.
#[tokio::test]
async fn an_empty_idempotency_key_is_refused_with_invalid_params() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    let (answer, _) = connection
        .request("session/prompt", prompt(&session, "x", Some("")))
        .await;
    assert_eq!(answer["error"]["code"], -32602, "{answer}");
    assert_eq!(fixture.executor_effect_counts().1, 0);
    connection.abort().await;
}

// catches: a failure after insertion answered as a JSON-RPC error, or ended
// without the cause a host can act on.
#[tokio::test]
async fn budget_guard_provider_and_overflow_end_idle_with_error_and_kind() {
    for (exit, kind) in [
        (ExitReason::Budget, "budget"),
        (ExitReason::Guard, "guard"),
        (ExitReason::Provider, "provider"),
        (ExitReason::ContextOverflow, "context_overflow"),
    ] {
        let fixture = DurableAcpFixture::new();
        fixture
            .executor
            .child_events
            .lock()
            .unwrap()
            .push(PublicEvent::TurnCompleted {
                turn: TurnId::new(),
                ok: false,
                exit_reason: exit,
            });
        let mut connection = Connected::new(fixture.router());
        let session = opened(&mut connection).await;
        let id = connection
            .send_request("session/prompt", prompt(&session, "go", Some("k-1")))
            .await;
        let frames = until_idle(&mut connection).await;
        let (_, answer) = response(&frames, id);
        assert!(
            answer["result"]["messageId"].is_string(),
            "{kind}: {answer}"
        );
        let idle = frames.iter().rev().find_map(state).unwrap();
        assert_eq!(idle["stopReason"], "error", "{kind}: {idle}");
        assert_eq!(idle["error"]["data"]["kind"], kind, "{idle}");
        if kind == "context_overflow" {
            let message = idle["error"]["message"].as_str().unwrap();
            assert!(message.contains("could not be compacted"), "{idle}");
            assert!(!message.contains("_it.straus.ego/"), "{idle}");
        }
        let code = idle["error"]["code"].as_i64().unwrap();
        assert!(
            !(-32768..=-32000).contains(&code),
            "{kind}: reserved code {code}"
        );
        connection.abort().await;
    }
}

// catches: an expired login reported as a plain provider or usage failure, so
// a host must poll `ego auth status` to offer a renewal; or the renewal
// target missing from the error data.
#[tokio::test]
async fn a_refused_login_refresh_ends_idle_with_auth_expired_and_the_account() {
    let fixture = DurableAcpFixture::new();
    let turn = TurnId::new();
    fixture.executor.child_events.lock().unwrap().extend([
        PublicEvent::LoginExpired {
            turn,
            login: ego_core::generation_model_source::ExpiredLogin {
                provider: "anthropic".into(),
                account: Some(2),
            },
        },
        PublicEvent::TurnCompleted {
            turn,
            ok: false,
            exit_reason: ExitReason::AuthExpired,
        },
    ]);
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    connection
        .send_request("session/prompt", prompt(&session, "go", Some("k-1")))
        .await;
    let frames = until_idle(&mut connection).await;
    let idle = frames.iter().rev().find_map(state).unwrap();
    assert_eq!(idle["stopReason"], "error", "{idle}");
    assert_eq!(idle["error"]["code"], 1020, "{idle}");
    assert_eq!(
        idle["error"]["data"],
        json!({"kind": "auth_expired", "provider": "anthropic", "account": 2}),
        "{idle}"
    );
    connection.abort().await;
}

// catches: a paused turn reported as cancelled (over) instead of waiting, or
// a settlement failure without its kind.
#[test]
fn settlements_map_to_their_v2_idle() {
    let wire = |settlement: RunSettlement| {
        serde_json::to_value(idle_v2(Some(&settlement), None, false, "")).unwrap()
    };
    let paused = wire(RunSettlement::Paused);
    assert_eq!(paused["state"], "idle");
    assert_eq!(paused["stopReason"], ego_acp::ns::PAUSED, "{paused}");
    assert_eq!(ego_acp::ns::PAUSED, "_it.straus.ego/paused");
    let overflow = wire(RunSettlement::ContextOverflow);
    assert_eq!(overflow["error"]["data"]["kind"], "context_overflow");
    let cancelled = wire(RunSettlement::CancelledBeforeStart);
    assert_eq!(cancelled["stopReason"], "cancelled");
    let budget = serde_json::to_value(idle_v2(
        Some(&RunSettlement::Interrupted { diagnostic: None }),
        Some(ExitReason::Budget),
        false,
        "",
    ))
    .unwrap();
    assert_eq!(budget["error"]["data"]["kind"], "budget", "{budget}");
}

// Catches: reporting a permission failure after the host cancelled the turn.
#[test]
fn v2_permission_wait_reports_cancelled_only_when_the_host_cancelled() {
    let settlement = RunSettlement::permission_required(
        "foreign network access",
        ego_core::run::DeniedBy::Nobody,
    );
    let wire = |cancel_requested| {
        serde_json::to_value(idle_v2(
            Some(&settlement),
            Some(ExitReason::PermissionRequired),
            cancel_requested,
            "",
        ))
        .unwrap()
    };
    assert_eq!(wire(true)["stopReason"], "cancelled");
    let failed = wire(false);
    assert_eq!(failed["stopReason"], "error");
    assert_eq!(failed["error"]["data"]["kind"], "permission");
}

/// Records the read roots a session is configured with.
#[derive(Default)]
struct RecordingRoots {
    configured: Mutex<Vec<std::path::PathBuf>>,
}

impl SessionConfinementAdmission for RecordingRoots {
    fn admit_read_directory(
        &self,
        _root: &RunRoot,
        directories: &[std::path::PathBuf],
    ) -> Result<Option<std::path::PathBuf>, ControlError> {
        Ok(directories.first().cloned())
    }

    fn configure_read_directory(
        &self,
        _session: SessionId,
        _root: &RunRoot,
        directory: &std::path::Path,
    ) -> Result<(), ControlError> {
        self.configured
            .lock()
            .unwrap()
            .push(directory.to_path_buf());
        Ok(())
    }

    fn initialize(&self, _session: SessionId, _root: RunRoot) -> SessionConfinementFuture {
        Box::pin(async { Ok(()) })
    }

    fn observation(
        &self,
        _session: SessionId,
        _confinement: Confinement,
    ) -> Result<ExecObservation, ControlError> {
        Err(ControlError::Refused {
            control: "sandbox",
            why: "not measured in this test".to_owned(),
        })
    }
}

// catches: v2 additionalDirectories accepted on the wire but never granted
// to the session as a root.
#[tokio::test]
async fn a_v2_session_new_with_additional_directories_grants_those_roots() {
    let fixture = DurableAcpFixture::new();
    let roots = Arc::new(RecordingRoots::default());
    let admission: Arc<dyn SessionConfinementAdmission> = roots.clone();
    let mut connection = Connected::new(fixture.router_with_confinement(Some(admission)));
    let init = initialized(&mut connection).await;
    assert!(
        init["result"]["capabilities"]["session"]["additionalDirectories"].is_object(),
        "{init}"
    );
    let (answer, _) = connection
        .request(
            "session/new",
            json!({"cwd": ROOT, "additionalDirectories": [UPLOADS]}),
        )
        .await;
    assert!(answer["result"]["sessionId"].is_string(), "{answer}");
    assert_eq!(
        *roots.configured.lock().unwrap(),
        [std::path::PathBuf::from(UPLOADS)]
    );
    connection.abort().await;
}

mod teardown;
