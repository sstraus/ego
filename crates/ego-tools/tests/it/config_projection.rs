//! Story 084 contract for reading stored user authority through the OS adapter.

use crate::store_io::{Fault, FaultIo, Operation};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ego_core::config::{
    ConfigLayer, ManagedConfigKey, ManagedConfigValue, Mode, ModelRef, ProfileName, Source,
    UserConfigSnapshot, UserConfigStore, UserConfigTarget,
};
use ego_core::generator::types::ThinkingLevel;
use ego_core::permit::Confinement;
use ego_tools::config::OsUserConfigStore;

fn read_io(fail_read: Arc<AtomicBool>) -> Arc<FaultIo> {
    Arc::new(FaultIo::new(move |operation, _| {
        if operation == Operation::Read && fail_read.load(Ordering::SeqCst) {
            Fault::Fail("injected read failure")
        } else {
            Fault::Pass
        }
    }))
}

fn adapter(path: &Path, io: &Arc<FaultIo>) -> OsUserConfigStore<Arc<FaultIo>> {
    OsUserConfigStore::new(Arc::clone(io), path)
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let text = "model = 'provider/raw'\nthinking = 'low'\nmode = 'edits'\nsandbox = 'workspace'\nbudget = '5$'\nbare = false\n[permissions]\njudge = 'judge/raw'\n[ui.statusline]\ntemplate = '{{ prompt }}'\n[profile.dev]\nmodel = 'dev/raw'\n[profile.ci]\nsession_dir = '/sessions'\nartifact_dir = '/artifacts'\n";
    std::fs::write(&path, text).unwrap();
    ConfigLayer::parse(Source::User, text).expect("fixture is strict");
    dir
}

fn stored_values(
    snapshot: UserConfigSnapshot,
) -> std::collections::BTreeMap<ManagedConfigKey, ManagedConfigValue> {
    snapshot
        .values
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key, value)))
        .collect()
}

#[test]
fn real_adapter_reads_only_stored_authority_without_writes() {
    let dir = fixture();
    let path = dir.path().join("config.toml");
    let io = read_io(Arc::default());
    let store = adapter(&path, &io);
    let snapshot: UserConfigSnapshot = store.snapshot(UserConfigTarget::Base).unwrap();
    assert_eq!(snapshot.target, UserConfigTarget::Base);
    let expected = vec![
        (
            ManagedConfigKey::Model,
            ManagedConfigValue::Model(ModelRef("provider/raw".into())),
        ),
        (
            ManagedConfigKey::Thinking,
            ManagedConfigValue::Thinking(ThinkingLevel::Low),
        ),
        (
            ManagedConfigKey::Mode,
            ManagedConfigValue::Mode(Mode::Edits),
        ),
        (
            ManagedConfigKey::Sandbox,
            ManagedConfigValue::Sandbox(Confinement::Workspace),
        ),
        (
            ManagedConfigKey::Budget,
            ManagedConfigValue::Budget("5$".parse().unwrap()),
        ),
        (ManagedConfigKey::Bare, ManagedConfigValue::Bare(false)),
        (
            ManagedConfigKey::PermissionsJudge,
            ManagedConfigValue::PermissionsJudge(ModelRef("judge/raw".into())),
        ),
        (
            ManagedConfigKey::StatuslineTemplate,
            ManagedConfigValue::StatuslineTemplate("{{ prompt }}".into()),
        ),
    ];
    assert_eq!(stored_values(snapshot), expected.into_iter().collect());
    assert_eq!(io.calls(Operation::Publish), 0);
}

#[test]
fn profile_and_ci_are_exact_authorities_and_missing_profile_is_empty() {
    let dir = fixture();
    let path = dir.path().join("config.toml");
    let io = read_io(Arc::default());
    let store = adapter(&path, &io);
    let dev = store
        .snapshot(UserConfigTarget::Profile(
            ProfileName::parse("dev").unwrap(),
        ))
        .unwrap();
    assert_eq!(
        stored_values(dev),
        [(
            ManagedConfigKey::Model,
            ManagedConfigValue::Model(ModelRef("dev/raw".into()))
        ),]
        .into_iter()
        .collect()
    );
    let ci = store
        .snapshot(UserConfigTarget::Profile(ProfileName::parse("ci").unwrap()))
        .unwrap();
    assert_eq!(
        stored_values(ci),
        [
            (
                ManagedConfigKey::SessionDir,
                ManagedConfigValue::Path(PathBuf::from("/sessions"))
            ),
            (
                ManagedConfigKey::ArtifactDir,
                ManagedConfigValue::Path(PathBuf::from("/artifacts"))
            ),
        ]
        .into_iter()
        .collect()
    );
    let missing = store
        .snapshot(UserConfigTarget::Profile(
            ProfileName::parse("missing").unwrap(),
        ))
        .unwrap();
    assert_eq!(
        missing.target,
        UserConfigTarget::Profile(ProfileName::parse("missing").unwrap())
    );
    assert!(missing.values.iter().all(|(_, value)| value.is_none()));
}

#[test]
fn malformed_or_unreadable_authority_fails_closed_and_never_publishes() {
    let dir = fixture();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "model = [not valid toml").unwrap();
    let fail_read = Arc::<AtomicBool>::default();
    let io = read_io(fail_read.clone());
    let store = adapter(&path, &io);
    assert!(store.snapshot(UserConfigTarget::Base).is_err());
    assert_eq!(io.calls(Operation::Publish), 0);
    fail_read.store(true, Ordering::SeqCst);
    assert!(store.snapshot(UserConfigTarget::Base).is_err());
    assert_eq!(io.calls(Operation::Publish), 0);
}
