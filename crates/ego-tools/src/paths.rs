//! Process-owned resolution of the user home and Ego's state directory.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum UserHomeError {
    Missing,
    Invalid(PathBuf, io::Error),
}

impl std::fmt::Display for UserHomeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => {
                #[cfg(windows)]
                return f.write_str("neither HOME nor USERPROFILE is set");
                #[cfg(not(windows))]
                return f.write_str("HOME is not set");
            }
            Self::Invalid(path, error) => {
                write!(f, "cannot resolve user home {}: {error}", path.display())
            }
        }
    }
}

impl std::error::Error for UserHomeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Missing => None,
            Self::Invalid(_, error) => Some(error),
        }
    }
}

/// Canonical identity of the existing user home directory.
/// Windows falls back to USERPROFILE only when HOME is unset or empty.
pub fn user_home() -> Result<PathBuf, UserHomeError> {
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty());
    #[cfg(windows)]
    let home = home.or_else(|| std::env::var_os("USERPROFILE"));
    resolve_home(home)
}

fn resolve_home(home: Option<OsString>) -> Result<PathBuf, UserHomeError> {
    let path: PathBuf = home
        .filter(|value| !value.is_empty())
        .ok_or(UserHomeError::Missing)?
        .into();
    let resolve = || {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an absolute path",
            ));
        }
        let canonical = std::fs::canonicalize(&path)?;
        if !std::fs::metadata(&canonical)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "expected a directory",
            ));
        }
        Ok(canonical)
    };
    resolve().map_err(|error| UserHomeError::Invalid(path, error))
}

/// Read the native EGO_HOME override, or use .ego under the resolved user home.
pub fn ego_home() -> Option<PathBuf> {
    std::env::var_os("EGO_HOME")
        .map(PathBuf::from)
        .or_else(|| user_home().ok().map(|home| default_ego_home(&home)))
}

/// Accept the already-resolved home when the caller uses its filesystem identity.
#[cfg(target_os = "macos")]
pub(crate) fn ego_home_from(home: &Path) -> PathBuf {
    std::env::var_os("EGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| default_ego_home(home))
}

fn default_ego_home(home: &Path) -> PathBuf {
    home.join(".ego")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_resolution_distinguishes_missing_invalid_and_canonical_directory() {
        let home = tempfile::tempdir().unwrap();
        let sub = home.path().join("child");
        std::fs::create_dir(&sub).unwrap();
        let path = sub.join("..");
        assert_eq!(
            resolve_home(Some(path.into())).unwrap(),
            home.path().canonicalize().unwrap()
        );
        assert!(matches!(resolve_home(None), Err(UserHomeError::Missing)));
        assert!(matches!(
            resolve_home(Some(home.path().join("absent").into())),
            Err(UserHomeError::Invalid(_, _))
        ));
        assert!(matches!(
            resolve_home(Some(".".into())),
            Err(UserHomeError::Invalid(_, _))
        ));
    }
}
