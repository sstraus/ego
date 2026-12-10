use crate::store_io::{Fault, FaultIo, Operation};
use ego_core::run::RunId;
use ego_core::store::run_artifact::{
    ArtifactPublication, PublishedRunArtifact, RunArtifactId, RunArtifactStore,
    RunArtifactStoreError,
};
use ego_tools::store::{JsonlStore, OsIo};

fn run(s: &str) -> RunId {
    s.parse().expect("valid run id")
}
fn artifact(bytes: &[u8]) -> PublishedRunArtifact {
    PublishedRunArtifact::output("text/plain", bytes.to_vec())
}

#[test]
fn publication_is_idempotent_replaces_changed_bytes_and_isolated_by_nonce() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(dir.path(), "/workspace", Box::new(OsIo));
    let a = run("00000000-0000-0000-0000-000000000058.00000000-0000-0000-0000-000000000001");
    let b = run("00000000-0000-0000-0000-000000000058.00000000-0000-0000-0000-000000000002");
    store.publish(a, artifact(b"one")).unwrap();
    store.publish(a, artifact(b"one")).unwrap();
    store.publish(a, artifact(b"two")).unwrap();
    assert_eq!(
        store.read(a, RunArtifactId::output()).unwrap().bytes(),
        b"two"
    );
    assert!(matches!(
        store.read(b, RunArtifactId::output()),
        Err(RunArtifactStoreError::Absent { .. })
    ));
    assert!(
        dir.path()
            .join(a.session_id().to_string())
            .join("artifacts")
            .join(a.nonce().to_string())
            .join("output.json")
            .exists()
    );
}

#[test]
fn malformed_and_wrong_artifact_records_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(dir.path(), "/workspace", Box::new(OsIo));
    let id = run("00000000-0000-0000-0000-000000000058.00000000-0000-0000-0000-000000000003");
    let path = dir
        .path()
        .join(id.session_id().to_string())
        .join("artifacts")
        .join(id.nonce().to_string())
        .join("output.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"not json").unwrap();
    assert!(matches!(
        store.read(id, RunArtifactId::output()),
        Err(RunArtifactStoreError::Io { .. })
    ));
    std::fs::write(
        &path,
        br#"{"artifact_id":"other","mime_type":"text/plain","bytes":[]}"#,
    )
    .unwrap();
    assert!(matches!(
        store.read(id, RunArtifactId::output()),
        Err(RunArtifactStoreError::Conflict { .. })
    ));
}

#[test]
fn uncertain_atomic_publication_is_reported_as_typed_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(
        dir.path(),
        "/workspace",
        Box::new(FaultIo::new(|operation, _| match operation {
            Operation::Publish => Fault::PublishUncertain("injected uncertainty"),
            _ => Fault::Pass,
        })),
    );
    let id = run("00000000-0000-0000-0000-000000000058.00000000-0000-0000-0000-000000000004");
    assert!(matches!(
        store.publish(id, artifact(b"bytes")),
        Ok(ArtifactPublication::PublishedDurabilityUncertain { diagnostic })
            if diagnostic.contains("uncertainty")
    ));
}
