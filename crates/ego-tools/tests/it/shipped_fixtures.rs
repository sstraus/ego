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
        if name.ends_with("/continuations.jsonl") {
            resume_continuation(name, &bytes);
        } else {
            resume_session(name, &bytes);
        }
    }
    assert!(files.is_empty(), "unregistered fixtures: {files:?}");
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
