use std::collections::BTreeSet;
use std::path::Path;

use ego_core::event::time::Timestamp;
use ego_core::store::codec::{StoreLine, decode_log};
use ego_core::suspension::{ContinuationJournal, ContinuationState};
use ego_tools::mcp_continuation::JsonlContinuationJournal;
use ego_tools::store::{JsonlStore, OsIo};
use sha2::{Digest, Sha256};

// Catches a missing, edited, or unregistered released log, or a reader that
// can no longer resume one. CI separately prevents edits to existing digests.
#[test]
fn shipped_fixtures_remain_frozen_and_resumable() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/shipped");
    let ledger = std::fs::read_to_string(root.join("SHA256SUMS")).unwrap();
    let mut files = BTreeSet::new();
    for release in root.read_dir().unwrap() {
        let release = release.unwrap();
        if !release.file_type().unwrap().is_dir() {
            assert_eq!(release.file_name(), "SHA256SUMS");
            continue;
        }
        for file in release.path().read_dir().unwrap() {
            let file = file.unwrap();
            assert!(file.file_type().unwrap().is_file());
            files.insert(format!(
                "{}/{}",
                release.file_name().to_str().unwrap(),
                file.file_name().to_str().unwrap()
            ));
        }
    }
    assert!(!files.is_empty());
    for line in ledger.lines() {
        let (digest, name) = line.split_once("  ").unwrap();
        assert!(files.remove(name), "missing or duplicate fixture: {name}");
        let bytes = std::fs::read(root.join(name)).unwrap();
        assert_eq!(format!("{:x}", Sha256::digest(&bytes)), digest, "{name}");
        if name == "0.5.2/wire-golden.jsonl" {
            decode_released_core_wire(&bytes);
        } else if name.ends_with("/continuations.jsonl") {
            resume_continuation(name, &bytes);
        } else {
            resume_session(name, &bytes);
        }
    }
    assert!(files.is_empty(), "unregistered fixtures: {files:?}");
}

// The released core-codec golden contains DomainEvent payloads, not the
// SessionEntry envelopes used by session journals. Keep both fixture kinds frozen.
fn decode_released_core_wire(bytes: &[u8]) {
    let lines = decode_log(bytes).unwrap();
    let StoreLine::Header(header) = &lines[0] else {
        panic!("header")
    };
    assert_eq!(header.v, 13);
    let mut positions = Vec::new();
    let mut prompts = Vec::new();
    for line in &lines[1..] {
        let StoreLine::Record(record) = line else {
            panic!("record")
        };
        positions.push(record.seq.get());
        let event: ego_core::event::domain::DomainEvent =
            serde_json::from_str(record.payload.get()).unwrap();
        if let ego_core::event::domain::EventKind::UserPrompt { text, .. } = event.kind {
            prompts.push(text);
        }
    }
    assert_eq!(positions, [1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(prompts, ["list the files"]);
}

fn resume_session(name: &str, bytes: &[u8]) {
    let records = decode_log(bytes).unwrap_or_else(|error| panic!("{name}: {error}"));
    let Some(StoreLine::Header(header)) = records.first() else {
        panic!("{name}: expected a session header");
    };
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join(header.session.to_string());
    std::fs::create_dir(&session_dir).unwrap();
    std::fs::write(session_dir.join("events.jsonl"), bytes).unwrap();
    let store = JsonlStore::new(dir.path(), header.workspace_root.clone(), Box::new(OsIo));
    let (state, _) = store
        .resume(&header.session)
        .unwrap_or_else(|error| panic!("{name}: {error}"));
    assert!(!state.items.is_empty(), "{name}: no items recovered");
    if name == "0.5.2/compaction-seeded.jsonl" {
        assert_eq!(header.v, 13);
        assert_eq!(state.last_seq.get(), 1);
        assert_eq!(state.context_checkpoint_seq().map(|seq| seq.get()), Some(1));
        let lineage = state.lineage.map(|lineage| match lineage {
            ego_core::session::SessionLineage::Compaction {
                source,
                source_seq,
                prompt_revision,
            } => (source.to_string(), source_seq.get(), prompt_revision),
            other => panic!("expected compaction lineage, got {other:?}"),
        });
        assert_eq!(
            lineage,
            Some(("00000000-0000-7000-8000-000000000051".to_owned(), 12, 4))
        );
        assert_eq!(
            state
                .items
                .values()
                .filter(|item| item.kind == ego_core::state::ItemKind::ContextCheckpoint)
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>(),
            [
                "# Objective\nResume the released session.\n# Binding constraints and preferences\nPreserve the durable read contract.\n# Completed work and evidence\nRelease 0.5.2 writer capture.\n# Work in progress\nContinue after the checkpoint.\n# Decisions and rationale\nFreeze bytes instead of regenerating them.\n# Blockers and uncertainty\nNone.\n# Ordered next steps\nResume on the next release.\n# Critical references\nCodec version 13."
            ],
        );
    }
    if name.ends_with("/suspended-session.jsonl") {
        state
            .pending_question()
            .expect("recover the suspended MCP question");
    }
}

fn resume_continuation(name: &str, bytes: &[u8]) {
    let first = bytes.split(|&byte| byte == b'\n').next().unwrap();
    let wire: serde_json::Value = serde_json::from_slice(first).unwrap();
    let id = wire["record"]["id"].as_str().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("continuations.jsonl"), bytes).unwrap();
    let journal = JsonlContinuationJournal::open(dir.path()).unwrap();
    let record =
        ContinuationJournal::load(&journal, id).unwrap_or_else(|error| panic!("{name}: {error}"));
    assert_eq!(record.state(), ContinuationState::Pending, "{name}");
    let round = record.question_round().unwrap();
    round.validate().unwrap();
    assert!(round.requests.contains_key("answer"), "{name}");
    let before_expiry = Timestamp::from_millis(record.expires_at().as_millis() - 1);
    let answer = br#"{"answer":{"action":"accept","content":{"choice":"yes"}}}"#;
    journal.accept_answer(id, answer, before_expiry).unwrap();
    let claim = ContinuationJournal::claim(&journal, id, before_expiry).unwrap();
    assert_eq!(claim.record().accepted_answer(), Some(answer.as_slice()));
}
