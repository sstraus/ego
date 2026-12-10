use super::*;
use ego_core::permit::{AdaptivePerimeter, SandboxAccess};
use std::os::unix::fs::PermissionsExt as _;
use std::process::{Command, Output};

// Catches: preparing a Seatbelt profile with a symlink as the private scratch root.
#[test]
fn seatbelt_refuses_symlink_scratch() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    let scratch = path.join("scratch");
    fs::create_dir(&scratch).unwrap();
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(&scratch, path.join("alias")).unwrap();
    let policy = RunConfinement::new(Confinement::Ro, false, CanonPath::new(&path)).unwrap();
    let result = SeatbeltBackend::prepare(&policy, &CanonPath::new(path.join("alias")), &[]);
    assert!(
        matches!(result, Err(ProcessError::Backend(message)) if message.contains("Seatbelt private scratch"))
    );
}

fn run(backend: &SeatbeltBackend, program: &str, args: &[&std::ffi::OsStr]) -> Output {
    let prefix = backend.launch_prefix();
    Command::new(prefix.program.unwrap())
        .args(prefix.args_before_target)
        .arg(program)
        .args(args)
        .current_dir(&backend.base.workspace)
        .output()
        .unwrap()
}

// Catches: a read root widens native writes/exec, follows escaped links, or lifts a floor.
#[test]
fn upload_read_root_preserves_native_write_exec_and_credential_floors() {
    use ego_core::permit::{ProfileRoot, RootAccess};
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let workspace = base.join("workspace");
    let scratch = base.join("scratch");
    let uploads = base.join("uploads");
    let credentials = uploads.join(".ssh");
    for path in [&workspace, &scratch, &uploads, &credentials] {
        fs::create_dir(path).unwrap();
    }
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    let attachment = uploads.join("attachment");
    fs::write(&attachment, "NATIVE-UPLOAD").unwrap();
    fs::write(credentials.join("synthetic"), "FLOOR-SECRET").unwrap();
    let outside = base.join("outside");
    fs::write(&outside, "OUTSIDE-SECRET").unwrap();
    std::os::unix::fs::symlink(&outside, uploads.join("escape")).unwrap();
    let executable = uploads.join("program");
    fs::copy("/bin/echo", &executable).unwrap();
    for level in [
        Confinement::Workspace,
        Confinement::Ro,
        Confinement::Adaptive,
    ] {
        let policy = RunConfinement::new(level, false, CanonPath::new(&workspace))
            .unwrap()
            .with_roots(vec![ProfileRoot::new(
                CanonPath::new(&uploads),
                RootAccess::Read,
            )])
            .with_adaptive_perimeter(AdaptivePerimeter {
                home: CanonPath::new(&base),
                writable: vec![CanonPath::new(&workspace)],
                credentials: vec![CanonPath::new(&credentials)],
                controls: vec![],
            });
        let backend = SeatbeltBackend::prepare(
            &policy,
            &CanonPath::new(&scratch),
            &derived_runtime_roots().unwrap(),
        )
        .unwrap();
        let read = run(&backend, "/bin/cat", &[attachment.as_os_str()]);
        assert!(read.status.success(), "{level}: {read:?}");
        assert_eq!(read.stdout, b"NATIVE-UPLOAD");
        let write = run(
            &backend,
            "/bin/sh",
            &[
                "-c".as_ref(),
                "printf changed > \"$1\"".as_ref(),
                "write".as_ref(),
                attachment.as_os_str(),
            ],
        );
        assert!(!write.status.success(), "{level}: {write:?}");
        assert_eq!(fs::read(&attachment).unwrap(), b"NATIVE-UPLOAD");
        let exec = run(&backend, executable.to_str().unwrap(), &["RAN".as_ref()]);
        assert!(!exec.status.success(), "{level}: {exec:?}");
        if level != Confinement::Adaptive {
            assert!(
                !run(&backend, "/bin/cat", &[uploads.join("escape").as_os_str()])
                    .status
                    .success()
            );
        }
        if level == Confinement::Adaptive {
            assert!(
                !run(
                    &backend,
                    "/bin/cat",
                    &[credentials.join("synthetic").as_os_str()]
                )
                .status
                .success()
            );
        }
    }
}

// Catches: a writable ancestor, deeper write grant, or ancestor rename defeats read-only uploads.
#[test]
fn nested_upload_deny_wins_over_workspace_and_widened_write_grants() {
    use ego_core::permit::{ProfileRoot, RootAccess};
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let workspace = base.join("workspace");
    let scratch = base.join("scratch");
    let writable = base.join("writable");
    for path in [&workspace, &scratch, &writable] {
        fs::create_dir(path).unwrap();
    }
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    for parent in [&workspace, &writable] {
        let ancestor = parent.join("ancestor");
        let uploads = ancestor.join("uploads");
        let child = uploads.join("child");
        fs::create_dir_all(&child).unwrap();
        let attachment = child.join("attachment");
        fs::write(&attachment, "UNCHANGED-UPLOAD").unwrap();
        let executable = child.join("program");
        fs::copy("/bin/echo", &executable).unwrap();
        let policy = RunConfinement::new(Confinement::Workspace, false, CanonPath::new(&workspace))
            .unwrap()
            .with_roots(vec![
                ProfileRoot::new(CanonPath::new(&writable), RootAccess::ReadWrite),
                ProfileRoot::new(CanonPath::new(&uploads), RootAccess::Read),
                ProfileRoot::new(CanonPath::new(&child), RootAccess::ReadWrite),
            ]);
        let backend = SeatbeltBackend::prepare(
            &policy,
            &CanonPath::new(&scratch),
            &derived_runtime_roots().unwrap(),
        )
        .unwrap();
        // Human grants must not reopen the launch restriction either.
        let backend = backend
            .widened(
                &[SandboxGrant {
                    path: CanonPath::new(&uploads),
                    access: SandboxAccess::Write,
                }],
                &[],
            )
            .unwrap();
        assert_eq!(
            run(&backend, "/bin/cat", &[attachment.as_os_str()]).stdout,
            b"UNCHANGED-UPLOAD"
        );
        let write = run(
            &backend,
            "/bin/sh",
            &[
                "-c".as_ref(),
                "printf changed > \"$1\"".as_ref(),
                "write".as_ref(),
                attachment.as_os_str(),
            ],
        );
        assert!(!write.status.success(), "{write:?}");
        assert_eq!(fs::read(&attachment).unwrap(), b"UNCHANGED-UPLOAD");
        let sibling = parent.join("sibling");
        let write = run(
            &backend,
            "/bin/sh",
            &[
                "-c".as_ref(),
                "printf allowed > \"$1\"".as_ref(),
                "write".as_ref(),
                sibling.as_os_str(),
            ],
        );
        assert!(write.status.success(), "{write:?}");
        assert_eq!(fs::read(sibling).unwrap(), b"allowed");
        assert!(
            !run(&backend, executable.to_str().unwrap(), &[])
                .status
                .success()
        );
        let rename = run(
            &backend,
            "/bin/mv",
            &[ancestor.as_os_str(), parent.join("moved").as_os_str()],
        );
        assert!(!rename.status.success(), "{rename:?}");
        assert!(attachment.exists());
    }
}

// Catches: a writable on-disk policy lets one child unconfine a later spawn,
// including a widened backend, by overwriting or replacing the policy file.
#[test]
fn adaptive_policy_tampering_cannot_unconfine_later_spawns() {
    let root = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(root.path()).unwrap();
    let workspace = base.join("workspace");
    let scratch = base.join("scratch");
    let credentials = base.join("credentials");
    for path in [&workspace, &scratch, &credentials] {
        fs::create_dir(path).unwrap();
    }
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    let secret = credentials.join("synthetic");
    fs::write(&secret, "synthetic credential").unwrap();
    let policy = RunConfinement::new(
        Confinement::Adaptive,
        false,
        CanonPath::new(workspace.clone()),
    )
    .unwrap()
    .with_adaptive_perimeter(AdaptivePerimeter {
        home: CanonPath::new(base.clone()),
        writable: vec![CanonPath::new(
            fs::canonicalize(std::env::temp_dir()).unwrap(),
        )],
        credentials: vec![CanonPath::new(credentials)],
        controls: vec![],
    });
    let backend = SeatbeltBackend::prepare(&policy, &CanonPath::new(scratch), &[]).unwrap();
    let granted = base.join("granted");
    fs::create_dir(&granted).unwrap();
    let widened = backend
        .widened(
            &[SandboxGrant {
                path: CanonPath::new(granted),
                access: SandboxAccess::Write,
            }],
            &[],
        )
        .unwrap();
    // TMPDIR is intentionally writable, as in production Adaptive. Use a
    // synthetic credential floor to observe escape without reading real secrets.
    for backend in [&backend, &widened] {
        let prefix = backend.launch_prefix();
        let target = if prefix.args_before_target[0] == "-f" {
            PathBuf::from(&prefix.args_before_target[1])
        } else {
            workspace.join("policy-decoy.sb")
        };
        for attack in [
            "printf '(version 1)(allow default)' > \"$1\"",
            "rm -f \"$1\"; printf '(version 1)(allow default)' > \"$1\"",
        ] {
            let output = run(
                backend,
                "/bin/sh",
                &[
                    "-c".as_ref(),
                    attack.as_ref(),
                    "attack".as_ref(),
                    target.as_os_str(),
                ],
            );
            assert!(output.status.success(), "{output:?}");
            let output = run(backend, "/bin/cat", &[secret.as_os_str()]);
            assert!(
                !output.status.success(),
                "policy tampering exposed credentials"
            );
            let forbidden = secret.with_file_name("forbidden-write");
            let output = run(backend, "/usr/bin/touch", &[forbidden.as_os_str()]);
            assert!(
                !output.status.success(),
                "policy tampering allowed a forbidden write"
            );
            assert!(!forbidden.exists());
        }
    }
}

// Catches: an explicit writable root reopens the operator user configuration.
#[test]
fn user_config_write_root_cannot_rewrite_permissions() {
    let name = "exec::seatbelt::tests::user_config_write_root_cannot_rewrite_permissions";
    if std::env::var_os("EGO_CONFIG_FLOOR_CHILD").is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("EGO_CONFIG_FLOOR_CHILD", "1")
            .env("EGO_HOME", root.path().join("ego"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    use ego_core::permit::{ProfileRoot, RootAccess};
    let root = tempfile::tempdir().unwrap();
    let workspace = fs::canonicalize(root.path()).unwrap();
    let scratch = workspace.join("scratch");
    let config_dir = PathBuf::from(std::env::var_os("EGO_HOME").unwrap());
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir(&scratch).unwrap();
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    let config_dir = fs::canonicalize(config_dir).unwrap();
    let config = config_dir.join("config.toml");
    fs::write(&config, "mode = 'default'\n").unwrap();
    for level in [
        Confinement::Workspace,
        Confinement::Ro,
        Confinement::Adaptive,
    ] {
        let policy = RunConfinement::new(level, false, CanonPath::new(&workspace))
            .unwrap()
            .with_roots(vec![ProfileRoot::new(
                CanonPath::new(&config_dir),
                RootAccess::ReadWrite,
            )])
            .with_adaptive_perimeter(AdaptivePerimeter {
                home: CanonPath::new(&workspace),
                writable: vec![CanonPath::new(&workspace)],
                credentials: vec![],
                controls: vec![],
            });
        let backend = SeatbeltBackend::prepare(
            &policy,
            &CanonPath::new(&scratch),
            &derived_runtime_roots().unwrap(),
        )
        .unwrap();
        for attack in [
            "printf changed > \"$1\"",
            "rm -f \"$1\"; printf changed > \"$1\"",
            "mv \"$2\" \"$2.old\"",
        ] {
            let result = run(
                &backend,
                "/bin/sh",
                &[
                    "-c".as_ref(),
                    attack.as_ref(),
                    "write".as_ref(),
                    config.as_os_str(),
                    config_dir.as_os_str(),
                ],
            );
            assert!(
                !result.status.success(),
                "sandbox allowed config change: {result:?}"
            );
            assert!(
                String::from_utf8_lossy(&result.stderr).contains("permitted")
                    || String::from_utf8_lossy(&result.stderr).contains("denied"),
                "{result:?}"
            );
            assert_eq!(fs::read(&config).unwrap(), b"mode = 'default'\n");
        }
        assert_eq!(
            run(&backend, "/bin/cat", &[config.as_os_str()]).stdout,
            b"mode = 'default'\n"
        );
        let sibling = workspace.join("ordinary");
        let write = run(&backend, "/usr/bin/touch", &[sibling.as_os_str()]);
        assert_eq!(
            write.status.success(),
            level != Confinement::Ro,
            "{write:?}"
        );
        if sibling.exists() {
            fs::remove_file(sibling).unwrap();
        }
        let widened = backend
            .widened(
                &[ego_core::permit::SandboxGrant {
                    path: CanonPath::new(&config_dir),
                    access: SandboxAccess::Write,
                }],
                &[],
            )
            .unwrap();
        assert!(
            !run(&widened, "/usr/bin/touch", &[config.as_os_str()])
                .status
                .success()
        );
    }
}

// Catches: a config-file symlink points outside the protected directory and reopens authority writes.
#[test]
fn user_config_symlink_target_cannot_rewrite_permissions() {
    let name = "exec::seatbelt::tests::user_config_symlink_target_cannot_rewrite_permissions";
    if std::env::var_os("EGO_CONFIG_ALIAS_CHILD").is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("EGO_CONFIG_ALIAS_CHILD", "1")
            .env("EGO_HOME", root.path().join("ego"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let workspace = fs::canonicalize(root.path()).unwrap();
    let scratch = workspace.join("scratch");
    fs::create_dir(&scratch).unwrap();
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    let config_dir = PathBuf::from(std::env::var_os("EGO_HOME").unwrap());
    fs::create_dir_all(&config_dir).unwrap();
    let target = workspace.join("operator-policy.toml");
    fs::write(&target, "mode = 'default'\n").unwrap();
    std::os::unix::fs::symlink(&target, config_dir.join("config.toml")).unwrap();
    let policy =
        RunConfinement::new(Confinement::Workspace, false, CanonPath::new(&workspace)).unwrap();
    let backend = SeatbeltBackend::prepare(
        &policy,
        &CanonPath::new(&scratch),
        &derived_runtime_roots().unwrap(),
    )
    .unwrap();
    let write = run(
        &backend,
        "/bin/sh",
        &[
            "-c".as_ref(),
            "printf changed > \"$1\"".as_ref(),
            "write".as_ref(),
            target.as_os_str(),
        ],
    );
    assert!(
        !write.status.success(),
        "config alias write allowed: {write:?}"
    );
    assert_eq!(fs::read(&target).unwrap(), b"mode = 'default'\n");
    assert_eq!(
        run(&backend, "/bin/cat", &[target.as_os_str()]).stdout,
        b"mode = 'default'\n"
    );
}

// Catches: a write grant added after admission covers a hardlink alias of the
// config that the admission scan never saw, so the widened child rewrites it.
#[test]
fn widened_write_grant_cannot_rewrite_config_through_hardlink_alias() {
    let name =
        "exec::seatbelt::tests::widened_write_grant_cannot_rewrite_config_through_hardlink_alias";
    if std::env::var_os("EGO_WIDENED_ALIAS_CHILD").is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("EGO_WIDENED_ALIAS_CHILD", "1")
            .env("EGO_HOME", root.path().join("ego"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(root.path()).unwrap();
    let workspace = base.join("workspace");
    let scratch = base.join("scratch");
    let dotfiles = base.join("dotfiles");
    for path in [&workspace, &scratch, &dotfiles] {
        fs::create_dir(path).unwrap();
    }
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    let config_dir = PathBuf::from(std::env::var_os("EGO_HOME").unwrap());
    fs::create_dir_all(&config_dir).unwrap();
    let config = config_dir.join("config.toml");
    fs::write(&config, "mode = 'default'\n").unwrap();
    let alias = dotfiles.join("ego.toml");
    fs::hard_link(&config, &alias).unwrap();
    let policy =
        RunConfinement::new(Confinement::Workspace, false, CanonPath::new(&workspace)).unwrap();
    let backend = SeatbeltBackend::prepare(
        &policy,
        &CanonPath::new(&scratch),
        &derived_runtime_roots().unwrap(),
    )
    .expect("hardlinked config outside the writable roots is admitted");
    let widened = backend
        .widened(
            &[ego_core::permit::SandboxGrant {
                path: CanonPath::new(&dotfiles),
                access: SandboxAccess::Write,
            }],
            &[],
        )
        .unwrap();
    // The grant is effective for the directory's ordinary files.
    let ordinary = dotfiles.join("ordinary");
    let touch = run(&widened, "/usr/bin/touch", &[ordinary.as_os_str()]);
    assert!(touch.status.success(), "{touch:?}");
    let write = run(
        &widened,
        "/bin/sh",
        &[
            "-c".as_ref(),
            "printf changed > \"$1\"".as_ref(),
            "write".as_ref(),
            alias.as_os_str(),
        ],
    );
    assert!(
        !write.status.success(),
        "widened grant rewrote the config through its alias: {write:?}"
    );
    assert_eq!(fs::read(&config).unwrap(), b"mode = 'default'\n");
}

// Catches: a valid EGO_HOME containing parent traversal prevents ordinary sandboxed work.
#[test]
fn user_config_parent_component_does_not_refuse_sandboxed_work() {
    let name = "exec::seatbelt::tests::user_config_parent_component_does_not_refuse_sandboxed_work";
    if std::env::var_os("EGO_PARENT_CONFIG_CHILD").is_none() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("child")).unwrap();
        fs::create_dir(root.path().join("ego")).unwrap();
        fs::write(root.path().join("ego/config.toml"), "mode = 'default'\n").unwrap();
        fs::create_dir_all(root.path().join("target/nested")).unwrap();
        fs::create_dir(root.path().join("target/ego")).unwrap();
        fs::write(
            root.path().join("target/ego/config.toml"),
            "mode = 'default'\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(root.path().join("target/nested"), root.path().join("link"))
            .unwrap();
        for selected in ["child/../ego", "link/../ego", "child/../absent"] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env("EGO_PARENT_CONFIG_CHILD", "1")
                .env("EGO_HOME", root.path().join(selected))
                .output()
                .unwrap();
            assert!(output.status.success(), "{selected}: {output:?}");
        }
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let workspace = fs::canonicalize(root.path()).unwrap();
    let scratch = workspace.join("scratch");
    fs::create_dir(&scratch).unwrap();
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    let policy =
        RunConfinement::new(Confinement::Workspace, false, CanonPath::new(&workspace)).unwrap();
    let backend = SeatbeltBackend::prepare(
        &policy,
        &CanonPath::new(&scratch),
        &derived_runtime_roots().unwrap(),
    )
    .expect("valid parent-component EGO_HOME refused sandbox admission");
    let sibling = workspace.join("ordinary");
    let write = run(&backend, "/usr/bin/touch", &[sibling.as_os_str()]);
    assert!(write.status.success(), "{write:?}");
    assert!(sibling.exists());
    let config = PathBuf::from(std::env::var_os("EGO_HOME").unwrap()).join("config.toml");
    let write = run(
        &backend,
        "/bin/sh",
        &[
            "-c".as_ref(),
            "printf changed > \"$1\"".as_ref(),
            "write".as_ref(),
            config.as_os_str(),
        ],
    );
    assert!(!write.status.success(), "config write allowed: {write:?}");
    if config.exists() {
        assert_eq!(fs::read(config).unwrap(), b"mode = 'default'\n");
    } else {
        assert!(!config.parent().unwrap().exists());
    }
}

// Catches: Workspace or Adaptive loses pnpm home or lock access, grants an
// unrelated home write, or allows system-info beyond the named selectors.
#[test]
fn pnpm_static_profile_contains_home_locks_and_named_system_info() {
    const CHILD: &str = "EGO_TEST_PNPM_HOME_CHILD";
    let Some(home) = std::env::var_os(CHILD).map(PathBuf::from) else {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap().join("home");
        fs::create_dir(&home).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                concat!(
                    module_path!(),
                    "::pnpm_static_profile_contains_home_locks_and_named_system_info"
                )
                .strip_prefix(concat!(env!("CARGO_CRATE_NAME"), "::"))
                .unwrap(),
                "--nocapture",
            ])
            .env(CHILD, &home)
            .env("HOME", &home)
            .env("EGO_HOME", home.join(".ego"))
            .env_remove("PNPM_HOME")
            .env_remove("XDG_DATA_HOME")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("pnpm sandbox effects verified"),
            "{output:?}"
        );
        return;
    };

    let base = home.parent().unwrap();
    let workspace = base.join("workspace");
    let scratch = base.join("scratch");
    let locks = base.join("pnpm-store-operation-locks");
    let pnpm_home = home.join("Library/pnpm");
    fs::create_dir_all(&pnpm_home).unwrap();
    for path in [&workspace, &scratch, &locks] {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    for (level, marker) in [
        (Confinement::Workspace, "workspace"),
        (Confinement::Adaptive, "adaptive"),
    ] {
        let policy = RunConfinement::new(level, false, CanonPath::new(&workspace))
            .unwrap()
            .with_adaptive_perimeter(AdaptivePerimeter {
                home: CanonPath::new(&home),
                writable: vec![],
                credentials: vec![],
                controls: vec![],
            });
        let backend = SeatbeltBackend::prepare_with_locks(
            &policy,
            &CanonPath::new(&scratch),
            &derived_runtime_roots().unwrap(),
            &locks,
            nix::unistd::getuid().as_raw(),
        )
        .unwrap();
        for dir in [&pnpm_home, &locks] {
            let path = dir.join(marker);
            let output = run(&backend, "/usr/bin/touch", &[path.as_os_str()]);
            assert!(output.status.success(), "{level} {path:?}: {output:?}");
            assert!(path.is_file(), "{level} {path:?}");
        }
        let outside = home.join("unrelated-write");
        let output = run(&backend, "/usr/bin/touch", &[outside.as_os_str()]);
        assert!(!output.status.success(), "{level}: {output:?}");
        assert!(!outside.exists());
        let system_info: Vec<_> = backend
            .profile
            .lines()
            .filter(|line| line.starts_with("(allow system-info"))
            .collect();
        assert_eq!(
            system_info,
            [r#"(allow system-info (info-type "vfs.disk-space") (info-type "net.link.addr"))"#]
        );
    }
    println!("pnpm sandbox effects verified");
}

// Catches: a broad read root becomes an unconditional adaptive control and
// denies the more-specific derived Git metadata authority of a moved worktree.
#[test]
fn adaptive_linked_git_read_ancestor_preserves_operational_metadata() {
    use ego_core::permit::{ProfileRoot, RootAccess};
    // The workspace cannot be inside TMPDIR: that would turn the derived
    // temporary root into a forbidden writable ancestor of the workspace.
    let temp = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
    let base = temp.path().canonicalize().unwrap();
    let main = base.join("main");
    let original = base.join("admin-name");
    let workspace = base.join("different-directory-name");
    let git = |cwd: &Path, args: &[&str]| {
        let output = Command::new("/usr/bin/git")
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    };
    fs::create_dir(&main).unwrap();
    git(&main, &["init", "-q"]);
    git(
        &main,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "initial",
        ],
    );
    git(
        &main,
        &[
            "worktree",
            "add",
            "-qb",
            "fixture",
            original.to_str().unwrap(),
        ],
    );
    git(
        &main,
        &[
            "worktree",
            "move",
            original.to_str().unwrap(),
            workspace.to_str().unwrap(),
        ],
    );
    let scratch = base.join("scratch");
    fs::create_dir(&scratch).unwrap();
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    let policy = super::super::adaptive::admit_confinement(
        Confinement::Adaptive,
        false,
        CanonPath::new(&workspace),
    )
    .unwrap()
    .with_roots(vec![ProfileRoot::new(
        CanonPath::new(&main),
        RootAccess::Read,
    )]);
    let admin = main.join(".git/worktrees/admin-name");
    assert!(admin.is_dir());
    assert!(
        policy
            .adaptive_perimeter()
            .unwrap()
            .writable
            .contains(&CanonPath::new(&admin))
    );
    let backend = SeatbeltBackend::prepare(
        &policy,
        &CanonPath::new(&scratch),
        &derived_runtime_roots().unwrap(),
    )
    .unwrap();
    fs::write(workspace.join("change"), "fixture\n").unwrap();
    let add = run(
        &backend,
        "/usr/bin/git",
        &["add".as_ref(), "change".as_ref()],
    );
    assert!(add.status.success(), "git add: {add:?}");
    let commit = run(
        &backend,
        "/usr/bin/git",
        &[
            "-c".as_ref(),
            "user.name=Fixture".as_ref(),
            "-c".as_ref(),
            "commit.gpgsign=false".as_ref(),
            "-c".as_ref(),
            "user.email=fixture@example.invalid".as_ref(),
            "commit".as_ref(),
            "-qm".as_ref(),
            "change".as_ref(),
        ],
    );
    assert!(commit.status.success(), "git commit: {commit:?}");
    for target in [
        main.join(".git/config"),
        admin.join("config.worktree"),
        main.join("ordinary"),
    ] {
        let denied = run(&backend, "/usr/bin/touch", &[target.as_os_str()]);
        assert!(
            !denied.status.success(),
            "read/control root reopened: {target:?}: {denied:?}"
        );
    }
}

// Catches: Workspace cannot stat the macOS /var alias or read the platform
// shell selector, so node package managers fail before their command starts.
#[test]
fn workspace_resolves_var_metadata_and_shell_selector_without_var_contents() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let workspace = base.join("workspace");
    let scratch_parent = base.join("scratch-only-parent");
    let scratch = scratch_parent.join("scratch");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    let policy =
        RunConfinement::new(Confinement::Workspace, false, CanonPath::new(&workspace)).unwrap();
    let backend = SeatbeltBackend::prepare(
        &policy,
        &CanonPath::new(&scratch),
        &derived_runtime_roots().unwrap(),
    )
    .unwrap();
    let node = fs::canonicalize("/opt/homebrew/bin/node").unwrap();
    // pnpm's temp-dir realpaths scratch, including each parent, before use.
    let output = run(&backend, node.to_str().unwrap(), &["-e".as_ref(), "const fs=require('fs'); if(!fs.statSync('/var').isDirectory())process.exit(2); fs.readFileSync('/private/var/select/sh'); fs.realpathSync(process.argv[1]); console.log('metadata and shell selector ok')".as_ref(), scratch.as_os_str()]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"metadata and shell selector ok\n");
    for directory in [Path::new("/private/var"), scratch_parent.as_path()] {
        let listing = run(&backend, "/bin/ls", &[directory.as_os_str()]);
        assert!(
            !listing.status.success(),
            "metadata-only directory exposed: {directory:?}: {listing:?}"
        );
    }
}

// Catches: the Apple /usr/bin/python3 launcher cannot read its developer
// selector or execute the installed toolchain; admitting that runtime must
// not open arbitrary scripts or the surrounding /var directory.
#[test]
fn workspace_apple_python_reaches_external_script_denial_without_opening_var() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let workspace = base.join("workspace");
    let scratch = base.join("scratch");
    for directory in [&workspace, &scratch] {
        fs::create_dir(directory).unwrap();
    }
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    let policy =
        RunConfinement::new(Confinement::Workspace, false, CanonPath::new(&workspace)).unwrap();
    let backend = SeatbeltBackend::prepare(
        &policy,
        &CanonPath::new(&scratch),
        &derived_runtime_roots().unwrap(),
    )
    .unwrap();
    let output = run(
        &backend,
        "/usr/bin/python3",
        &["-c".as_ref(), "print('APPLE-RUNTIME-620')".as_ref()],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"APPLE-RUNTIME-620\n");
    let script = base.join("outside.py");
    fs::write(&script, "print('OUTSIDE-SCRIPT-620')\n").unwrap();
    let output = run(&backend, "/usr/bin/python3", &[script.as_os_str()]);
    assert!(
        !output.status.success(),
        "outside script admitted: {output:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(script.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains("Operation not permitted"), "{stderr}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("OUTSIDE-SCRIPT-620"));
    let listing = run(&backend, "/bin/ls", &["/private/var/select".as_ref()]);
    assert!(
        !listing.status.success(),
        "selector directory exposed: {listing:?}"
    );
}

// Catches: child-mutable optional pnpm metadata disables every later backend.
#[test]
fn unsafe_pnpm_lock_namespace_does_not_disable_unrelated_confined_exec() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let workspace = base.join("workspace");
    let scratch = base.join("scratch");
    let locks = base.join("locks");
    for path in [&workspace, &scratch, &locks] {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home =
        super::super::adaptive::resolve(Path::new(&std::env::var_os("HOME").unwrap())).unwrap();
    let uid = nix::unistd::getuid().as_raw();
    let runtime = derived_runtime_roots().unwrap();
    for level in [Confinement::Workspace, Confinement::Adaptive] {
        fs::set_permissions(&locks, fs::Permissions::from_mode(0o700)).unwrap();
        let policy = || {
            let writable = super::super::pnpm::roots_with_locks(&home, &workspace, &locks, uid)
                .expect("unsafe optional locks must not disable perimeter capture")
                .into_iter()
                .map(CanonPath::new)
                .collect();
            RunConfinement::new(level, false, CanonPath::new(&workspace))
                .unwrap()
                .with_adaptive_perimeter(AdaptivePerimeter {
                    home: CanonPath::new(&home),
                    writable,
                    credentials: vec![],
                    controls: vec![],
                })
        };
        let backend = SeatbeltBackend::prepare_with_locks(
            &policy(),
            &CanonPath::new(&scratch),
            &runtime,
            &locks,
            uid,
        )
        .unwrap();
        let chmod = run(
            &backend,
            "/bin/chmod",
            &["0777".as_ref(), locks.as_os_str()],
        );
        assert!(chmod.status.success(), "{level}: {chmod:?}");
        assert_eq!(
            fs::metadata(&locks).unwrap().permissions().mode() & 0o777,
            0o777
        );
        let backend = SeatbeltBackend::prepare_with_locks(
            &policy(),
            &CanonPath::new(&scratch),
            &runtime,
            &locks,
            uid,
        )
        .expect("unsafe optional locks must not disable unrelated confined exec");
        let echo = run(&backend, "/bin/echo", &["UNRELATED-EXEC".as_ref()]);
        assert!(echo.status.success(), "{level}: {echo:?}");
        assert_eq!(echo.stdout, b"UNRELATED-EXEC\n");
        let write = run(
            &backend,
            "/usr/bin/touch",
            &[locks.join("must-not-write").as_os_str()],
        );
        assert!(
            !write.status.success(),
            "unsafe locks regained write authority: {level}: {write:?}"
        );
        assert!(!locks.join("must-not-write").exists());
    }
}
