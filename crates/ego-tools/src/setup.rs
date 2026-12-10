//! Bounded native setup reads. No command, writer, hook or transport is owned.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use ego_core::permit::CanonPath;
use ego_core::setup::{Observation, ProbeReader};

pub struct NativeProbeReader {
    path: Option<std::ffi::OsString>,
}

impl NativeProbeReader {
    pub fn capture() -> Self {
        Self {
            path: std::env::var_os("PATH"),
        }
    }
}

fn identity(metadata: &fs::Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}:{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime_nsec()
        )
    }
    #[cfg(not(unix))]
    {
        format!("{}:{:?}", metadata.len(), metadata.modified().ok())
    }
}

fn observe(
    path: &Path,
    canonical: PathBuf,
    metadata: &fs::Metadata,
    bytes: Vec<u8>,
    truncated: bool,
) -> Observation {
    Observation {
        requested: path.to_path_buf(),
        canonical: CanonPath::new(canonical),
        regular: metadata.is_file(),
        bytes,
        truncated,
        identity: identity(metadata),
    }
}

// Keep the symbolic errno and description in setup observations.
#[cfg(unix)]
fn setup_errno(error: rustix::io::Errno) -> String {
    nix::errno::Errno::from_raw(error.raw_os_error()).to_string()
}

fn metadata_no_links(path: &Path) -> Result<fs::Metadata, String> {
    let (directory, leaf) = crate::privacy::walk_no_links(path).map_err(|e| e.to_string())?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use rustix::fs::{Mode, OFlags, openat};
        #[cfg(target_os = "linux")]
        let access = OFlags::PATH;
        #[cfg(target_os = "macos")]
        let access = OFlags::from_bits_retain(nix::libc::O_EVTONLY as u32);
        let file = fs::File::from(
            openat(
                &directory,
                leaf,
                access | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(|e| format!("probe no-link metadata failed: {}", setup_errno(e)))?,
        );
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if metadata.file_type().is_symlink() {
            return Err("probe metadata path became a symlink".into());
        }
        Ok(metadata)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (directory, leaf);
        Err("race-safe setup metadata is unsupported on this platform".into())
    }
}

fn absent_no_links(path: &Path) -> Result<bool, String> {
    let (directory, leaf) = crate::privacy::walk_no_links(path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use rustix::fs::{AtFlags, statat};
        if leaf == Path::new(".") {
            return Err("absence needs an ordinary leaf".into());
        }
        match statat(&directory, leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => Ok(true),
            Ok(_) => Ok(false),
            Err(error) => Err(setup_errno(error)),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (directory, leaf);
        unreachable!("non-Unix walk returns unsupported")
    }
}

fn link_target_no_links(path: &Path) -> Result<Option<PathBuf>, String> {
    let (directory, leaf) = crate::privacy::walk_no_links(path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use rustix::fs::{AtFlags, FileType, readlinkat, statat};
        use std::os::unix::ffi::OsStringExt as _;
        let metadata = statat(&directory, leaf, AtFlags::SYMLINK_NOFOLLOW).map_err(setup_errno)?;
        if FileType::from_raw_mode(metadata.st_mode) != FileType::Symlink {
            return Ok(None);
        }
        readlinkat(&directory, leaf, Vec::new())
            .map(|target| {
                Some(PathBuf::from(std::ffi::OsString::from_vec(
                    target.into_bytes(),
                )))
            })
            .map_err(setup_errno)
    }
    #[cfg(not(unix))]
    {
        let _ = (directory, leaf);
        unreachable!("non-Unix walk returns unsupported")
    }
}

fn diagnostic_path(path: &Path) -> Result<PathBuf, String> {
    use std::collections::VecDeque;
    use std::path::Component;
    let absolute = std::path::absolute(path).map_err(|error| error.to_string())?;
    let mut pending = absolute
        .components()
        .map(|part| part.as_os_str().to_os_string())
        .collect::<VecDeque<_>>();
    let mut resolved = PathBuf::new();
    let mut links = 0;
    while let Some(part) = pending.pop_front() {
        if part == ".." {
            resolved.pop();
            continue;
        }
        if part == "." {
            continue;
        }
        resolved.push(&part);
        let mut destination = resolved.clone();
        for component in &pending {
            destination.push(component);
        }
        if ego_core::config::Ruleset::is_credential_path(&CanonPath::new(&resolved))
            || ego_core::config::Ruleset::is_credential_path(&CanonPath::new(destination))
        {
            return Err("credential diagnostic access is forbidden".into());
        }
        if let Some(target) = link_target_no_links(&resolved)? {
            links += 1;
            if links > 32 {
                return Err("diagnostic symlink limit exceeded".into());
            }
            resolved.pop();
            if target.is_absolute() {
                resolved.clear();
            }
            for part in target.components().rev() {
                match part {
                    Component::CurDir => {}
                    _ => pending.push_front(part.as_os_str().to_os_string()),
                }
            }
        }
    }
    Ok(resolved)
}

fn open_regular_no_links(path: &Path) -> Result<fs::File, String> {
    if path == Path::new("/") {
        return Err("probe read requires a regular file".into());
    }
    crate::privacy::open_no_links(path)
        .map_err(|error| format!("probe no-link open failed: {error}"))
}

impl ProbeReader for NativeProbeReader {
    fn action(
        &self,
        argv: &[String],
        cwd: &Path,
    ) -> Result<ego_core::permit::PreparedCall, String> {
        use ego_core::permit::{EnvPolicy, Op, PreparedCall, SpawnSpec};
        if argv.is_empty()
            || argv.len() > 64
            || argv.iter().map(String::len).sum::<usize>() > 16 * 1024
            || !Path::new(&argv[0]).is_absolute()
            || !cwd.is_absolute()
        {
            return Err("action requires absolute executable/cwd and bounded argv".into());
        }
        let program = self.metadata(Path::new(&argv[0]))?;
        let directory = self.metadata(cwd)?;
        if !program.regular || !metadata_no_links(directory.canonical.as_path())?.is_dir() {
            return Err("action executable/cwd metadata invalid".into());
        }
        #[cfg(unix)]
        {
            let metadata = metadata_no_links(program.canonical.as_path())?;
            if !crate::exec::has_execute_permission(&metadata) {
                return Err("action executable is not executable".into());
            }
        }
        let spec = SpawnSpec::new(
            argv.iter().map(std::ffi::OsString::from).collect(),
            Some(directory.canonical),
            None,
            EnvPolicy::exact(Vec::new()).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        Ok(PreparedCall::new("exec", Op::Spawn { spec }))
    }

    fn metadata(&self, path: &Path) -> Result<Observation, String> {
        let canonical = diagnostic_path(path)?;
        let metadata = metadata_no_links(&canonical)?;
        Ok(observe(path, canonical, &metadata, Vec::new(), false))
    }

    fn write_metadata(&self, path: &Path) -> Result<Observation, String> {
        match self.metadata(path) {
            Ok(observation) => Ok(observation),
            Err(error) => {
                // Only one absent ordinary leaf is representable. Never treat
                // a dangling symlink or inaccessible component as absence.
                let absolute = std::path::absolute(path).map_err(|error| error.to_string())?;
                if ego_core::config::Ruleset::is_credential_path(&CanonPath::new(&absolute)) {
                    return Err("credential diagnostic access is forbidden".into());
                }
                let parent = absolute.parent().ok_or("write target has no parent")?;
                let canonical_parent = diagnostic_path(parent)?;
                let name = absolute
                    .file_name()
                    .ok_or("write target needs an ordinary leaf")?;
                let selected = canonical_parent.join(name);
                if !absent_no_links(&selected)? {
                    return Err(error);
                }
                let parent = absolute.parent().ok_or("write target has no parent")?;
                let ancestor = self.metadata(parent)?;
                if ancestor.regular {
                    return Err("write target parent is not a directory".into());
                }
                let name = absolute
                    .file_name()
                    .ok_or("write target needs an ordinary leaf")?;
                let canonical = ancestor.canonical.as_path().join(name);
                if ego_core::config::Ruleset::is_credential_path(&CanonPath::new(&canonical)) {
                    return Err("credential diagnostic access is forbidden".into());
                }
                if !absent_no_links(&canonical)? {
                    return Err("write target identity changed".into());
                }
                Ok(Observation {
                    requested: path.to_path_buf(),
                    canonical: CanonPath::new(canonical),
                    regular: false,
                    bytes: Vec::new(),
                    truncated: false,
                    identity: format!("absent-leaf:{}", ancestor.identity),
                })
            }
        }
    }

    fn read(&self, canonical: &CanonPath, max_bytes: usize) -> Result<Observation, String> {
        let resolved = diagnostic_path(canonical.as_path())?;
        if resolved != canonical.as_path() {
            return Err("probe canonical path changed".into());
        }
        let path = resolved.as_path();
        let before = metadata_no_links(path)?;
        if !before.is_file() {
            return Err("probe read requires a regular file".into());
        }
        let file = open_regular_no_links(path)?;
        let opened = file
            .metadata()
            .map_err(|error| format!("probe metadata failed: {error}"))?;
        if !opened.is_file() || identity(&opened) != identity(&before) {
            return Err("probe file identity changed before open".into());
        }
        let mut bytes = Vec::new();
        file.take((max_bytes + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("probe read failed: {error}"))?;
        let truncated = bytes.len() > max_bytes;
        bytes.truncate(max_bytes);
        Ok(observe(path, path.to_path_buf(), &opened, bytes, truncated))
    }

    fn tool(&self, name: &str) -> Result<Observation, String> {
        if name.is_empty() || name.contains(['/', '\\']) {
            return Err("tool probe needs one PATH name".into());
        }
        let candidates =
            crate::exec::path_candidates(std::ffi::OsStr::new(name), self.path.as_deref(), None);
        for target in candidates.take(128) {
            if let Ok(observation) = self.metadata(&target) {
                if !observation.regular {
                    continue;
                }
                #[cfg(unix)]
                {
                    let metadata = metadata_no_links(observation.canonical.as_path())?;
                    if !crate::exec::has_execute_permission(&metadata) {
                        continue;
                    }
                }
                return Ok(observation);
            }
        }
        Err("requested tool is missing from bounded operator PATH inventory".into())
    }
}

#[cfg(all(test, unix))]
mod metadata_tests {
    // Catches: an absent-leaf check traverses a replaced ancestor and accepts credential absence.
    #[test]
    fn setup_absence_refuses_replaced_credential_ancestor() {
        let root = tempfile::tempdir().unwrap();
        let secret = root.path().join(".ssh");
        std::fs::create_dir(&secret).unwrap();
        let alias = root.path().join("safe");
        std::os::unix::fs::symlink(&secret, &alias).unwrap();
        assert!(
            super::absent_no_links(&alias.join("missing")).is_err(),
            "absence check traversed credential ancestor alias"
        );
    }

    // Catches: metadata follows a replaced credential alias after diagnostic resolution.
    #[test]
    fn setup_metadata_refuses_replaced_leaf_and_ancestor_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let safe = root.path().join("safe");
        let secret = root.path().join(".ssh");
        std::fs::create_dir(&safe).unwrap();
        std::fs::create_dir(&secret).unwrap();
        std::fs::write(secret.join("id_fixture"), "synthetic").unwrap();
        let target = safe.join("target");
        std::os::unix::fs::symlink(secret.join("id_fixture"), &target).unwrap();
        assert!(
            super::metadata_no_links(&target).is_err(),
            "metadata followed replaced leaf alias"
        );
        std::fs::remove_file(&target).unwrap();
        std::fs::remove_dir(&safe).unwrap();
        std::os::unix::fs::symlink(&secret, &safe).unwrap();
        assert!(
            super::metadata_no_links(&safe.join("id_fixture")).is_err(),
            "metadata followed replaced ancestor alias"
        );
    }
}

/// Expand selected instruction/Git selectors through bounded native reads only.
/// The caller still classifies every result under the target policy.
pub fn inventory(workspace: &Path) -> Vec<ego_core::setup::Probe> {
    inventory_admitted(workspace, &|path| path.as_path().starts_with(workspace))
}

#[derive(Debug)]
pub struct Inventory {
    pub probes: Vec<ego_core::setup::Probe>,
    pub omissions: Vec<String>,
}

pub fn inventory_admitted(
    workspace: &Path,
    content_admitted: &dyn Fn(&CanonPath) -> bool,
) -> Vec<ego_core::setup::Probe> {
    inventory_report(workspace, content_admitted).probes
}

/// Bounded catalogue plus explicit limits; an incomplete graph is never silent.
pub fn inventory_report(
    workspace: &Path,
    content_admitted: &dyn Fn(&CanonPath) -> bool,
) -> Inventory {
    use ego_core::setup::Probe;
    let mut omissions = Vec::new();
    let reader = NativeProbeReader::capture();
    let mut probes = Vec::new();
    let mut queue = std::collections::VecDeque::from([
        (
            workspace.join("AGENTS.md"),
            0usize,
            "workspace entry".to_owned(),
        ),
        (workspace.join("CLAUDE.md"), 0, "workspace entry".to_owned()),
    ]);
    let mut visited = std::collections::HashSet::new();
    while let Some((path, depth, source)) = queue.pop_front() {
        if probes.len() >= 32 {
            omissions.push(format!(
                "instruction item limit 32: at least {} queued references omitted",
                queue.len() + 1
            ));
            break;
        }
        probes.push(Probe::Instructions {
            path: path.clone(),
            reason: format!("instruction reference depth {depth}; source {source}"),
        });
        let Ok(metadata) = reader.metadata(&path) else {
            continue;
        };
        if depth >= 8 {
            omissions.push(format!(
                "instruction depth limit 8 at {}; descendants not inspected",
                ego_core::permit::terminal_safe(&path.display().to_string())
            ));
            continue;
        }
        if !content_admitted(&metadata.canonical)
            || !metadata.regular
            || !visited.insert(metadata.canonical.clone())
        {
            continue;
        }
        let Ok(content) = reader.read(&metadata.canonical, 64 * 1024) else {
            continue;
        };
        if content.truncated {
            omissions.push(format!(
                "instruction byte limit 65536 at {}; references not expanded",
                ego_core::permit::terminal_safe(&path.display().to_string())
            ));
            continue;
        }
        let Ok(text) = std::str::from_utf8(&content.bytes) else {
            continue;
        };
        let references = ego_core::config::instruction_references(text);
        if references.len() > 16 {
            omissions.push(format!(
                "instruction reference limit 16 at {}: {} references omitted",
                ego_core::permit::terminal_safe(&path.display().to_string()),
                references.len() - 16
            ));
        }
        for reference in references.into_iter().take(16) {
            if reference.is_empty() {
                continue;
            }
            let requested = PathBuf::from(&reference);
            let target = if requested.is_absolute() {
                requested
            } else {
                path.parent().unwrap_or(workspace).join(requested)
            };
            queue.push_back((
                target,
                depth + 1,
                ego_core::permit::terminal_safe(&path.display().to_string()),
            ));
        }
    }
    let marker = workspace.join(".git");
    probes.push(Probe::Metadata {
        path: marker.clone(),
        reason: "Git workspace selector".into(),
    });
    if let Ok(observation) = reader.metadata(&marker) {
        let git = if observation.regular && content_admitted(&observation.canonical) {
            reader
                .read(&observation.canonical, 4096)
                .ok()
                .filter(|read| !read.truncated)
                .and_then(|read| String::from_utf8(read.bytes).ok())
                .and_then(|text| {
                    text.trim()
                        .strip_prefix("gitdir: ")
                        .map(|path| workspace.join(path))
                })
        } else if !observation.regular {
            Some(marker)
        } else {
            None
        };
        if let Some(git) = git {
            probes.push(Probe::Metadata {
                path: git.clone(),
                reason: "Git operational metadata".into(),
            });
            let common_marker = git.join("commondir");
            probes.push(Probe::Read {
                path: common_marker.clone(),
                reason: "linked Git common-dir selector".into(),
            });
            let common = reader
                .metadata(&common_marker)
                .ok()
                .filter(|metadata| content_admitted(&metadata.canonical))
                .and_then(|metadata| reader.read(&metadata.canonical, 4096).ok())
                .filter(|read| !read.truncated)
                .and_then(|read| String::from_utf8(read.bytes).ok())
                .map(|text| git.join(text.trim()))
                .unwrap_or_else(|| git.clone());
            for name in ["objects", "refs", "HEAD", "config", "hooks"] {
                probes.push(Probe::Metadata {
                    path: common.join(name),
                    reason: "Git common metadata/control (not executed)".into(),
                });
            }
        }
    }
    for name in ["git", "cargo", "rustc", "node", "pnpm", "xcodebuild"] {
        probes.push(Probe::Tool {
            name: name.into(),
            reason: "operator PATH inventory; health/exec not proven".into(),
        });
    }
    for key in [
        "DEVELOPER_DIR",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "TMPDIR",
        "PNPM_HOME",
        "npm_config_cache",
    ] {
        if let Some(path) = std::env::var_os(key) {
            probes.push(Probe::Metadata {
                path: PathBuf::from(path),
                reason: format!("operator environment {key}; presence only"),
            });
        }
    }
    // Derived sources are operator-owned paths, not model-selected authority.
    // Keep the catalogue finite and inspect presence only; never create caches.
    if let Ok(home) = crate::paths::user_home() {
        let cargo = std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".cargo"));
        let rustup = std::env::var_os("RUSTUP_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".rustup"));
        let source = |key: &str| {
            if std::env::var_os(key).is_some() {
                format!("operator {key}")
            } else {
                "operator HOME default".into()
            }
        };
        for (path, reason) in [
            (
                cargo.join("registry"),
                format!("derived Cargo registry cache ({})", source("CARGO_HOME")),
            ),
            (
                cargo.join("git"),
                format!("derived Cargo Git cache ({})", source("CARGO_HOME")),
            ),
            (
                rustup.join("downloads"),
                format!("derived rustup downloads ({})", source("RUSTUP_HOME")),
            ),
            (
                rustup.join("tmp"),
                format!("derived rustup temporary cache ({})", source("RUSTUP_HOME")),
            ),
        ] {
            probes.push(Probe::Metadata { path, reason });
        }
    }
    if let Ok(home) = crate::paths::user_home() {
        let configured = |key: &str| {
            std::env::var_os(key)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let pnpm = configured("PNPM_HOME")
            .or_else(|| configured("XDG_DATA_HOME").map(|path| path.join("pnpm")))
            .unwrap_or_else(|| home.join("Library/pnpm"));
        let caches = configured("XDG_CACHE_HOME").unwrap_or_else(|| home.join("Library/Caches"));
        let npm = configured("npm_config_cache")
            .or_else(|| configured("NPM_CONFIG_CACHE"))
            .unwrap_or_else(|| home.join(".npm"));
        for (path, reason) in [
            (
                pnpm.join("store"),
                "derived pnpm content store (operator PNPM_HOME/XDG_DATA_HOME/HOME); links stay protected",
            ),
            (
                caches.join("pnpm"),
                "derived pnpm cache (operator XDG_CACHE_HOME/HOME); dlx stays protected",
            ),
            (
                npm.join("_cacache"),
                "derived npm content cache (operator npm_config_cache/NPM_CONFIG_CACHE/HOME)",
            ),
            (
                npm.join("_logs"),
                "derived npm log cache (operator npm_config_cache/NPM_CONFIG_CACHE/HOME)",
            ),
        ] {
            probes.push(Probe::Metadata {
                path,
                reason: reason.into(),
            });
        }
    }
    #[cfg(target_os = "macos")]
    probes.push(Probe::Metadata { path: std::env::var_os("DEVELOPER_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/var/db/xcode_select_link")), reason: "operator/platform developer selection; inspect selector only, never xcode-select execution".into() });
    // Collapse exact kind/path duplicates only; retain every source reason.
    // Aliases remain distinct requested paths for confirmation identity binding.
    let mut unique: Vec<Probe> = Vec::new();
    for probe in probes {
        let (kind, path, reason) = probe_parts(&probe);
        if let Some(existing) = unique.iter_mut().find(|existing| {
            let (other_kind, other_path, _) = probe_parts(existing);
            kind == other_kind && path == other_path
        }) {
            let previous = match existing {
                Probe::Read { reason, .. }
                | Probe::Metadata { reason, .. }
                | Probe::Write { reason, .. }
                | Probe::Tool { reason, .. }
                | Probe::Git { reason, .. }
                | Probe::Instructions { reason, .. }
                | Probe::Action { reason, .. } => reason,
            };
            if !previous.contains(reason) {
                previous.push_str("; ");
                previous.push_str(reason);
            }
        } else {
            unique.push(probe);
        }
    }
    if unique.len() > 64 {
        omissions.push(format!(
            "catalogue item limit 64: {} entries omitted",
            unique.len() - 64
        ));
        unique.truncate(64);
    }
    Inventory {
        probes: unique,
        omissions,
    }
}

fn probe_parts(probe: &ego_core::setup::Probe) -> (u8, &std::ffi::OsStr, &str) {
    use ego_core::setup::Probe;
    match probe {
        Probe::Action { cwd, reason, .. } => (6, cwd.as_os_str(), reason),
        Probe::Read { path, reason } => (0, path.as_os_str(), reason),
        Probe::Metadata { path, reason } => (1, path.as_os_str(), reason),
        Probe::Write { path, reason } => (2, path.as_os_str(), reason),
        Probe::Tool { name, reason } => (3, std::ffi::OsStr::new(name), reason),
        Probe::Git { path, reason } => (4, path.as_os_str(), reason),
        Probe::Instructions { path, reason } => (5, path.as_os_str(), reason),
    }
}
