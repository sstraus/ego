//! Protected control paths and exact owner maintenance candidates.
//!
//! The exec sandbox refuses the same names for its own writes
//! (`ego-tools/src/exec/adaptive_floor.rs`), so a file tool never writes what
//! a command of the same run could not. The Git control names below are the one
//! list both floors derive from.

use super::CanonPath;
use crate::instruction_files::{self, AGENT_HOMES};
use std::path::Component;

/// Git control entries: they run or steer code the next time Git runs.
pub const GIT_CONTROLS: [&str; 6] = [
    "config",
    "config.worktree",
    "hooks",
    "commondir",
    "gitdir",
    "info/attributes",
];

/// Only an exact regular or creatable file can reach an owner maintenance
/// question. Directories, special files and unresolved parents are never roots
/// for this exception. Prepared paths are canonical; admission rechecks identity.
pub(crate) fn is_maintenance_file(path: &CanonPath) -> bool {
    if !is_control_path(path) {
        return false;
    }
    match std::fs::symlink_metadata(path.as_path()) {
        Ok(metadata) => metadata.is_file(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            path.as_path().parent().is_some_and(std::path::Path::is_dir)
        }
        Err(_) => false,
    }
}

/// True for a Git control entry, an agent instruction file or an operator
/// instruction file, wherever it sits. Names match case-insensitively: the
/// usual macOS filesystem treats case variants as one file.
pub(crate) fn is_control_path(path: &CanonPath) -> bool {
    let parts = lowered(path);
    let operator = parts
        .iter()
        .position(|part| AGENT_HOMES.contains(&part.as_str()));
    operator.is_some_and(|at| parts[at + 1..].iter().any(|part| part.ends_with(".md")))
        || is_reserved(&parts, path)
}

/// The directory one owner approval may cover for skill maintenance: the
/// canonical `<home>/.codex/skills` or `<home>/.claude/skills` that holds the
/// exact maintenance file `path`. Agent instruction files and Git controls
/// keep their exact-file question, and so does every path whose skills
/// directory, or any directory on the way to it, is a symlink.
pub(crate) fn skills_scope(path: &CanonPath, home: &CanonPath) -> Option<CanonPath> {
    let file = path.as_path();
    if !file.is_absolute()
        || !file.components().all(|part| {
            matches!(
                part,
                Component::Prefix(_) | Component::RootDir | Component::Normal(_)
            )
        })
        || !is_maintenance_file(path)
        || is_reserved(&lowered(path), path)
    {
        return None;
    }
    let parent = file.parent()?;
    if !std::fs::canonicalize(parent).is_ok_and(|actual| actual == parent) {
        return None;
    }
    AGENT_HOMES
        .iter()
        .copied()
        .filter(|base| skills_home(base))
        .map(|base| home.as_path().join(base).join("skills"))
        .find(|dir| file.starts_with(dir) && file != dir)
        .filter(|dir| {
            std::fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.is_dir())
                && std::fs::canonicalize(dir).is_ok_and(|actual| actual == *dir)
        })
        .map(CanonPath::new)
}

/// A root named `.codex/skills` or `.claude/skills`, compared without case.
pub fn is_skills_root(root: &CanonPath) -> bool {
    matches!(
        lowered(root).as_slice(),
        [.., base, last] if skills_home(base) && last == "skills"
    )
}

/// A skills root never covers a write to an agent instruction file or a Git
/// control below it: those keep their own exact owner question. Restrictive
/// only, so the name alone decides.
pub(crate) fn skills_root_withholds(root: &CanonPath, path: &CanonPath) -> bool {
    is_skills_root(root) && is_reserved(&lowered(path), path)
}

fn skills_home(name: &str) -> bool {
    AGENT_HOMES.contains(&name) && name != ".claude-private"
}

fn lowered(path: &CanonPath) -> Vec<String> {
    path.as_path()
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

/// An agent instruction file or a Git control entry: never covered by a
/// directory approval.
fn is_reserved(parts: &[String], path: &CanonPath) -> bool {
    if parts.iter().any(|part| instruction_files::is_name(part)) {
        return true;
    }
    let Some(git) = parts.iter().position(|part| part == ".git") else {
        return false;
    };
    let rest = &parts[git + 1..];
    if rest.is_empty() {
        // A `.git` file selects the repository; a directory is a new checkout.
        return !path.as_path().is_dir();
    }
    (0..rest.len()).any(|at| {
        let prefix_ok = match rest[..at].first().map(String::as_str) {
            None => true,
            Some("modules") => true,
            Some("worktrees") => at == 2,
            Some(_) => false,
        };
        prefix_ok
            && GIT_CONTROLS.iter().any(|control| {
                let names: Vec<&str> = control.split('/').collect();
                rest.get(at..at + names.len())
                    .is_some_and(|window| window.iter().map(String::as_str).eq(names))
            })
    })
}
