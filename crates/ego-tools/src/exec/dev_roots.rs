//! Reach that ordinary development work needs and the operator already owns.
//!
//! Capture the operator's toolchain paths before launching a child. Seatbelt,
//! Landlock and bwrap translate these grants into their native rules.

use std::path::{Path, PathBuf};

use ego_core::permit::Confinement;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct DevRoots {
    /// Run and read: the cargo shim directory, the `tuic` binary.
    pub(super) exec: Vec<PathBuf>,
    /// Read only: the mbx configuration, SSH public keys and signers file.
    pub(super) read: Vec<PathBuf>,
    /// Read and write: the mbx cache and its managed target directories.
    pub(super) write: Vec<PathBuf>,
}

/// Where the operator keeps the Rust toolchain: `CARGO_HOME` and `RUSTUP_HOME`,
/// else the defaults under the home directory.
pub(super) struct Toolchain {
    pub(super) cargo: PathBuf,
    pub(super) rustup: PathBuf,
}

impl Toolchain {
    pub(super) fn capture(home: &Path) -> Self {
        let env = |key| std::env::var_os(key).map(PathBuf::from);
        Self {
            cargo: env("CARGO_HOME").unwrap_or_else(|| home.join(".cargo")),
            rustup: env("RUSTUP_HOME").unwrap_or_else(|| home.join(".rustup")),
        }
    }

    pub(super) fn writable(
        level: Confinement,
        cargo: Option<&Path>,
        rustup: Option<&Path>,
    ) -> Vec<PathBuf> {
        let adaptive = level == Confinement::Adaptive;
        let exact = |parent: &Path, name: &str, existing: fn(&Path) -> Option<PathBuf>| {
            let path = parent.join(name);
            let resolved = if adaptive {
                match std::fs::symlink_metadata(&path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        Some(path.clone())
                    }
                    _ => existing(&path),
                }
            } else {
                existing(&path)
            };
            resolved.filter(|canonical| *canonical == path)
        };
        let mut roots = Vec::new();
        if let Some(cargo) = cargo {
            roots.extend(
                ["registry", "git"]
                    .into_iter()
                    .filter_map(|name| exact(cargo, name, canonical_dir)),
            );
            roots.extend(
                [".package-cache", ".package-cache-mutate", ".global-cache"]
                    .into_iter()
                    .filter_map(|name| exact(cargo, name, canonical_file)),
            );
        }
        // Workspace binds existing Cargo caches only. Adaptive also grants
        // rustup staging paths, but never installed toolchains.
        if let Some(rustup) = rustup.filter(|_| adaptive) {
            roots.extend(
                ["downloads", "tmp"]
                    .into_iter()
                    .filter_map(|name| exact(rustup, name, canonical_dir)),
            );
        }
        roots
    }
}

pub(super) fn capture(level: Confinement) -> DevRoots {
    if !matches!(level, Confinement::Workspace | Confinement::Adaptive) {
        return DevRoots::default();
    }
    let Ok(home) = crate::paths::user_home() else {
        return DevRoots::default();
    };
    let toolchain = Toolchain::capture(&home);
    let macos = cfg!(target_os = "macos");
    let tuic = if macos {
        super::tuic_binary(
            crate::host::session_marker().as_deref(),
            std::env::var_os("PATH").as_deref(),
        )
    } else {
        None
    };
    for_platform(level, &home, &toolchain, macos, tuic.as_deref())
}

fn for_platform(
    level: Confinement,
    home: &Path,
    toolchain: &Toolchain,
    macos: bool,
    tuic: Option<&Path>,
) -> DevRoots {
    if !matches!(level, Confinement::Workspace | Confinement::Adaptive) {
        return DevRoots::default();
    }
    let mut roots = DevRoots::default();
    // Grant only the expected children of the selected Rust homes. An alias
    // such as registry -> HOME would otherwise grant unrelated files.
    let cargo = rust_home(home, &toolchain.cargo);
    let rustup = rust_home(home, &toolchain.rustup);
    if let Some(cargo) = &cargo {
        roots.exec.extend(exact_child(cargo, "bin", canonical_dir));
    }
    if level == Confinement::Workspace {
        roots.write = Toolchain::writable(level, cargo.as_deref(), rustup.as_deref());
    }
    if let Some(rustup) = rustup {
        roots
            .exec
            .extend(exact_child(&rustup, "toolchains", canonical_dir));
        roots.read.push(rustup);
    }
    if let Some(cargo) = cargo {
        for name in ["config.toml", "config"] {
            roots.read.extend(exact_child(&cargo, name, canonical_file));
        }
    }
    if macos {
        add_macos_roots(&mut roots, home, tuic);
    }
    roots
}

fn rust_home(home: &Path, path: &Path) -> Option<PathBuf> {
    canonical_dir(path).filter(|path| !home.starts_with(path))
}

fn exact_child(
    parent: &Path,
    name: &str,
    resolve: fn(&Path) -> Option<PathBuf>,
) -> Option<PathBuf> {
    let path = parent.join(name);
    resolve(&path).filter(|canonical| *canonical == path)
}

fn add_macos_roots(roots: &mut DevRoots, home: &Path, tuic: Option<&Path>) {
    let mbx = home.join("Library/Application Support/mbx");
    if let Some(shims) = canonical_dir(&mbx.join("bin")) {
        roots.exec.push(shims);
        roots.read.extend(canonical_dir(&mbx));
        roots.write.extend(mbx_cache(home, &mbx));
    }
    // Apple build tooling: Xcode products and SwiftPM caches. The per-user
    // temporary directory stays closed: the capability probes use it as the
    // outside location that a write must not reach.
    roots.write.extend(
        [
            "Library/Developer/Xcode/DerivedData",
            "Library/org.swift.swiftpm",
            "Library/Caches/org.swift.swiftpm",
            ".swiftpm",
        ]
        .iter()
        .filter_map(|path| canonical_dir(&home.join(path))),
    );
    let ssh = home.join(".ssh");
    if let Ok(entries) = std::fs::read_dir(&ssh) {
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name == "allowed_signers" || name.ends_with(".pub"))
            })
            .filter_map(|path| std::fs::canonicalize(path).ok())
            .filter(|path| path.is_file())
            .collect();
        files.sort();
        roots.read.extend(files);
    }
    roots.exec.extend(
        tuic.and_then(|path| std::fs::canonicalize(path).ok())
            .filter(|path| path.is_file()),
    );
}

/// How bwrap mounts one perimeter path. The order matters at equal paths: a
/// later mount hides an earlier one.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Mount {
    Read,
    Write,
    /// A read root that subtracts writes from a writable ancestor
    /// (`ProfileRoot::restricts_writes`). It is never dropped.
    RestrictWrite,
}

/// bwrap perimeter binds as `(path, writable)` pairs in mount order: policy
/// roots, operator dev roots, the workspace and the scratch directory.
#[cfg(any(target_os = "linux", test))]
pub(super) fn perimeter(
    policy: &ego_core::permit::RunConfinement,
    scratch: &ego_core::permit::CanonPath,
    dev: &DevRoots,
) -> Vec<(PathBuf, bool)> {
    use ego_core::permit::RootAccess;
    let workspace = policy.level() == Confinement::Workspace;
    let directory = if workspace { Mount::Write } else { Mount::Read };
    let binds = policy
        .roots()
        .iter()
        .map(|root| {
            let mount = if !workspace {
                Mount::Read
            } else if root.access() == RootAccess::ReadWrite
                && policy.allows_source_write(root.path())
            {
                Mount::Write
            } else if root.restricts_writes(policy.workspace(), policy.roots()) {
                Mount::RestrictWrite
            } else {
                Mount::Read
            };
            (root.path().as_path().to_path_buf(), mount)
        })
        .chain(
            policy
                .write_scope()
                .into_iter()
                .flat_map(|scope| scope.write_roots())
                .map(|path| (path.as_path().to_path_buf(), directory)),
        )
        .chain(dev.read.iter().map(|path| (path.clone(), Mount::Read)))
        .chain(dev.write.iter().map(|path| (path.clone(), Mount::Write)))
        .chain(
            [
                (
                    policy.workspace().as_path(),
                    if policy.write_scope().is_some() {
                        Mount::Read
                    } else {
                        directory
                    },
                ),
                (scratch.as_path(), directory),
            ]
            .map(|(path, access)| (path.to_path_buf(), access)),
        )
        .collect();
    mount_order(binds)
}

/// Mount order for a backend whose later mounts hide earlier ones (bwrap), as
/// `(path, writable)` pairs. Ancestors come first and a plain read-only path
/// inside a writable one is dropped, so the effective access is the union of
/// the grants, as with Landlock's additive rules. A write restriction stays
/// and mounts after its writable ancestor.
#[cfg(any(target_os = "linux", test))]
pub(super) fn mount_order(mut binds: Vec<(PathBuf, Mount)>) -> Vec<(PathBuf, bool)> {
    binds.sort();
    binds.dedup();
    let writable: Vec<PathBuf> = binds
        .iter()
        .filter(|(_, mount)| *mount == Mount::Write)
        .map(|(path, _)| path.clone())
        .collect();
    binds
        .into_iter()
        .filter(|(path, mount)| {
            *mount != Mount::Read || !writable.iter().any(|root| path.starts_with(root))
        })
        .map(|(path, mount)| (path, mount == Mount::Write))
        .collect()
}

impl DevRoots {
    #[cfg(target_os = "linux")]
    pub(super) fn bind_identity(
        &self,
        hash: &mut sha2::Sha256,
    ) -> Result<(), ego_core::permit::ProcessError> {
        for (access, paths) in [
            (b"dev_exec".as_slice(), &self.exec),
            (b"dev_read", &self.read),
            (b"dev_write", &self.write),
        ] {
            for path in paths {
                super::update_path_field(hash, access, path.as_os_str())?;
            }
        }
        Ok(())
    }
}

fn canonical_file(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path)
        .ok()
        .filter(|path| path.is_file())
}

fn canonical_dir(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path)
        .ok()
        .filter(|path| path.is_dir())
}

/// `cache_dir` of the mbx configuration, else its documented default.
fn mbx_cache(home: &Path, mbx: &Path) -> Option<PathBuf> {
    let configured = std::fs::read_to_string(mbx.join("config.toml"))
        .ok()
        .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
        .and_then(|doc| doc.get("cache_dir")?.as_str().map(PathBuf::from))
        .filter(|path| path.is_absolute());
    canonical_dir(&configured.unwrap_or_else(|| home.join("Library/Caches/mbx")))
        .filter(|path| !home.starts_with(path))
}

#[cfg(test)]
#[path = "dev_roots_tests.rs"]
mod tests;
