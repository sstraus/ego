use ego_core::event::domain::Envelope;
use ego_core::event::id::{EventId, TurnId};

use super::*;
use crate::store::OsIo;

fn transaction(session: &SessionId, revision: u64, expected: Option<u64>) -> RunTransaction {
    serde_json::from_value(serde_json::json!({
        "revision": revision,
        "run_id": {
            "session_id": serde_json::to_value(session).unwrap(),
            "nonce": "00000000-0000-7000-8000-000000000054"
        },
        "origin": {"kind": "top_level"},
        "root": "/workspace",
        "selections": {"model": "model/test", "thinking": null, "mode": null, "budget": null, "profile": null},
        "command": {
            "kind": "command_admitted",
            "request_id": "00000000-0000-7000-8000-000000000055",
            "digest": "cursor",
            "expected_revision": expected,
            "lease": "00000000-0000-7000-8000-000000000056",
            "executor_id": "00000000-0000-7000-8000-000000000057",
            "prompt": "cursor",
            "model": "model/test",
            "start": revision == 1
        },
        "status": "running",
        "observed_at": 0,
        "pruned_receipts": []
    }))
    .unwrap()
}

fn prompt(seq: Seq) -> DomainEvent {
    DomainEvent {
        env: Envelope {
            seq,
            id: EventId::new(),
            turn: TurnId::new(),
            item: None,
            parent: None,
            ts: Timestamp::from_millis(1_000),
            producer: Producer::Main,
        },
        kind: EventKind::UserPrompt {
            text: "external".into(),
            images: Vec::new(),
            audio: Vec::new(),
            queued_prompt: None,
        },
    }
}

// Catches: a cursor rebuilt from disk keeps its old reducer state next to a prefix that
// already covers an event appended by another process, so a snapshot binds the prefix to
// a state that lacks that event and resume accepts it.
#[test]
fn cursor_rebuilt_after_an_external_append_reduces_the_whole_log() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(dir.path(), "/workspace", Box::new(OsIo));
    let id = SessionId::new();
    store
        .compare_and_append_run(&id, None, transaction(&id, 1, None))
        .unwrap();
    // The state of a replay-based reset: no run index, state of the log so far.
    let mut cursor = AppendCursor {
        state: Some(SessionState::default()),
        ..AppendCursor::default()
    };
    // Another process appends without the lease between the reset and the transaction.
    let mut seq = Seq::ZERO;
    let external = prompt(seq.next());
    store.append(&id, &external).unwrap();
    store
        .compare_and_append_run_leased(
            &id,
            Some(RunRevision::new(1)),
            transaction(&id, 2, Some(1)),
            &mut cursor,
        )
        .unwrap();
    assert_eq!(cursor.state.as_ref().unwrap().last_seq, external.env.seq);
    let log = std::fs::read(store.log_path(&id)).unwrap();
    assert_eq!(cursor.log_prefix.end, log.len());
}

// Catches: a cursor rebuilt over a torn last line hashes the torn bytes into the prefix
// that a snapshot later binds, although full replay drops that line.
#[test]
fn cursor_is_not_rebuilt_over_a_torn_tail() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(dir.path(), "/workspace", Box::new(OsIo));
    let id = SessionId::new();
    store
        .compare_and_append_run(&id, None, transaction(&id, 1, None))
        .unwrap();
    {
        use std::io::Write as _;
        fs::OpenOptions::new()
            .append(true)
            .open(store.log_path(&id))
            .unwrap()
            .write_all(b"{\"torn\"")
            .unwrap();
    }
    let error = store
        .read_run_cursor(&id, &mut LogPrefix::default())
        .err()
        .expect("a torn tail is refused");
    assert!(error.to_string().contains("torn"), "{error}");
}

// Catches: append rebuilds its cursor over a torn last line and writes the next record
// after the torn bytes, which corrupts that record.
#[test]
fn append_with_a_reset_cursor_refuses_a_torn_tail() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(dir.path(), "/workspace", Box::new(OsIo));
    let id = SessionId::new();
    store
        .compare_and_append_run(&id, None, transaction(&id, 1, None))
        .unwrap();
    let _appender = store.retain_cursor(&id, AppendCursor::default()).unwrap();
    {
        use std::io::Write as _;
        fs::OpenOptions::new()
            .append(true)
            .open(store.log_path(&id))
            .unwrap()
            .write_all(b"{\"torn\"")
            .unwrap();
    }
    let before = std::fs::read(store.log_path(&id)).unwrap();
    let mut seq = Seq::ZERO;
    let error = store
        .append(&id, &prompt(seq.next()))
        .expect_err("a torn tail is refused");
    assert!(error.to_string().contains("torn"), "{error}");
    assert_eq!(std::fs::read(store.log_path(&id)).unwrap(), before);
}
