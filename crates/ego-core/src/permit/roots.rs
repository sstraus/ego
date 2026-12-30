//! Profile roots: extra canonical directories a profile opens to the run.
//!
//! The workspace stays the one boundary ego draws for itself. A profile may
//! widen it with named roots, each read-only or read-write, but only an
//! operator-owned layer can say so (`config::layer`) and only after
//! [`admit_roots`] has resolved every entry.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{CanonPath, PathResolver};

/// What a run may do under a root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RootAccess {
    Read,
    ReadWrite,
}

impl RootAccess {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::ReadWrite => "read-write",
        }
    }
}

/// One root as written in a profile: a path, before resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootCfg {
    pub path: PathBuf,
    pub access: RootAccess,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consent: Option<RootConsent>,
}

/// Identifies one terminal approval and its authoritative session journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootConsent {
    pub revision: crate::event::id::SessionId,
    pub session: crate::event::id::SessionId,
    pub store: PathBuf,
}

/// A permanent receipt is useful only while the exact configured revision exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermanentRootConsent {
    pub root: ProfileRoot,
    pub receipt: RootConsent,
}

/// One admitted root: canonical, and checked against the ceilings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileRoot {
    path: CanonPath,
    access: RootAccess,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<crate::config::Source>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ceiling_source: Option<String>,
    /// Set when ego derived the root itself instead of reading it from a config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    derived: Option<DerivedRoot>,
    /// An exact write root approved at the terminal, not an ordinary profile root.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    terminal_write: bool,
}

/// Why ego admitted a root nobody configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DerivedRoot {
    /// A checkout or git directory of the workspace's own repository.
    SameRepository,
}

impl DerivedRoot {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SameRepository => "same-repository",
        }
    }
}

// Provenance is diagnostic; authority identity remains path and access.
impl PartialEq for ProfileRoot {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path && self.access == other.access
    }
}
impl Eq for ProfileRoot {}
impl std::hash::Hash for ProfileRoot {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.path, state);
        std::hash::Hash::hash(&self.access, state);
    }
}

impl ProfileRoot {
    pub fn new(path: CanonPath, access: RootAccess) -> Self {
        Self {
            path,
            access,
            source: None,
            ceiling_source: None,
            derived: None,
            terminal_write: false,
        }
    }

    pub fn derived_from(mut self, derived: DerivedRoot) -> Self {
        self.derived = Some(derived);
        self
    }

    pub fn derived(&self) -> Option<DerivedRoot> {
        self.derived
    }

    pub fn with_provenance(
        mut self,
        source: Option<crate::config::Source>,
        ceiling_source: Option<String>,
    ) -> Self {
        self.source = source;
        self.ceiling_source = ceiling_source;
        self
    }

    pub fn source(&self) -> Option<crate::config::Source> {
        self.source
    }
    pub fn ceiling_source(&self) -> Option<&str> {
        self.ceiling_source.as_deref()
    }

    pub fn path(&self) -> &CanonPath {
        &self.path
    }

    pub fn access(&self) -> RootAccess {
        self.access
    }

    /// Mark a root whose exact scope was approved by the terminal.
    pub fn with_terminal_write(mut self) -> Self {
        self.terminal_write = self.access == RootAccess::ReadWrite;
        self
    }

    pub fn terminal_write(&self) -> bool {
        self.terminal_write
    }

    /// A terminal control-file grant must never turn into directory authority
    /// when the approved file is replaced before admission or use.
    pub fn owner_write_target_is_current(&self) -> bool {
        self.access != RootAccess::ReadWrite
            || !super::write_floor::is_control_path(&self.path)
            || super::write_floor::is_maintenance_file(&self.path)
    }

    /// A read root inside writable authority subtracts that subtree. The
    /// workspace itself retains its built-in write authority, including when
    /// an equal read root also lies inside a broader writable profile root.
    /// A broad read root may contain a more specific writable root or workspace.
    pub fn restricts_writes(&self, workspace: &CanonPath, roots: &[ProfileRoot]) -> bool {
        self.access == RootAccess::Read
            && self.path != *workspace
            && (self.path.is_or_under(workspace)
                || roots.iter().any(|root| {
                    root.access == RootAccess::ReadWrite && self.path.is_or_under(&root.path)
                }))
    }
}

/// Why a profile's roots were refused at load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootsError {
    OutsideCeiling {
        path: CanonPath,
    },
    NotAbsolute {
        path: PathBuf,
    },
    Unresolvable {
        path: PathBuf,
        reason: String,
    },
    Overbroad {
        path: CanonPath,
        contains: &'static str,
    },
}

impl std::fmt::Display for RootsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RootsError::OutsideCeiling { path } => {
                write!(f, "extra root {path} exceeds the system roots ceiling")
            }
            RootsError::NotAbsolute { path } => write!(
                f,
                "profile root {} must be an absolute path or start with `~/`",
                path.display()
            ),
            RootsError::Unresolvable { path, reason } => {
                write!(
                    f,
                    "profile root {} cannot be resolved: {reason}",
                    path.display()
                )
            }
            RootsError::Overbroad { path, contains } => {
                write!(
                    f,
                    "profile root {path} is too broad: it contains {contains}"
                )
            }
        }
    }
}

impl std::error::Error for RootsError {}

/// Resolve and vet a profile's roots.
///
/// Ceilings are judged on the canonical path, so a symlink cannot smuggle a
/// broad directory past them. `home` and `/etc/ego` (the administrator's
/// ceiling directory) must stay outside every root: a root may not be, or
/// contain, either of them.
pub fn admit_roots(
    roots: &[RootCfg],
    home: &CanonPath,
    resolver: &dyn PathResolver,
) -> Result<Vec<ProfileRoot>, RootsError> {
    let admitted = roots
        .iter()
        .map(|root| {
            let expanded = expand_root_path(&root.path, home)?;
            let path = resolve_root(&expanded, root.access, resolver).map_err(|error| {
                RootsError::Unresolvable {
                    path: root.path.clone(),
                    reason: error.to_string(),
                }
            })?;
            for (protected, contains) in [
                (home.as_path(), "the home directory"),
                (
                    Path::new(ADMIN_DIR),
                    "the administrator's ceilings in /etc/ego",
                ),
            ] {
                if protected.starts_with(path.as_path()) {
                    return Err(RootsError::Overbroad { path, contains });
                }
            }
            Ok(ProfileRoot::new(path, root.access))
        })
        .collect::<Result<Vec<_>, RootsError>>()?;
    Ok(admitted)
}

/// The canonical target of a root.
///
/// A read-write root may name a file that does not exist yet (story 954-4d0a):
/// it is then the canonical parent plus the exact file name, and only when the
/// parent exists and is spelled canonically. A missing parent, or one that
/// resolves through a symlink alias, stays unresolvable, and so does every
/// read root: the grant never widens to the parent directory.
pub fn resolve_root(
    path: &Path,
    access: RootAccess,
    resolver: &dyn PathResolver,
) -> Result<CanonPath, crate::permit::FsError> {
    match resolver.canonicalize(path) {
        Err(crate::permit::FsError::NotFound { .. }) if access == RootAccess::ReadWrite => {
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(crate::permit::FsError::NotAFile {
                    path: CanonPath::new(path),
                });
            };
            let canonical = resolver.canonicalize(parent)?;
            if canonical.as_path() != parent {
                return Err(crate::permit::FsError::NotFound {
                    path: CanonPath::new(path),
                });
            }
            Ok(CanonPath::new(canonical.as_path().join(name)))
        }
        other => other,
    }
}

const ADMIN_DIR: &str = "/etc/ego";

/// Expand a home-relative root and reject paths without an absolute authority.
pub fn expand_root_path(path: &Path, home: &CanonPath) -> Result<PathBuf, RootsError> {
    if let Ok(rest) = path.strip_prefix("~") {
        return Ok(home.as_path().join(rest));
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Err(RootsError::NotAbsolute {
            path: path.to_path_buf(),
        })
    }
}

/// Canonical administrator bounds carried with native write policy. Each
/// independently declared layer must allow an external write; an empty layer
/// refuses all external writes. The workspace keeps its admitted authority.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RootCeilings(Vec<Vec<ProfileRoot>>);

impl RootCeilings {
    pub fn new(layers: Vec<Vec<ProfileRoot>>) -> Self {
        Self(layers)
    }

    pub fn is_unbounded(&self) -> bool {
        self.0.is_empty()
    }

    /// Combine restrictions without replacing any previously captured layer.
    pub fn intersect(mut self, other: Self) -> Self {
        for layer in other.0 {
            if !self.0.contains(&layer) {
                self.0.push(layer);
            }
        }
        self
    }

    pub(crate) fn allows_write(&self, path: &CanonPath, workspace: &CanonPath) -> bool {
        self.0
            .iter()
            .all(|bounds| root_within_ceiling(path, RootAccess::ReadWrite, bounds, workspace))
    }
}

fn root_within_ceiling(
    path: &CanonPath,
    access: RootAccess,
    bounds: &[ProfileRoot],
    workspace: &CanonPath,
) -> bool {
    if path.is_or_under(workspace) {
        return true;
    }
    let containing = bounds
        .iter()
        .filter(|bound| path.is_or_under(bound.path()))
        .max_by_key(|bound| bound.path().as_path().components().count());
    let access_allowed = containing
        .is_some_and(|bound| access == RootAccess::Read || bound.access() == RootAccess::ReadWrite);
    let covers_read_only = access == RootAccess::ReadWrite
        && bounds.iter().any(|bound| {
            bound.access() == RootAccess::Read
                && bound.path().is_or_under(path)
                && !bound.path().is_or_under(workspace)
        });
    access_allowed && !covers_read_only
}

/// Immutable source-write ceiling, independent of grants and permission mode.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteScope {
    root: CanonPath,
    common_git: Option<CanonPath>,
}

impl WriteScope {
    pub fn new(root: CanonPath, common_git: Option<CanonPath>) -> Self {
        Self { root, common_git }
    }

    pub fn root(&self) -> &CanonPath {
        &self.root
    }

    pub fn write_roots(&self) -> impl Iterator<Item = &CanonPath> {
        std::iter::once(&self.root).chain(self.common_git.iter())
    }

    pub fn allows(&self, path: &CanonPath) -> bool {
        self.write_roots().any(|root| path.is_or_under(root))
    }
}

/// Refuse extra canonical roots outside any independently declared system bound.
pub fn check_root_ceilings(
    roots: &[ProfileRoot],
    ceilings: &[Vec<RootCfg>],
    home: &CanonPath,
    workspace: &CanonPath,
    resolver: &dyn PathResolver,
) -> Result<(), RootsError> {
    for ceiling in ceilings {
        let allowed = admit_roots(ceiling, home, resolver)?;
        for root in roots {
            if !root_within_ceiling(root.path(), root.access(), &allowed, workspace) {
                return Err(RootsError::OutsideCeiling {
                    path: root.path().clone(),
                });
            }
        }
    }
    Ok(())
}
