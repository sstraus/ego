use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use ego_core::permit::{CanonPath, Confinement, ProfileRoot, RootAccess, RunConfinement};

use super::super::dev_roots::DevRoots;
use super::super::landlock::LandlockBackend;
use super::bind_perimeter;

fn scratch() -> tempfile::TempDir {
    let scratch = tempfile::tempdir().unwrap();
    std::fs::set_permissions(scratch.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    scratch
}

/// Index of the `[mode, path, path]` triple in a bwrap argument list.
fn bind_at(arguments: &[OsString], mode: &str, path: &Path) -> Option<usize> {
    arguments.windows(3).position(|window| {
        window[0] == mode && window[1] == path.as_os_str() && window[2] == path.as_os_str()
    })
}

/// Index of the `[marker, path]` pair in a Landlock launch prefix.
fn rule_at(arguments: &[OsString], marker: &str, path: &Path) -> Option<usize> {
    arguments
        .windows(2)
        .position(|window| window[0] == marker && window[1] == path.as_os_str())
}

// Catches: bwrap mounting the writable Cargo registry before a read-only policy
// root that contains it, so the later read-only mount hides it, while Landlock
// adds the registry write rule on top of the read rule.
#[test]
fn bwrap_and_landlock_both_write_the_registry_inside_a_read_only_root() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let home = base.join("home");
    let registry = home.join(".cargo/registry");
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&registry).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    let policy = RunConfinement::new(Confinement::Workspace, false, CanonPath::new(&workspace))
        .unwrap()
        .with_roots(vec![ProfileRoot::new(
            CanonPath::new(&home),
            RootAccess::Read,
        )]);
    let dev = DevRoots {
        write: vec![registry.clone()],
        ..DevRoots::default()
    };
    let scratch = scratch();
    let scratch_path = CanonPath::new(scratch.path().canonicalize().unwrap());

    let mut arguments = Vec::new();
    bind_perimeter(&mut arguments, &policy, &scratch_path, &dev);
    let root = bind_at(&arguments, "--ro-bind", &home).expect("read-only home bind");
    let write = bind_at(&arguments, "--bind", &registry).expect("writable registry bind");
    assert!(root < write, "{arguments:?}");

    let landlock = LandlockBackend::prepare(&policy, &scratch_path, &[], &dev).unwrap();
    let prefix = landlock.launch_prefix().args_before_target;
    assert!(rule_at(&prefix, "r", &home).is_some(), "{prefix:?}");
    assert!(
        rule_at(&prefix, "rw-data", &registry).is_some(),
        "{prefix:?}"
    );

    // Catches: a backend identity that ignores the dev roots.
    let plain =
        LandlockBackend::prepare(&policy, &scratch_path, &[], &DevRoots::default()).unwrap();
    assert_ne!(landlock.revision(), plain.revision());
}

// Catches: a Cargo lock file that is a hardlink of the ego config being granted
// writable. Landlock protects it, so its write rule is skipped; bwrap cannot
// subtract it and refuses.
#[test]
fn a_lock_alias_of_the_config_is_protected_by_landlock_and_refused_by_bwrap() {
    let name = "exec::bwrap::tests::a_lock_alias_of_the_config_is_protected_by_landlock_and_refused_by_bwrap";
    if std::env::var_os("EGO_LOCK_ALIAS_CHILD").is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("EGO_LOCK_ALIAS_CHILD", "1")
            .env("EGO_HOME", root.path().canonicalize().unwrap().join("ego"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    let config_dir = PathBuf::from(std::env::var_os("EGO_HOME").unwrap());
    std::fs::create_dir(&config_dir).unwrap();
    let config = config_dir.join("config.toml");
    std::fs::write(&config, "mode = 'default'\n").unwrap();
    let base = config_dir.parent().unwrap();
    let cargo = base.join("cargo");
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&cargo).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    let lock = cargo.join(".package-cache");
    std::fs::hard_link(&config, &lock).unwrap();
    let dev = DevRoots {
        write: vec![lock.clone()],
        ..DevRoots::default()
    };
    let policy =
        RunConfinement::new(Confinement::Workspace, false, CanonPath::new(&workspace)).unwrap();
    let scratch = scratch();
    let scratch_path = CanonPath::new(scratch.path().canonicalize().unwrap());

    let landlock = LandlockBackend::prepare(&policy, &scratch_path, &[], &dev).unwrap();
    let prefix = landlock.launch_prefix().args_before_target;
    let protected = prefix
        .iter()
        .rposition(|argument| argument == lock.as_os_str());
    let granted = rule_at(&prefix, "rw-data", &lock);
    assert!(
        protected.is_some_and(|protected| granted.is_some_and(|granted| protected > granted + 1)),
        "the lock must also be listed as protected: {prefix:?}"
    );

    let error = super::super::user_config::reject_overlap(&[lock.as_path()]).unwrap_err();
    assert!(
        error.to_string().contains("bwrap cannot subtract"),
        "{error}"
    );
}
