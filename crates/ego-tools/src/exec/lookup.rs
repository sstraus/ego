//! Ordered PATH lookup and native executable checks.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// Resolve a launch target, anchoring relative PATH entries at the spawn cwd.
/// Windows tries the exact name before its PATHEXT suffixes in each directory.
pub(super) fn resolve_candidates(
    program: &OsStr,
    cwd: &Path,
    path_env: Option<&OsStr>,
    windows_extensions: Option<&str>,
) -> Option<PathBuf> {
    let path = Path::new(program);
    if program.is_empty() {
        return None;
    }
    if path.is_absolute() || path.components().count() > 1 {
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        return executable_candidate(candidate, windows_extensions);
    }
    path_candidates(program, path_env, Some(cwd))
        .find_map(|candidate| executable_candidate(candidate, windows_extensions))
}

fn executable_candidate(candidate: PathBuf, windows_extensions: Option<&str>) -> Option<PathBuf> {
    if is_executable(&candidate) {
        return Some(candidate);
    }
    if candidate.extension().is_some() {
        return None;
    }
    windows_extensions?
        .split(';')
        .filter_map(|extension| extension.trim().strip_prefix('.'))
        .filter(|extension| !extension.is_empty() && !extension.contains(['/', '\\', ':']))
        .map(|extension| candidate.with_extension(extension))
        .find(|candidate| is_executable(candidate))
}

/// Locate the native TUIC CLI for a managed session.
pub fn tuic_binary(session: Option<&OsStr>, path: Option<&OsStr>) -> Option<PathBuf> {
    if !crate::host::managed(session) {
        return None;
    }
    let name = if cfg!(windows) { "tuic.exe" } else { "tuic" };
    std::path::absolute(find_executable_on_path(OsStr::new(name), path)?).ok()
}

/// Select the first executable with this exact name in PATH order.
pub fn find_executable_on_path(program: &OsStr, path: Option<&OsStr>) -> Option<PathBuf> {
    path_candidates(program, path, None).find(|candidate| is_executable(candidate))
}

/// Yield exact-name candidates in PATH order, including empty entries.
/// A supplied cwd anchors relative entries. Otherwise keep their spelling.
pub fn path_candidates<'a>(
    program: &'a OsStr,
    path: Option<&'a OsStr>,
    cwd: Option<&'a Path>,
) -> impl Iterator<Item = PathBuf> + 'a {
    path.into_iter()
        .flat_map(std::env::split_paths)
        .map(move |root| {
            if let Some(cwd) = cwd
                && !root.is_absolute()
            {
                return cwd.join(root).join(program);
            }
            root.join(program)
        })
}

/// Check for a regular file with at least one execute bit on Unix.
pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && has_execute_permission(&metadata))
}

/// Whether native file permissions allow execution (file type is checked separately).
pub fn has_execute_permission(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        true
    }
}
