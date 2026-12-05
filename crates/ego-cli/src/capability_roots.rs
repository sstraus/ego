//! Shared, highest-precedence-first filesystem roots for skills and commands.

use std::{
    io,
    path::{Path, PathBuf},
};

use ego_core::event::skill::SkillSourceAuthority;
use ego_core::skill::SkillSourceFamily;

#[derive(Clone, Debug)]
pub(crate) struct CapabilityRoot {
    pub(crate) source: SkillSourceAuthority,
    pub(crate) path: PathBuf,
    /// The other agent format that owns this root; `None` for ego's own roots.
    pub(crate) family: Option<SkillSourceFamily>,
}

/// The family a `.NAMESPACE/skills` or `.NAMESPACE/commands` root belongs to.
fn namespace_family(namespace: &str) -> Option<SkillSourceFamily> {
    match namespace {
        ".agents" => Some(SkillSourceFamily::Agents),
        ".claude" => Some(SkillSourceFamily::Claude),
        ".codex" => Some(SkillSourceFamily::Codex),
        ".github" => Some(SkillSourceFamily::Github),
        _ => None,
    }
}

impl CapabilityRoot {
    pub(crate) fn canonical_skill_root(&self) -> io::Result<PathBuf> {
        let root = self.path.canonicalize()?;
        if self.source == SkillSourceAuthority::Project {
            let project = self
                .path
                .ancestors()
                .nth(2)
                .expect("project skill root has a namespace")
                .canonicalize()?;
            if !root.starts_with(&project) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "skill root resolves outside its project directory",
                ));
            }
        }
        Ok(root)
    }
}

/// Project roots are never inspected without trust. Walk only as far as the
/// nearest repository marker (a directory or worktree `.git` file).
/// Precedence: nearest project first, then user, then system.
pub(crate) fn discover_capability_roots(
    workspace: &Path,
    trusted_project: bool,
    system: &Path,
    ego_home: &Path,
    home: Option<&Path>,
    leaf: &str,
) -> Vec<CapabilityRoot> {
    let mut roots = Vec::new();
    if trusted_project {
        let boundary = workspace
            .ancestors()
            .find(|path| path.join(".git").exists());
        // A non-repository workspace has no authority over its ancestors.
        for directory in workspace.ancestors() {
            for namespace in if leaf == "commands" {
                &[".ego", ".agents", ".claude", ".opencode"][..]
            } else {
                &[".ego", ".agents", ".claude", ".codex", ".github"][..]
            } {
                roots.push(CapabilityRoot {
                    source: SkillSourceAuthority::Project,
                    path: directory.join(namespace).join(leaf),
                    family: namespace_family(namespace),
                });
            }
            if boundary.is_none() || Some(directory) == boundary {
                break;
            }
        }
    }
    roots.push(CapabilityRoot {
        source: SkillSourceAuthority::User,
        path: ego_home.join(leaf),
        family: None,
    });
    if let Some(home) = home {
        for namespace in [".agents", ".claude"] {
            roots.push(CapabilityRoot {
                source: SkillSourceAuthority::User,
                path: home.join(namespace).join(leaf),
                family: namespace_family(namespace),
            });
        }
    }
    if leaf == "commands"
        && let Some(home) = home
    {
        for namespace in [".opencode", ".config/opencode"] {
            roots.push(CapabilityRoot {
                source: SkillSourceAuthority::User,
                path: home.join(namespace).join(leaf),
                family: None,
            });
        }
    }
    roots.push(CapabilityRoot {
        source: SkillSourceAuthority::System,
        path: system.join(leaf),
        family: None,
    });
    roots
}

/// Add filesystem-backed foreign skill roots without importing foreign policy.
/// Plugin caches are intentionally not roots: installation does not mean enabled.
pub(crate) fn register_external_skill_roots(
    roots: &mut Vec<CapabilityRoot>,
    codex_home: Option<&Path>,
    claude_config: Option<&Path>,
    claude_managed: &Path,
    codex_managed: &Path,
) {
    let insertion = roots
        .iter()
        .position(|root| root.source == SkillSourceAuthority::System)
        .unwrap_or(roots.len());
    let mut external = Vec::new();
    if let Some(base) = codex_home {
        for suffix in ["skills", "skills/.system"] {
            external.push(CapabilityRoot {
                // Both caches are writable by the user, not machine policy.
                source: SkillSourceAuthority::User,
                path: base.join(suffix),
                family: Some(SkillSourceFamily::Codex),
            });
        }
    }
    if let Some(base) = claude_config {
        external.push(CapabilityRoot {
            source: SkillSourceAuthority::User,
            path: base.join("skills"),
            family: Some(SkillSourceFamily::Claude),
        });
    }
    for (path, family) in [
        (
            claude_managed.join(".claude/skills"),
            SkillSourceFamily::Claude,
        ),
        (codex_managed.join("skills"), SkillSourceFamily::Codex),
    ] {
        external.push(CapabilityRoot {
            source: SkillSourceAuthority::System,
            path,
            family: Some(family),
        });
    }
    external.retain(|candidate| !roots.iter().any(|root| root.path == candidate.path));
    roots.splice(insertion..insertion, external);
}

pub(crate) fn claude_managed_directory() -> PathBuf {
    if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/ClaudeCode")
    } else if cfg!(windows) {
        PathBuf::from(r"C:\Program Files\ClaudeCode")
    } else {
        PathBuf::from("/etc/claude-code")
    }
}

pub(crate) fn codex_managed_directory() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(r"C:\ProgramData\OpenAI\Codex")
    } else {
        PathBuf::from("/etc/codex")
    }
}

/// No cache scan can reproduce foreign enablement, account sync or host context.
/// Doctor reports these unsupported source classes even when no cache exists.
pub(crate) const UNSUPPORTED_SKILL_SOURCES: &[(&str, &str)] = &[
    (
        "skills.plugins.claude",
        "Claude Code plugin skills are unsupported: enabled plugin roots, manifest skills paths, root SKILL.md and --plugin-dir require foreign enablement and namespace policy; installed caches are not admitted",
    ),
    (
        "skills.plugins.codex",
        "Codex plugin skills are unsupported: configured, bundled and remote plugin roots require foreign enablement and namespace policy; installed caches are not admitted",
    ),
    (
        "skills.dynamic",
        "Dynamic skill sources are unsupported: Claude additional-directory, worktree-origin and claude.ai synced skills; Codex remote environment roots and custom config-layer roots; install a reviewed standalone skill in an ego skill root",
    ),
];
