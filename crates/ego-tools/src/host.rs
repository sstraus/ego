//! Terminal-manager session detection.

use std::ffi::{OsStr, OsString};

/// Read the marker supplied to children by the terminal manager.
pub fn session_marker() -> Option<OsString> {
    std::env::var_os("TUIC_SESSION")
}

/// Whether the session marker identifies a managed process.
pub fn managed(marker: Option<&OsStr>) -> bool {
    marker.is_some_and(|session| !session.is_empty())
}
