use super::{FileIdentity, Preview, Record, Repository, error, file_mode, git};
use crate::fs::{PreparedReplacement, sync_directory};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

mod rewind;

#[derive(PartialEq, Eq)]
struct FileVersion {
    identity: FileIdentity,
    mode: u32,
    modified: Option<SystemTime>,
    size: u64,
}

impl FileVersion {
    fn of(file: &fs::File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(conflict());
        }

        Ok(Self {
            identity: FileIdentity::of(file, &metadata)?,
            mode: file_mode(&metadata),
            modified: metadata.modified().ok(),
            size: metadata.len(),
        })
    }
}

#[derive(PartialEq, Eq)]
struct ObservedFile {
    version: FileVersion,
    bytes: Vec<u8>,
}

impl ObservedFile {
    fn read(path: &Path) -> io::Result<Option<Self>> {
        let mut file = match open_target(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let version = FileVersion::of(&file)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;

        // Reopen the name to catch atomic saves during the read of the old inode.
        let current = open_target(path)?;
        if FileVersion::of(&current)? != version {
            return Err(conflict());
        }
        Ok(Some(Self { version, bytes }))
    }
}

pub(super) fn open_target(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A path changed into a FIFO must not make restore block on open.
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

struct Inspection {
    preview: Preview,
    before: Option<Vec<u8>>,
    current: Option<ObservedFile>,
    checked: bool,
}

impl Repository {
    pub(super) fn preview(&self, id: &str) -> io::Result<Preview> {
        Ok(self.inspect(id)?.preview)
    }

    pub(super) fn preview_chain(&self) -> io::Result<Vec<Preview>> {
        let records = self
            .ids()?
            .into_iter()
            .map(|id| self.record(&id).map(|record| (id, record)))
            .collect::<io::Result<Vec<_>>>()?;
        let restored: HashSet<_> = records
            .iter()
            .filter(|(_, record)| record.restoration)
            .filter_map(|(_, record)| {
                Some((record.path.as_path(), record.postimage_identity.as_ref()?))
            })
            .collect();
        let mut paths = HashMap::<_, Vec<_>>::new();
        for (index, (id, record)) in records
            .iter()
            .filter(|(_, row)| !row.restoration)
            .enumerate()
        {
            paths
                .entry(record.path.as_path())
                .or_default()
                .push((index, id, record));
        }
        let mut previews = Vec::new();
        for (path, records) in paths {
            // Grouping bounds live-file memory to one observation and avoids
            // mixing versions of the same path under external workspace edits.
            let (checked, current) = self.observe(path)?;
            for (index, id, record) in records {
                let (preview, _) =
                    self.compare(id, record, checked, current.as_ref(), |path, identity| {
                        Ok(restored.contains(&(path, identity)))
                    })?;
                previews.push((index, preview));
            }
        }
        previews.sort_unstable_by_key(|(index, _)| *index);
        Ok(previews.into_iter().map(|(_, preview)| preview).collect())
    }

    fn observe(&self, relative: &Path) -> io::Result<(bool, Option<ObservedFile>)> {
        match self.checked_path(relative) {
            Ok(path) => Ok((true, ObservedFile::read(&path)?)),
            Err(_) => Ok((false, None)),
        }
    }

    fn inspect(&self, id: &str) -> io::Result<Inspection> {
        let record = self.owned_record(id)?;
        let (checked, current) = self.observe(&record.path)?;
        let (preview, before) =
            self.compare(id, &record, checked, current.as_ref(), |path, identity| {
                self.owns_restored_identity(path, identity)
            })?;
        Ok(Inspection {
            preview,
            before,
            current,
            checked,
        })
    }

    fn compare(
        &self,
        id: &str,
        record: &Record,
        checked: bool,
        current: Option<&ObservedFile>,
        owns_restored_identity: impl FnOnce(&Path, &FileIdentity) -> io::Result<bool>,
    ) -> io::Result<(Preview, Option<Vec<u8>>)> {
        let read = |name| git(&self.root, &["show", &format!("{id}:{name}")], &[]);
        let before = record.existed.then_some(read("before")?);
        let after = read("after")?;
        let mode = record.mode;
        let mut preview = restore_preview(id, record.path.clone(), record.existed);
        if checked {
            preview.already_original = match &before {
                Some(bytes) => {
                    current.is_some_and(|file| &file.bytes == bytes && file.version.mode == mode)
                }
                None => current.is_none(),
            };
            let matches_postimage = match current {
                Some(file) if file.bytes == after && file.version.mode == mode => {
                    let identity = &file.version.identity;
                    record.postimage_identity.as_ref() == Some(identity)
                        || owns_restored_identity(&preview.path, identity)?
                }
                _ => false,
            };
            preview.conflict = !preview.already_original && !matches_postimage;
        }
        Ok((preview, before))
    }
}

fn restore_preview(id: &str, path: PathBuf, existed: bool) -> Preview {
    Preview {
        checkpoint: id.to_owned(),
        path,
        effect: if existed { "replace" } else { "delete" },
        conflict: true,
        already_original: false,
    }
}

fn conflict() -> io::Error {
    error(
        "external change conflicts with checkpoint; preserve or resolve it explicitly before restoring",
    )
}

pub(super) struct PreparedRestore {
    intent: String,
    relative: PathBuf,
    expected: ObservedFile,
    replacement: Option<PreparedReplacement>,
}

impl PreparedRestore {
    pub(super) fn prepare(
        repo: &Repository,
        checkpoint: &str,
    ) -> io::Result<(Preview, Option<Self>)> {
        let Inspection {
            preview,
            before,
            current,
            ..
        } = repo.inspect(checkpoint)?;
        if preview.conflict {
            return Err(conflict());
        }
        if preview.already_original {
            return Ok((preview, None));
        }

        let expected = current.ok_or_else(conflict)?;
        let path = repo.checked_path(&preview.path)?;
        let replacement = before
            .as_deref()
            .map(|before| PreparedReplacement::new(&path, before))
            .transpose()?;
        let staged = replacement
            .as_ref()
            .map(|replacement| FileVersion::of(replacement.file()))
            .transpose()?;
        let relative = preview.path.clone();
        let record = Record {
            path: relative.clone(),
            existed: true,
            mode: staged
                .as_ref()
                .map_or(expected.version.mode, |file| file.mode),
            preimage_identity: Some(expected.version.identity.clone()),
            postimage_identity: staged.map(|file| file.identity),
            restoration: true,
            restores: Some(checkpoint.to_owned()),
        };
        let intent = repo.save(
            &record,
            &expected.bytes,
            before.as_deref().unwrap_or_default(),
        )?;
        Ok((
            preview,
            Some(Self {
                intent,
                relative,
                expected,
                replacement,
            }),
        ))
    }

    pub(super) fn commit(self, repo: &Repository) -> io::Result<()> {
        let checked = repo.checked_path(&self.relative).and_then(|path| {
            // Rename and unlink do not compare versions. A writer can still
            // race after this observation.
            if ObservedFile::read(&path)?.as_ref() != Some(&self.expected) {
                return Err(conflict());
            }
            Ok(path)
        });
        // A refused final check proves that no mutation ran. Keep the intent
        // for publication errors, which can occur after the mutation.
        let path = checked.map_err(|refusal| match repo.withdraw_restore(&self.intent) {
            Ok(()) => refusal,
            Err(rollback) => error(format!(
                "{refusal}. Failed to withdraw refused restoration {}: {rollback}",
                self.intent
            )),
        })?;
        match self.replacement {
            Some(replacement) => replacement.commit(),
            None => {
                fs::remove_file(&path)?;
                sync_directory(path.parent().expect("checked parent"))
            }
        }
    }
}

#[cfg(test)]
mod tests;
