//! Shared names for rebuilding a Windows child environment without ambient credentials.

/// Platform startup values retained by cleared-environment Windows children.
/// The group supports native shell startup; individual necessity is not implied.
/// This is not permission to inherit arbitrary application or provider variables.
pub const WINDOWS_PLATFORM_ENV: &[&str] = &[
    "SYSTEMROOT",
    "WINDIR",
    "SystemDrive",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "LOCALAPPDATA",
    "APPDATA",
    "PSModulePath",
    "COMSPEC",
];
