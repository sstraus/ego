//! Handle-based Windows image observation; unavailable identities stay incomplete.

use std::fs::{File, Metadata, OpenOptions};
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use ::windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
};
use ego_core::permit::analysis::IdentityFailure;

pub(super) fn open(path: &Path) -> Result<File, IdentityFailure> {
    // Pin the opened image against writes and deletion while it is observed.
    // Canonicalization belongs to the caller; a substituted reparse leaf is
    // opened itself, not followed, and rejected below.
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map_err(|_| IdentityFailure::Read)?;
    reject_reparse(&file.metadata().map_err(|_| IdentityFailure::Read)?)?;
    Ok(file)
}

fn reject_reparse(metadata: &Metadata) -> Result<(), IdentityFailure> {
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(IdentityFailure::Read);
    }
    Ok(())
}

pub(super) fn stamp(file: &File) -> Result<Vec<u8>, IdentityFailure> {
    let info =
        winapi_util::file::information(file).map_err(|_| IdentityFailure::UnsupportedPlatform)?;
    // The safe wrapper exposes the 64-bit file index, not ReFS's 128-bit ID.
    // Its filesystem limitation is recorded in docs/design-limits.md.
    let mut bytes = b"windows-file-index-v1".to_vec();
    for value in [
        info.volume_serial_number(),
        info.file_index(),
        info.file_size(),
        info.file_attributes(),
        info.creation_time()
            .ok_or(IdentityFailure::UnsupportedPlatform)?,
        info.last_write_time()
            .ok_or(IdentityFailure::UnsupportedPlatform)?,
    ] {
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    // Access time may change merely by reading; it is not image authority.
    Ok(bytes)
}
