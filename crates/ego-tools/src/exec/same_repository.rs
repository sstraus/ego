//! The checkouts that share the workspace's git repository.
//!
//! One repository is one workspace: the main checkout, every linked worktree
//! and the common git directory. Membership comes only from validated git
//! metadata (`commondir`, `worktrees/<id>/gitdir` and the `.git` file that
//! points back), never from a path name.

use std::path::{Path, PathBuf};

use ego_core::permit::CanonPath;

/// Canonical roots of the repository that contains `workspace`, the
/// workspace's own checkout included. Empty outside a git working tree or when
/// the metadata is not self-consistent; an inconsistent entry is skipped, so a
/// foreign or forged pointer never widens the set. A root that would contain
/// the home directory or `/etc/ego` is skipped, as `admit_roots` does for
/// configured roots. Cheap enough to call again before each spawn.
pub fn same_repository_roots(workspace: &Path) -> Vec<CanonPath> {
    let Ok((git, _)) = super::adaptive::git_roots(workspace) else {
        return Vec::new();
    };
    let Some(common) = git.get(1) else {
        return Vec::new();
    };
    let mut roots = vec![common.clone()];
    if common.file_name().is_some_and(|name| name == ".git")
        && let Some(checkout) = common.parent()
    {
        roots.push(checkout.to_path_buf());
    }
    if let Ok(entries) = std::fs::read_dir(common.join("worktrees")) {
        roots.extend(entries.flatten().filter_map(|entry| linked(&entry.path())));
    }
    roots.sort();
    roots.dedup();
    let home = crate::paths::user_home().ok();
    roots
        .into_iter()
        .filter(|root| {
            !home.as_ref().is_some_and(|home| home.starts_with(root))
                && !Path::new("/etc/ego").starts_with(root)
        })
        .map(CanonPath::new)
        .collect()
}

/// Resolve/intersect launch ceilings. A saved canonical root may not be retargeted.
pub fn intersect_write_scopes(
    workspace: &Path,
    launch: Option<&Path>,
    saved: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let resolve = |path: &Path| -> Result<PathBuf, String> {
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            workspace.join(path)
        };
        let canonical = std::fs::canonicalize(&path)
            .map_err(|error| format!("cannot resolve write scope {}: {error}", path.display()))?;
        if !canonical.is_dir() {
            return Err("write scope must be an existing directory".into());
        }
        Ok(canonical)
    };
    let launch = launch.map(resolve).transpose()?;
    let saved = saved
        .map(|path| -> Result<PathBuf, String> {
            let actual = resolve(path)?;
            if actual != path {
                return Err("saved write scope changed its canonical target".into());
            }
            Ok(actual)
        })
        .transpose()?;
    match (launch, saved) {
        (Some(a), Some(b)) if a.starts_with(&b) => Ok(Some(a)),
        (Some(a), Some(b)) if b.starts_with(&a) => Ok(Some(b)),
        (Some(_), Some(_)) => Err("launch and session write scopes do not intersect".into()),
        (a, b) => Ok(a.or(b)),
    }
}

/// Bind the immutable source ceiling to validated Git metadata, without granting authority.
pub fn scoped_confinement(
    policy: ego_core::permit::RunConfinement,
    root: Option<&Path>,
) -> Result<ego_core::permit::RunConfinement, String> {
    let Some(root) = intersect_write_scopes(policy.workspace().as_path(), root, None)? else {
        return Ok(policy);
    };
    if policy.level() == ego_core::permit::Confinement::Off {
        return Err("--write-scope requires an enforcing sandbox; sandbox off cannot contain command writes".into());
    }
    if !root.starts_with(policy.workspace().as_path()) {
        return Err("write scope must be inside the selected workspace directory".into());
    }
    let common = super::adaptive::git_roots(policy.workspace().as_path())
        .ok()
        .and_then(|(roots, _)| roots.get(1).cloned())
        .map(CanonPath::new);
    Ok(policy.with_write_scope(ego_core::permit::WriteScope::new(
        CanonPath::new(root),
        common,
    )))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn validate_scope_exceptions(
    policy: &ego_core::permit::RunConfinement,
    roots: &[CanonPath],
) -> Result<(), ego_core::permit::ProcessError> {
    let Some(scope) = policy.write_scope() else {
        return Ok(());
    };
    let checkouts = same_repository_roots(policy.workspace().as_path());
    for checkout in checkouts.iter().chain(std::iter::once(policy.workspace())) {
        if !scope.allows(checkout)
            && roots.iter().any(|root| {
                !scope.allows(root) && (checkout.is_or_under(root) || root.is_or_under(checkout))
            })
        {
            return Err(ego_core::permit::ProcessError::Backend(format!(
                "runtime write exception exposes checkout {checkout} outside write scope"
            )));
        }
    }
    Ok(())
}

/// The checkout of one `worktrees/<id>` entry, only when its back pointer and
/// the checkout's `.git` file name each other.
fn linked(entry: &Path) -> Option<PathBuf> {
    let entry = std::fs::canonicalize(entry).ok()?;
    let marker = std::fs::canonicalize(entry_gitdir(&entry)?).ok()?;
    let text = std::fs::read_to_string(&marker).ok()?;
    let pointed = std::fs::canonicalize(text.trim().strip_prefix("gitdir: ")?).ok()?;
    (pointed == entry).then(|| marker.parent().map(Path::to_path_buf))?
}

fn entry_gitdir(entry: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(entry.join("gitdir")).ok()?;
    Some(PathBuf::from(text.trim())).filter(|path| path.is_absolute())
}

#[cfg(test)]
#[path = "same_repository_tests.rs"]
mod tests;
