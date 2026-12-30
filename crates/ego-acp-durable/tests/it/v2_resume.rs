//! ACP v2 resume and replay (plan Step 7, R#5 #27 #14): `session/resume` with
//! `replayFrom` replays history and ends it with one `replay_complete` before
//! the response; without it no history is sent. Notices are never replayed,
//! and durable cards reach only a client that opted in.

use std::sync::Arc;
use std::time::Duration;

use ego_acp_durable::serve::{
    McpAdmissionContext, McpSessionAdmissionError, McpSessionAdmitter, SessionMcpAdmission,
};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::support::{Connected, DurableAcpFixture};

const ROOT: &str = crate::support::WORKSPACE;
const WAIT: Duration = Duration::from_secs(5);

async fn initialized(connection: &mut Connected, capabilities: Value) {
    let (answer, _) = connection
        .request(
            "initialize",
            json!({"protocolVersion": 2, "info": {"name": "v2-test", "version": "0"}, "capabilities": capabilities}),
        )
        .await;
    assert_eq!(answer["result"]["protocolVersion"], 2, "{answer}");
}

fn update_kind(frame: &Value) -> Option<&str> {
    (frame["method"] == "session/update")
        .then(|| frame["params"]["update"]["sessionUpdate"].as_str())
        .flatten()
}

fn kinds(frames: &[Value]) -> Vec<&str> {
    frames.iter().filter_map(update_kind).collect()
}

async fn until_idle(connection: &mut Connected) -> Vec<Value> {
    let mut frames = Vec::new();
    loop {
        let frame = tokio::time::timeout(WAIT, connection.frame())
            .await
            .unwrap_or_else(|_| panic!("the turn never went idle; saw {frames:#?}"));
        let idle = update_kind(&frame) == Some("state_update")
            && frame["params"]["update"]["state"] == "idle";
        frames.push(frame);
        if idle {
            return frames;
        }
    }
}

/// One settled turn on a first connection: the session id and the
/// `messageId` its prompt was answered with.
async fn settled_turn(fixture: &DurableAcpFixture, text: &str) -> (String, Value) {
    let mut connection = Connected::new(fixture.router());
    initialized(&mut connection, json!({})).await;
    let (opened, _) = connection
        .request("session/new", json!({"cwd": ROOT}))
        .await;
    let session = opened["result"]["sessionId"].as_str().unwrap().to_owned();
    let id = connection
        .send_request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": text}], "idempotencyKey": "k-1"}),
        )
        .await;
    let frames = until_idle(&mut connection).await;
    let answer = frames
        .iter()
        .find(|frame| frame["id"] == id)
        .unwrap_or_else(|| panic!("the prompt was answered: {frames:#?}"));
    let message = answer["result"]["messageId"].clone();
    assert!(message.is_string(), "{answer}");
    connection.abort().await;
    (session, message)
}

async fn resumed(
    fixture: &DurableAcpFixture,
    session: &str,
    capabilities: Value,
    replay: bool,
) -> (Connected, Value, Vec<Value>) {
    let mut connection = Connected::new(fixture.router());
    initialized(&mut connection, capabilities).await;
    let mut params = json!({"sessionId": session, "cwd": ROOT});
    if replay {
        params["replayFrom"] = json!({"type": "start"});
    }
    let (answer, frames) = tokio::time::timeout(WAIT, connection.request("session/resume", params))
        .await
        .expect("session/resume is answered");
    assert!(answer.get("error").is_none(), "{answer}");
    (connection, answer, frames)
}

// Catches: v2 resume restores transcript rows but leaves the usage meter blank.
#[tokio::test]
async fn resume_reports_current_usage_once_after_any_history() {
    let fixture = DurableAcpFixture::new();
    let seeded = fixture.seed_replay_session(ROOT, "usage snapshot", 8_192);
    fixture.append_priced_generation(&seeded.session_id);
    for replay in [true, false] {
        let (connection, _, frames) =
            resumed(&fixture, &seeded.session_id, json!({}), replay).await;
        let usage: Vec<_> = frames
            .iter()
            .enumerate()
            .filter(|(_, frame)| update_kind(frame) == Some("usage_update"))
            .collect();
        assert_eq!(usage.len(), 1, "{frames:#?}");
        let (pos, usage) = usage[0];
        assert_eq!(usage["params"]["update"]["used"], 1_234);
        assert_eq!(usage["params"]["update"]["size"], 8_192);
        assert_eq!(
            usage["params"]["update"]["cost"],
            json!({"amount": 0.42, "currency": "USD"})
        );
        if replay {
            assert!(
                frames[..pos]
                    .iter()
                    .any(|frame| update_kind(frame) == Some("replay_complete"))
            );
        }
        connection.abort().await;
    }
}

// catches: a replay with no end marker, or one marker per turn, so a host
// cannot tell history from live updates.
#[tokio::test]
async fn replay_from_start_ends_with_exactly_one_replay_complete_before_the_response() {
    let fixture = DurableAcpFixture::new();
    let (session, message) = settled_turn(&fixture, "remember this").await;
    let (connection, _, frames) = resumed(&fixture, &session, json!({}), true).await;
    let kinds = kinds(&frames);
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| **kind == "replay_complete")
            .count(),
        1,
        "{frames:#?}"
    );
    let complete = kinds
        .iter()
        .position(|kind| *kind == "replay_complete")
        .unwrap();
    let user = frames
        .iter()
        .filter(|frame| update_kind(frame).is_some())
        .position(|frame| update_kind(frame) == Some("user_message"))
        .unwrap_or_else(|| panic!("the user message is replayed: {frames:#?}"));
    assert!(user < complete, "{frames:#?}");
    assert_eq!(kinds.last(), Some(&"state_update"), "{frames:#?}");
    // The replayed user message is the one the prompt response named.
    let replayed = frames
        .iter()
        .find(|frame| update_kind(frame) == Some("user_message"))
        .unwrap();
    assert_eq!(
        replayed["params"]["update"]["messageId"], message,
        "{replayed}"
    );
    connection.abort().await;
}

// catches: a plain resume replaying history, or answering before the host
// knows whether work is running.
#[tokio::test]
async fn resume_without_replay_from_sends_no_history_only_current_info_and_state() {
    let fixture = DurableAcpFixture::new();
    let (session, _) = settled_turn(&fixture, "history").await;
    let (connection, _, frames) = resumed(&fixture, &session, json!({}), false).await;
    assert_eq!(
        kinds(&frames),
        ["session_info_update", "state_update"],
        "{frames:#?}"
    );
    assert_eq!(frames[1]["params"]["update"]["state"], "idle");
    connection.abort().await;
}

// ACP-RESUME-214. Catches: current session info sent after the resume
// response, or ahead of the replayed history, so a client cannot synchronize
// its session info by the time the resume answers.
#[tokio::test]
async fn acp_resume_214_resume_sends_session_info_after_the_replay_and_before_responding() {
    let fixture = DurableAcpFixture::new();
    let (session, _) = settled_turn(&fixture, "history").await;
    for replay in [false, true] {
        let (connection, _, frames) = resumed(&fixture, &session, json!({}), replay).await;
        let kinds = kinds(&frames);
        let info = kinds
            .iter()
            .position(|kind| *kind == "session_info_update")
            .unwrap_or_else(|| {
                panic!("replay={replay}: no session_info_update before the response: {frames:#?}")
            });
        if replay {
            let complete = kinds
                .iter()
                .position(|kind| *kind == "replay_complete")
                .unwrap();
            assert!(complete < info, "info preceded the replay: {frames:#?}");
        }
        connection.abort().await;
    }
}

// catches: an idempotency key forgotten across a restart, so a retry on the
// next connection inserts the prompt a second time.
#[tokio::test]
async fn the_same_idempotency_key_answers_the_original_message_after_a_restart() {
    let fixture = DurableAcpFixture::new();
    let (session, message) = settled_turn(&fixture, "once").await;
    let (mut connection, _, _) = resumed(&fixture, &session, json!({}), false).await;
    let (retry, between) = tokio::time::timeout(
        WAIT,
        connection.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "once"}], "idempotencyKey": "k-1"}),
        ),
    )
    .await
    .expect("the retry is answered");
    assert_eq!(retry["result"]["messageId"], message, "{retry}");
    assert!(
        !kinds(&between).contains(&"state_update"),
        "a retry starts no turn: {between:#?}"
    );
    // A client whose process ended before the first answer opened a turn for this
    // retry, and only an idle state with a stop reason ends it.
    let frames = until_idle(&mut connection).await;
    let last = frames.last().expect("the idle state");
    assert_eq!(kinds(&frames), ["state_update"], "{frames:#?}");
    assert_eq!(last["params"]["update"]["stopReason"], "end_turn", "{last}");
    assert_eq!(fixture.executor_effect_counts().1, 1, "no second turn ran");
    connection.abort().await;
}

// Catches: the idle of a repeated key sent while a new prompt waits behind it, which ends
// the turn of the new prompt at the client while the agent still works on it.
#[tokio::test]
async fn a_repeated_key_after_a_restart_reports_no_idle_while_a_new_prompt_waits() {
    let fixture = DurableAcpFixture::new();
    let (session, message) = settled_turn(&fixture, "once").await;
    let (mut connection, _, _) = resumed(&fixture, &session, json!({}), false).await;
    fixture.block_next_turn();
    let prompt = |text, key| json!({"sessionId": session, "prompt": [{"type": "text", "text": text}], "idempotencyKey": key});
    let retry = connection
        .send_request("session/prompt", prompt("once", "k-1"))
        .await;
    connection
        .send_request("session/prompt", prompt("new work", "k-2"))
        .await;
    tokio::time::timeout(WAIT, fixture.turn_began())
        .await
        .expect("the new prompt runs");
    let (_, frames) = tokio::time::timeout(WAIT, connection.request("session/list", json!({})))
        .await
        .expect("the session list is answered");
    let answer = frames
        .iter()
        .find(|frame| frame["id"] == retry)
        .expect("the retry is answered");
    assert_eq!(answer["result"]["messageId"], message, "{answer}");
    let states = |frames: &[Value]| -> Vec<Value> {
        frames
            .iter()
            .map(|frame| frame["params"]["update"]["state"].clone())
            .filter(|state| !state.is_null())
            .collect()
    };
    assert_eq!(states(&frames), ["running"], "{frames:#?}");
    fixture.release_turn();
    let frames = until_idle(&mut connection).await;
    assert_eq!(states(&frames), ["idle"], "{frames:#?}");
    connection.abort().await;
}

// Catches: replay matching the newest identical text instead of the original key.
#[tokio::test]
async fn retry_after_resume_keeps_the_first_key_message_when_a_held_prompt_repeats_text() {
    let fixture = DurableAcpFixture::new();
    fixture.block_next_turn();
    let mut connection = Connected::new(fixture.router());
    initialized(&mut connection, json!({})).await;
    let (opened, _) = connection
        .request("session/new", json!({"cwd": ROOT}))
        .await;
    let session = opened["result"]["sessionId"].as_str().unwrap();
    let prompt = |key| json!({"sessionId": session, "prompt": [{"type": "text", "text": "check again"}], "idempotencyKey": key});
    let first = connection
        .send_request("session/prompt", prompt("first"))
        .await;
    tokio::time::timeout(WAIT, fixture.turn_began())
        .await
        .unwrap();
    let held = connection
        .send_request("session/prompt", prompt("held"))
        .await;
    let (_, mut frames) = tokio::time::timeout(WAIT, connection.request("session/list", json!({})))
        .await
        .unwrap();
    fixture.release_turn();
    frames.extend(until_idle(&mut connection).await);
    frames.extend(until_idle(&mut connection).await);
    let message =
        |id| frames.iter().find(|frame| frame["id"] == id).unwrap()["result"]["messageId"].clone();
    let original = message(first);
    let later = message(held);
    assert!(original.is_string() && later.is_string());
    assert_ne!(original, later);
    connection.abort().await;

    let (mut connection, _, _) = resumed(&fixture, session, json!({}), false).await;
    let (retry, _) =
        tokio::time::timeout(WAIT, connection.request("session/prompt", prompt("first")))
            .await
            .expect("the retry is answered after resume");
    assert_eq!(
        fixture.executor_effect_counts().1,
        2,
        "no second run for the key"
    );
    assert_eq!(
        retry["result"]["messageId"], original,
        "the key must not resolve to the later identical text: {retry}"
    );
    connection.abort().await;
}

// catches: notices replayed as live notices, or cards sent to a client that
// never asked for them.
#[tokio::test]
async fn cards_are_replayed_only_to_a_client_that_opted_in() {
    let fixture = DurableAcpFixture::new();
    let (session, _) = fixture.seed_settled_messages(ROOT);
    append_error(&fixture, &session, "the disk exploded");

    let (plain, _, frames) = resumed(&fixture, &session, json!({}), true).await;
    let plain_kinds = kinds(&frames);
    assert!(!plain_kinds.contains(&"_it.straus.ego/card"), "{frames:#?}");
    assert!(!plain_kinds.contains(&"notice"), "{frames:#?}");
    plain.abort().await;

    let (opted, _, frames) = resumed(
        &fixture,
        &session,
        json!({"_meta": {"it.straus.ego/cardReplay": {"version": 1}}}),
        true,
    )
    .await;
    let opted_kinds = kinds(&frames);
    assert!(!opted_kinds.contains(&"notice"), "{frames:#?}");
    let card = opted_kinds
        .iter()
        .position(|kind| *kind == "_it.straus.ego/card")
        .unwrap_or_else(|| panic!("the failure card is replayed: {frames:#?}"));
    let complete = opted_kinds
        .iter()
        .position(|kind| *kind == "replay_complete")
        .unwrap();
    assert!(card < complete, "{frames:#?}");
    let update = &frames
        .iter()
        .find(|frame| update_kind(frame) == Some("_it.straus.ego/card"))
        .unwrap()["params"]["update"];
    assert!(update["id"].is_string(), "{update}");
    assert!(
        update["text"]
            .as_str()
            .unwrap()
            .contains("the disk exploded"),
        "{update}"
    );
    assert_eq!(update["severity"], "error", "{update}");
    assert!(update.get("action").is_some(), "{update}");
    opted.abort().await;
}

/// A durable failure notice after the two seeded turns (seq 1 to 4).
fn append_error(fixture: &DurableAcpFixture, session: &str, message: &str) {
    use ego_core::event::domain::{DomainEvent, Envelope, EventKind};
    use ego_core::event::id::{EventId, Producer, SessionId, TurnId};
    use ego_core::event::time::Timestamp;
    use ego_core::store::session_store::SessionStore;
    let session: SessionId = session.parse().unwrap();
    fixture
        .store
        .append(
            &session,
            &DomainEvent {
                env: Envelope {
                    seq: serde_json::from_value(json!(5)).unwrap(),
                    id: EventId::new(),
                    turn: TurnId::new(),
                    item: None,
                    parent: None,
                    ts: Timestamp::EPOCH,
                    producer: Producer::Main,
                },
                kind: EventKind::Error {
                    message: message.to_owned(),
                    kind: ego_core::generator::types::ErrorKind::Unclassified,
                },
            },
        )
        .unwrap();
}

/// Holds MCP admission open until released, so a prompt can arrive while a
/// resume is still being prepared.
#[derive(Default)]
struct HeldAdmission {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl McpSessionAdmitter for HeldAdmission {
    fn admit(
        &self,
        _servers: Vec<agent_client_protocol_schema::v1::McpServer>,
        _connection: Option<agent_client_protocol::ConnectionTo<agent_client_protocol::Client>>,
        _context: McpAdmissionContext,
    ) -> BoxFuture<'static, Result<Option<Arc<dyn SessionMcpAdmission>>, McpSessionAdmissionError>>
    {
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            Err(McpSessionAdmissionError::new("released by the test"))
        })
    }
}

// catches: a prompt admitted into a session whose replay has not finished,
// interleaving live work with history.
#[tokio::test]
async fn a_prompt_before_the_resume_answers_gets_session_not_found() {
    let fixture = DurableAcpFixture::new();
    let (session, _) = settled_turn(&fixture, "history").await;
    let admission = Arc::new(HeldAdmission::default());
    let mut connection =
        Connected::new(fixture.router_with_mcp_admitter(admission.clone(), None, None));
    initialized(&mut connection, json!({})).await;
    let resume = connection
        .send_request(
            "session/resume",
            json!({
                "sessionId": session,
                "cwd": ROOT,
                "replayFrom": {"type": "start"},
                "mcpServers": [{"type": "http", "name": "tools", "url": "http://127.0.0.1:9/mcp", "headers": []}],
            }),
        )
        .await;
    tokio::time::timeout(WAIT, admission.entered.notified())
        .await
        .expect("the resume reached MCP admission");
    let (early, _) = tokio::time::timeout(
        WAIT,
        connection.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "too soon"}], "idempotencyKey": "k-2"}),
        ),
    )
    .await
    .expect("the early prompt is answered");
    assert_eq!(early["error"]["code"], -32002, "{early}");
    admission.release.notify_one();
    let (answer, _) = tokio::time::timeout(WAIT, connection.response(resume))
        .await
        .expect("the resume completes");
    // The held admission refuses on release; the early prompt was the point.
    assert_eq!(answer["error"]["code"], -32602, "{answer}");
    assert_eq!(fixture.executor_effect_counts().1, 1);
    connection.abort().await;
}

// ACP-RESUME-205. Catches: replayed chunks appended to whatever a client still
// holds under the same id, because no whole-entity update emptied it first.
#[test]
fn acp_resume_205_every_replayed_chunk_follows_its_emptied_whole_entity_update() {
    use ego_core::event::id::{ItemId, TurnId};
    use ego_core::public::{ItemKind, PublicEvent};
    use ego_core::session_lifecycle::ReplayFrame;
    use ego_core::state::SessionState;
    let turn = TurnId::new();
    let (thought, message, tool) = (ItemId::new(), ItemId::new(), ItemId::new());
    let delta = |item, kind, text: &str| PublicEvent::ItemDelta {
        turn,
        item,
        kind,
        text: text.to_owned(),
    };
    let events = [
        delta(thought, ItemKind::Reasoning, "I need"),
        delta(thought, ItemKind::Reasoning, " to think"),
        PublicEvent::ItemStarted {
            turn,
            item: tool,
            kind: ItemKind::Tool,
            name: Some("exec".to_owned()),
            text: Some(r#"{"argv":["ls"]}"#.to_owned()),
        },
        delta(tool, ItemKind::Tool, "out"),
        delta(message, ItemKind::AgentMessage, "Hel"),
        delta(message, ItemKind::AgentMessage, "lo"),
    ];
    let frames: Vec<_> = events
        .into_iter()
        .map(|event| ReplayFrame {
            event,
            state: SessionState::default(),
            inherited: false,
            images: Vec::new(),
        })
        .collect();
    let replayed: Vec<Value> =
        ego_acp_durable::project::project_replay_v2(&frames, std::path::Path::new(ROOT), false)
            .into_iter()
            .map(|update| serde_json::to_value(update).unwrap())
            .collect();
    let primers = [
        ("agent_thought_chunk", "agent_thought", "messageId"),
        ("agent_message_chunk", "agent_message", "messageId"),
        ("tool_call_content_chunk", "tool_call_update", "toolCallId"),
    ];
    let mut chunks = 0;
    for (index, update) in replayed.iter().enumerate() {
        let Some((_, whole, id)) = primers
            .iter()
            .find(|(chunk, _, _)| update["sessionUpdate"] == *chunk)
        else {
            continue;
        };
        chunks += 1;
        let primed = replayed[..index].iter().any(|prior| {
            prior["sessionUpdate"] == *whole
                && prior[*id] == update[*id]
                && prior["content"] == json!([])
        });
        assert!(primed, "chunk {index} is not primed: {replayed:#?}");
    }
    assert_eq!(chunks, 5, "{replayed:#?}");
    // One primer per entity, not one per chunk.
    assert_eq!(
        replayed
            .iter()
            .filter(|update| update["content"] == json!([]))
            .count(),
        3,
        "{replayed:#?}"
    );
}

// catches: v2 still serving the removed session/load.
#[tokio::test]
async fn v2_session_load_is_method_not_found() {
    let fixture = DurableAcpFixture::new();
    let (session, _) = settled_turn(&fixture, "history").await;
    let mut connection = Connected::new(fixture.router());
    initialized(&mut connection, json!({})).await;
    let (answer, _) = connection
        .request(
            "session/load",
            json!({"sessionId": session, "cwd": ROOT, "mcpServers": []}),
        )
        .await;
    assert_eq!(answer["error"]["code"], -32601, "{answer}");
    connection.abort().await;
}

#[derive(Default)]
struct PromptWrites(std::sync::Mutex<Vec<ego_core::config::SessionPromptOptions>>);

impl ego_acp_durable::serve::SessionConfinementAdmission for PromptWrites {
    fn configure_prompt(
        &self,
        _session: ego_core::event::id::SessionId,
        options: ego_core::config::SessionPromptOptions,
    ) -> Result<(), ego_core::control::ControlError> {
        self.0.lock().unwrap().push(options);
        Ok(())
    }

    fn initialize(
        &self,
        _session: ego_core::event::id::SessionId,
        _root: ego_core::run::RunRoot,
    ) -> ego_acp_durable::serve::SessionConfinementFuture {
        Box::pin(async { Ok(()) })
    }

    fn observation(
        &self,
        _session: ego_core::event::id::SessionId,
        _confinement: ego_core::permit::Confinement,
    ) -> Result<ego_core::permit::ExecObservation, ego_core::control::ControlError> {
        Err(ego_core::control::ControlError::Refused {
            control: "sandbox",
            why: "not measured in this test".to_owned(),
        })
    }
}

// Catches: a root/MCP refusal applying its prompt override, concurrent resumes
// displacing the same registration, or profile restore losing an accepted override.
#[tokio::test]
async fn refused_and_concurrent_resumes_do_not_apply_prompt_overrides() {
    let fixture = DurableAcpFixture::new();
    let (session, _) = settled_turn(&fixture, "history").await;
    let admission = Arc::new(HeldAdmission::default());
    let prompts = Arc::new(PromptWrites::default());
    let mut connection = Connected::new(fixture.router_with_mcp_admitter(
        admission.clone(),
        None,
        Some(prompts.clone()),
    ));
    initialized(&mut connection, json!({})).await;
    let options =
        json!({"mode": "append", "content": [{"type": "text", "text": "Only on success"}]});
    let (refused, _) = connection
        .request(
            "session/resume",
            json!({
                "sessionId": session, "cwd": crate::support::MISSING_ROOT, "systemPrompt": options,
            }),
        )
        .await;
    assert!(refused.get("error").is_some(), "{refused}");
    assert!(
        prompts.0.lock().unwrap().is_empty(),
        "a refused root writes no prompt"
    );

    let pending = connection.send_request("session/resume", json!({
        "sessionId": session, "cwd": ROOT, "systemPrompt": options,
        "mcpServers": [{"type": "http", "name": "tools", "url": "http://127.0.0.1:9/mcp", "headers": []}],
    })).await;
    tokio::time::timeout(WAIT, admission.entered.notified())
        .await
        .expect("MCP admission entered");
    let (competing, _) = tokio::time::timeout(
        WAIT,
        connection.request(
            "session/resume",
            json!({
                "sessionId": session, "cwd": ROOT, "systemPrompt": options,
            }),
        ),
    )
    .await
    .expect("a competing resume is refused without waiting");
    assert_eq!(competing["error"]["code"], 1010, "{competing}");
    assert!(
        prompts.0.lock().unwrap().is_empty(),
        "no pending or refused override is applied"
    );
    admission.release.notify_one();
    let (refused, _) = tokio::time::timeout(WAIT, connection.response(pending))
        .await
        .expect("MCP refusal answered");
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    assert!(
        prompts.0.lock().unwrap().is_empty(),
        "MCP refusal writes no prompt"
    );
    let (accepted, _) = connection
        .request(
            "session/resume",
            json!({
                "sessionId": session, "cwd": ROOT, "systemPrompt": options,
            }),
        )
        .await;
    assert!(accepted.get("error").is_none(), "{accepted}");
    let configured = prompts.0.lock().unwrap().clone();
    assert_eq!(
        configured.len(),
        1,
        "only the successful resume applies its override"
    );
    assert_eq!(
        configured[0].system_prompt.as_ref().unwrap().text,
        "Only on success"
    );
    connection.abort().await;
}
