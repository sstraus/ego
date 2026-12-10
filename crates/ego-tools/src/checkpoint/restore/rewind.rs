//! Checkpoint previews for a fresh or interrupted rewind.

use super::{Inspection, ObservedFile, restore_preview};
use crate::checkpoint::{HistoryEntry, Repository, RewindPreview, error, git};
use std::io;
use std::path::Path;

impl Repository {
    pub(in crate::checkpoint) fn preview_rewind(
        &self,
        checkpoints: &[&str],
        history: &[HistoryEntry],
    ) -> io::Result<RewindPreview> {
        let Some(&newest) = checkpoints.first() else {
            return Ok(RewindPreview {
                completed: Vec::new(),
                pending: None,
            });
        };
        let Inspection {
            preview,
            current,
            checked,
            ..
        } = self.inspect(newest)?;
        let restored = if checked {
            self.restored_through(newest, &preview.path, current.as_ref(), history)?
        } else {
            None
        };
        let Some(index) =
            restored.and_then(|restored| checkpoints.iter().position(|id| *id == restored))
        else {
            return Ok(RewindPreview {
                completed: Vec::new(),
                pending: Some(preview),
            });
        };
        let mut previews = Vec::new();
        for &id in &checkpoints[..=index] {
            let record = self.record(id)?;
            if record.path != preview.path || record.restoration {
                return Err(error("rewind checkpoints must be writes to the same file"));
            }
            let mut completed = restore_preview(id, record.path, record.existed);
            completed.already_original = true;
            completed.conflict = false;
            previews.push(completed);
        }
        let pending = checkpoints
            .get(index + 1)
            .map(|id| self.preview(id))
            .transpose()?;
        Ok(RewindPreview {
            completed: previews,
            pending,
        })
    }

    fn restored_through(
        &self,
        newest: &str,
        path: &Path,
        current: Option<&ObservedFile>,
        history: &[HistoryEntry],
    ) -> io::Result<Option<String>> {
        // A restore records intent before publication. A replacement must
        // match its live postimage. For an erase, a checked absent path has
        // reached the desired state, regardless of who removed the file.
        let restorations = history
            .iter()
            .take_while(|entry| entry.checkpoint != newest)
            .filter(|entry| entry.restoration && entry.path == path);
        for entry in restorations {
            let id = &entry.checkpoint;
            let record = self.record(id)?;
            match current {
                None => {
                    return Ok(record
                        .restores
                        .filter(|_| record.postimage_identity.is_none()));
                }
                Some(file)
                    if record.postimage_identity.as_ref() == Some(&file.version.identity)
                        && record.mode == file.version.mode
                        && file.bytes
                            == git(&self.root, &["show", &format!("{id}:after")], &[])? =>
                {
                    return Ok(record.restores);
                }
                Some(_) => {}
            }
        }
        Ok(None)
    }
}
