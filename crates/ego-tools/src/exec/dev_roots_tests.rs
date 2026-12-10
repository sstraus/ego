use std::path::Path;

use ego_core::permit::Confinement;

use super::{DevRoots, Toolchain, for_platform};

fn derive(home: &Path, toolchain: &Toolchain, tuic: Option<&Path>) -> DevRoots {
    for_platform(Confinement::Workspace, home, toolchain, true, tuic)
}

fn toolchain(home: &std::path::Path) -> Toolchain {
    Toolchain {
        cargo: home.join(".cargo"),
        rustup: home.join(".rustup"),
    }
}

fn tree() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    (dir, home)
}

// Catches: the shim, the cache named by the mbx config or the public keys are
// not derived, so cargo through the shim and SSH signing stay blocked.
#[test]
fn derives_the_shim_the_configured_cache_and_public_keys() {
    let (_dir, home) = tree();
    let mbx = home.join("Library/Application Support/mbx");
    std::fs::create_dir_all(mbx.join("bin")).unwrap();
    std::fs::create_dir_all(home.join("cache")).unwrap();
    std::fs::write(
        mbx.join("config.toml"),
        format!("cache_dir = \"{}\"\n", home.join("cache").display()),
    )
    .unwrap();
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    for name in ["id_ed25519", "id_ed25519.pub", "allowed_signers", "config"] {
        std::fs::write(home.join(".ssh").join(name), "x").unwrap();
    }
    let roots = derive(&home, &toolchain(&home), None);
    assert_eq!(roots.exec, vec![mbx.join("bin")]);
    assert_eq!(roots.write, vec![home.join("cache")]);
    assert!(roots.read.contains(&home.join(".ssh/id_ed25519.pub")));
    assert!(roots.read.contains(&home.join(".ssh/allowed_signers")));
    // Catches: a private key or ssh config derived as readable.
    assert!(!roots.read.contains(&home.join(".ssh/id_ed25519")));
    assert!(!roots.read.contains(&home.join(".ssh/config")));
}

// Catches: an absent tool deriving a root, or a cache that holds the home directory.
#[test]
fn derives_nothing_without_the_tools_and_never_the_home_directory() {
    let (_dir, home) = tree();
    assert_eq!(derive(&home, &toolchain(&home), None), DevRoots::default());
    let mbx = home.join("Library/Application Support/mbx");
    std::fs::create_dir_all(mbx.join("bin")).unwrap();
    std::fs::write(
        mbx.join("config.toml"),
        format!("cache_dir = \"{}\"\n", home.display()),
    )
    .unwrap();
    assert!(derive(&home, &toolchain(&home), None).write.is_empty());
}

// Catches: the tuic binary derived for a path that is not a file.
#[test]
fn derives_the_tuic_binary_only_when_it_is_a_file() {
    let (_dir, home) = tree();
    let binary = home.join("tuic");
    std::fs::write(&binary, "x").unwrap();
    assert_eq!(
        derive(&home, &toolchain(&home), Some(&binary)).exec,
        vec![binary.clone()]
    );
    assert!(
        derive(&home, &toolchain(&home), Some(&home))
            .exec
            .is_empty()
    );
}

// Catches: cargo under Workspace cannot run or lock its caches, or the toolchain
// grant reaches the cargo credentials that sit beside the registry.
#[test]
fn derives_the_toolchain_without_cargo_credentials() {
    let (_dir, home) = tree();
    let cargo = home.join(".cargo");
    for dir in ["bin", "registry", "git"] {
        std::fs::create_dir_all(cargo.join(dir)).unwrap();
    }
    std::fs::create_dir_all(home.join(".rustup/toolchains")).unwrap();
    for name in ["config.toml", "credentials.toml", ".package-cache"] {
        std::fs::write(cargo.join(name), "x").unwrap();
    }
    let roots = derive(&home, &toolchain(&home), None);
    assert!(roots.exec.contains(&cargo.join("bin")));
    assert!(roots.exec.contains(&home.join(".rustup/toolchains")));
    assert!(roots.write.contains(&cargo.join("registry")));
    assert!(roots.write.contains(&cargo.join(".package-cache")));
    let all: Vec<_> = roots
        .exec
        .iter()
        .chain(&roots.read)
        .chain(&roots.write)
        .collect();
    assert!(
        all.iter()
            .all(|path| !path.ends_with("credentials.toml") && **path != cargo)
    );
}

// Catches: the default-home Cargo registry is omitted from Linux Workspace policy.
#[test]
fn workspace_grants_existing_rust_paths_on_macos_and_linux() {
    let (_dir, home) = tree();
    let cargo = home.join(".cargo");
    let rustup = home.join(".rustup");
    for path in [
        cargo.join("bin"),
        cargo.join("registry"),
        rustup.join("toolchains"),
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    for file in ["config.toml", "credentials.toml", ".package-cache"] {
        std::fs::write(cargo.join(file), "fixture").unwrap();
    }
    std::os::unix::fs::symlink(&home, cargo.join("git")).unwrap();
    let expected = DevRoots {
        exec: vec![cargo.join("bin"), rustup.join("toolchains")],
        read: vec![rustup, cargo.join("config.toml")],
        write: vec![cargo.join("registry"), cargo.join(".package-cache")],
    };
    for macos in [true, false] {
        assert_eq!(
            for_platform(
                Confinement::Workspace,
                &home,
                &toolchain(&home),
                macos,
                None
            ),
            expected,
            "Workspace Rust paths for macos={macos}",
        );
        assert_eq!(
            for_platform(Confinement::Ro, &home, &toolchain(&home), macos, None),
            DevRoots::default(),
        );
    }
}

// Catches: CARGO_HOME or RUSTUP_HOME set to the home directory or an ancestor
// of it grants the whole home through the Rust toolchain roots.
#[test]
fn a_rust_home_at_or_above_the_home_directory_grants_nothing() {
    let (_dir, home) = tree();
    for child in [".cargo/bin", ".cargo/registry", ".rustup/toolchains"] {
        std::fs::create_dir_all(home.join(child)).unwrap();
    }
    for dir in ["bin", "registry", "toolchains"] {
        std::fs::create_dir_all(home.join(dir)).unwrap();
    }
    let parent = home.parent().unwrap().to_path_buf();
    for path in [home.clone(), parent] {
        let toolchain = Toolchain {
            cargo: path.clone(),
            rustup: path.clone(),
        };
        assert_eq!(
            for_platform(Confinement::Workspace, &home, &toolchain, false, None),
            DevRoots::default(),
            "Rust home {}",
            path.display()
        );
    }
}

// Catches: bwrap mounting a writable dev root before a read-only root that
// contains it, so the later read-only mount hides it; or a read-only path
// inside a writable one shadowing the write access Landlock grants there.
#[test]
fn mount_order_grants_the_union_of_nested_roots() {
    use std::path::PathBuf;
    let path = PathBuf::from;
    use super::Mount::{Read, RestrictWrite, Write};
    let order = super::mount_order(vec![
        (path("/home/u/.cargo/registry"), Write),
        (path("/home/u/.cargo/config.toml"), Read),
        (path("/home/u"), Read),
        (path("/work"), Write),
        (path("/work/docs"), Read),
        (path("/work"), Write),
        (path("/work/frozen"), RestrictWrite),
        (path("/work/frozen"), Write),
    ]);
    assert_eq!(
        order,
        vec![
            (path("/home/u"), false),
            (path("/home/u/.cargo/config.toml"), false),
            (path("/home/u/.cargo/registry"), true),
            (path("/work"), true),
            (path("/work/frozen"), true),
            (path("/work/frozen"), false),
        ]
    );
}

// Catches: bwrap dropping a read-only policy root inside a writable one, so
// shell exec writes a subtree that the read root subtracts for the built-in
// tools and Seatbelt.
#[test]
fn perimeter_mounts_a_write_restricting_root_read_only_after_its_ancestor() {
    use ego_core::permit::{CanonPath, ProfileRoot, RootAccess, RunConfinement};
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let (data, frozen, workspace) = (base.join("data"), base.join("data/frozen"), base.join("ws"));
    for path in [&frozen, &workspace] {
        std::fs::create_dir_all(path).unwrap();
    }
    let policy = RunConfinement::new(Confinement::Workspace, false, CanonPath::new(&workspace))
        .unwrap()
        .with_roots(vec![
            ProfileRoot::new(CanonPath::new(&data), RootAccess::ReadWrite),
            ProfileRoot::new(CanonPath::new(&frozen), RootAccess::Read),
        ]);
    let scratch = CanonPath::new(base.join("scratch"));

    let order = super::perimeter(&policy, &scratch, &DevRoots::default());
    let at = |entry: (std::path::PathBuf, bool)| order.iter().position(|bind| *bind == entry);
    let ancestor = at((data, true)).expect("writable /data bind");
    let restricted = at((frozen.clone(), false)).expect("read-only /data/frozen bind");
    assert!(ancestor < restricted, "{order:?}");
    assert!(!order.contains(&(frozen, true)), "{order:?}");
}

// Catches: Adaptive follows a Cargo cache alias into an unrelated directory.
#[cfg(unix)]
#[test]
fn adaptive_and_workspace_exclude_aliased_cargo_cache() {
    let (_dir, home) = tree();
    let toolchain = toolchain(&home);
    std::fs::create_dir(&toolchain.cargo).unwrap();
    let unrelated = home.join("unrelated");
    std::fs::create_dir(&unrelated).unwrap();
    std::os::unix::fs::symlink(&unrelated, toolchain.cargo.join("registry")).unwrap();
    std::fs::create_dir(toolchain.cargo.join("git")).unwrap();
    assert_eq!(
        for_platform(Confinement::Workspace, &home, &toolchain, false, None).write,
        [toolchain.cargo.join("git")]
    );
    assert_eq!(
        Toolchain::writable(
            Confinement::Adaptive,
            Some(&toolchain.cargo),
            Some(&toolchain.rustup)
        ),
        [
            toolchain.cargo.join("git"),
            toolchain.cargo.join(".package-cache"),
            toolchain.cargo.join(".package-cache-mutate"),
            toolchain.cargo.join(".global-cache"),
            toolchain.rustup.join("downloads"),
            toolchain.rustup.join("tmp")
        ]
    );
}
