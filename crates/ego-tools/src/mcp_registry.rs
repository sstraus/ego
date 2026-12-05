//! Append-only machine evidence for MCP registry reconciliation.

use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::sync::Mutex;

use ego_core::turn::{
    McpRegistryEvent, McpRegistryJournal, McpRegistryJournalError, McpRegistryJournalErrorKind,
    McpRegistryJournalOperation,
};
use fd_lock::RwLock;
use serde::{Deserialize, Serialize};

use crate::store::{AtomicReplacePublication, PrivateLogWriter, StoreIo, committed_jsonl_prefix};

const JOURNAL_FILE: &str = "registry.jsonl";
const LOCK_FILE: &str = "registry.lock";
const RECORD_VERSION: u32 = 1;
const PRIVATE_DIRECTORY: &str = "private-diagnostics";

#[derive(Serialize)]
struct PrivateDiagnostic<'a> {
    server: &'a str,
    cause: &'a str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated: bool,
}

/// Bound one hostile backend cause before JSON escaping can amplify it.
const MAX_PRIVATE_CAUSE_BYTES: usize = 16 * 1024;
/// Six-byte JSON escapes for each source byte fit below this record ceiling.
const MAX_PRIVATE_RECORD_BYTES: usize = 128 * 1024;
/// Cap each retained owner file; later diagnostics are discarded without rotation.
const MAX_PRIVATE_LOG_BYTES: u64 = 128 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    event: McpRegistryEvent,
}

#[derive(Deserialize)]
struct VersionProbe {
    version: u32,
}

/// JSONL adapter under `$EGO_HOME/mcp/`.
pub struct JsonlMcpRegistryJournal {
    path: PathBuf,
    lock_path: PathBuf,
    io: Box<dyn StoreIo>,
    private_root: PathBuf,
    private_writer: Mutex<Option<Box<dyn PrivateLogWriter>>>,
}

impl JsonlMcpRegistryJournal {
    pub fn new(root: impl Into<PathBuf>, io: Box<dyn StoreIo>) -> Self {
        let root = root.into();
        Self::with_private_diagnostic_root(&root, root.join(PRIVATE_DIRECTORY), io)
    }

    /// Keep private diagnostics beyond an ephemeral registry's lifetime.
    pub fn with_private_diagnostic_root(
        root: impl Into<PathBuf>,
        private_root: impl Into<PathBuf>,
        io: Box<dyn StoreIo>,
    ) -> Self {
        let root = root.into();
        Self {
            private_root: private_root.into(),
            private_writer: Mutex::new(None),
            path: root.join(JOURNAL_FILE),
            lock_path: root.join(LOCK_FILE),
            io,
        }
    }

    fn error(
        operation: McpRegistryJournalOperation,
        kind: McpRegistryJournalErrorKind,
    ) -> McpRegistryJournalError {
        McpRegistryJournalError::new(operation, kind)
    }

    fn with_lock<T>(
        &self,
        operation: McpRegistryJournalOperation,
        work: impl FnOnce() -> Result<T, McpRegistryJournalError>,
    ) -> Result<T, McpRegistryJournalError> {
        if let Some(parent) = self.lock_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|_| Self::error(operation, McpRegistryJournalErrorKind::Unavailable))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.lock_path)
            .map_err(|_| Self::error(operation, McpRegistryJournalErrorKind::Unavailable))?;
        let mut lock = RwLock::new(file);
        let _guard = lock
            .write()
            .map_err(|_| Self::error(operation, McpRegistryJournalErrorKind::Unavailable))?;
        work()
    }

    fn recover_torn_tail(
        &self,
        bytes: &[u8],
        operation: McpRegistryJournalOperation,
    ) -> Result<(), McpRegistryJournalError> {
        let committed_len = committed_jsonl_prefix(bytes).len();
        if committed_len == bytes.len() {
            return Ok(());
        }
        match self
            .io
            .replace_atomic_publication(&self.path, &bytes[..committed_len])
            .map_err(|_| Self::error(operation, McpRegistryJournalErrorKind::Unavailable))?
        {
            AtomicReplacePublication::PublishedDurably => Ok(()),
            AtomicReplacePublication::PublishedDurabilityUncertain { .. } => Err(Self::error(
                operation,
                McpRegistryJournalErrorKind::DurabilityUncertain,
            )),
        }
    }

    fn append_locked(
        &self,
        event: McpRegistryEvent,
        operation: McpRegistryJournalOperation,
    ) -> Result<(), McpRegistryJournalError> {
        let bytes = self.read_journal(operation)?;
        decode_committed(committed_jsonl_prefix(&bytes), operation)?;
        self.recover_torn_tail(&bytes, operation)?;

        self.append_record(event, operation)
    }

    // The caller holds the lock and has validated the committed prefix and
    // repaired any torn tail before adding a new record.
    fn append_record(
        &self,
        event: McpRegistryEvent,
        operation: McpRegistryJournalOperation,
    ) -> Result<(), McpRegistryJournalError> {
        let line = serde_json::to_vec(&Record {
            version: RECORD_VERSION,
            event,
        })
        .map_err(|_| Self::error(operation, McpRegistryJournalErrorKind::Corrupt))?;
        self.io
            .append_line(&self.path, &line)
            .map_err(|_| Self::error(operation, McpRegistryJournalErrorKind::Unavailable))?;
        self.io
            .fsync(&self.path)
            .map_err(|_| Self::error(operation, McpRegistryJournalErrorKind::DurabilityUncertain))
    }

    fn replay_locked(
        &self,
        operation: McpRegistryJournalOperation,
    ) -> Result<Vec<McpRegistryEvent>, McpRegistryJournalError> {
        let bytes = self.read_journal(operation)?;
        decode_committed(committed_jsonl_prefix(&bytes), operation)
    }

    fn read_journal(
        &self,
        operation: McpRegistryJournalOperation,
    ) -> Result<Vec<u8>, McpRegistryJournalError> {
        self.io
            .read(&self.path)
            .map(Option::unwrap_or_default)
            .map_err(|_| Self::error(operation, McpRegistryJournalErrorKind::Unavailable))
    }
}

impl McpRegistryJournal for JsonlMcpRegistryJournal {
    fn record_private_diagnostic(
        &self,
        server: &str,
        cause: &str,
    ) -> Result<(), McpRegistryJournalError> {
        let operation = McpRegistryJournalOperation::PrivateDiagnostic;
        let error = || Self::error(operation, McpRegistryJournalErrorKind::Unavailable);
        let mut end = cause.len().min(MAX_PRIVATE_CAUSE_BYTES);
        while !cause.is_char_boundary(end) {
            end -= 1;
        }
        let record = serde_json::to_vec(&PrivateDiagnostic {
            server,
            cause: &cause[..end],
            truncated: end != cause.len(),
        })
        .map_err(|_| error())?;
        if record.len() > MAX_PRIVATE_RECORD_BYTES {
            return Err(error());
        }
        let mut writer = self.private_writer.lock().map_err(|_| error())?;
        if writer.is_none() {
            *writer = Some(
                self.io
                    .open_private_log(&self.private_root, MAX_PRIVATE_LOG_BYTES)
                    .map_err(|_| error())?,
            );
        }
        writer
            .as_mut()
            .expect("initialized private writer")
            .append(&record)
            .map_err(|_| error())
    }

    fn append(&self, event: McpRegistryEvent) -> Result<(), McpRegistryJournalError> {
        self.with_lock(McpRegistryJournalOperation::Append, || {
            self.append_locked(event, McpRegistryJournalOperation::Append)
        })
    }

    fn begin_refresh(
        &self,
        request_id: String,
        trigger: String,
        server_scope: Option<String>,
    ) -> Result<u64, McpRegistryJournalError> {
        let operation = McpRegistryJournalOperation::BeginRefresh;
        self.with_lock(operation, || {
            let bytes = self.read_journal(operation)?;
            let next = decode_committed(committed_jsonl_prefix(&bytes), operation)?
                .into_iter()
                .filter_map(|event| match event {
                    McpRegistryEvent::RefreshRequested {
                        config_revision, ..
                    } => Some(config_revision),
                    _ => None,
                })
                .max()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| Self::error(operation, McpRegistryJournalErrorKind::Exhausted))?;
            self.recover_torn_tail(&bytes, operation)?;
            self.append_record(
                McpRegistryEvent::RefreshRequested {
                    request_id,
                    trigger,
                    server_scope,
                    config_revision: next,
                },
                operation,
            )?;
            Ok(next)
        })
    }

    fn replay(&self) -> Result<Vec<McpRegistryEvent>, McpRegistryJournalError> {
        self.with_lock(McpRegistryJournalOperation::Replay, || {
            self.replay_locked(McpRegistryJournalOperation::Replay)
        })
    }
}

fn decode_committed(
    committed: &[u8],
    operation: McpRegistryJournalOperation,
) -> Result<Vec<McpRegistryEvent>, McpRegistryJournalError> {
    let error = |kind| McpRegistryJournalError::new(operation, kind);
    let mut events = Vec::new();
    if committed.is_empty() {
        return Ok(events);
    }
    for line in committed[..committed.len() - 1].split(|byte| *byte == b'\n') {
        if line.is_empty() {
            return Err(error(McpRegistryJournalErrorKind::Corrupt));
        }
        let version: VersionProbe = serde_json::from_slice(line)
            .map_err(|_| error(McpRegistryJournalErrorKind::Corrupt))?;
        if version.version != RECORD_VERSION {
            return Err(error(McpRegistryJournalErrorKind::UnsupportedVersion));
        }
        let record: Record = serde_json::from_slice(line)
            .map_err(|_| error(McpRegistryJournalErrorKind::Corrupt))?;
        events.push(record.event);
    }
    Ok(events)
}
