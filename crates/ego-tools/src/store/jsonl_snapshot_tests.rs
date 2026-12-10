//! Real public-open snapshot regressions with the store's native replay accounting.
//! No tracing subscriber or public testing API participates in the oracle.

use super::JsonlStore;
use crate::store::{LeaseInputs, OsIo, SNAPSHOT_VERSION, SnapshotRejection};
use ego_core::event::domain::{DomainEvent, Envelope, EventKind};
use ego_core::event::id::{EventId, ItemId, Producer, Seq, SessionId, TurnId};
use ego_core::event::time::Timestamp;
use ego_core::evidence::{
    ConfigProvenance, EvidenceAdmissionService, EvidenceWrite, RunContextEvidence, RunInvocationId,
};
use ego_core::run::RunId;
use ego_core::state::SessionState;
use ego_core::store::session_store::{NoticeDelivery, SessionStore};
use tempfile::tempdir;

#[derive(serde::Deserialize)]
struct SnapshotFields {
    source_seq: Seq,
    state: SessionState,
}

// Read after the real public open, while its leased writer owns the appender.
// This is the reducer's existing checkpoint-cadence count, not a second counter.
fn replayed_events(store: &JsonlStore, id: &SessionId) -> usize {
    store
        .appender(id)
        .unwrap()
        .expect("open writer appender")
        .lock()
        .unwrap()
        .cursor
        .events_since_snapshot
}

fn lease() -> LeaseInputs<'static> {
    LeaseInputs {
        pid: std::process::id(),
        now: Timestamp::from_millis(10_000),
        stale_after: std::time::Duration::from_secs(30),
        is_alive: &|_| true,
    }
}

fn title_event(seq: Seq, turn: TurnId, title: String) -> DomainEvent {
    DomainEvent {
        env: Envelope {
            seq,
            id: EventId::new(),
            turn,
            item: None,
            parent: None,
            ts: Timestamp::from_millis(seq.get()),
            producer: Producer::Main,
        },
        kind: EventKind::SessionTitleChanged { title: Some(title) },
    }
}

// Catches accepting an old question checkpoint but dropping its request or
// failing to correlate the settlement when only the suffix is replayed.
#[test]
fn old_question_snapshot_without_intervention_replays_suffix_identically() {
    use ego_core::question::{QuestionOutcome, QuestionRequest, QuestionTarget};

    let dir = tempdir().unwrap();
    let store = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
    let id = SessionId::new();
    let turn = TurnId::new();
    let question = ItemId::new();
    // The exact request shape before #3422-1dd8, independently of its serializer.
    let old_request = serde_json::json!({
        "prompt": "Continue after inspection?",
        "mode": "free_text",
        "options": [],
        "free_text": true
    });
    let request: QuestionRequest = serde_json::from_value(old_request.clone()).unwrap();
    let mut seq = Seq::ZERO;
    let mut expected = SessionState::default();
    let opened = store.open_writer(&id, lease()).unwrap();
    for _ in 0..499 {
        let event = title_event(seq.next(), turn, "old checkpoint".into());
        opened.writer.append(&id, &event).unwrap();
        expected.apply(&event);
    }
    let mut requested = title_event(seq.next(), turn, String::new());
    requested.env.item = Some(question);
    requested.kind = EventKind::QuestionRequested {
        request,
        target: QuestionTarget::ModelTool {
            tool_call: ItemId::new(),
        },
    };
    opened.writer.append(&id, &requested).unwrap();
    expected.apply(&requested);
    assert!(expected.pending_question().is_some());

    let path = dir.path().join(id.to_string()).join("snapshot.json");
    let snapshot: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(snapshot["v"], SNAPSHOT_VERSION);
    assert_eq!(
        snapshot["state"]["pending_question"]["request"],
        old_request
    );

    let mut settled = title_event(seq.next(), turn, String::new());
    settled.env.item = Some(question);
    settled.env.parent = Some(requested.env.id);
    settled.kind = EventKind::QuestionSettled {
        outcome: QuestionOutcome::Cancelled,
    };
    opened.writer.append(&id, &settled).unwrap();
    expected.apply(&settled);
    drop(opened);

    let fresh = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
    let opened = fresh.open_writer(&id, lease()).unwrap();
    let applied = replayed_events(&fresh, &id);
    assert_eq!(
        opened.snapshot, None,
        "old question bytes must remain a valid cache"
    );
    assert_eq!(applied, 1, "only the settlement suffix should be replayed");
    assert!(opened.state.pending_question().is_none());
    assert!(opened.state.settled_question(question).is_some());
    assert_eq!(opened.state, expected);
}

#[test]
// Catches: the leased writer never checkpoints, or fresh opens still reduce the prefix.
fn leased_writer_checkpoints_and_fresh_open_replays_only_the_suffix() {
    let dir = tempdir().unwrap();
    let store = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
    let id = SessionId::new();
    let path = dir.path().join(id.to_string()).join("snapshot.json");
    let opened = store.open_writer(&id, lease()).unwrap();
    let turn = TurnId::new();
    let mut seq = Seq::ZERO;
    let mut expected = SessionState::default();
    for n in 1..=501 {
        let event = title_event(seq.next(), turn, format!("title {n}"));
        opened.writer.append(&id, &event).unwrap();
        expected.apply(&event);
        if n == 499 {
            assert!(
                !path.exists(),
                "a snapshot was published below the threshold"
            );
        }
    }
    drop(opened);
    crate::privacy::validate_private_path(&path, crate::privacy::PrivatePathKind::File)
        .expect("writer must publish an owner-only snapshot");
    let snapshot: SnapshotFields = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(snapshot.source_seq.get(), 500);
    assert_eq!(snapshot.state.last_seq.get(), 500);
    assert_eq!(snapshot.state.title.as_deref(), Some("title 500"));

    let fresh = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
    let opened = fresh.open_writer(&id, lease()).unwrap();
    let applied = replayed_events(&fresh, &id);
    assert_eq!(opened.snapshot, None);
    assert_eq!(opened.state, expected);
    assert_eq!(applied, 1, "only event 501 should reach the reducer");
}

#[test]
// Catches: a parseable snapshot resurrects state from a replaced log prefix.
fn snapshot_from_a_regrown_log_falls_back_to_full_replay() {
    let dir = tempdir().unwrap();
    let store = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
    let id = SessionId::new();
    let turn = TurnId::new();
    let mut seq = Seq::ZERO;
    let opened = store.open_writer(&id, lease()).unwrap();
    let first = title_event(seq.next(), turn, "first".to_owned());
    opened.writer.append(&id, &first).unwrap();
    let log = dir.path().join(id.to_string()).join("events.jsonl");
    let prefix = std::fs::read(&log).unwrap();
    let mut regrown = prefix.clone();
    for _ in 1..500 {
        let mut original = title_event(seq.next(), turn, "original".to_owned());
        opened.writer.append(&id, &original).unwrap();
        original.kind = EventKind::SessionTitleChanged {
            title: Some("replaced".to_owned()),
        };
        // Changed payloads need fresh record checksums: a raw byte replacement
        // would test torn-log repair instead of snapshot-prefix verification.
        regrown.extend(
            ego_core::store::codec::encode_record(
                original.env.seq,
                &ego_core::store::session_store::SessionEntry::Event(original),
            )
            .unwrap(),
        );
        regrown.push(b'\n');
    }

    drop(opened);
    // Recover the short prefix, then regrow it with different events at the same
    // sequences without publishing a replacement checkpoint.
    std::fs::write(&log, prefix).unwrap();
    store.recover(&id).unwrap();
    std::fs::write(&log, regrown).unwrap();

    let fresh = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
    let opened = fresh.open_writer(&id, lease()).unwrap();
    let applied = replayed_events(&fresh, &id);
    assert_eq!(opened.snapshot, Some(SnapshotRejection::LogMismatch));
    assert_eq!(opened.state.title.as_deref(), Some("replaced"));
    assert_eq!(applied, 500, "the replacement log should be fully replayed");
}

#[test]
fn snapshot_cold_open_preserves_non_event_records_inside_the_verified_prefix() {
    let dir = tempdir().unwrap();
    let store = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
    let id = SessionId::new();
    let turn = TurnId::new();
    let mut seq = Seq::ZERO;
    let invocation = RunInvocationId::new();
    let context = RunContextEvidence::new(
        id,
        invocation,
        RunId::new(id, invocation.uuid()),
        ConfigProvenance::default(),
    );
    let service = EvidenceAdmissionService::new();
    let opened = store.open_candidate(&id, lease()).unwrap();
    let mut expected = SessionState::default();
    for n in 1..=501 {
        if n == 250 {
            assert_eq!(
                service
                    .admit_run_context(&opened.writer, context.clone())
                    .unwrap(),
                EvidenceWrite::Published,
            );
        }
        if n == 300 {
            store
                .record_model_selection(&id, ego_core::config::ModelRef("example/test".into()))
                .unwrap();
            store
                .record_notice(
                    &id,
                    NoticeDelivery {
                        card_id: "example".into(),
                        source_path: None,
                        delivered_at: Timestamp::from_millis(n),
                    },
                )
                .unwrap();
        }
        let event = title_event(seq.next(), turn, format!("title {n}"));
        opened.writer.append(&id, &event).unwrap();
        expected.apply(&event);
    }
    drop(opened);

    let fresh = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
    let opened = fresh.open_candidate(&id, lease()).unwrap();
    let applied = replayed_events(&fresh, &id);
    assert_eq!(opened.snapshot, None);
    assert_eq!(applied, 1);
    assert_eq!(opened.state, expected);
    assert_eq!(
        service.admit_run_context(&opened.writer, context).unwrap(),
        EvidenceWrite::AlreadyRecorded,
    );

    for n in 502..=1000 {
        let event = title_event(seq.next(), turn, format!("title {n}"));
        opened.writer.append(&id, &event).unwrap();
        expected.apply(&event);
    }
    drop(opened);
    let opened = store.open_candidate(&id, lease()).unwrap();
    let applied = replayed_events(&store, &id);
    assert_eq!(opened.snapshot, None);
    assert_eq!(
        applied, 0,
        "the cold-seeded checkpoint must cover every event"
    );
    assert_eq!(opened.state, expected);
}
