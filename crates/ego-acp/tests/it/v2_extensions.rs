//! ego's extensions on ACP v2 (story 1224-1c8f, deviation register R#45):
//! each one the standard has no form for is advertised in the v2
//! `initialize` under a namespaced `_meta` key with its version, and served
//! with v2 session semantics. One test per extension family.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ego_acp_durable::project::rate_limits_v2;
use ego_acp_durable::serve::{
    SessionConfinementAdmission, SessionConfinementFuture, SessionTrustAdmission,
    SessionTrustStatus,
};
use ego_core::config::Trust;
use ego_core::control::ControlError;
use ego_core::event::id::{ItemId, SessionId, TurnId};
use ego_core::generator::types::ErrorKind;
use ego_core::permit::{Confinement, ExecObservation};
use ego_core::public::{ItemKind, PublicEvent};
use ego_core::run::RunRoot;
use serde_json::{Value, json};

use crate::support::{self, Connected, DurableAcpFixture};

const ROOT: &str = crate::support::WORKSPACE;
const WAIT: Duration = Duration::from_secs(5);
const REQUEST: &str = "00000000-0000-0000-0000-000000001224";
const SECOND_REQUEST: &str = "00000000-0000-0000-0000-000000001225";

async fn initialized(connection: &mut Connected) -> Value {
    let (answer, _) = connection
        .request(
            "initialize",
            json!({"protocolVersion": 2, "info": {"name": "v2-test", "version": "0"}, "capabilities": {}}),
        )
        .await;
    assert_eq!(answer["result"]["protocolVersion"], 2, "{answer}");
    answer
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

fn hold_params(session: &str, request: &str) -> Value {
    json!({"v": 1, "sessionId": session, "requestId": request})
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

/// Frames until one satisfies `done`, that frame included.
async fn until(connection: &mut Connected, done: impl Fn(&Value) -> bool) -> Vec<Value> {
    let mut frames = Vec::new();
    loop {
        let frame = tokio::time::timeout(WAIT, connection.frame())
            .await
            .unwrap_or_else(|_| panic!("the expected frame never came; saw {frames:#?}"));
        let last = done(&frame);
        frames.push(frame);
        if last {
            return frames;
        }
    }
}

fn is_idle(frame: &Value) -> bool {
    update(frame).is_some_and(|update| {
        update["sessionUpdate"] == "state_update" && update["state"] == "idle"
    })
}

fn hold_info(frame: &Value) -> Option<&Value> {
    update(frame)
        .filter(|update| update["sessionUpdate"] == "session_info_update")
        .and_then(|update| update["_meta"].get("it.straus.ego/hold"))
}

// catches: a v2 host that cannot discover any ego extension, an extension
// advertised without the port that serves it, or a v1-only entry (steer,
// childActivity, compacted) leaking into the v2 answer.
#[tokio::test]
async fn v2_initialize_advertises_the_namespaced_extensions() {
    let fixture = DurableAcpFixture::new();
    // The composition with every port, compaction included.
    let mut connection = Connected::new(fixture.router_with_confinement(None));
    let answer = initialized(&mut connection).await;
    let meta = &answer["result"]["capabilities"]["_meta"];
    assert_eq!(
        meta["it.straus.ego/retry"],
        json!({"version": 1, "method": "_it.straus.ego/retry"}),
        "{answer}"
    );
    assert_eq!(
        meta["it.straus.ego/compact"]["method"],
        "_it.straus.ego/compact"
    );
    assert_eq!(meta["it.straus.ego/compact"]["update"], "compaction_update");
    let hold = &meta["it.straus.ego/hold"];
    assert_eq!(hold["version"], 1);
    assert_eq!(hold["pause"], "_it.straus.ego/pause");
    assert_eq!(hold["resume"], "_it.straus.ego/resume");
    assert_eq!(hold["stopReason"], "_it.straus.ego/paused");
    for family in [
        "providerRetry",
        "goal",
        "sessionInfo",
        "inherited",
        "sessionInputs",
    ] {
        assert_eq!(
            meta[format!("it.straus.ego/{family}")]["version"],
            1,
            "{family}: {answer}"
        );
    }
    assert_eq!(
        meta["it.straus.ego/sessionInputs"]["fields"],
        json!(["mcpRetry"])
    );
    for v1_only in ["steer", "childActivity", "compacted"] {
        assert!(
            meta.get(format!("it.straus.ego/{v1_only}")).is_none(),
            "{v1_only}: {answer}"
        );
    }
    assert!(meta.get("ego").is_none(), "{answer}");
    connection.abort().await;

    // No compaction port: no compact, and the method is not served.
    let mut uncompacted = Connected::new(fixture.router());
    let answer = initialized(&mut uncompacted).await;
    assert!(
        answer["result"]["capabilities"]["_meta"]
            .get("it.straus.ego/compact")
            .is_none(),
        "{answer}"
    );
    let (compact, _) = uncompacted
        .request(
            "_it.straus.ego/compact",
            json!({"v": 1, "sessionId": REQUEST, "requestId": REQUEST}),
        )
        .await;
    assert_eq!(compact["error"]["code"], -32601, "{compact}");
    uncompacted.abort().await;

    // No lifecycle port: no hold, and the methods are not served.
    let mut bare = Connected::new(support::agent());
    let answer = initialized(&mut bare).await;
    assert!(
        answer["result"]["capabilities"]["_meta"]
            .get("it.straus.ego/hold")
            .is_none(),
        "{answer}"
    );
    let (paused, _) = bare
        .request("_it.straus.ego/pause", hold_params(REQUEST, REQUEST))
        .await;
    assert_eq!(paused["error"]["code"], -32601, "{paused}");
    bare.abort().await;
}

// catches: a v2 client that never sees a provider wait (or sees one that is
// never cleared), or `_it.straus.ego/retry` answering method-not-found on v2.
#[tokio::test]
async fn provider_retry_is_a_session_info_patch_and_retry_is_served() {
    let fixture = DurableAcpFixture::new();
    let turn = TurnId::new();
    *fixture.executor.child_events.lock().unwrap() = vec![
        PublicEvent::ProviderRetry {
            turn,
            attempt: 2,
            limit: 6,
            recovery_remaining_ms: None,
            delay_ms: 1_500,
            kind: ErrorKind::Transient,
            capacity: true,
            cause: "Server overloaded".to_owned(),
        },
        PublicEvent::ItemDelta {
            turn,
            item: ItemId::new(),
            kind: ItemKind::AgentMessage,
            text: "hello".to_owned(),
        },
    ];
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;

    // Idle: served, and nothing waits.
    let (retry, _) = connection
        .request(
            "_it.straus.ego/retry",
            json!({"v": 1, "sessionId": session}),
        )
        .await;
    assert_eq!(
        retry["result"],
        json!({"v": 1, "state": "not-waiting"}),
        "{retry}"
    );

    connection
        .send_request("session/prompt", prompt(&session))
        .await;
    let frames = until(&mut connection, is_idle).await;
    let statuses: Vec<&Value> = updates(&frames, "session_info_update")
        .into_iter()
        .filter_map(|update| update["_meta"].get("it.straus.ego/providerRetry"))
        .collect();
    assert_eq!(statuses.len(), 2, "one wait, one clear: {frames:#?}");
    assert_eq!(statuses[0]["state"], "waiting");
    assert_eq!(statuses[0]["attempt"], 2);
    assert_eq!(statuses[0]["capacity"], true);
    assert_eq!(statuses[0]["force"]["method"], "_it.straus.ego/retry");
    assert!(statuses[1].is_null(), "the provider answered: {frames:#?}");
    connection.abort().await;

    let quota = serde_json::to_value(rate_limits_v2(&[])).unwrap();
    assert_eq!(quota["sessionUpdate"], "session_info_update");
    assert_eq!(quota["_meta"]["it.straus.ego/rateLimits"], json!([]));
}

// catches: an explicit compaction on v2 that hands the client a new session
// id instead of continuing the session, or that sends no standard update.
#[tokio::test]
async fn explicit_compaction_keeps_the_session_id_and_sends_compaction_update() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router_with_confinement(None));
    let session = opened(&mut connection).await;
    let (answer, before) = connection
        .request(
            "_it.straus.ego/compact",
            json!({"v": 1, "sessionId": session, "requestId": REQUEST}),
        )
        .await;
    let result = &answer["result"];
    assert_eq!(result["sessionId"], session, "{answer}");
    assert_eq!(result["publication"]["kind"], "published_durably");
    assert!(result.get("targetSessionId").is_none(), "{answer}");
    let compaction = result["compactionId"].as_str().expect("a compaction id");
    let compactions = updates(&before, "compaction_update");
    assert_eq!(compactions.len(), 1, "{before:#?}");
    assert_eq!(compactions[0]["compactionId"], compaction);
    assert_eq!(compactions[0]["status"], "completed");
    assert!(
        before
            .iter()
            .all(|frame| frame["params"]["sessionId"] == session),
        "{before:#?}"
    );
    connection.abort().await;
}

// catches: pause/resume unreachable on v2, an answer naming a durable id the
// client never saw, a hold the client is not told about, or a held session
// that accepts a prompt it cannot run.
#[tokio::test]
async fn pause_and_resume_work_on_v2_and_a_held_prompt_is_refused_with_1011() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;

    let (paused, _) = connection
        .request("_it.straus.ego/pause", hold_params(&session, REQUEST))
        .await;
    assert_eq!(paused["result"]["state"], "paused", "{paused}");
    assert_eq!(paused["result"]["sessionId"], session);
    assert_eq!(paused["result"]["requestId"], REQUEST);
    let frames = until(&mut connection, |frame| hold_info(frame).is_some()).await;
    assert_eq!(
        hold_info(frames.last().unwrap()).unwrap()["state"],
        "paused"
    );

    let (refused, _) = connection.request("session/prompt", prompt(&session)).await;
    assert_eq!(refused["error"]["code"], 1011, "{refused}");
    assert_eq!(refused["error"]["data"]["kind"], "session_held");
    assert!(!fixture.has_run(&session), "a held prompt starts nothing");

    let (released, _) = connection
        .request(
            "_it.straus.ego/resume",
            hold_params(&session, SECOND_REQUEST),
        )
        .await;
    assert_eq!(released["result"]["state"], "running", "{released}");
    let frames = until(&mut connection, |frame| hold_info(frame).is_some()).await;
    assert_eq!(
        hold_info(frames.last().unwrap()).unwrap()["state"],
        "running"
    );

    let id = connection
        .send_request("session/prompt", prompt(&session))
        .await;
    let frames = until(&mut connection, is_idle).await;
    let answer = frames
        .iter()
        .find(|frame| frame["id"].as_u64() == Some(id))
        .unwrap_or_else(|| panic!("the released prompt is answered: {frames:#?}"));
    assert!(answer["result"]["messageId"].is_string(), "{answer}");
    connection.abort().await;
}

// catches: the current goal never reaching a v2 host.
#[tokio::test]
async fn goal_metadata_reaches_a_v2_session() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    connection.abort().await;
    fixture.set_current_goal(&session, "Fix the cache");

    let mut resumed = Connected::new(fixture.router());
    initialized(&mut resumed).await;
    // Current session info precedes the resume response (ACP-RESUME-214).
    let (answer, before) = resumed
        .request("session/resume", json!({"sessionId": session, "cwd": ROOT}))
        .await;
    assert!(answer.get("error").is_none(), "{answer}");
    let goal = before
        .iter()
        .filter_map(update)
        .find(|update| update["_meta"].get("it.straus.ego/objective").is_some())
        .unwrap_or_else(|| panic!("no objective before the response: {before:#?}"));
    assert_eq!(goal["_meta"]["it.straus.ego/objective"], "Fix the cache");
    assert_eq!(goal["_meta"]["it.straus.ego/goalState"], "active");
    assert!(goal["_meta"]["it.straus.ego/goalId"].is_string(), "{goal}");
    resumed.abort().await;
}

/// A fork of a seeded two-turn session made on v1, cut after the first turn.
async fn forked(fixture: &DurableAcpFixture) -> (String, String) {
    let (source, items) = fixture.seed_settled_messages(ROOT);
    let mut v1 = Connected::new(fixture.router());
    v1.initialize().await;
    let (forked, _) = v1
        .request(
            "session/fork",
            json!({
                "sessionId": source, "cwd": ROOT, "mcpServers": [],
                "_meta": {"it.straus.ego/atMessageId": items[0]}
            }),
        )
        .await;
    let child = forked["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("fork failed: {forked}"))
        .to_owned();
    v1.abort().await;
    (source, child)
}

// catches: v2 list rows and resumes without the hold and lineage a host needs
// for its picker and session tree.
#[tokio::test]
async fn list_rows_and_resume_carry_hold_summary_and_lineage() {
    let fixture = DurableAcpFixture::new();
    let (source, child) = forked(&fixture).await;
    let mut connection = Connected::new(fixture.router());
    initialized(&mut connection).await;
    let (listed, _) = connection.request("session/list", json!({})).await;
    let rows = listed["result"]["sessions"].as_array().expect("rows");
    let row = rows
        .iter()
        .find(|row| row["sessionId"] == child)
        .unwrap_or_else(|| panic!("the fork is listed: {listed}"));
    assert_eq!(
        row["_meta"]["it.straus.ego/hold"]["state"], "running",
        "{row}"
    );
    let lineage = &row["_meta"]["it.straus.ego/lineage"];
    assert_eq!(lineage["kind"], "fork", "{row}");
    assert_eq!(lineage["sourceSessionId"], source);
    let source_row = rows.iter().find(|row| row["sessionId"] == source).unwrap();
    assert!(
        source_row["_meta"].get("it.straus.ego/lineage").is_none(),
        "{source_row}"
    );

    // The current session info precedes the resume response (ACP-RESUME-214).
    let (answer, before) = connection
        .request("session/resume", json!({"sessionId": child, "cwd": ROOT}))
        .await;
    assert!(answer.get("error").is_none(), "{answer}");
    let info = before
        .iter()
        .find(|frame| hold_info(frame).is_some())
        .and_then(update)
        .unwrap_or_else(|| panic!("no hold info before the response: {before:#?}"));
    assert_eq!(info["_meta"]["it.straus.ego/hold"]["state"], "running");
    assert_eq!(info["_meta"]["it.straus.ego/lineage"]["kind"], "fork");
    connection.abort().await;
}

// catches: a v2 replay of a fork that cannot tell ancestor history from the
// fork's own.
#[tokio::test]
async fn inherited_replay_is_marked_on_v2() {
    let fixture = DurableAcpFixture::new();
    let (_, child) = forked(&fixture).await;
    fixture.append_settled_message(&child, "child turn");
    let mut connection = Connected::new(fixture.router());
    initialized(&mut connection).await;
    let (answer, before) = connection
        .request(
            "session/resume",
            json!({"sessionId": child, "cwd": ROOT, "replayFrom": {"type": "start"}}),
        )
        .await;
    assert!(answer.get("error").is_none(), "{answer}");
    let messages = updates(&before, "user_message");
    assert_eq!(messages.len(), 2, "{before:#?}");
    assert_eq!(
        messages[0]["_meta"]["it.straus.ego/inherited"], true,
        "{before:#?}"
    );
    assert!(
        messages[1]
            .get("_meta")
            .is_none_or(|meta| meta.get("it.straus.ego/inherited").is_none()),
        "the fork's own turn is not inherited: {before:#?}"
    );
    connection.abort().await;
}

/// Resolves every requested profile and records what it was asked.
#[derive(Default)]
struct Profiles {
    asked: Mutex<Vec<(Option<String>, Option<String>)>>,
}

impl SessionConfinementAdmission for Profiles {
    fn configure_profiles(
        &self,
        _session: SessionId,
        _root: &RunRoot,
        profile: Option<&str>,
        ceiling: Option<&str>,
    ) -> Result<Value, ControlError> {
        self.asked
            .lock()
            .unwrap()
            .push((profile.map(str::to_owned), ceiling.map(str::to_owned)));
        Ok(json!({
            "profile": profile, "ceilingProfile": ceiling,
            "effective": {"mode": "default", "sandbox": "workspace", "roots": [], "execPaths": []},
            "warnings": [],
        }))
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

/// Records the roots a host attested as trusted.
#[derive(Default)]
struct Attested(Mutex<Vec<String>>);

impl SessionTrustAdmission for Attested {
    fn attest_trusted(&self, root: &RunRoot) {
        self.0
            .lock()
            .unwrap()
            .push(root.as_path().display().to_string());
    }

    fn status(&self, _root: &RunRoot) -> SessionTrustStatus {
        SessionTrustStatus::Empty
    }

    fn record_answer(&self, _root: &RunRoot, _fingerprint: &str, _decision: Trust) -> bool {
        true
    }
}

// catches: v2 `session/new` silently dropping the host's profile, ceiling,
// trust attestation or explicit MCP retry, so a v2 session runs with launch
// authority the host asked to narrow.
#[tokio::test]
async fn session_new_takes_profile_trust_and_mcp_retry_meta() {
    let fixture = DurableAcpFixture::new();

    // Without a confinement port a requested profile is refused, not ignored.
    let mut plain = Connected::new(fixture.router());
    initialized(&mut plain).await;
    let (refused, _) = plain
        .request(
            "session/new",
            json!({"cwd": ROOT, "_meta": {"it.straus.ego/profile": "repo"}}),
        )
        .await;
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    let (refused, _) = plain
        .request(
            "session/new",
            json!({
                "cwd": ROOT,
                "mcpServers": [{"type": "http", "name": "tools", "url": "http://127.0.0.1:9/mcp", "headers": []}],
                "_meta": {"it.straus.ego/mcpRetry": "yes"}
            }),
        )
        .await;
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    assert!(
        refused["error"]["data"]
            .as_str()
            .is_some_and(|data| data.contains("mcpRetry")),
        "{refused}"
    );
    plain.abort().await;

    let profiles = Arc::new(Profiles::default());
    let attested = Arc::new(Attested::default());
    let mut connection = Connected::new(fixture.router_with_trust(
        None,
        Some(profiles.clone() as Arc<dyn SessionConfinementAdmission>),
        Some(attested.clone() as Arc<dyn SessionTrustAdmission>),
    ));
    let init = initialized(&mut connection).await;
    assert_eq!(
        init["result"]["capabilities"]["_meta"]["it.straus.ego/sessionInputs"]["fields"],
        json!(["mcpRetry", "profile", "ceilingProfile", "trust"]),
        "{init}"
    );
    let (answer, _) = connection
        .request(
            "session/new",
            json!({"cwd": ROOT, "_meta": {
                "it.straus.ego/profile": "repo",
                "it.straus.ego/ceilingProfile": "machine",
                "it.straus.ego/trust": "trusted"
            }}),
        )
        .await;
    assert!(answer["result"]["sessionId"].is_string(), "{answer}");
    let meta = &answer["result"]["_meta"];
    assert_eq!(meta["it.straus.ego/profile"], "repo", "{answer}");
    assert_eq!(meta["it.straus.ego/ceilingProfile"], "machine");
    assert_eq!(meta["it.straus.ego/effective"]["sandbox"], "workspace");
    assert_eq!(
        *profiles.asked.lock().unwrap(),
        [(Some("repo".to_owned()), Some("machine".to_owned()))]
    );
    assert_eq!(
        attested.0.lock().unwrap().len(),
        1,
        "the attestation reached the trust port"
    );
    connection.abort().await;
}

// catches: a v2 prompt carrying a block type the `initialize` answer did not
// advertise under `capabilities.session.prompt` being inserted (answered with
// a messageId, reported running) instead of refused with -32602 up front.
#[tokio::test]
async fn v2_prompt_with_an_unadvertised_block_type_is_refused_and_not_inserted() {
    let fixture = DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    let init = initialized(&mut connection).await;
    let advertised = &init["result"]["capabilities"]["session"]["prompt"];
    assert!(advertised.get("audio").is_none_or(Value::is_null), "{init}");
    let (answer, _) = connection
        .request("session/new", json!({"cwd": ROOT}))
        .await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    for (kind, block) in [
        (
            "audio",
            json!({"type": "audio", "mimeType": "audio/wav", "data": "UklGRg=="}),
        ),
        ("skill", json!({"type": "skill", "name": "review"})),
        ("_vendor/x", json!({"type": "_vendor/x"})),
    ] {
        let id = connection
            .send_request(
                "session/prompt",
                json!({"sessionId": session, "prompt": [
                    {"type": "text", "text": "go"}, block
                ]}),
            )
            .await;
        let frames = until(&mut connection, |frame| frame["id"].as_u64() == Some(id)).await;
        let reply = frames.last().unwrap();
        assert_eq!(reply["error"]["code"], -32602, "{kind}: {reply}");
        assert!(reply["result"].is_null(), "{kind}: no messageId: {reply}");
        assert!(
            reply.to_string().contains(kind),
            "the error names the block type {kind}: {reply}"
        );
        assert!(
            frames.iter().all(|frame| update(frame).is_none()),
            "{kind}: a refused prompt sends no state_update: {frames:#?}"
        );
        assert!(!fixture.has_run(&session), "{kind}: nothing was inserted");
    }
    connection.abort().await;
}
