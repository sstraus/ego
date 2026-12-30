//! ACP v2 session controls (plan Step 8, register R#9 and R#44):
//! `session/close`, `session/delete`, `session/set_config_option` and the
//! unstable `session/fork`, served with the standard v2 types on the same
//! session semantics as v1.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ego_core::config::{Mode, ModelRef};
use ego_core::control::{
    ControlError, ControlSelect, SessionControlChange, SessionControlState, SessionControls,
};
use ego_core::event::id::SessionId;
use ego_core::generator::types::ThinkingLevel;
use ego_core::permit::Confinement;
use serde_json::{Value, json};

use crate::support::{Connected, DurableAcpFixture};

const ROOT: &str = crate::support::WORKSPACE;
const WAIT: Duration = Duration::from_secs(5);
const UNKNOWN: &str = "00000000-0000-4000-8000-0000000000aa";

async fn initialized(connection: &mut Connected, capabilities: Value) -> Value {
    let (answer, _) = connection
        .request(
            "initialize",
            json!({"protocolVersion": 2, "info": {"name": "v2-test", "version": "0"}, "capabilities": capabilities}),
        )
        .await;
    assert_eq!(answer["result"]["protocolVersion"], 2, "{answer}");
    answer
}

async fn opened(connection: &mut Connected) -> String {
    let (answer, _) = connection
        .request("session/new", json!({"cwd": ROOT}))
        .await;
    answer["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("v2 session/new opens a session: {answer}"))
        .to_owned()
}

fn idle(frame: &Value) -> Option<&Value> {
    let update = &frame["params"]["update"];
    (frame["method"] == "session/update"
        && update["sessionUpdate"] == "state_update"
        && update["state"] == "idle")
        .then_some(update)
}

/// A session on `connection` whose turn waits for a permission answer, and
/// that permission request.
async fn waiting_turn(fixture: &DurableAcpFixture, connection: &mut Connected) -> (String, Value) {
    fixture.ask_permission_next_turn();
    let session = opened(connection).await;
    connection
        .send_request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "run it"}]}),
        )
        .await;
    loop {
        let frame = tokio::time::timeout(WAIT, connection.frame())
            .await
            .expect("the turn asks for permission");
        if frame["method"] == "session/request_permission" {
            return (session, frame);
        }
    }
}

/// Send `method` while the turn waits on `permission`, answer the
/// permission the way a host does once the agent cancels it, and return the
/// method's answer with every frame before it.
async fn stopping(
    connection: &mut Connected,
    permission: &Value,
    method: &str,
    session: &str,
) -> (Value, Vec<Value>) {
    let id = connection
        .send_request(method, json!({"sessionId": session}))
        .await;
    connection
        .answer(permission, json!({"outcome": {"outcome": "cancelled"}}))
        .await;
    tokio::time::timeout(WAIT, connection.response(id))
        .await
        .unwrap_or_else(|_| panic!("{method} is answered"))
}

/// Send `method` and return its answer with every frame before it.
async fn answered(connection: &mut Connected, method: &str, params: Value) -> (Value, Vec<Value>) {
    tokio::time::timeout(WAIT, connection.request(method, params))
        .await
        .unwrap_or_else(|_| panic!("{method} is answered"))
}

// catches: close answering before the cancelled turn's final idle, or a
// closed session that still accepts prompts or emits updates.
#[tokio::test]
async fn v2_close_cancels_the_running_turn_sends_idle_first_and_forgets_the_session() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    initialized(&mut connection, json!({})).await;
    let (session, permission) = waiting_turn(&fixture, &mut connection).await;

    let (closed, before) = stopping(&mut connection, &permission, "session/close", &session).await;
    assert!(closed.get("error").is_none(), "{closed}");
    let stopped = before
        .iter()
        .find_map(idle)
        .unwrap_or_else(|| panic!("no idle before the close response: {before:#?}"));
    assert_eq!(stopped["stopReason"], "cancelled", "{stopped}");

    let (prompted, between) = answered(
        &mut connection,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "again"}]}),
    )
    .await;
    assert_eq!(prompted["error"]["code"], -32002, "{prompted}");
    assert!(
        !between
            .iter()
            .any(|frame| frame["method"] == "session/update"),
        "a closed session emits nothing: {between:#?}"
    );
    connection.abort().await;
}

// catches (ACP-CLOSE-003): close answering -32002 or -32602 for a session
// that is unknown, malformed or already closed, instead of the empty result.
#[tokio::test]
async fn v2_close_is_idempotent_for_unknown_malformed_and_closed_sessions() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    initialized(&mut connection, json!({})).await;
    let (answer, _) = answered(
        &mut connection,
        "session/close",
        json!({"sessionId": UNKNOWN}),
    )
    .await;
    assert_eq!(answer["result"], json!({}), "{answer}");
    let (malformed, _) = answered(
        &mut connection,
        "session/close",
        json!({"sessionId": "not-an-ego-id"}),
    )
    .await;
    assert_eq!(malformed["result"], json!({}), "{malformed}");
    let session = opened(&mut connection).await;
    for _ in 0..2 {
        let (closed, _) = answered(
            &mut connection,
            "session/close",
            json!({"sessionId": session}),
        )
        .await;
        assert_eq!(closed["result"], json!({}), "{closed}");
    }
    connection.abort().await;
}

// catches: v2 delete refusing a running session as busy (the v1 rule)
// instead of closing it first, as the v2 standard requires.
#[tokio::test]
async fn v2_delete_of_a_running_session_closes_it_then_deletes_it() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    let init = initialized(&mut connection, json!({})).await;
    assert_eq!(
        init["result"]["capabilities"]["session"]["delete"]["_meta"]["it.straus.ego/force"], true,
        "{init}"
    );
    let (session, permission) = waiting_turn(&fixture, &mut connection).await;

    let (deleted, before) =
        stopping(&mut connection, &permission, "session/delete", &session).await;
    assert!(deleted.get("error").is_none(), "{deleted}");
    let stopped = before
        .iter()
        .find_map(idle)
        .unwrap_or_else(|| panic!("no idle before the delete response: {before:#?}"));
    assert_eq!(stopped["stopReason"], "cancelled", "{stopped}");

    let (listed, _) = answered(&mut connection, "session/list", json!({"cwd": ROOT})).await;
    let sessions = listed["result"]["sessions"].as_array().unwrap();
    assert!(
        !sessions.iter().any(|row| row["sessionId"] == session),
        "a deleted session is not listed: {listed}"
    );
    let (resumed, _) = answered(
        &mut connection,
        "session/resume",
        json!({"sessionId": session, "cwd": ROOT}),
    )
    .await;
    assert_eq!(resumed["error"]["code"], -32002, "{resumed}");
    assert_eq!(resumed["error"]["data"]["sessionId"], session, "{resumed}");
    connection.abort().await;
}

// catches (ACP-DELETE-002): delete answering an error for an unknown or
// malformed id instead of succeeding silently; and a child task deleted out
// from under its parent.
#[tokio::test]
async fn v2_delete_succeeds_silently_for_unknown_ids_and_refuses_child_sessions() {
    let fixture = DurableAcpFixture::new();
    let (parent, _) = fixture.seed_settled_messages(ROOT);
    let child = fixture.seed_child_session(ROOT, &parent);
    let mut connection = Connected::new(fixture.router());
    initialized(&mut connection, json!({})).await;
    let (unknown, _) = answered(
        &mut connection,
        "session/delete",
        json!({"sessionId": UNKNOWN}),
    )
    .await;
    assert_eq!(unknown["result"], json!({}), "{unknown}");
    let (malformed, _) = answered(
        &mut connection,
        "session/delete",
        json!({"sessionId": "not-an-ego-id"}),
    )
    .await;
    assert_eq!(malformed["result"], json!({}), "{malformed}");
    let (refused, _) = answered(
        &mut connection,
        "session/delete",
        json!({"sessionId": child}),
    )
    .await;
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    connection.abort().await;
}

/// A seat with the four ego options; it remembers what was staged.
#[derive(Debug, Default)]
struct Seat {
    staged: Mutex<Vec<SessionControlChange>>,
}

impl SessionControls for Seat {
    fn state(&self, _session: SessionId) -> Result<SessionControlState, ControlError> {
        let mode = self
            .staged
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|change| match change {
                SessionControlChange::Mode(mode) => Some(*mode),
                _ => None,
            });
        Ok(SessionControlState {
            auto_unavailable_reason: None,
            model_labels: Default::default(),
            model: ControlSelect {
                current: Some(ModelRef("ollama/qwen3".to_owned())),
                chosen: None,
                available: vec![ModelRef("ollama/qwen3".to_owned())],
            },
            effort: ControlSelect {
                current: Some(ThinkingLevel::Off),
                chosen: None,
                available: vec![ThinkingLevel::Off],
            },
            mode: ControlSelect {
                current: Some(mode.unwrap_or(Mode::Default)),
                chosen: mode,
                available: vec![Mode::Plan, Mode::Default],
            },
            sandbox: ControlSelect {
                current: Some(Confinement::Workspace),
                chosen: None,
                available: vec![Confinement::Ro, Confinement::Workspace],
            },
        })
    }

    fn stage(
        &self,
        session: SessionId,
        change: SessionControlChange,
    ) -> Result<SessionControlState, ControlError> {
        self.staged.lock().unwrap().push(change);
        self.state(session)
    }
}

fn option<'a>(options: &'a Value, id: &str) -> &'a Value {
    options
        .as_array()
        .unwrap_or_else(|| panic!("no config options: {options}"))
        .iter()
        .find(|option| option["configId"] == id)
        .unwrap_or_else(|| panic!("no `{id}` option (v2 spells it configId): {options}"))
}

// catches: v2 set_config_option missing, answered in the v1 spelling (`id`),
// without the namespaced sandbox category, or without the update a host
// refreshes its picker from.
#[tokio::test]
async fn v2_set_config_option_answers_the_v2_set_and_publishes_one_update() {
    let fixture = DurableAcpFixture::new();
    let seat = Arc::new(Seat::default());
    let mut connection = Connected::new(fixture.router_with_confinement_and_controls(
        Some(Arc::clone(&seat) as Arc<dyn SessionControls>),
        None,
    ));
    initialized(&mut connection, json!({})).await;
    let session = opened(&mut connection).await;

    let (answer, _) = answered(
        &mut connection,
        "session/set_config_option",
        json!({"sessionId": session, "configId": "mode", "type": "id", "value": "plan"}),
    )
    .await;
    let options = &answer["result"]["configOptions"];
    assert_eq!(option(options, "mode")["currentValue"], "plan", "{answer}");
    assert_eq!(
        option(options, "sandbox")["category"],
        "_it.straus.ego/sandbox"
    );
    assert_eq!(
        *seat.staged.lock().unwrap(),
        [SessionControlChange::Mode(Mode::Plan)]
    );
    let updates: Vec<Value> = connection
        .announced(ROOT)
        .await
        .into_iter()
        .filter(|frame| frame["params"]["update"]["sessionUpdate"] == "config_option_update")
        .collect();
    assert_eq!(updates.len(), 1, "{updates:#?}");
    assert_eq!(updates[0]["params"]["update"]["configOptions"], *options);

    let (unknown, _) = answered(
        &mut connection,
        "session/set_config_option",
        json!({"sessionId": UNKNOWN, "configId": "mode", "type": "id", "value": "plan"}),
    )
    .await;
    assert_eq!(unknown["error"]["code"], -32002, "{unknown}");
    let (refused, _) = answered(
        &mut connection,
        "session/set_config_option",
        json!({"sessionId": session, "configId": "colour", "type": "id", "value": "red"}),
    )
    .await;
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    assert_eq!(
        seat.staged.lock().unwrap().len(),
        1,
        "a refusal stages nothing"
    );
    connection.abort().await;
}

// catches: v2 session/new and session/resume answered without configOptions,
// so a host's model and effort pickers wait for an offer that only a first
// session/set_config_option would publish.
#[tokio::test]
async fn v2_session_new_and_resume_carry_the_config_offer() {
    let fixture = DurableAcpFixture::new();
    let seat = Arc::new(Seat::default());
    let mut connection = Connected::new(fixture.router_with_confinement_and_controls(
        Some(Arc::clone(&seat) as Arc<dyn SessionControls>),
        None,
    ));
    initialized(&mut connection, json!({})).await;
    let (created, _) = answered(&mut connection, "session/new", json!({"cwd": ROOT})).await;
    let options = &created["result"]["configOptions"];
    for id in ["mode", "model", "effort"] {
        option(options, id);
    }
    assert_eq!(
        option(options, "sandbox")["category"],
        "_it.straus.ego/sandbox",
        "{created}"
    );
    let session = created["result"]["sessionId"].as_str().unwrap().to_owned();

    let (resumed, _) = answered(
        &mut connection,
        "session/resume",
        json!({"sessionId": session, "cwd": ROOT}),
    )
    .await;
    assert_eq!(resumed["result"]["configOptions"], *options, "{resumed}");
    connection.abort().await;
}

// catches: a v2 fork of a session whose turn is running answered only once
// that turn ends (or refused as busy), and a fork that copies the half-written
// turn instead of stopping at the last completed one.
#[tokio::test]
async fn v2_fork_during_a_running_turn_answers_at_once_without_the_turn_in_flight() {
    let fixture = DurableAcpFixture::new();
    let (source, _) = fixture.seed_settled_messages(ROOT);
    let mut connection = Connected::new(fixture.router());
    initialized(
        &mut connection,
        json!({"_meta": {"it.straus.ego/sessionFork": {}}}),
    )
    .await;
    let (resumed, _) = answered(
        &mut connection,
        "session/resume",
        json!({"sessionId": source, "cwd": ROOT}),
    )
    .await;
    assert!(resumed.get("error").is_none(), "{resumed}");
    fixture.ask_permission_next_turn();
    connection
        .send_request(
            "session/prompt",
            json!({"sessionId": source, "prompt": [{"type": "text", "text": "in flight"}]}),
        )
        .await;
    let permission = loop {
        let frame = tokio::time::timeout(WAIT, connection.frame())
            .await
            .expect("the turn asks for permission");
        if frame["method"] == "session/request_permission" {
            break frame;
        }
    };
    fixture.append_open_prompt(&source, "in flight");

    let fork = connection
        .send_request("session/fork", json!({"sessionId": source, "cwd": ROOT}))
        .await;
    let (forked, _) = tokio::time::timeout(Duration::from_secs(2), connection.response(fork))
        .await
        .expect("session/fork waited for the running turn of its source");
    let child = forked["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("the fork opens a session: {forked}"))
        .to_owned();
    assert_eq!(
        fixture.lineage_source(&child).as_deref(),
        Some(source.as_str())
    );

    let (replayed, frames) = answered(
        &mut connection,
        "session/resume",
        json!({"sessionId": child, "cwd": ROOT, "replayFrom": {"type": "start"}}),
    )
    .await;
    assert!(replayed.get("error").is_none(), "{replayed}");
    let history: Vec<String> = frames
        .iter()
        .filter(|frame| frame["params"]["sessionId"] == child)
        .map(Value::to_string)
        .collect();
    assert!(
        history.iter().any(|frame| frame.contains("turn 2")),
        "the fork lost the completed turns: {history:#?}"
    );
    assert!(
        !history.iter().any(|frame| frame.contains("in flight")),
        "the fork copied the turn in flight: {history:#?}"
    );
    connection
        .answer(&permission, json!({"outcome": {"outcome": "cancelled"}}))
        .await;
    connection.abort().await;
}

// catches: the unstable fork advertised or served on v2 to a client that
// never declared it, inferred from this build's own feature.
#[tokio::test]
async fn v2_fork_without_the_declaration_is_not_advertised_and_is_method_not_found() {
    let fixture = DurableAcpFixture::new();
    let (source, _) = fixture.seed_settled_messages(ROOT);
    let mut connection = Connected::new(fixture.router());
    let init = initialized(&mut connection, json!({})).await;
    assert!(
        init["result"]["capabilities"]["session"]
            .get("fork")
            .is_none(),
        "{init}"
    );
    let (refused, _) = answered(
        &mut connection,
        "session/fork",
        json!({"sessionId": source, "cwd": ROOT}),
    )
    .await;
    assert_eq!(refused["error"]["code"], -32601, "{refused}");
    connection.abort().await;
}

// catches: a declared v2 client refused, the fork ignoring the namespaced
// atMessageId, or an unknown source answered as anything but -32002.
#[tokio::test]
async fn v2_fork_with_the_declaration_forks_at_the_namespaced_message() {
    let fixture = DurableAcpFixture::new();
    let (source, items) = fixture.seed_settled_messages(ROOT);
    let mut connection = Connected::new(fixture.router());
    let init = initialized(
        &mut connection,
        json!({"_meta": {"it.straus.ego/sessionFork": {}}}),
    )
    .await;
    assert_eq!(
        init["result"]["capabilities"]["session"]["fork"]["_meta"]["it.straus.ego/atMessage"], true,
        "{init}"
    );
    let (forked, _) = answered(
        &mut connection,
        "session/fork",
        json!({"sessionId": source, "cwd": ROOT, "_meta": {"it.straus.ego/atMessageId": items[0]}}),
    )
    .await;
    let child = forked["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("the fork opens a session: {forked}"));
    assert_ne!(child, source);
    assert_eq!(
        fixture.lineage_source(child).as_deref(),
        Some(source.as_str())
    );

    let (unknown, _) = answered(
        &mut connection,
        "session/fork",
        json!({"sessionId": UNKNOWN, "cwd": ROOT}),
    )
    .await;
    assert_eq!(unknown["error"]["code"], -32002, "{unknown}");
    connection.abort().await;
}

// catches (ACP-ERROR-004): resume of an id that is no ego session answered
// -32602, or -32002 without data.sessionId.
#[tokio::test]
async fn v2_resume_of_a_malformed_or_unknown_id_is_not_found_with_the_session_id() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    initialized(&mut connection, json!({})).await;
    for id in ["not-an-ego-id", UNKNOWN] {
        let (answer, _) = answered(
            &mut connection,
            "session/resume",
            json!({"sessionId": id, "cwd": ROOT}),
        )
        .await;
        assert_eq!(answer["error"]["code"], -32002, "{answer}");
        assert_eq!(answer["error"]["data"]["sessionId"], id, "{answer}");
    }
    connection.abort().await;
}
