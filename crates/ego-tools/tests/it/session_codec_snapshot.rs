//! contract for M4 S1's one-way codec and snapshot migration.

use ego_core::event::id::{Seq, SessionId};
use ego_core::event::time::Timestamp;
use ego_core::state::SessionState;
use ego_core::store::codec::{Header, StoreLine, decode_line, encode_header};
use ego_core::store::session_store::StoreError;
use ego_tools::store::{JsonlStore, LeaseInputs, OpenError, OsIo, SnapshotRejection, StoreIo};
use std::path::Path;
use std::time::Duration;
use tempfile::tempdir;

const ALWAYS_ALIVE: &dyn Fn(u32) -> bool = &|_| true;
const FIXTURE_SESSION: &str = "00000000-0000-0000-0000-000000000001";

fn lease_inputs() -> LeaseInputs<'static> {
    LeaseInputs {
        pid: 73073,
        now: ego_core::event::time::Timestamp::from_millis(9_000),
        stale_after: Duration::from_secs(30),
        is_alive: ALWAYS_ALIVE,
    }
}

fn session_dir(root: &Path, id: &SessionId) -> std::path::PathBuf {
    root.join(id.to_string())
}

fn write_fixture(root: &Path, id: &SessionId, bytes: &[u8]) -> std::path::PathBuf {
    let directory = session_dir(root, id);
    std::fs::create_dir_all(&directory).expect("fixture session directory");
    let path = directory.join("events.jsonl");
    std::fs::write(&path, bytes).expect("codec-10 fixture");
    path
}

mod codec_snapshot_073 {
    use super::*;

    #[test]
    fn older_codec_is_rejected_without_a_compatibility_reader_or_byte_mutation() {
        let dir = tempdir().unwrap();
        let id: SessionId = FIXTURE_SESSION.parse().unwrap();
        let path = write_fixture(
            dir.path(),
            &id,
            include_bytes!("../fixtures/store_log_codec10.jsonl"),
        );
        let before = std::fs::read(&path).unwrap();
        let store = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
        assert!(matches!(
            store.open_writer(&id, lease_inputs()),
            Err(OpenError::Recover(StoreError::UnsupportedLog { found: 10 }))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn versions_eight_and_fifteen_are_snapshot_cache_misses() {
        let dir = tempdir().unwrap();
        let session = SessionId::new();
        let mut log = encode_header(&Header::new(session, Timestamp::EPOCH, "/ws".into()));
        log.push(b'\n');
        let path = write_fixture(dir.path(), &session, &log).with_file_name("snapshot.json");
        let store = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));

        for found in [8, 15] {
            let old = serde_json::json!({
                "v": found, "session": session, "source_seq": Seq::ZERO,
                "state": SessionState::default(),
            });
            OsIo.replace_atomic_private(&path, &serde_json::to_vec(&old).unwrap())
                .unwrap();
            let (state, rejection) = store.resume(&session).unwrap();
            assert_eq!(state, SessionState::default());
            assert_eq!(rejection, Some(SnapshotRejection::Version { found }));
        }
    }

    #[test]
    fn unknown_records_fail_closed_without_compatibility_migration_or_byte_mutation() {
        let dir = tempdir().unwrap();
        let id: SessionId = FIXTURE_SESSION.parse().unwrap();
        let unknown_line = br#"{"future_m4_record":true}"#;
        let StoreLine::Unknown(raw) = decode_line(unknown_line).unwrap() else {
            panic!("future JSON record must remain opaque to this codec")
        };
        assert_eq!(raw.as_bytes(), unknown_line);
        let header = ego_core::store::codec::Header::new(
            id,
            ego_core::event::time::Timestamp::from_millis(0),
            "/ws".into(),
        );
        let mut image = ego_core::store::codec::encode_header(&header);
        image.push(b'\n');
        image.extend_from_slice(unknown_line);
        image.extend_from_slice(b"\n{torn");
        let path = write_fixture(dir.path(), &id, &image);
        let store = JsonlStore::new(dir.path(), "/ws", Box::new(OsIo));
        let error = store.resume(&id).unwrap_err();
        assert!(
            error.to_string().contains("unknown session record"),
            "{error}"
        );
        assert!(store.open_writer(&id, lease_inputs()).is_err());
        assert_eq!(std::fs::read(path).unwrap(), image);
    }
}
