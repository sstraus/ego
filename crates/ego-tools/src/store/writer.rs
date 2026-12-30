//! Opening a session for writing: lease, repair, resume — in that order.
//!
//! See `docs/guides/sessions.md`. The five
//! durable-store pieces (`recover`, `resume`, the lease, and the two snapshot
//! APIs) were each correct and each uncalled; this is the composition of the
//! three that belong to opening. The append path checkpoints the state it
//! maintains under the lease.
//!
//! ## Why repair is not opt-in
//!
//! Whether a crash happened is not observable from outside the store, so
//! "recover if damaged" is not a decision a caller can make; it can only
//! guess, and the common guess is to forget. `crates/ego-tools/tests/it/resume.rs`
//! measures what forgetting costs: appending to a torn log splices a complete
//! record onto a partial one, `valid_prefix` rejects that line and everything
//! behind it, and the next recovery discards every append made since the
//! crash — each of which returned `Ok`.
//!
//! This applies to **writing**, not to looking. `SessionStore::read`
//! deliberately surfaces every bad line as its own error, and a read that
//! repaired would destroy the evidence the port exists to expose.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ego_core::event::domain::DomainEvent;
use ego_core::event::id::SessionId;
use ego_core::event::time::Timestamp;
use ego_core::evidence::{
    EvidenceError as RunEvidenceError, EvidenceKey, EvidenceRecord, EvidenceStore, EvidenceWrite,
};
use ego_core::run::{RunAppend, RunRevision, RunTransaction};
use ego_core::session::{
    ReplaySource, ReplaySourceError, SessionBlobSource, SessionLineage, TargetPublication,
    TargetSeed, TargetStore,
};
use ego_core::session_lifecycle::{
    LeasedLifecycleAppend, LifecycleAppendError, LifecyclePublication,
};
use ego_core::state::SessionState;
use ego_core::store::blob::BlobRef;
use ego_core::store::evidence::EvidenceError as BlobEvidenceError;
use ego_core::store::session_store::{SessionEntry, SessionMeta, SessionStore, StoreError};
use futures::stream::BoxStream;

use super::SessionEvidenceStore;
use super::jsonl_store::{AppendState, EvidenceIndex, JsonlStore, Repair};
use super::lease::{Lease, LeaseError};
use super::snapshot::SnapshotRejection;

/// The facts `Lease::acquire` needs and the store must not invent.
///
/// `pid`, `now` and `is_alive` are the caller's to supply — that is the seam
/// a test uses to present a deterministically stale lease without racing a
/// real process or the wall clock (`lease.rs`'s doc comment on `acquire`).
/// A store that read the clock and the process table itself to fill its own
/// signature would take that seam away and adopt a liveness policy that is
/// not its to hold. The store contributes only the path.
pub struct LeaseInputs<'a> {
    pub pid: u32,
    pub now: Timestamp,
    /// How long a holder may be silent before a caller that also believes it
    /// is dead may take the lease over.
    pub stale_after: Duration,
    pub is_alive: &'a dyn Fn(u32) -> bool,
}

/// Why opening for writing failed, and what it had already changed.
///
/// Separate variants because "nothing happened",
/// "the log may have been partly rewritten" and "the log was rewritten, here
/// is exactly how" are three different things to tell a human, and collapsing
/// them into `StoreError` would drop the `Repair` on the floor precisely when
/// it is the only record that the session on disk is no longer what it was.
#[derive(Debug)]
pub enum OpenError {
    /// The writer lease could not be taken. Nothing was touched.
    Lease(LeaseError),
    /// Recovery itself failed. It is idempotent and safe to retry, but what
    /// it managed to change before failing is not knowable from here.
    Recover(StoreError),
    /// Recovery succeeded and rebuilding the state then failed. `repair` is
    /// the only record that the log on disk was rewritten.
    Resume { source: StoreError, repair: Repair },
    /// The session was rebuilt, but its open time could not be recorded.
    RecordOpen { source: StoreError, repair: Repair },
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::Lease(e) => write!(f, "cannot open session for writing: {e}"),
            OpenError::Recover(e) => write!(f, "session recovery failed: {e}"),
            OpenError::Resume { source, repair } => write!(
                f,
                "session recovery rewrote the log ({} bytes, {} lines dropped) \
                 and rebuilding the state then failed: {source}",
                repair.truncated_bytes, repair.dropped_lines
            ),
            OpenError::RecordOpen { source, .. } => {
                write!(f, "cannot record session open time: {source}")
            }
        }
    }
}

impl std::error::Error for OpenError {}

/// A session opened for writing.
///
/// `repair` is a value rather than a log line on purpose: a caller decides
/// whether dropping N events is routine (the last append was interrupted) or
/// alarming (half the session vanished), and it cannot decide what it was
/// never handed. It is clean on the overwhelmingly common path.
pub struct OpenSession<'a> {
    /// The session as of the open, rebuilt after any repair.
    pub state: SessionState,
    /// What opening had to change on disk to get there.
    pub repair: Repair,
    /// Why the snapshot could not be used, if there was one and it could not.
    /// `None` means the snapshot was applied, or that replay was never going
    /// to consult one.
    pub snapshot: Option<SnapshotRejection>,
    /// The store to hand `TurnLoop`. Holds the lease; see [`SessionWriter`].
    pub writer: SessionWriter<'a>,
}

/// Native ownership retained by one persistent host registration. This is a
/// capability for this store and session, not a generally reentrant lease.
pub struct SessionOwner {
    store: Arc<JsonlStore>,
    id: SessionId,
    pid: u32,
    appender: Arc<Mutex<AppendState>>,
    lease: Arc<Lease>,
    evidence: SessionEvidenceStore,
    evidence_index: Arc<Mutex<EvidenceIndex>>,
    turn: Arc<tokio::sync::Mutex<()>>,
}

impl SessionOwner {
    pub(crate) fn writer_lease(
        &self,
        id: &SessionId,
    ) -> Result<ego_core::store::session_store::SessionWriterLease<'_>, StoreError> {
        let opened = self
            .store
            .open_retained(self, id)
            .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))?;
        Ok(ego_core::store::session_store::SessionWriterLease {
            state: opened.state,
            writer: Box::new(opened.writer),
        })
    }
}

/// The only `SessionStore` whose `append` is covered by a writer lease.
///
/// It exists because a `Lease` kept as a private field of the opened session
/// would enforce nothing: a caller could take the state, drop that value —
/// releasing the lease — and hand the bare `JsonlStore` to `TurnLoop`, which
/// accepts any `&dyn SessionStore`. Making the lease-holder *be* the store
/// the loop borrows closes that: dropping the writer to escape the lease also
/// drops the only thing the loop could have written through.
///
/// It serves exactly one session. Both id-taking operations refuse another
/// with [`StoreError::WrongSession`] rather than delegating, since an append
/// to a second session would be an append the lease does not cover. `list`
/// takes no id and delegates: the catalogue belongs to the store, not to a
/// session.
pub struct SessionWriter<'a> {
    store: &'a JsonlStore,
    id: SessionId,
    pid: u32,
    /// Drop append descriptors before releasing the writer lease.
    _appender: Arc<Mutex<AppendState>>,
    /// Released on drop, which is the whole point. Never read.
    _lease: Arc<Lease>,
    /// References derived from the repaired log and accepted snapshot state.
    reachable_blobs: Vec<BlobRef>,
    /// Rebuilt once from log truth and discarded with this lease.
    evidence_index: Arc<Mutex<EvidenceIndex>>,
    retained_evidence: Option<SessionEvidenceStore>,
    _retained_turn: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for SessionWriter<'_> {
    fn drop(&mut self) {
        self.store.cache_writer(
            self.id,
            &self._appender,
            std::mem::take(&mut self.reachable_blobs),
        );
    }
}

impl SessionWriter<'_> {
    /// Retain the already-admitted native owner across headless host turns.
    pub fn retain(
        &mut self,
        store: Arc<JsonlStore>,
        hard_cap: u64,
    ) -> Result<Arc<SessionOwner>, BlobEvidenceError> {
        if !std::ptr::eq(self.store, store.as_ref()) {
            return Err(BlobEvidenceError::Io {
                message: "session owner belongs to a different store".into(),
            });
        }
        if self.retained_evidence.is_some() {
            return Err(BlobEvidenceError::Io {
                message: "native session writer is already retained".into(),
            });
        }
        let evidence = self.evidence_store(hard_cap)?;
        let turn = Arc::new(tokio::sync::Mutex::new(()));
        self._retained_turn =
            Some(
                Arc::clone(&turn)
                    .try_lock_owned()
                    .map_err(|error| BlobEvidenceError::Io {
                        message: error.to_string(),
                    })?,
            );
        self.retained_evidence = Some(evidence.clone());
        let owner = Arc::new(SessionOwner {
            store: Arc::clone(&store),
            id: self.id,
            pid: self.pid,
            appender: Arc::clone(&self._appender),
            lease: Arc::clone(&self._lease),
            evidence,
            evidence_index: Arc::clone(&self.evidence_index),
            turn,
        });
        let mut owners = store
            .retained_owners
            .lock()
            .expect("retained session owners");
        owners.retain(|_, owner| owner.strong_count() > 0);
        owners.insert(self.id, Arc::downgrade(&owner));
        Ok(owner)
    }

    /// Publish this writer as the process's active session after candidate acceptance.
    pub fn publish_pid_index(&self) -> std::io::Result<()> {
        self.store.index_lease(&self._lease, &self.id, self.pid)
    }

    /// The session this writer holds the lease for.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// Bind complete tool evidence to this lease-held session.
    pub fn evidence_store(&self, hard_cap: u64) -> Result<SessionEvidenceStore, BlobEvidenceError> {
        if let Some(evidence) = &self.retained_evidence {
            if evidence.hard_cap() != hard_cap {
                return Err(BlobEvidenceError::Io {
                    message: "retained session evidence limit differs from the requested limit"
                        .into(),
                });
            }
            // Live background writers still use this CAS. Reopening a turn
            // must neither recover their staging nor collect pending outputs.
            return Ok(evidence.clone());
        }
        let store = SessionEvidenceStore::with_io(
            self.store.session_dir(&self.id),
            hard_cap,
            Arc::clone(&self.store.io),
            Arc::clone(&self._lease),
        )?;
        let mut reachable = self.reachable_blobs.clone();
        let indexed = self
            .store
            .indexed_reachable_blobs(&self.id)
            .map_err(|error| BlobEvidenceError::Io {
                message: error.to_string(),
            })?;
        if let Some(references) = indexed {
            reachable.extend(references);
        } else {
            match self.store.read_events(&self.id) {
                Ok(events) => {
                    reachable.extend(events.iter().flat_map(|event| event.kind.blob_references()))
                }
                Err(StoreError::NotFound) => {}
                Err(error) => {
                    return Err(BlobEvidenceError::Io {
                        message: error.to_string(),
                    });
                }
            }
        }
        store.collect_garbage(&reachable)?;
        Ok(store)
    }

    fn check(&self, asked: &SessionId) -> Result<(), StoreError> {
        if *asked == self.id {
            Ok(())
        } else {
            Err(StoreError::WrongSession {
                expected: self.id,
                asked: *asked,
            })
        }
    }
}

impl SessionStore for SessionWriter<'_> {
    fn append(&self, id: &SessionId, ev: &DomainEvent) -> Result<(), StoreError> {
        self.check(id)?;
        self.store.append(id, ev)
    }

    fn read(
        &self,
        id: &SessionId,
    ) -> Result<BoxStream<'static, Result<SessionEntry, StoreError>>, StoreError> {
        self.check(id)?;
        SessionStore::read(self.store, id)
    }

    fn compare_and_append_run(
        &self,
        session: &SessionId,
        expected_revision: Option<RunRevision>,
        transaction: RunTransaction,
    ) -> Result<RunAppend, StoreError> {
        self.check(session)?;
        self.store
            .compare_and_append_run(session, expected_revision, transaction)
    }

    fn list(&self) -> Result<Vec<SessionMeta>, StoreError> {
        self.store.list()
    }

    fn list_readable(
        &self,
        unreadable: &mut dyn FnMut(SessionId, StoreError),
    ) -> Result<Vec<SessionMeta>, StoreError> {
        self.store.list_readable(unreadable)
    }
}

impl LeasedLifecycleAppend for SessionWriter<'_> {
    fn session_id(&self) -> SessionId {
        self.id
    }

    fn compare_and_append_lifecycle(
        &self,
        expected: ego_core::event::id::Seq,
        event: DomainEvent,
    ) -> Result<LifecyclePublication, LifecycleAppendError> {
        self.store
            .compare_and_append_lifecycle_leased(self.id, expected, event)
    }
}

struct RetainedLifecycleAppend<'a>(SessionWriter<'a>);

impl LeasedLifecycleAppend for RetainedLifecycleAppend<'_> {
    fn session_id(&self) -> SessionId {
        self.0.session_id()
    }

    fn compare_and_append_lifecycle(
        &self,
        expected: ego_core::event::id::Seq,
        event: DomainEvent,
    ) -> Result<LifecyclePublication, LifecycleAppendError> {
        self.0.compare_and_append_lifecycle(expected, event)
    }
}

impl ego_core::session_lifecycle::InactiveSessionLease for RetainedLifecycleAppend<'_> {}

impl JsonlStore {
    pub(super) fn retained_lifecycle_lease(
        &self,
        id: SessionId,
    ) -> Result<
        Option<Box<dyn ego_core::session_lifecycle::InactiveSessionLease + '_>>,
        LifecycleAppendError,
    > {
        let owner = self
            .retained_owners
            .lock()
            .expect("retained session owners")
            .get(&id)
            .and_then(std::sync::Weak::upgrade);
        let Some(owner) = owner else {
            return Ok(None);
        };
        // open_retained checks the exact store/session capability and takes
        // owner.turn with try_lock_owned. The returned writer retains that
        // guard through the activity check and the complete metadata append.
        let opened = self
            .open_retained(&owner, &id)
            .map_err(|error| match error {
                OpenError::Lease(LeaseError::LeaseHeld { .. }) => LifecycleAppendError::LeaseHeld,
                error => LifecycleAppendError::Store(StoreError::Io(std::io::Error::other(
                    error.to_string(),
                ))),
            })?;
        Ok(Some(Box::new(RetainedLifecycleAppend(opened.writer))))
    }
}

impl EvidenceStore for SessionWriter<'_> {
    fn write(
        &self,
        key: EvidenceKey,
        record: EvidenceRecord,
    ) -> Result<EvidenceWrite, RunEvidenceError> {
        if key.session() != self.id {
            return Err(RunEvidenceError::Store {
                key,
                diagnostic: "evidence targets a session not covered by this writer lease"
                    .to_owned(),
            });
        }
        self.store
            .write_evidence(&self.id, &self.evidence_index, key, record)
    }
}

impl TargetStore for SessionWriter<'_> {
    fn publish_target(&self, seed: &TargetSeed) -> TargetPublication {
        self.store.publish_target(&self.id, seed)
    }
}

impl ReplaySource for SessionWriter<'_> {
    fn lineage(&self, session: &SessionId) -> Result<Option<SessionLineage>, ReplaySourceError> {
        self.store.lineage(session)
    }

    fn entries(&self, session: &SessionId) -> Result<Option<Vec<SessionEntry>>, ReplaySourceError> {
        self.store.entries(session)
    }
}

impl SessionBlobSource for SessionWriter<'_> {
    fn read(
        &self,
        session: &SessionId,
        reference: &BlobRef,
    ) -> Result<Vec<u8>, ego_core::store::blob::BlobError> {
        SessionBlobSource::read(self.store, session, reference)
    }
}

impl JsonlStore {
    /// The per-session writer lease, alongside `events.jsonl`,
    /// `manifest.json` and `snapshot.json` (`ARCHITECTURE.md` ).
    pub(super) fn lease_path(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("lease")
    }

    /// Take the queued-turn lease of `id` (`CLI.md` , `resume --queue`).
    ///
    /// A second lock file beside the writer lease, and not the writer lease
    /// itself: a queued invocation must hold its place while the turn's own
    /// open takes the writer lease in the same process. Contention is
    /// [`LeaseError::LeaseHeld`]; a crashed holder's lock is released by the
    /// kernel, so `lease.is_alive` only governs the stale-but-locked case.
    pub fn acquire_queue_lease(
        &self,
        id: &SessionId,
        lease: LeaseInputs<'_>,
    ) -> Result<Lease, LeaseError> {
        Lease::acquire(
            &self.session_dir(id).join("queue"),
            lease.pid,
            lease.now,
            lease.stale_after,
            lease.is_alive,
        )
    }

    /// Whether some process holds `id`'s writer lease right now. Never takes
    /// or creates the lease.
    pub fn writer_lease_held(&self, id: &SessionId) -> std::io::Result<bool> {
        super::lease::is_held(&self.lease_path(id))
    }

    /// Take the writer lease on `id`, repair whatever a crash left behind,
    /// and rebuild the session's state.
    ///
    /// Correct for a session that has never been written as well as for one
    /// being resumed, so there is no second "create" entry point to forget to
    /// keep in step with this one — and, more to the point, no way to start a
    /// session that skips the lease. `recover` is already safe on a session
    /// id with no log (`jsonl_store.rs`), but `resume` is not: it reads
    /// through `SessionStore::read`, which reports [`StoreError::NotFound`]
    /// for a session with no durable log. That is the right answer for the
    /// port — a reader asking for a session that does not exist is asking for
    /// nothing — and the wrong one here, where "no log yet" is the ordinary
    /// first moment of every session's life. It is absorbed as the empty
    /// state; every other failure is reported.
    ///
    /// **The order is load-bearing.** The lease is taken *first* so that
    /// nothing else can append between the repair and the caller's first
    /// write — an append landing in that window splices onto the log the
    /// repair just made whole, and silently un-repairs it. Repair establishes
    /// the valid log prefix before the checkpoint can be verified.
    pub fn open_writer(
        &self,
        id: &SessionId,
        lease: LeaseInputs<'_>,
    ) -> Result<OpenSession<'_>, OpenError> {
        let now = lease.now;
        let opened = self.open_candidate(id, lease)?;
        ego_core::session_lifecycle::SessionLifecycleStore::note_opened(self, *id, now).map_err(
            |source| OpenError::RecordOpen {
                source,
                repair: opened.repair,
            },
        )?;
        opened
            .writer
            .publish_pid_index()
            .map_err(|error| OpenError::Lease(LeaseError::Io(error)))?;
        Ok(opened)
    }

    /// Reborrow the same registration's writer without taking another lease or
    /// performing destructive recovery while its background effects are live.
    pub fn open_retained(
        &self,
        owner: &SessionOwner,
        id: &SessionId,
    ) -> Result<OpenSession<'_>, OpenError> {
        if !std::ptr::eq(self, owner.store.as_ref()) || *id != owner.id {
            return Err(OpenError::Recover(StoreError::Io(std::io::Error::other(
                "retained session owner does not authorize this store and session",
            ))));
        }
        let turn = Arc::clone(&owner.turn)
            .try_lock_owned()
            .map_err(|_| OpenError::Lease(LeaseError::LeaseHeld { pid: owner.pid }))?;
        let (state, snapshot) = self.resume(id).map_err(OpenError::Recover)?;
        let reachable_blobs = state.blob_references();
        Ok(OpenSession {
            state,
            repair: Repair::default(),
            snapshot,
            writer: SessionWriter {
                store: self,
                id: *id,
                pid: owner.pid,
                _appender: Arc::clone(&owner.appender),
                _lease: Arc::clone(&owner.lease),
                reachable_blobs,
                evidence_index: Arc::clone(&owner.evidence_index),
                retained_evidence: Some(owner.evidence.clone()),
                _retained_turn: Some(turn),
            },
        })
    }

    /// Lease and rebuild a candidate without replacing the active process index.
    /// The accepting caller publishes through [`SessionWriter::publish_pid_index`].
    pub fn open_candidate(
        &self,
        id: &SessionId,
        lease: LeaseInputs<'_>,
    ) -> Result<OpenSession<'_>, OpenError> {
        let held = Lease::acquire(
            &self.lease_path(id),
            lease.pid,
            lease.now,
            lease.stale_after,
            lease.is_alive,
        )
        .map_err(OpenError::Lease)?;
        // A cold session goes back to plain files before any replay or append.
        self.restore_plain_session(id).map_err(OpenError::Recover)?;

        let indexed = match self.open_indexed_writer(id).map_err(OpenError::Recover)? {
            Some(indexed) => indexed,
            None => self.rebuild_writer(id)?,
        };
        Ok(OpenSession {
            state: indexed.state,
            repair: indexed.repair,
            snapshot: indexed.snapshot,
            writer: SessionWriter {
                store: self,
                id: *id,
                pid: lease.pid,
                _lease: Arc::new(held),
                _appender: indexed.appender,
                reachable_blobs: indexed.reachable_blobs,
                evidence_index: Arc::new(Mutex::new(indexed.evidence_index)),
                retained_evidence: None,
                _retained_turn: None,
            },
        })
    }
}
