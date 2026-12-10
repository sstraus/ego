//! Private filesystem state with equivalent Unix modes and Windows DACLs.

use std::fs;
use std::io;
use std::path::Path;

/// Open each parent relative to its predecessor; return the pinned parent
/// and the still-unopened leaf. The root itself is represented by `.`.
pub(crate) fn walk_no_links(path: &Path) -> io::Result<(fs::File, &Path)> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, openat};
        use std::path::Component;
        let mut parts = path.components().peekable();
        if parts.next() != Some(Component::RootDir) {
            return Err(io::Error::other("no-link path must be absolute"));
        }
        let mut directory = fs::File::open("/")?;
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(io::Error::other("no-link path must be normalized"));
            };
            if parts.peek().is_none() {
                return Ok((directory, Path::new(name)));
            }
            // Linux can pin an execute-only directory without reading it.
            #[cfg(target_os = "linux")]
            let access = OFlags::PATH;
            #[cfg(target_os = "macos")]
            let access = OFlags::from_bits_retain(nix::libc::O_EVTONLY as u32);
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let access = OFlags::RDONLY;
            directory = openat(
                &directory,
                Path::new(name),
                access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(|error| {
                io::Error::from(if error == rustix::io::Errno::NOTDIR {
                    rustix::io::Errno::LOOP
                } else {
                    error
                })
            })?
            .into();
        }
        Ok((directory, Path::new(".")))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "race-safe no-link path access is unsupported on this platform",
        ))
    }
}

pub(crate) fn open_no_links(path: &Path) -> io::Result<fs::File> {
    let (directory, leaf) = walk_no_links(path)?;
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, openat};
        openat(
            &directory,
            leaf,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map(fs::File::from)
        .map_err(io::Error::from)
    }
    #[cfg(not(unix))]
    {
        let _ = (directory, leaf);
        unreachable!("non-Unix walk returns unsupported")
    }
}

/// Exclusively create a private file; callers choose whether it is readable.
pub(crate) fn create_private_file(path: &Path, read: bool) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(read).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(PrivatePathKind::File.unix_mode());
    }
    let file = options.open(path)?;
    if let Err(error) = harden_private_path(path, PrivatePathKind::File) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(file)
}

/// The filesystem object whose private policy is being applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivatePathKind {
    /// A regular file, equivalent to Unix mode `0600`.
    File,
    /// A directory, equivalent to Unix mode `0700` and inherited by children.
    Directory,
}

#[cfg(unix)]
impl PrivatePathKind {
    pub(crate) const fn unix_mode(self) -> u32 {
        match self {
            Self::File => 0o600,
            Self::Directory => 0o700,
        }
    }
}

/// Restrict a file or directory to the current operating-system user.
pub fn harden_private_path(path: &Path, kind: PrivatePathKind) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        fs::set_permissions(path, fs::Permissions::from_mode(kind.unix_mode()))
    }

    #[cfg(windows)]
    {
        use windows_permissions::Sid;
        use windows_permissions::constants::{SeObjectType, SecurityInformation};
        use windows_permissions::utilities::current_process_sid;
        use windows_permissions::wrappers::SetNamedSecurityInfo;

        let sid = current_process_sid().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("failed to obtain the current Windows user SID: {error}"),
            )
        })?;
        let descriptor = owner_only_descriptor(&sid, kind)?;
        let dacl = descriptor.dacl().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "the owner-only Windows security descriptor has no DACL",
            )
        })?;
        SetNamedSecurityInfo(
            path.as_os_str(),
            SeObjectType::SE_FILE_OBJECT,
            SecurityInformation::Dacl | SecurityInformation::ProtectedDacl,
            None::<&Sid>,
            None::<&Sid>,
            Some(dacl),
            None,
        )
    }
}

/// Build the owner-only DACL shared by path and handle hardening.
#[cfg(windows)]
pub(crate) fn owner_only_descriptor(
    sid: &impl std::fmt::Display,
    kind: PrivatePathKind,
) -> io::Result<windows_permissions::LocalBox<windows_permissions::SecurityDescriptor>> {
    let inheritance = match kind {
        PrivatePathKind::File => "",
        PrivatePathKind::Directory => "OICI",
    };
    format!("D:P(A;{inheritance};FA;;;{sid})")
        .parse()
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to build an owner-only Windows DACL: {error}"),
            )
        })
}

/// The one ACE of the owner-only DACL, as the SDDL writer prints it.
///
/// The writer prints well-known accounts as aliases (`LA` for the built-in
/// Administrator), so comparing against a hand-built SID string fails for
/// those accounts. Rendering the expected entry through the same writer keeps
/// both sides in one spelling.
#[cfg(windows)]
pub fn owner_only_entry(sid: &impl std::fmt::Display, kind: PrivatePathKind) -> io::Result<String> {
    let expected = owner_only_descriptor(sid, kind)?
        .as_sddl()?
        .to_string_lossy()
        .into_owned();
    expected
        .find('(')
        .map(|start| expected[start..].to_owned())
        .ok_or_else(|| private_error("the expected Windows DACL has no entry"))
}

/// Refuse a path unless its leaf meets the private filesystem policy.
///
/// This validates the current leaf. A caller that keeps using an open file
/// should validate that handle to bind the checks to the file it uses.
pub fn validate_private_path(path: &Path, kind: PrivatePathKind) -> io::Result<()> {
    #[cfg(unix)]
    {
        validate_private_metadata(
            &fs::symlink_metadata(path)?,
            kind,
            nix::unistd::geteuid().as_raw(),
        )
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;

        const READ_CONTROL: u32 = 0x0002_0000;
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;

        let file = fs::OpenOptions::new()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
            .open(path)?;
        validate_private_handle(&file, kind)
    }
}

/// Restrict an already-open filesystem object to the current user.
#[cfg(unix)]
pub(crate) fn harden_private_handle(file: &fs::File, kind: PrivatePathKind) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    file.set_permissions(fs::Permissions::from_mode(kind.unix_mode()))
}

/// Restrict an already-open filesystem object to the current user.
#[cfg(windows)]
pub(crate) fn harden_private_handle(file: &mut fs::File, kind: PrivatePathKind) -> io::Result<()> {
    use windows_permissions::Sid;
    use windows_permissions::constants::{SeObjectType, SecurityInformation};
    use windows_permissions::utilities::current_process_sid;
    use windows_permissions::wrappers::SetSecurityInfo;

    let invalid = || private_error("private log handle is not owner-only");
    let sid = current_process_sid()?;
    let descriptor = owner_only_descriptor(&sid, kind).map_err(|_| invalid())?;
    SetSecurityInfo(
        file,
        SeObjectType::SE_FILE_OBJECT,
        SecurityInformation::Dacl | SecurityInformation::ProtectedDacl,
        None::<&Sid>,
        None::<&Sid>,
        Some(descriptor.dacl().ok_or_else(invalid)?),
        None,
    )
}

#[cfg(unix)]
pub(crate) fn validate_private_handle(file: &fs::File, kind: PrivatePathKind) -> io::Result<()> {
    validate_private_metadata(&file.metadata()?, kind, nix::unistd::geteuid().as_raw())
}

#[cfg(unix)]
fn has_private_mode(mode: u32, kind: PrivatePathKind) -> bool {
    mode & 0o777 == kind.unix_mode()
}

#[cfg(unix)]
fn validate_private_metadata(
    metadata: &fs::Metadata,
    kind: PrivatePathKind,
    expected_uid: u32,
) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let expected_type = match kind {
        PrivatePathKind::File => metadata.is_file(),
        PrivatePathKind::Directory => metadata.is_dir(),
    };
    if !expected_type {
        return Err(private_error(
            "the private path has an unexpected file type",
        ));
    }
    if metadata.uid() != expected_uid {
        return Err(private_error(
            "the private path is not owned by the current user",
        ));
    }
    if kind == PrivatePathKind::File && metadata.nlink() > 1 {
        return Err(private_error(
            "the private file has more than one hard link",
        ));
    }
    if !has_private_mode(metadata.mode(), kind) {
        return Err(private_error("the private path mode is not owner-only"));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn validate_private_handle(file: &fs::File, kind: PrivatePathKind) -> io::Result<()> {
    use windows_permissions::constants::{SeObjectType, SecurityInformation};
    use windows_permissions::utilities::current_process_sid;
    use windows_permissions::wrappers::GetSecurityInfo;

    const REPARSE_POINT: u64 = 0x400;
    let info = winapi_util::file::information(file)?;
    let metadata = file.metadata()?;
    let expected_type = match kind {
        PrivatePathKind::File => metadata.is_file(),
        PrivatePathKind::Directory => metadata.is_dir(),
    };
    if !expected_type || info.file_attributes() & REPARSE_POINT != 0 {
        return Err(private_error(
            "the private path has an unexpected file type",
        ));
    }
    if kind == PrivatePathKind::File && info.number_of_links() != 1 {
        return Err(private_error(
            "the private file does not have exactly one hard link",
        ));
    }

    let descriptor = GetSecurityInfo(
        file,
        SeObjectType::SE_FILE_OBJECT,
        SecurityInformation::Dacl,
    )?;
    let dacl = descriptor
        .dacl()
        .ok_or_else(|| private_error("the private path has no Windows DACL"))?;
    let sddl = descriptor.as_sddl()?.to_string_lossy().into_owned();
    let expected_entry = owner_only_entry(&current_process_sid()?, kind)?;
    if sddl.starts_with("D:P") && dacl.len() == 1 && sddl.ends_with(&expected_entry) {
        return Ok(());
    }
    Err(private_error(
        "the private path Windows DACL is not owner-only",
    ))
}

#[cfg(any(unix, windows))]
fn private_error(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;

    // Catches: treating owner-only mode as sufficient even when the owner differs.
    #[cfg(unix)]
    #[test]
    fn private_metadata_rejects_an_unexpected_owner_even_with_private_mode() {
        use std::os::unix::fs::MetadataExt as _;

        let file = tempfile::NamedTempFile::new().unwrap();
        let kind = PrivatePathKind::File;
        harden_private_handle(file.as_file(), kind).unwrap();
        let metadata = file.as_file().metadata().unwrap();
        validate_private_metadata(&metadata, kind, metadata.uid()).unwrap();

        let error = validate_private_metadata(&metadata, kind, metadata.uid() ^ 1).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            error.to_string(),
            "the private path is not owned by the current user"
        );
    }

    // Catches: the private-path check accepting a regular file with another hard link.
    #[test]
    fn private_path_rejects_multiply_linked_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("private");
        std::fs::write(&path, "test record").unwrap();
        harden_private_path(&path, PrivatePathKind::File).unwrap();
        validate_private_path(&path, PrivatePathKind::File).unwrap();
        std::fs::hard_link(&path, root.path().join("alias")).unwrap();

        assert_eq!(
            validate_private_path(&path, PrivatePathKind::File)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
