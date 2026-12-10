//! ego 0.5.0 shipped codec v12. `assistant-delta.jsonl` is a real v12
//! session log, copied byte for byte from a 0.5.0 store. It holds a legacy
//! `AssistantDelta` chunk before the assembled `AssistantMessage`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use ego_core::event::domain::{DomainEvent, Envelope, EventKind};
use ego_core::event::id::{EventId, ItemId, Producer, SessionId, TurnId};
use ego_core::event::time::Timestamp;
use ego_core::generator::history::conversation_from;
use ego_core::generator::types::{ContentBlock, Role};
use ego_core::state::{ItemKind, SessionState};
use ego_core::store::session_store::SessionStore;
use ego_tools::store::{JsonlStore, LeaseInputs, OsIo};
use tempfile::tempdir;

const FIXTURE: &[u8] =
    include_bytes!("../../../../tests/fixtures/shipped/0.5.0/assistant-delta.jsonl");
const SESSION: &str = "01a17a1d-9fab-70f0-84f4-31ca1c2600b3";
const WORKSPACE: &str = "/Users/fixture/Gits/.tmp/ego-fingerprint-20261026";

fn write_fixture(root: &Path, id: &SessionId) -> PathBuf {
    let path = root.join(id.to_string()).join("events.jsonl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, FIXTURE).unwrap();
    path
}

fn texts(state: &SessionState, kind: ItemKind) -> Vec<String> {
    let mut items: Vec<_> = state
        .items
        .values()
        .filter(|item| item.kind == kind)
        .collect();
    items.sort_by_key(|item| item.seq);
    items.into_iter().map(|item| item.text.clone()).collect()
}

// Catches: a build that refuses the v12 header as an incompatible log, reads
// a legacy chunk as appended text ("OKOK") or drops the message, or rewrites
// the 0.5.0 bytes when it resumes and appends.
#[test]
fn a_v050_log_lists_resumes_and_appends_without_rewriting() {
    let dir = tempdir().unwrap();
    let id: SessionId = SESSION.parse().unwrap();
    let path = write_fixture(dir.path(), &id);
    let store = JsonlStore::new(dir.path(), WORKSPACE, Box::new(OsIo));

    let mut unreadable = Vec::new();
    let listed = store
        .list_readable(&mut |id, error| unreadable.push((id, error.to_string())))
        .unwrap();
    assert!(unreadable.is_empty(), "{unreadable:?}");
    assert_eq!(listed.iter().map(|meta| meta.id).collect::<Vec<_>>(), [id]);

    let (state, _) = store.resume(&id).unwrap();
    assert_eq!(texts(&state, ItemKind::UserPrompt), ["Reply exactly OK."]);
    assert_eq!(texts(&state, ItemKind::Assistant), ["OK"]);
    let (conversation, _) = conversation_from(&state).unwrap();
    let last = conversation.messages().last().unwrap();
    assert_eq!(last.role, Role::Assistant);
    assert_eq!(last.content, [ContentBlock::Text { text: "OK".into() }]);

    let open = store
        .open_writer(
            &id,
            LeaseInputs {
                pid: 4242,
                now: Timestamp::from_millis(9_000),
                stale_after: Duration::from_secs(30),
                is_alive: &|_| true,
            },
        )
        .unwrap();
    assert_eq!(open.repair.truncated_bytes, 0, "{:?}", open.repair);
    assert_eq!(open.repair.dropped_lines, 0, "{:?}", open.repair);
    assert_eq!(open.state.items, state.items);
    let mut seq = open.state.last_seq;
    let event = DomainEvent {
        env: Envelope {
            id: EventId::new(),
            seq: seq.next(),
            ts: Timestamp::from_millis(9_100),
            turn: TurnId::new(),
            item: Some(ItemId::new()),
            parent: None,
            producer: Producer::Main,
        },
        kind: EventKind::UserPrompt {
            text: "and again".into(),
            images: Vec::new(),
            audio: Vec::new(),
            queued_prompt: None,
        },
    };
    open.writer.append(&id, &event).unwrap();
    drop(open);

    let bytes = std::fs::read(&path).unwrap();
    assert!(bytes.starts_with(FIXTURE), "the 0.5.0 bytes were rewritten");
    let (state, _) = store.resume(&id).unwrap();
    assert_eq!(
        texts(&state, ItemKind::UserPrompt),
        ["Reply exactly OK.", "and again"]
    );
    assert_eq!(texts(&state, ItemKind::Assistant), ["OK"]);
}
