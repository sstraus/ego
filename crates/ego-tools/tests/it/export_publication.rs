//! contract for story 069 and story 070: sanitized artifact publication.

use crate::store_io::{Fault, FaultIo, Operation};

use ego_core::run::RunId;
use ego_core::store::run_artifact::{
    ArtifactPublication, PublishedRunArtifact, RunArtifactId, RunArtifactStore,
    RunArtifactStoreError,
};
use ego_tools::store::{JsonlStore, OsIo};

fn run() -> RunId {
    "00000000-0000-0000-0000-000000000069.00000000-0000-0000-0000-000000000001"
        .parse()
        .expect("valid run id")
}

fn artifact(bytes: &[u8]) -> PublishedRunArtifact {
    PublishedRunArtifact::sanitized_bundle(bytes.to_vec())
}

#[test]
fn sanitized_bundle_has_a_distinct_stable_identity_and_durable_result() {
    assert_eq!(
        RunArtifactId::sanitized_bundle().as_str(),
        "sanitized_bundle"
    );
    assert_ne!(RunArtifactId::sanitized_bundle(), RunArtifactId::output());

    let root = tempfile::tempdir().expect("artifact root");
    let store = JsonlStore::new(root.path(), "/workspace", Box::new(OsIo));
    let result = store
        .publish(run(), artifact(br#"{"v":1,"records":[],"redactions":[]}"#))
        .expect("sanitized bundle publication");
    assert_eq!(result, ArtifactPublication::PublishedDurably);
    assert_eq!(
        store
            .read(run(), RunArtifactId::sanitized_bundle())
            .expect("published bundle")
            .bytes(),
        br#"{"v":1,"records":[],"redactions":[]}"#
    );
}

#[test]
fn prepublication_failure_leaves_no_sanitized_bundle_and_is_retry_safe() {
    let root = tempfile::tempdir().expect("artifact root");
    let store = JsonlStore::new(
        root.path(),
        "/workspace",
        Box::new(FaultIo::new(|operation, _| match operation {
            Operation::Replace | Operation::Publish => {
                Fault::Fail("injected pre-publication failure")
            }
            _ => Fault::Pass,
        })),
    );
    assert!(matches!(
        store.publish(run(), artifact(b"bundle")),
        Err(RunArtifactStoreError::Io { message }) if message.contains("pre-publication")
    ));
    assert!(matches!(
        store.read(run(), RunArtifactId::sanitized_bundle()),
        Err(RunArtifactStoreError::Absent { .. })
    ));
}

#[test]
fn identical_sanitized_bytes_are_idempotent_and_different_bytes_conflict() {
    let root = tempfile::tempdir().expect("artifact root");
    let store = JsonlStore::new(root.path(), "/workspace", Box::new(OsIo));
    let bytes = br#"{"v":1,"records":[],"redactions":[]}"#;
    assert_eq!(
        store
            .publish(run(), artifact(bytes))
            .expect("first publication"),
        ArtifactPublication::PublishedDurably
    );
    assert_eq!(
        store
            .publish(run(), artifact(bytes))
            .expect("idempotent publication"),
        ArtifactPublication::PublishedDurably
    );
    assert!(matches!(
        store.publish(run(), artifact(b"different")),
        Err(RunArtifactStoreError::Conflict { .. })
    ));
    assert_eq!(
        store
            .read(run(), RunArtifactId::sanitized_bundle())
            .expect("original publication remains")
            .bytes(),
        bytes
    );
}

#[test]
fn postpublication_uncertainty_returns_typed_result_and_keeps_readable_bytes() {
    let root = tempfile::tempdir().expect("artifact root");
    let io = FaultIo::new(|operation, _| match operation {
        Operation::Publish => Fault::PublishUncertain("injected post-publication uncertainty"),
        _ => Fault::Pass,
    });
    let store = JsonlStore::new(root.path(), "/workspace", Box::new(io.clone()));
    let bytes = br#"{"v":1,"records":[],"redactions":[]}"#;
    assert!(matches!(
        store.publish(run(), artifact(bytes)),
        Ok(ArtifactPublication::PublishedDurabilityUncertain { diagnostic })
            if diagnostic.contains("post-publication uncertainty")
    ));
    assert_eq!(io.calls(Operation::Publish), 1);
    assert_eq!(io.calls(Operation::Remove), 0);
    assert_eq!(
        store
            .read(run(), RunArtifactId::sanitized_bundle())
            .expect("uncertain publication remains readable")
            .bytes(),
        bytes
    );
}
