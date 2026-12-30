//! One case per shared standard fix of the ACP deviation register
//! (R#10 #13 #21 #22 #26 #30 #33 #38 #39 #42), asserted on the v1 wire.
//!
//! Each case names the deviation it closes, so a regression reads as the
//! register row it reopens.

use std::time::Duration;

use ego_core::event::time::Timestamp;
use serde_json::{Value, json};

use crate::support;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/target/standard-conformance");
const NS: &str = "it.straus.ego/";

fn prompt(session: &str) -> Value {
    json!({"sessionId": session, "prompt": [{"type": "text", "text": "hello"}]})
}

async fn opened(connection: &mut support::Connected) -> String {
    connection.initialize().await;
    connection.new_session(ROOT).await["result"]["sessionId"]
        .as_str()
        .expect("session id")
        .to_owned()
}

// R#10. Catches: a relative cwd resolved against the agent's own directory.
#[tokio::test]
async fn a_relative_cwd_is_invalid_params() {
    let fixture = support::DurableAcpFixture::new();
    let mut connection = support::Connected::new(fixture.router());
    connection.initialize().await;
    let (answer, _) = connection
        .request(
            "session/new",
            json!({"cwd": "relative/dir", "mcpServers": []}),
        )
        .await;
    assert_eq!(answer["error"]["code"], -32602, "{answer}");
    connection.abort().await;
}

// R#38. Catches: a relative stdio MCP command admitted and resolved against $PATH or the cwd.
#[tokio::test]
async fn a_relative_stdio_mcp_command_is_invalid_params() {
    let fixture = support::DurableAcpFixture::new();
    let mut connection = support::Connected::new(fixture.router());
    connection.initialize().await;
    let (answer, _) = connection
        .request(
            "session/new",
            json!({"cwd": ROOT, "mcpServers": [
                {"name": "relative", "command": "mcp-server", "args": [], "env": []}
            ]}),
        )
        .await;
    assert_eq!(answer["error"]["code"], -32602, "{answer}");
    connection.abort().await;
}

// R#33. Catches: an unopened session answered as bad params instead of not found with its id.
#[tokio::test]
async fn an_unopened_session_is_not_found_with_its_id() {
    let fixture = support::DurableAcpFixture::new();
    let mut connection = support::Connected::new(fixture.router());
    connection.initialize().await;
    let unopened = "00000000-0000-7000-8000-00000000c0de";
    let (answer, _) = connection.request("session/prompt", prompt(unopened)).await;
    assert_eq!(answer["error"]["code"], -32002, "{answer}");
    assert_eq!(answer["error"]["data"]["sessionId"], unopened, "{answer}");
    connection.abort().await;
}

fn outside_reserved_range(code: &Value) -> i64 {
    let code = code.as_i64().expect("numeric error code");
    assert!(
        !(-32768..=-32000).contains(&code),
        "{code} is inside the range ACP and JSON-RPC reserve"
    );
    code
}

// R#30. Catches: the held code back in the reserved range, or without data.kind.
#[tokio::test]
async fn a_held_session_answers_a_named_code_with_data_kind() {
    let fixture = support::DurableAcpFixture::new();
    let mut connection = support::Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    let (paused, _) = connection
        .request(
            "_it.straus.ego/pause",
            json!({"v": 1, "sessionId": session,
                   "requestId": "00000000-0000-7000-8000-00000000c0d1"}),
        )
        .await;
    assert_eq!(paused["result"]["state"], "paused", "{paused}");
    let (answer, _) = connection.request("session/prompt", prompt(&session)).await;
    assert_eq!(outside_reserved_range(&answer["error"]["code"]), 1011);
    assert_eq!(answer["error"]["data"]["kind"], "session_held", "{answer}");
    connection.abort().await;
}

// R#30. Catches: the busy code back in the reserved range, or without data.kind.
#[tokio::test]
async fn a_busy_session_answers_a_named_code_with_data_kind() {
    let fixture = support::DurableAcpFixture::new();
    let mut connection = support::Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    fixture.executor.block_preparation();
    let running = connection
        .send_request("session/prompt", prompt(&session))
        .await;
    tokio::time::timeout(
        Duration::from_secs(5),
        fixture.executor.preparation_started(),
    )
    .await
    .expect("the turn is preparing");
    let (deleted, _) = connection
        .request(
            "session/delete",
            json!({"sessionId": session, "_meta": {"it.straus.ego/force": true}}),
        )
        .await;
    fixture.executor.release_preparation();
    let _ = connection.response(running).await;
    assert_eq!(outside_reserved_range(&deleted["error"]["code"]), 1010);
    assert_eq!(
        deleted["error"]["data"]["kind"], "session_busy",
        "{deleted}"
    );
    connection.abort().await;
}

// R#30. Catches: an uncertain effect answered with a bare internal error.
#[tokio::test]
async fn an_uncertain_session_answers_a_named_code_with_data_kind() {
    let fixture = support::DurableAcpFixture::new();
    let mut connection = support::Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    fixture.fail_next_attach("effect authority could not be attached");
    let (failed, _) = connection.request("session/prompt", prompt(&session)).await;
    assert!(failed["error"].is_object(), "{failed}");
    let (answer, _) = connection.request("session/prompt", prompt(&session)).await;
    assert_eq!(outside_reserved_range(&answer["error"]["code"]), 1012);
    assert_eq!(
        answer["error"]["data"]["kind"], "effect_uncertain",
        "{answer}"
    );
    connection.abort().await;
}

// R#30. Catches: a v1 context overflow answered as a bare internal error that a
// host can only recognize by the wording of `message`.
#[tokio::test]
async fn a_context_overflow_answers_the_turn_failed_code_with_data_kind() {
    let fixture = support::DurableAcpFixture::new();
    fixture.settle_next_turn(ego_core::run::RunSettlement::ContextOverflow);
    let mut connection = support::Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    let (answer, _) = connection.request("session/prompt", prompt(&session)).await;
    assert_eq!(outside_reserved_range(&answer["error"]["code"]), 1020);
    assert_eq!(
        answer["error"]["data"]["kind"], "context_overflow",
        "{answer}"
    );
    connection.abort().await;
}

// R#13. Catches: session/list ordered by creation instead of most recent update.
#[tokio::test]
async fn list_is_ordered_by_updated_at_most_recent_first() {
    let fixture = support::DurableAcpFixture::new();
    // Created oldest first, updated in the reverse order.
    let oldest_update =
        fixture.seed_replay_session_at(ROOT, "a", 200_000, Timestamp::from_millis(1_000));
    let newest_update =
        fixture.seed_replay_session_at(ROOT, "b", 200_000, Timestamp::from_millis(9_000));
    let middle_update =
        fixture.seed_replay_session_at(ROOT, "c", 200_000, Timestamp::from_millis(5_000));
    let mut connection = support::Connected::new(fixture.router());
    connection.initialize().await;
    let (listed, _) = connection
        .request("session/list", json!({"cwd": ROOT}))
        .await;
    let ids: Vec<&str> = listed["result"]["sessions"]
        .as_array()
        .expect("sessions")
        .iter()
        .map(|row| row["sessionId"].as_str().expect("id"))
        .collect();
    assert_eq!(
        ids,
        [
            newest_update.session_id.as_str(),
            middle_update.session_id.as_str(),
            oldest_update.session_id.as_str()
        ],
        "{listed}"
    );
    connection.abort().await;
}

// R#26 #39. Catches: a bare `ego` _meta key or an unprefixed ego key on any answer.
#[tokio::test]
async fn every_meta_key_carries_the_namespace() {
    fn walk(value: &Value, path: &str, offences: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    if key == "_meta"
                        && let Value::Object(meta) = child
                    {
                        for name in meta.keys() {
                            if !name.starts_with(NS) {
                                offences.push(format!("{path}/_meta/{name}"));
                            }
                        }
                    }
                    walk(child, &format!("{path}/{key}"), offences);
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    walk(child, &format!("{path}/{index}"), offences);
                }
            }
            _ => {}
        }
    }
    let fixture = support::DurableAcpFixture::new();
    let mut connection = support::Connected::new(fixture.router());
    let initialized = connection.initialize().await;
    let created = connection.new_session(ROOT).await;
    let (listed, _) = connection
        .request("session/list", json!({"cwd": ROOT}))
        .await;
    let mut offences = Vec::new();
    for (name, frame) in [
        ("initialize", &initialized),
        ("session/new", &created),
        ("session/list", &listed),
    ] {
        walk(frame, name, &mut offences);
    }
    assert!(
        offences.is_empty(),
        "un-namespaced _meta keys: {offences:?}"
    );
    let capabilities = &initialized["result"]["agentCapabilities"]["_meta"];
    assert!(
        capabilities["it.straus.ego/steer"].is_object(),
        "{initialized}"
    );
    assert_eq!(
        capabilities["it.straus.ego/steer"]["method"],
        "_it.straus.ego/steer"
    );
    connection.abort().await;
}

// R#42. Catches: a cancelled turn leaving its permission request open on the client.
#[tokio::test]
async fn session_cancel_sends_cancel_request_for_a_pending_permission() {
    let fixture = support::DurableAcpFixture::new();
    fixture.ask_permission_next_turn();
    let mut connection = support::Connected::new(fixture.router());
    let session = opened(&mut connection).await;
    let pending = connection
        .send_request("session/prompt", prompt(&session))
        .await;
    let permission = tokio::time::timeout(Duration::from_secs(5), connection.agent_request())
        .await
        .expect("permission request");
    assert_eq!(permission["method"], "session/request_permission");
    connection
        .notify("session/cancel", json!({"sessionId": session}))
        .await;
    let cancel = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = connection.frame().await;
            if frame["method"] == "$/cancel_request" {
                return frame;
            }
        }
    })
    .await
    .expect("the agent cancels its pending permission request");
    assert_eq!(cancel["params"]["requestId"], permission["id"], "{cancel}");
    connection
        .answer(&permission, json!({"outcome": {"outcome": "cancelled"}}))
        .await;
    let answer = tokio::time::timeout(Duration::from_secs(5), connection.response(pending))
        .await
        .expect("prompt settles")
        .0;
    assert_eq!(answer["result"]["stopReason"], "cancelled", "{answer}");
    connection.abort().await;
}

// Catches: a diagnostic reasoning drop becomes a conversation notice or loses its details.
#[test]
fn reasoning_drop_stays_diagnostic_in_both_protocols() {
    use ego_acp_durable::project::{project_v1, project_v2};
    use ego_core::event::id::TurnId;
    use ego_core::public::PublicEvent;

    for (count, reason) in [
        (1, "reason not reported"),
        (2, "model_mismatch, prefix_mismatch"),
    ] {
        let event = PublicEvent::ReasoningDropped {
            turn: TurnId::new(),
            count,
            reason: reason.into(),
        };
        assert!(project_v1(&event).is_none());
        assert!(project_v2(&event).is_none());
        let diagnostic = serde_json::to_value(&event).unwrap();
        assert_eq!(diagnostic["type"], "reasoning_dropped");
        assert_eq!(diagnostic["count"], count);
        assert_eq!(diagnostic["reason"], reason);
    }
}

// Catches: requested compaction stays silent until completion, or leaves its
// start unmatched on service failure, cancellation, or no publication.
#[tokio::test]
async fn requested_v2_compaction_has_an_early_start_and_one_typed_terminal_update() {
    use ego_core::compact::{
        CompactionCommand, CompactionError, CompactionFuture, CompactionReceipt,
        CompactionTransitionError, CompactionTransitionRequest,
    };
    use ego_core::event::domain::CancelCause;
    use ego_core::event::id::Seq;
    use ego_core::run::RequestId;
    use ego_core::session::TargetPublication;
    use std::sync::Arc;

    #[derive(Clone, Copy)]
    enum Outcome {
        Published,
        Failed,
        Cancelled,
        Unneeded,
    }

    struct DeferredCompaction {
        outcome: Outcome,
        release: tokio::sync::Notify,
    }

    impl CompactionCommand for DeferredCompaction {
        fn compact<'a>(
            &'a self,
            request: CompactionTransitionRequest,
        ) -> CompactionFuture<'a, Result<CompactionReceipt, CompactionTransitionError>> {
            Box::pin(async move {
                self.release.notified().await;
                let publication = match self.outcome {
                    Outcome::Failed => {
                        return Err(CompactionTransitionError::Preparation(
                            CompactionError::Internal("fixture failure".to_owned()),
                        ));
                    }
                    Outcome::Cancelled => {
                        return Err(CompactionTransitionError::Preparation(
                            CompactionError::Cancelled(CancelCause::User),
                        ));
                    }
                    Outcome::Unneeded => TargetPublication::NotPublished {
                        diagnostic: "no compaction needed".to_owned(),
                    },
                    Outcome::Published => TargetPublication::PublishedDurably { diagnostic: None },
                };
                Ok(CompactionReceipt {
                    source: request.source,
                    source_seq: Seq::ZERO,
                    target: RequestId::session_id(request.request_id),
                    publication,
                    successor_start_request_id: request.request_id,
                })
            })
        }
    }

    const REQUEST: &str = "00000000-0000-7000-8000-000000001595";
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (outcome, status, error, answer_kind) in [
        (Outcome::Published, "completed", None, "result"),
        (
            Outcome::Failed,
            "failed",
            Some("compaction preparation failed: fixture failure"),
            "error",
        ),
        (
            Outcome::Cancelled,
            "cancelled",
            Some("compaction preparation failed: compaction was cancelled by User"),
            "error",
        ),
        (
            Outcome::Unneeded,
            "failed",
            Some("no compaction needed"),
            "result",
        ),
    ] {
        let service = Arc::new(DeferredCompaction {
            outcome,
            release: tokio::sync::Notify::new(),
        });
        let router = support::agent_with_compaction(
            Arc::new(support::Store::default()),
            Arc::new(support::Executor::default()),
            Arc::new(support::TEST_CLOCK),
            Arc::new(support::TestIds::default()),
            service.clone(),
            None,
        );
        let mut connection = support::Connected::new(router);
        let (initialized, _) = connection.request("initialize", json!({
            "protocolVersion": 2, "info": {"name": "compaction-progress-test", "version": "0"},
            "capabilities": {}
        })).await;
        assert_eq!(initialized["result"]["protocolVersion"], 2, "{initialized}");
        let opened = connection.new_session(ROOT).await;
        let session = opened["result"]["sessionId"]
            .as_str()
            .expect("opened session");
        let request = connection
            .send_request(
                "_it.straus.ego/compact",
                json!({
                    "v": 1, "sessionId": session, "requestId": REQUEST
                }),
            )
            .await;
        let mut frames = Vec::new();
        // The service cannot finish until this host has observed the start.
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), connection.frame())
                .await
                .expect("compaction start must arrive while the service is pending");
            let started = frame["params"]["update"]["sessionUpdate"] == "compaction_update";
            frames.push(frame);
            if started {
                break;
            }
        }
        service.release.notify_one();
        let (answer, terminal) = connection.response(request).await;
        frames.extend(terminal);
        // Fence the stream so an accidental duplicate after the reply is visible.
        frames.extend(connection.announced(ROOT).await);
        let updates: Vec<_> = frames
            .iter()
            .filter(|frame| frame["params"]["update"]["sessionUpdate"] == "compaction_update")
            .map(|frame| {
                json!({
                    "sessionId": frame["params"]["sessionId"],
                    "compactionId": frame["params"]["update"]["compactionId"],
                    "status": frame["params"]["update"]["status"],
                    "error": frame["params"]["update"]["error"],
                })
            })
            .collect();
        observed.push(json!({
            "updates": updates,
            "answerKind": if answer.get("error").is_some() { "error" } else { "result" },
            "answerCompactionId": answer["result"]["compactionId"],
            "answerSessionId": answer["result"]["sessionId"],
            "targetSessionId": answer["result"]["targetSessionId"],
        }));
        expected.push(json!({
            "updates": [
                {"sessionId": session, "compactionId": REQUEST, "status": "in_progress", "error": null},
                {"sessionId": session, "compactionId": REQUEST, "status": status, "error": error},
            ],
            "answerKind": answer_kind,
            "answerCompactionId": if answer_kind == "result" { json!(REQUEST) } else { Value::Null },
            "answerSessionId": if answer_kind == "result" { json!(session) } else { Value::Null },
            "targetSessionId": null,
        }));
        connection.abort().await;
    }
    assert_eq!(observed, expected);
}
