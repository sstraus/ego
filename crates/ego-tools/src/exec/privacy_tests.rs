//! Opt-in native regression across the consumers of private filesystem validation.

use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::sync::Arc;

use ego_core::permit::{CanonPath, Confinement, ProcessError, RunConfinement};

use crate::config::OsUserConfigStore;
use crate::privacy::{PrivatePathKind, validate_private_handle, validate_private_path};
use crate::store::{OsIo, StoreIo as _};

const WRONG_OWNER: &str = "the private path is not owned by the current user";
const EXTRA_LINK: &str = "the private file has more than one hard link";

fn assert_denied<T>(result: io::Result<T>, reason: &str) {
    let error = result
        .err()
        .expect("private filesystem check accepted fixture");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(error.to_string(), reason);
}

fn foreign(metadata: &Metadata) {
    assert_ne!(metadata.uid(), nix::unistd::geteuid().as_raw());
}

// Catches: the path, log handle, config candidate, or sandbox scratch check
// accepting an inode owned by a different native UID or accepting an aliased file.
#[test]
#[ignore = "requires native foreign-owned inodes; see docs/guides/permissions.md"]
fn private_validators_reject_foreign_owner_and_file_aliases() {
    #[cfg(target_os = "linux")]
    let fixture = std::path::PathBuf::from(
        std::env::var_os("EGO_TEST_FOREIGN_PRIVATE_FIXTURES").expect("native fixture directory"),
    );
    #[cfg(target_os = "linux")]
    let (private_file, readable_file, readable_dir, scratch_dir) = (
        fixture.join("candidate"),
        fixture.join("readable"),
        fixture.join("log-dir"),
        fixture.join("scratch"),
    );
    #[cfg(target_os = "macos")]
    let (private_file, readable_file, readable_dir, scratch_dir) = (
        std::path::PathBuf::from("/private/etc/openldap/DB_CONFIG.example"),
        std::path::PathBuf::from("/private/etc/paths"),
        std::path::PathBuf::from("/private/etc"),
        std::path::PathBuf::from("/private/var/db/Sandbox"),
    );

    let file_metadata = fs::symlink_metadata(&private_file).unwrap();
    foreign(&file_metadata);
    assert_eq!(file_metadata.mode() & 0o777, 0o600);
    assert_eq!(file_metadata.nlink(), 1);
    assert_denied(
        validate_private_path(&private_file, PrivatePathKind::File),
        WRONG_OWNER,
    );

    let handle = File::open(&readable_file).unwrap();
    let metadata = handle.metadata().unwrap();
    foreign(&metadata);
    assert_eq!(metadata.nlink(), 1);
    assert_denied(
        validate_private_handle(&handle, PrivatePathKind::File),
        WRONG_OWNER,
    );
    foreign(&fs::symlink_metadata(&readable_dir).unwrap());
    assert_denied(OsIo.open_private_log(&readable_dir, 1024), WRONG_OWNER);

    #[cfg(target_os = "linux")]
    let temp = tempfile::tempdir_in(&fixture).unwrap();
    #[cfg(target_os = "macos")]
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let metadata = fs::symlink_metadata(&scratch_dir).unwrap();
    foreign(&metadata);
    assert_eq!(metadata.mode() & 0o777, 0o700);
    let policy = RunConfinement::new(Confinement::Ro, false, CanonPath::new(&root)).unwrap();
    let scratch = CanonPath::new(&scratch_dir);
    #[cfg(target_os = "macos")]
    let (backend, result) = (
        "Seatbelt",
        super::seatbelt::SeatbeltBackend::prepare(&policy, &scratch, &[]),
    );
    #[cfg(target_os = "linux")]
    let (backend, result) = (
        "Landlock",
        super::landlock::LandlockBackend::prepare(
            &policy,
            &scratch,
            &[],
            &super::dev_roots::DevRoots::default(),
        ),
    );
    assert!(matches!(result, Err(ProcessError::Backend(message))
        if message.starts_with(&format!("{backend} private scratch "))
            && message.ends_with(WRONG_OWNER)));

    let config = root.join("config.toml");
    let original = "model = \"ollama/qwen3\"\n";
    fs::write(&config, original).unwrap();
    let store = OsUserConfigStore::new(Arc::new(OsIo), &config);
    let edit = store.prepare_edit().unwrap();
    fs::remove_file(edit.candidate_path()).unwrap();
    #[cfg(target_os = "linux")]
    fs::rename(&private_file, edit.candidate_path()).unwrap();
    #[cfg(target_os = "macos")]
    fs::hard_link(&readable_file, edit.candidate_path()).unwrap();
    let metadata = fs::symlink_metadata(edit.candidate_path()).unwrap();
    foreign(&metadata);
    assert!(metadata.is_file());
    let candidate = edit.candidate_path().to_owned();
    let error = store
        .publish_edit(edit)
        .expect_err("foreign config published");
    assert!(error.to_string().contains(WRONG_OWNER), "{error}");
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
    fs::remove_file(candidate).unwrap();

    let edit = store.prepare_edit().unwrap();
    fs::write(edit.candidate_path(), "model = \"ollama/gemma3\"\n").unwrap();
    fs::hard_link(edit.candidate_path(), root.join("config-alias")).unwrap();
    let error = store
        .publish_edit(edit)
        .expect_err("aliased config published");
    assert!(error.to_string().contains(EXTRA_LINK), "{error}");
    assert_eq!(fs::read_to_string(config).unwrap(), original);

    let log_dir = root.join("logs");
    let mut log = OsIo.open_private_log(&log_dir, 1024).unwrap();
    log.append(b"first").unwrap();
    let entry = fs::read_dir(&log_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let alias = root.join("log-alias");
    fs::hard_link(&entry, &alias).unwrap();
    assert_denied(
        validate_private_path(&alias, PrivatePathKind::File),
        EXTRA_LINK,
    );
    assert_denied(log.append(b"second"), EXTRA_LINK);
    assert_eq!(fs::read(&entry).unwrap(), b"first\n");
}
