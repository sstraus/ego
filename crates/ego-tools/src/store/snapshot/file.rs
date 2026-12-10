//! Private checkpoint persistence and exact log-prefix verification.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;

use ego_core::event::id::{Seq, SessionId};
use ego_core::state::SessionState;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest as _, Sha256};

use crate::privacy::{PrivatePathKind, validate_private_path};

use super::{SNAPSHOT_VERSION, SnapshotRejection};

/// The persisted checkpoint with the log binding required for resume.
#[derive(Serialize, Deserialize)]
struct StoredSnapshot {
    v: u32,
    session: SessionId,
    source_seq: Seq,
    state: Box<RawValue>,
    log_end: usize,
    checksum: [u8; 32],
}

/// The exact persisted log prefix, before adding the snapshot state to its checksum.
#[derive(Default)]
pub(in crate::store) struct LogPrefix {
    hash: Sha256,
    pub end: usize,
}

impl LogPrefix {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut prefix = Self::default();
        prefix.extend(bytes);
        prefix
    }

    pub fn extend(&mut self, bytes: &[u8]) {
        self.hash.update(bytes);
        self.end += bytes.len();
    }

    pub fn extend_to(&mut self, log: &[u8]) {
        self.extend(&log[self.end..]);
    }

    pub fn append_line(&mut self, line: &[u8]) {
        self.extend(line);
        self.extend(b"\n");
    }

    fn checksum(&self, state: &RawValue) -> [u8; 32] {
        let mut hash = self.hash.clone();
        hash.update(state.get().as_bytes());
        hash.finalize().into()
    }
}

pub(in crate::store) fn encode(
    session: SessionId,
    state: &SessionState,
    prefix: &LogPrefix,
) -> serde_json::Result<Vec<u8>> {
    let state_json = serde_json::value::to_raw_value(state)?;
    serde_json::to_vec(&StoredSnapshot {
        v: SNAPSHOT_VERSION,
        session,
        source_seq: state.last_seq,
        log_end: prefix.end,
        checksum: prefix.checksum(&state_json),
        state: state_json,
    })
}

pub(in crate::store) struct SnapshotSeed {
    pub state: SessionState,
    pub prefix: LogPrefix,
}

pub(in crate::store) fn read_seed(
    path: &Path,
    id: &SessionId,
    log: &[u8],
    header_end: usize,
) -> Result<SnapshotSeed, SnapshotRejection> {
    let unreadable = |error: io::Error| SnapshotRejection::Unreadable(error.to_string());
    match validate_private_path(path, PrivatePathKind::File) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(SnapshotRejection::Absent);
        }
        Err(error) => return Err(unreadable(error)),
    }
    let mut file = File::open(path).map_err(unreadable)?;
    #[cfg(any(unix, windows))]
    crate::privacy::validate_private_handle(&file, PrivatePathKind::File).map_err(unreadable)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(unreadable)?;

    #[derive(Deserialize)]
    struct Identity {
        v: u32,
        session: SessionId,
    }
    let invalid_json = |error: serde_json::Error| SnapshotRejection::Unreadable(error.to_string());
    let identity: Identity = serde_json::from_slice(&bytes).map_err(invalid_json)?;
    if identity.v != SNAPSHOT_VERSION {
        return Err(SnapshotRejection::Version { found: identity.v });
    }
    if identity.session != *id {
        return Err(SnapshotRejection::WrongSession);
    }
    let stored: StoredSnapshot = serde_json::from_slice(&bytes).map_err(invalid_json)?;
    let Some(prefix) = log.get(..stored.log_end) else {
        let last = last_event_sequence(&log[header_end..]);
        return Err(if last < stored.source_seq {
            SnapshotRejection::AheadOfLog {
                snapshot: stored.source_seq,
                log: last,
            }
        } else {
            SnapshotRejection::LogMismatch
        });
    };
    if stored.log_end <= header_end || prefix.last() != Some(&b'\n') {
        return Err(SnapshotRejection::LogMismatch);
    }
    let prefix = LogPrefix::from_bytes(prefix);
    if prefix.checksum(&stored.state) != stored.checksum {
        return Err(SnapshotRejection::LogMismatch);
    }
    let state: SessionState = serde_json::from_str(stored.state.get()).map_err(invalid_json)?;
    if state.last_seq != stored.source_seq {
        return Err(SnapshotRejection::LogMismatch);
    }
    Ok(SnapshotSeed { state, prefix })
}

fn last_event_sequence(log: &[u8]) -> Seq {
    use ego_core::store::codec::{StoreLine, decode_line};
    use ego_core::store::session_store::SessionEntry;

    log.rsplit(|byte| *byte == b'\n')
        .find_map(|line| match decode_line(line).ok()? {
            StoreLine::Record(record) => match serde_json::from_str(record.payload.get()).ok()? {
                SessionEntry::Event(event) => Some(event.env.seq),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or(Seq::ZERO)
}
