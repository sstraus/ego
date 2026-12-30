//! Connection-neutral policy for durable session catalogue and activation.

use std::fmt;
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::ceiling::Ceilings;
use crate::event::domain::{DomainEvent, Envelope, EventKind, ExitReason};
use crate::event::id::{EventId, ItemId, Producer, Seq, SessionId, TurnId};
use crate::event::time::{Clock, Timestamp};
use crate::evidence::{EvidenceLogSource, ManifestEvidence, ManifestEvidenceError};
use crate::generator::types::{ErrorKind, Image, ImageRef};
use crate::goal::{GoalOwner, GoalRecord, GoalRefusal, GoalState, GoalTransition};
use crate::public::{PublicEvent, project_public};
use crate::run::{RequestId, RunCommand, RunSettlement};
use crate::session::{
    ForkError, LineageEdges, PreparedFork, ReplayContext, ReplayError, ReplaySource,
    ReplaySourceError, SessionBlobSource, SessionLineage, TargetPublication, TargetSeed,
    read_verified_blob, walk_lineage,
};
use crate::state::{HoldReceipts, PauseState, SessionState};
use crate::store::session_store::{
    SessionEntry, SessionMeta, SessionProfiles, SessionStore, StoreError,
};
use crate::turn::{Journal, SharedJournal, SharedJournalError};

/// Publication at a lifecycle boundary. Visibility, not a later cache write,
/// decides whether retrying could create a second transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecyclePublication {
    NotPublished { diagnostic: String },
    Published,
    PublishedWithProjectionWarning { diagnostic: String },
    PublishedDurabilityUncertain { diagnostic: String },
}

impl LifecyclePublication {
    pub const fn is_visible(&self) -> bool {
        !matches!(self, Self::NotPublished { .. })
    }

    pub const fn retry_safe(&self) -> bool {
        matches!(self, Self::NotPublished { .. })
    }
}

impl From<TargetPublication> for LifecyclePublication {
    fn from(value: TargetPublication) -> Self {
        match value {
            TargetPublication::NotPublished { diagnostic } => Self::NotPublished { diagnostic },
            TargetPublication::PublishedDurably { diagnostic: None } => Self::Published,
            TargetPublication::PublishedDurably {
                diagnostic: Some(diagnostic),
            } => Self::PublishedWithProjectionWarning { diagnostic },
            TargetPublication::PublishedDurabilityUncertain { diagnostic } => {
                Self::PublishedDurabilityUncertain { diagnostic }
            }
        }
    }
}

/// Atomic effects the existing append/read store does not express.
pub trait SessionLifecycleStore:
    SessionStore + ReplaySource + SessionBlobSource + EvidenceLogSource + Send + Sync
{
    fn publish_empty_session(
        &self,
        id: SessionId,
        root: &Path,
        created: Timestamp,
    ) -> Result<LifecyclePublication, StoreError> {
        self.publish_session(id, root, created, SessionProfiles::default())
    }

    fn publish_session(
        &self,
        id: SessionId,
        root: &Path,
        created: Timestamp,
        profiles: SessionProfiles,
    ) -> Result<LifecyclePublication, StoreError>;

    /// Diagnostic identity of the backing store, not the session's workspace.
    /// Non-filesystem adapters have no storage root.
    fn storage_root(&self) -> Option<PathBuf> {
        None
    }

    fn lifecycle_meta(&self, id: SessionId) -> Result<Option<SessionMeta>, StoreError>;

    /// Borrow this runtime's retained session owner, under its exclusive turn guard.
    /// A foreign owner is absence, not authority to borrow its native lease.
    fn borrow_retained_lease(
        &self,
        _id: SessionId,
    ) -> Result<Option<Box<dyn InactiveSessionLease + '_>>, LifecycleAppendError> {
        Ok(None)
    }

    fn acquire_inactive_lease(
        &self,
        id: SessionId,
    ) -> Result<Box<dyn InactiveSessionLease + '_>, LifecycleAppendError>;

    fn publish_fork(&self, id: SessionId, seed: &TargetSeed) -> TargetPublication;

    /// Hide a session from every lifecycle operation, durably and without its
    /// writer lease. For a session a request created and then refused while
    /// another writer holds it, so neither a delete nor an appended event can
    /// reach it. Idempotent. The log is left as it is: a later delete may still
    /// remove it.
    fn quarantine(&self, id: SessionId) -> Result<(), StoreError>;

    fn is_quarantined(&self, id: SessionId) -> Result<bool, StoreError>;

    /// Hold, deletion and cached lineage anchor of one catalogue row without
    /// replaying its log. `None` means this store keeps no such cache, and the
    /// caller replays the log instead. A store whose cache lacks the facts
    /// derives them once and persists them.
    fn listed_facts(&self, _id: SessionId) -> Result<Option<ListedFacts>, StoreError> {
        Ok(None)
    }

    /// Up to `limit` visible catalogue rows after `after`, newest first by
    /// `order` and then by id, from an index the store keeps. `None` means this
    /// store keeps no such index, and the caller filters and sorts
    /// [`SessionStore::list`]. For recent listings, the index orders the returned
    /// rows and resolves the cursor's id against the same ordering keys.
    fn catalogue_page(
        &self,
        _root: Option<&Path>,
        _order: CatalogueOrder,
        _after: Option<(Timestamp, SessionId)>,
        _limit: usize,
    ) -> Result<Option<Vec<SessionMeta>>, StoreError> {
        Ok(None)
    }

    /// Record that a client opened `id` at `at`, so retention keeps a session
    /// that is read without new events. A store without retention ignores it.
    /// Return an error if the store cannot record the opening durably.
    fn note_opened(&self, _id: SessionId, _at: Timestamp) -> Result<(), StoreError> {
        Ok(())
    }

    /// Metadata for optional catalogue ancestry, not restoration authority.
    fn listed_meta(&self, id: SessionId) -> Result<Option<SessionMeta>, StoreError> {
        self.lifecycle_meta(id)
    }

    /// Last visible message at a source cutoff. Stores may cache only these
    /// markers; the default keeps adapters without a projection correct.
    fn listed_message_at(
        &self,
        id: SessionId,
        cutoff: Seq,
    ) -> Result<Option<ItemId>, LifecycleError> {
        Ok(self
            .entries(&id)?
            .ok_or_else(|| LifecycleError::UnknownSession {
                session: id,
                store_root: self.storage_root(),
            })?
            .into_iter()
            .filter_map(|entry| match entry {
                SessionEntry::Event(event)
                    if event.env.seq <= cutoff
                        && matches!(
                            event.kind,
                            EventKind::UserPrompt { .. } | EventKind::AssistantMessage { .. }
                        ) =>
                {
                    event.env.item
                }
                _ => None,
            })
            .next_back())
    }

    /// Keep the derived anchor of `id`'s lineage so a later listing replays nothing.
    fn cache_lineage_anchor(
        &self,
        _id: SessionId,
        _anchor: LineageAnchor,
    ) -> Result<(), StoreError> {
        Ok(())
    }
}

/// Session-bound authority to append a lifecycle event while its writer lease is held.
///
/// A bare lifecycle store deliberately cannot implement this port. The session id
/// comes from the capability so a caller cannot use one session's lease to mutate
/// another session.
pub trait LeasedLifecycleAppend: Send + Sync {
    fn session_id(&self) -> SessionId;

    fn compare_and_append_lifecycle(
        &self,
        expected: Seq,
        event: DomainEvent,
    ) -> Result<LifecyclePublication, LifecycleAppendError>;
}

/// The session's single journal shared by ordinary and lifecycle appends.
pub struct LeasedSharedJournal<'s, S>
where
    S: SessionStore + LeasedLifecycleAppend,
{
    append: &'s S,
    journal: SharedJournal<'s>,
}

impl<'s, S> LeasedSharedJournal<'s, S>
where
    S: SessionStore + LeasedLifecycleAppend,
{
    pub fn new(
        append: &'s S,
        clock: &'s dyn Clock,
        sink: &'s dyn crate::sink::EventSink,
        producer: Producer,
        state: SessionState,
    ) -> Self {
        let journal = Journal::new(append.session_id(), append, clock, sink, producer, state);
        Self {
            append,
            journal: SharedJournal::new(journal),
        }
    }

    pub fn shared(&self) -> SharedJournal<'s> {
        self.journal.clone()
    }

    pub fn try_into_state(self) -> Result<SessionState, SharedJournalError> {
        self.journal.try_into_state()
    }
}

impl<S> LeasedLifecycleAppend for LeasedSharedJournal<'_, S>
where
    S: SessionStore + LeasedLifecycleAppend,
{
    fn session_id(&self) -> SessionId {
        self.append.session_id()
    }

    fn compare_and_append_lifecycle(
        &self,
        expected: Seq,
        event: DomainEvent,
    ) -> Result<LifecyclePublication, LifecycleAppendError> {
        self.journal
            .compare_and_append_lifecycle(self.append, expected, event)
    }
}

/// Exclusive, session-bound authority to append while no writer can attach.
pub trait InactiveSessionLease: LeasedLifecycleAppend {}

#[derive(Debug)]
pub enum LifecycleAppendError {
    Conflict,
    LeaseHeld,
    Store(StoreError),
}

impl fmt::Display for LifecycleAppendError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict => formatter.write_str("session changed concurrently"),
            Self::LeaseHeld => formatter.write_str("session has a live lease"),
            Self::Store(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for LifecycleAppendError {}

impl From<StoreError> for LifecycleAppendError {
    fn from(value: StoreError) -> Self {
        Self::Store(value)
    }
}

/// What a session's hold is, as a host can observe it.
///
/// Three values and not a boolean, because the middle one is the whole
/// reason `docs/decisions/2026-09-03-acp-host-control-is-negotiated-per-
/// session.md` distinguishes a request from a boundary: a host told `Paused`
/// may assume no further effect will happen, and a host told `Pending` may
/// not. Collapsing them would let a client act on a hold that has not landed.
///
/// Beside [`SessionActivity`] and not folded into it. Activity is about the
/// run — is a turn in flight — and this is about the session: a session can
/// be inactive because it finished and inactive because it is being held,
/// and only one of the two will start work when asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldState {
    /// Nothing is holding this session.
    Running,
    /// A pause is recorded and the turn has not reached a boundary yet.
    Pending,
    /// The hold is durable: the session stopped and nothing more runs under
    /// it until it is released.
    Paused,
}

/// Durable activity as observed by the one rooted run controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionActivity {
    Inactive,
    Active,
    LeaseHeld,
    Uncertain,
}

pub type CloseFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ClosedSession, LifecycleError>> + Send + 'a>>;
pub type ActivityFuture<'a> =
    Pin<Box<dyn Future<Output = Result<SessionActivity, LifecycleError>> + Send + 'a>>;
pub type HoldSignalFuture<'a> =
    Pin<Box<dyn Future<Output = Result<bool, LifecycleError>> + Send + 'a>>;

/// Narrow live-effect seam. Implementations delegate to `RunController` and
/// never keep a second durable run state.
pub trait SessionRunLifecycle: Send + Sync {
    fn activity(&self, session: SessionId) -> ActivityFuture<'_>;
    fn cancel_and_settle(&self, session: SessionId) -> CloseFuture<'_>;

    /// Deliver a pause to the turn this session is running, if it is running
    /// one. Answers whether there was a turn to deliver it to.
    ///
    /// Beside `cancel_and_settle` and deliberately not awaiting the outcome:
    /// closing a session waits for the effect it interrupted to settle,
    /// because the caller is about to stop caring about the session. A pause
    /// waits for nothing — the boundary lands in the log, and the caller
    /// reads it there.
    fn hold(&self, session: SessionId, request: RequestId) -> HoldSignalFuture<'_>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedSession {
    pub id: SessionId,
    pub publication: LifecyclePublication,
}

/// A lifecycle value together with the publication outcome that made it current.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleMutation<T> {
    pub value: T,
    pub publication: Option<LifecyclePublication>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedSession {
    pub id: SessionId,
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayFrame {
    pub event: PublicEvent,
    pub state: SessionState,
    pub inherited: bool,
    /// The prompt images of a replayed user message, with their bytes, so a
    /// host can show them. Empty for every other frame. Carried beside the
    /// public event, which stays text-only for line-oriented consumers.
    pub images: Vec<Image>,
}

/// Transient catalogue facts reconstructed from durable lineage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLineageInfo {
    pub lineage: SessionLineage,
    pub root: SessionId,
    pub at_message: Option<ItemId>,
    pub source_deleted: bool,
}

/// The immutable part of [`SessionLineageInfo`]: a lineage edge never changes,
/// so a store may keep its root and cutoff message beside the catalogue row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageAnchor {
    pub root: SessionId,
    pub at_message: Option<ItemId>,
}

/// What a catalogue row needs beyond [`SessionMeta`], read without a log replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListedFacts {
    pub pause: PauseState,
    pub deleted: bool,
    pub lineage_anchor: Option<LineageAnchor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionAttachment {
    pub id: SessionId,
    pub root: PathBuf,
    pub meta: SessionMeta,
    pub context_window: Option<u64>,
    pub context: crate::state::ContextWindow,
    pub monetary_cost: Option<crate::cost::Money>,
    pub replay: Vec<ReplayFrame>,
    /// Local child facts remain available on history-free resume.
    pub child_activity: Vec<PublicEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPage {
    pub items: Vec<SessionMeta>,
    pub next_cursor: Option<SessionCursor>,
}

/// The timestamp a catalogue page is ordered by, newest first and then by id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogueOrder {
    Created,
    Updated,
}

impl CatalogueOrder {
    /// The ordering timestamp of `meta`.
    pub fn key(self, meta: &SessionMeta) -> Timestamp {
        match self {
            Self::Created => meta.created,
            Self::Updated => meta.updated,
        }
    }
}

/// A page of [`SessionLifecycle::list_recent`]: the rows and whether more
/// follow the last one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentPage {
    pub items: Vec<SessionMeta>,
    pub has_more: bool,
}

/// Opaque, restart-safe keyset cursor bound to the exact root filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCursor(String);

#[derive(Serialize, Deserialize)]
struct CursorWire {
    v: u8,
    root: Option<PathBuf>,
    created: Timestamp,
    id: SessionId,
}

impl SessionCursor {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn parse(value: impl Into<String>) -> Result<Self, LifecycleError> {
        let cursor = Self(value.into());
        cursor.decode()?;
        Ok(cursor)
    }

    fn new(root: Option<&Path>, meta: &SessionMeta) -> Self {
        let bytes = serde_json::to_vec(&CursorWire {
            v: 1,
            root: root.map(Path::to_path_buf),
            created: meta.created,
            id: meta.id,
        })
        .expect("the closed cursor shape serializes");
        Self(hex_encode(&bytes))
    }

    fn decode(&self) -> Result<CursorWire, LifecycleError> {
        let bytes = hex_decode(&self.0).ok_or(LifecycleError::InvalidCursor)?;
        let wire: CursorWire =
            serde_json::from_slice(&bytes).map_err(|_| LifecycleError::InvalidCursor)?;
        if wire.v != 1 {
            return Err(LifecycleError::InvalidCursor);
        }
        Ok(wire)
    }
}

impl fmt::Display for SessionCursor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(DIGITS[(byte >> 4) as usize] as char);
        encoded.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16)?;
            let low = (pair[1] as char).to_digit(16)?;
            Some(((high << 4) | low) as u8)
        })
        .collect()
}

#[derive(Debug)]
pub enum LifecycleError {
    UnknownSession {
        session: SessionId,
        store_root: Option<PathBuf>,
    },
    Deleted,
    InvalidCursor,
    InvalidLimit,
    RootMismatch {
        stored: PathBuf,
        requested: PathBuf,
    },
    Active,
    LeaseHeld,
    EffectUncertain,
    Held,
    Conflict,
    Goal(GoalRefusal),
    /// A resume was asked for a session that is not durably paused.
    NotPaused {
        state: HoldState,
    },
    InvalidText,
    Fork(ForkError),
    Ancestry(ReplayError),
    Replay(ReplaySourceError),
    Evidence(ManifestEvidenceError),
    Store(StoreError),
    Run(String),
    NotPublished(String),
}

impl fmt::Display for LifecycleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownSession {
                session,
                store_root,
            } => {
                write!(formatter, "session not found: {session}")?;
                if let Some(root) = store_root {
                    write!(formatter, " (store root: {})", root.display())?;
                }
                Ok(())
            }
            Self::Deleted => formatter.write_str("session was deleted"),
            Self::NotPaused { state } => write!(
                formatter,
                "the session is not paused; it is {}",
                match state {
                    HoldState::Running => "running",
                    HoldState::Pending => "still reaching its boundary",
                    HoldState::Paused => "paused",
                }
            ),
            Self::InvalidCursor => formatter.write_str("invalid session cursor"),
            Self::InvalidLimit => formatter.write_str("session page limit must be non-zero"),
            Self::RootMismatch { stored, requested } => write!(
                formatter,
                "session belongs to {}, not {}",
                stored.display(),
                requested.display()
            ),
            Self::Active => formatter.write_str("session has active work"),
            Self::LeaseHeld => formatter.write_str("session has a live lease"),
            Self::EffectUncertain => formatter
                .write_str("session has an uncertain effect; deletion requires explicit force"),
            Self::Held => formatter.write_str("session is held; release the hold before deleting"),
            Self::Conflict => formatter.write_str("session changed concurrently"),
            Self::Goal(error) => error.fmt(formatter),
            Self::InvalidText => formatter.write_str("invalid operator text"),
            Self::Fork(error) => error.fmt(formatter),
            Self::Ancestry(error) => error.fmt(formatter),
            Self::Replay(error) => error.fmt(formatter),
            Self::Evidence(error) => error.fmt(formatter),
            Self::Store(error) => error.fmt(formatter),
            Self::Run(diagnostic) => formatter.write_str(diagnostic),
            Self::NotPublished(diagnostic) => formatter.write_str(diagnostic),
        }
    }
}

impl std::error::Error for LifecycleError {}
impl From<StoreError> for LifecycleError {
    fn from(value: StoreError) -> Self {
        Self::Store(value)
    }
}
impl From<ReplaySourceError> for LifecycleError {
    fn from(value: ReplaySourceError) -> Self {
        Self::Replay(value)
    }
}
impl From<ManifestEvidenceError> for LifecycleError {
    fn from(value: ManifestEvidenceError) -> Self {
        Self::Evidence(value)
    }
}
impl From<ForkError> for LifecycleError {
    fn from(value: ForkError) -> Self {
        Self::Fork(value)
    }
}
impl From<ReplayError> for LifecycleError {
    fn from(value: ReplayError) -> Self {
        Self::Ancestry(value)
    }
}
impl From<LifecycleAppendError> for LifecycleError {
    fn from(value: LifecycleAppendError) -> Self {
        match value {
            LifecycleAppendError::Conflict => Self::Conflict,
            LifecycleAppendError::LeaseHeld => Self::LeaseHeld,
            LifecycleAppendError::Store(error) => Self::Store(error),
        }
    }
}

impl From<GoalRefusal> for LifecycleError {
    fn from(value: GoalRefusal) -> Self {
        Self::Goal(value)
    }
}

/// Durable session metadata operations, independent of live run coordination.
pub struct SessionMetadata<S> {
    store: Arc<S>,
    clock: Arc<dyn Clock>,
}

impl<S> SessionMetadata<S>
where
    S: SessionLifecycleStore,
{
    pub fn new(store: Arc<S>, clock: Arc<dyn Clock>) -> Self {
        Self { store, clock }
    }

    /// The prompt images `references` name, with their verified bytes from the
    /// blobs of `session`. An image whose blob is missing or corrupt is left
    /// out with a warning: a display copy must not make a session unreadable.
    pub fn prompt_images(&self, session: SessionId, references: &[ImageRef]) -> Vec<Image> {
        references
            .iter()
            .filter_map(|image| {
                read_verified_blob(&*self.store, session, image.reference())
                    .map_err(|error| error.to_string())
                    .and_then(|bytes| image.hydrate(bytes).map_err(|error| error.to_string()))
                    .inspect_err(|error| {
                        tracing::warn!(
                            %session,
                            reference = %image.reference(),
                            %error,
                            "a prompt image could not be read for display"
                        );
                    })
                    .ok()
            })
            .collect()
    }

    /// Give each replayed user message of `session` its prompt images.
    fn hydrate_prompt_images(&self, session: SessionId, frames: &mut [ReplayFrame]) {
        for frame in frames {
            if let PublicEvent::ItemCompleted {
                item,
                kind: crate::public::ItemKind::UserMessage,
                ..
            } = frame.event
                && let Some(prompt) = frame.state.items.get(&item)
                && !prompt.images.is_empty()
            {
                frame.images = self.prompt_images(session, &prompt.images);
            }
        }
    }

    pub fn meta(&self, id: SessionId) -> Result<SessionMeta, LifecycleError> {
        let meta = self.raw_meta(id)?;
        if self.state(id)?.deleted {
            return Err(LifecycleError::Deleted);
        }
        Ok(meta)
    }

    pub fn set_title(
        &self,
        append: &dyn LeasedLifecycleAppend,
        expected: Seq,
        title: Option<String>,
    ) -> Result<LifecycleMutation<SessionMeta>, LifecycleError> {
        let id = append.session_id();
        let title = title.map(validate_operator_text).transpose()?;
        let current = self.meta(id)?;
        if current.title == title {
            return Ok(LifecycleMutation {
                value: current,
                publication: None,
            });
        }
        let event = lifecycle_event(
            expected,
            self.clock.now(),
            EventKind::SessionTitleChanged { title },
        );
        let state = self.state(id)?;
        let mut prepared_state = state.clone();
        prepared_state.apply(&event);
        let mut prepared = current;
        prepared.updated = event.env.ts;
        prepared.title = prepared_state.title;
        let publication = append.compare_and_append_lifecycle(expected, event)?;
        require_publication(publication.clone())?;
        Ok(LifecycleMutation {
            value: prepared,
            publication: Some(publication),
        })
    }

    /// The hold this session is under right now.
    pub fn hold(&self, id: SessionId) -> Result<HoldState, LifecycleError> {
        self.raw_meta(id)?;
        let state = self.state(id)?;
        if state.deleted {
            return Err(LifecycleError::Deleted);
        }
        Ok(hold_state(state.pause))
    }

    /// What this session has already answered each hold request with.
    ///
    /// Read at two seams: before a live run is signalled, so a re-delivered
    /// request never reaches a turn twice, and again under the lease, which is
    /// the only place the answer is authoritative.
    pub fn receipts(&self, id: SessionId) -> Result<HoldReceipts, LifecycleError> {
        self.meta(id)?;
        Ok(self.state(id)?.holds)
    }

    /// Record a hold on a session with no turn to stop.
    ///
    /// The idle half of `_ego/pause`. When a turn is running the boundary is
    /// written by that turn, which is the one writer holding the lease; when
    /// none is, there is nothing to wait for and the boundary is now.
    ///
    /// A request arriving while a hold is already in force finds it and
    /// answers with it, so a second host asking does not stack a second hold.
    ///
    /// This is idempotence by *state*, which is all this seam can offer: it
    /// sees where the session is, not what any particular request was told.
    /// Replaying a request the session has moved past is
    /// [`SessionLifecycle::pause`]'s job, because that answer has to be given
    /// before the run is signalled and this function runs after.
    pub fn pause(
        &self,
        append: &dyn LeasedLifecycleAppend,
        expected: Seq,
        request: RequestId,
    ) -> Result<HoldState, LifecycleError> {
        let id = append.session_id();
        self.meta(id)?;
        let current = self.state(id)?.pause;
        if let PauseState::Paused { .. } = current {
            // Told about a boundary it did not establish, and owed a receipt
            // for having been told: `paused` promises a durable record, and a
            // host cannot see that the boundary carries another request's id.
            // Not for `Requested`, which answers `pending` — a hold still
            // walking to its boundary has nothing durable to replay.
            let event = lifecycle_event(
                expected,
                self.clock.now(),
                EventKind::SessionPauseObserved { request },
            );
            require_publication(append.compare_and_append_lifecycle(expected, event)?)?;
            return Ok(HoldState::Paused);
        }
        if current != PauseState::Running {
            return Ok(hold_state(current));
        }
        // Two events and not one, for the reason the turn loop writes two: a
        // hold that recorded only its boundary would say a session stopped
        // without saying who asked, and the request id is what a reconnecting
        // host matches its own call against.
        let mut expected = expected;
        for kind in [
            EventKind::SessionPauseRequested { request },
            EventKind::SessionPaused { request },
        ] {
            let event = lifecycle_event(expected, self.clock.now(), kind);
            let appended = event.env.seq;
            require_publication(append.compare_and_append_lifecycle(expected, event)?)?;
            expected = appended;
        }
        Ok(HoldState::Paused)
    }

    /// Release a hold that is durably in place.
    ///
    /// Refuses only a session no hold was ever placed on. Replaying a release
    /// this session already performed belongs to [`SessionLifecycle::release`],
    /// which answers before taking the lease this function needs.
    ///
    /// A hold whose boundary never arrived is released like any other. The
    /// pair is two appends, not one record, so a process that died between
    /// them leaves `Requested` standing alone — and the writer that would have
    /// finished it is gone, so the boundary will never come. Refusing would
    /// wedge that session for good: too paused to run, not paused enough to
    /// resume. It is what the reducer's `SessionResumed` arm already assumes.
    ///
    /// A turn still walking to its boundary is a different thing and is
    /// refused earlier, by the inactive lease [`SessionLifecycle::release`]
    /// takes before calling this — releasing the hold underneath a live turn
    /// would let it carry on as though nobody had asked, the one outcome
    /// `_ego/pause` exists to prevent.
    pub fn release(
        &self,
        append: &dyn LeasedLifecycleAppend,
        expected: Seq,
        request: RequestId,
    ) -> Result<HoldState, LifecycleError> {
        let id = append.session_id();
        self.meta(id)?;
        let current = self.state(id)?.pause;
        if current == PauseState::Running {
            return Err(LifecycleError::NotPaused {
                state: HoldState::Running,
            });
        }
        let event = lifecycle_event(
            expected,
            self.clock.now(),
            EventKind::SessionResumed { request },
        );
        require_publication(append.compare_and_append_lifecycle(expected, event)?)?;
        Ok(HoldState::Running)
    }

    pub fn goal(&self, id: SessionId) -> Result<Option<GoalRecord>, LifecycleError> {
        self.meta(id)?;
        Ok(self.state(id)?.goal)
    }

    pub fn set_goal(
        &self,
        append: &dyn LeasedLifecycleAppend,
        expected: Seq,
        objective: String,
        owner: GoalOwner,
        ceilings: Ceilings,
    ) -> Result<LifecycleMutation<GoalRecord>, LifecycleError> {
        let session = append.session_id();
        let objective = validate_operator_text(objective)?;
        self.meta(session)?;
        let state = self.state(session)?;
        if owner != GoalOwner::Operator
            && state
                .goal
                .as_ref()
                .is_some_and(|goal| goal.state == GoalState::Active)
        {
            return Err(GoalRefusal::ActiveGoalExists.into());
        }
        let event = lifecycle_event(
            expected,
            self.clock.now(),
            EventKind::GoalSet {
                id: crate::event::id::GoalId::new(),
                objective,
                owner,
                ceilings,
                derived_from: None,
            },
        );
        let mut prepared_state = state.clone();
        prepared_state.apply(&event);
        let prepared = prepared_state
            .goal
            .ok_or_else(|| LifecycleError::from(GoalRefusal::NoActiveGoal))?;
        let publication = append.compare_and_append_lifecycle(expected, event)?;
        require_publication(publication.clone())?;
        Ok(LifecycleMutation {
            value: prepared,
            publication: Some(publication),
        })
    }

    /// Explicit operator resume: preserve the automatic goal and grant one more batch.
    pub fn resume_goal(
        &self,
        append: &dyn LeasedLifecycleAppend,
        expected: Seq,
    ) -> Result<LifecycleMutation<GoalRecord>, LifecycleError> {
        let goal = self
            .goal(append.session_id())?
            .ok_or(GoalRefusal::NoActiveGoal)?;
        if goal.owner != GoalOwner::Automated
            || goal.state != GoalState::Active
            || goal.continuation_turns
                < goal
                    .continuation_budget
                    .unwrap_or(crate::goal::AUTOMATIC_CONTINUATION_LIMIT)
        {
            return Err(GoalRefusal::AutomaticNotPaused.into());
        }
        self.transition_goal(
            append,
            expected,
            GoalTransition::AllowanceExtended {
                turns: crate::goal::AUTOMATIC_CONTINUATION_LIMIT,
            },
        )
    }

    pub fn transition_goal(
        &self,
        append: &dyn LeasedLifecycleAppend,
        expected: Seq,
        transition: GoalTransition,
    ) -> Result<LifecycleMutation<GoalRecord>, LifecycleError> {
        let session = append.session_id();
        let transition = match transition {
            GoalTransition::Waiting { reason } => GoalTransition::Waiting {
                reason: validate_operator_text(reason)?,
            },
            GoalTransition::Blocked { reason } => GoalTransition::Blocked {
                reason: validate_operator_text(reason)?,
            },
            GoalTransition::BlockerObserved { reason } => GoalTransition::BlockerObserved {
                reason: validate_operator_text(reason)?,
            },
            unchanged @ (GoalTransition::Achieved { .. }
            | GoalTransition::Cancelled { .. }
            | GoalTransition::AllowanceExtended { .. }) => unchanged,
        };
        self.meta(session)?;
        let state = self.state(session)?;
        let goal = state.goal.as_ref().ok_or(GoalRefusal::NoActiveGoal)?;
        goal.admits(&transition)?;
        let event = lifecycle_event(
            expected,
            self.clock.now(),
            EventKind::GoalTransitioned {
                id: goal.id,
                transition,
            },
        );
        let mut prepared_state = state.clone();
        prepared_state.apply(&event);
        let prepared = prepared_state
            .goal
            .ok_or_else(|| LifecycleError::from(GoalRefusal::NoActiveGoal))?;
        let publication = append.compare_and_append_lifecycle(expected, event)?;
        require_publication(publication.clone())?;
        Ok(LifecycleMutation {
            value: prepared,
            publication: Some(publication),
        })
    }

    fn unknown_session(&self, session: SessionId) -> LifecycleError {
        LifecycleError::UnknownSession {
            session,
            store_root: self.store.storage_root(),
        }
    }

    fn raw_meta(&self, id: SessionId) -> Result<SessionMeta, LifecycleError> {
        self.store
            .lifecycle_meta(id)?
            .ok_or_else(|| self.unknown_session(id))
    }

    fn state(&self, id: SessionId) -> Result<SessionState, LifecycleError> {
        Ok(self.replay(id)?.0)
    }

    fn replay(&self, id: SessionId) -> Result<(SessionState, Vec<ReplayFrame>), LifecycleError> {
        self.replay_prefix(id, None)
    }

    fn replay_prefix(
        &self,
        id: SessionId,
        cutoff: Option<Seq>,
    ) -> Result<(SessionState, Vec<ReplayFrame>), LifecycleError> {
        let (state, frames) = self.fold_prefix(id, cutoff, FrameMode::All)?;
        Ok((state, frames.into_frames()))
    }

    /// The state alone: no replay frame, so no per-event state snapshot.
    fn reduce_prefix(
        &self,
        id: SessionId,
        cutoff: Option<Seq>,
    ) -> Result<SessionState, LifecycleError> {
        Ok(self.fold_prefix(id, cutoff, FrameMode::Off)?.0)
    }

    /// The state and only the child-lifecycle and turn-completion events.
    fn reduce_with_child_activity(
        &self,
        id: SessionId,
    ) -> Result<(SessionState, Vec<PublicEvent>), LifecycleError> {
        let (state, frames) = self.fold_prefix(id, None, FrameMode::ChildActivity)?;
        Ok((state, frames.into_events()))
    }

    fn fold_prefix(
        &self,
        id: SessionId,
        cutoff: Option<Seq>,
        mode: FrameMode,
    ) -> Result<(SessionState, Frames), LifecycleError> {
        if self.store.is_quarantined(id)? {
            return Err(self.unknown_session(id));
        }
        let entries = self
            .store
            .entries(&id)?
            .ok_or_else(|| self.unknown_session(id))?;
        let mut state = SessionState::default();
        let mut frames = Frames::new(mode);
        let mut semantic = Seq::ZERO;
        // Receipt facts are display-only: never apply them to semantic state.
        // A fork stops at its exact semantic boundary, including receipt facts
        // before that event but not later admissions or settlements.
        let end = cutoff.map_or(entries.len(), |cutoff| {
            entries
                .iter()
                .position(
                    |entry| matches!(entry, SessionEntry::Event(event) if event.env.seq >= cutoff),
                )
                .map_or(entries.len(), |index| index + 1)
        });
        let entries = &entries[..end];
        let mut semantic_prompts = std::collections::HashSet::new();
        let mut current = None;
        for entry in entries {
            match entry {
                SessionEntry::RunTransaction(transaction) => {
                    if let RunCommand::CommandAdmitted { request_id, .. } = transaction.command() {
                        current = Some(*request_id);
                    }
                }
                SessionEntry::Event(event)
                    if matches!(event.kind, EventKind::UserPrompt { .. }) =>
                {
                    if let Some(request) = current {
                        semantic_prompts.insert(request);
                    }
                }
                _ => {}
            }
        }
        let mut admissions = std::collections::HashMap::new();
        let mut errors = std::collections::HashSet::new();
        let mut checkpoint_overflow = None;
        for (index, entry) in entries.iter().enumerate() {
            if let SessionEntry::RunTransaction(transaction) = entry {
                match transaction.command() {
                    RunCommand::CommandAdmitted {
                        request_id,
                        prompt,
                        lease,
                        ..
                    } => {
                        admissions.insert(*lease, *request_id);
                        errors.clear();
                        if !semantic_prompts.contains(request_id) {
                            frames.push(
                                || PublicEvent::ItemCompleted {
                                    turn: TurnId::from_uuid(request_id.uuid()),
                                    item: ItemId::from_uuid(request_id.uuid()),
                                    kind: crate::public::ItemKind::UserMessage,
                                    ok: true,
                                    text: Some(prompt.clone()),
                                },
                                &state,
                                (None, None),
                            );
                        }
                    }
                    RunCommand::CommandSettled { lease, settlement } => {
                        let message = match settlement {
                            RunSettlement::Interrupted { diagnostic } => {
                                Some(diagnostic.as_deref().unwrap_or("the turn failed"))
                            }
                            RunSettlement::Uncertain { diagnostic } => Some(
                                diagnostic
                                    .as_deref()
                                    .unwrap_or("the turn's execution is uncertain"),
                            ),
                            _ => None,
                        };
                        if let Some(message) = message
                            && !errors.contains(message)
                            && let Some(request_id) = admissions.get(lease)
                        {
                            frames.push(
                                || PublicEvent::Error {
                                    turn: TurnId::from_uuid(request_id.uuid()),
                                    item: None,
                                    message: message.to_owned(),
                                    kind: crate::generator::types::ErrorKind::Unclassified,
                                },
                                &state,
                                (None, None),
                            );
                        }
                    }
                    RunCommand::CancelRequested { .. } => {}
                }
            }
            if let SessionEntry::Event(event) = entry {
                if cutoff.is_some_and(|cutoff| event.env.seq > cutoff) {
                    break;
                }
                let expected = semantic.next();
                if event.env.seq != expected {
                    return Err(LifecycleError::Replay(ReplaySourceError::CorruptSession {
                        session: id,
                        reason: "semantic event sequence is not contiguous".to_owned(),
                    }));
                }
                semantic = event.env.seq;
                // Compaction completes its own turn before publishing the checkpoint.
                // Only the last turn at the source cutoff can be the recovered one.
                if mode == FrameMode::All {
                    match event.kind {
                        EventKind::ContextCompacted { source_seq, .. } => {
                            checkpoint_overflow = entries[..index].iter().rev().find_map(|entry| {
                                let SessionEntry::Event(event) = entry else {
                                    return None;
                                };
                                let EventKind::TurnCompleted { exit_reason, .. } = event.kind
                                else {
                                    return None;
                                };
                                (event.env.seq <= source_seq)
                                    .then_some((event.env.turn, exit_reason))
                            });
                        }
                        EventKind::TurnCompleted { .. } => {
                            if let Some((turn, ExitReason::ContextOverflow)) =
                                checkpoint_overflow.take()
                                && state
                                    .turns
                                    .get(&event.env.turn)
                                    .is_some_and(|turn| turn.checkpoint_continued)
                            {
                                remove_overflow_error(&mut frames.frames, turn);
                            }
                        }
                        _ => {}
                    }
                }
                state.apply(event);
                if let EventKind::Error { message, .. } = &event.kind {
                    errors.insert(message.clone());
                }
                if let Some(public) = frames.wanted().then(|| project_public(event)).flatten() {
                    frames.push(|| public, &state, (event.env.item, Some(event.env.turn)));
                }
                if let Some(public) = frames
                    .wanted()
                    .then(|| crate::public::project_child_lifecycle(event))
                    .flatten()
                {
                    frames.push(|| public, &state, (event.env.item, Some(event.env.turn)));
                }
            }
        }
        if !state.unresolved_parents.is_empty() {
            return Err(LifecycleError::Replay(ReplaySourceError::CorruptSession {
                session: id,
                reason: "event ancestry contains an unresolved parent".to_owned(),
            }));
        }
        Ok((state, frames))
    }
}

/// What a fold keeps besides the state.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameMode {
    /// The state alone.
    Off,
    /// Every public event with the state after it.
    All,
    /// Child-lifecycle and turn-completion events, without state snapshots.
    ChildActivity,
}

struct Frames {
    mode: FrameMode,
    frames: Vec<ReplayFrame>,
    events: Vec<PublicEvent>,
}

impl Frames {
    fn new(mode: FrameMode) -> Self {
        Self {
            mode,
            frames: Vec::new(),
            events: Vec::new(),
        }
    }

    fn wanted(&self) -> bool {
        self.mode != FrameMode::Off
    }

    fn push(
        &mut self,
        event: impl FnOnce() -> PublicEvent,
        state: &SessionState,
        names: (Option<ItemId>, Option<TurnId>),
    ) {
        match self.mode {
            FrameMode::Off => {}
            FrameMode::All => self.frames.push(ReplayFrame {
                event: event(),
                state: state.replay_slice(names.0, names.1),
                inherited: false,
                images: Vec::new(),
            }),
            FrameMode::ChildActivity => {
                let event = event();
                if matches!(
                    event,
                    PublicEvent::ChildLifecycle { .. } | PublicEvent::TurnCompleted { .. }
                ) {
                    self.events.push(event);
                }
            }
        }
    }

    fn into_frames(self) -> Vec<ReplayFrame> {
        self.frames
    }

    fn into_events(self) -> Vec<PublicEvent> {
        self.events
    }
}

/// A published seed alone does not mean recovery ran. Require the successor
/// to have settled its first turn as a checkpoint continuation. A normal
/// prompt (including one after explicit compaction) is not evidence of recovery.
fn starts_with_checkpoint(frames: &[ReplayFrame]) -> bool {
    frames
        .iter()
        .find_map(|frame| match &frame.event {
            PublicEvent::TurnCompleted { turn, .. } => Some(
                frame
                    .state
                    .turns
                    .get(turn)
                    .is_some_and(|turn| turn.checkpoint_continued),
            ),
            _ => None,
        })
        .unwrap_or(false)
}

fn suppress_recovered_overflow(frames: &mut Vec<ReplayFrame>) {
    let Some(PublicEvent::TurnCompleted {
        turn,
        exit_reason: ExitReason::ContextOverflow,
        ..
    }) = frames.iter().rev().find_map(|frame| match &frame.event {
        event @ PublicEvent::TurnCompleted { .. } => Some(event),
        _ => None,
    })
    else {
        return;
    };
    remove_overflow_error(frames, *turn);
}

fn remove_overflow_error(frames: &mut Vec<ReplayFrame>, turn: TurnId) {
    if let Some(position) = frames.iter().rposition(|frame| {
        matches!(
            &frame.event,
            PublicEvent::Error { turn: error_turn, kind: ErrorKind::ContextOverflow, .. }
                if *error_turn == turn
        )
    }) {
        frames.remove(position);
    }
}

/// One shared lifecycle service. Durable facts are always reconstructed from
/// the store; the run collaborator owns only live effect coordination.
pub struct SessionLifecycle<S> {
    metadata: SessionMetadata<S>,
    runs: Arc<dyn SessionRunLifecycle>,
}

impl<S> SessionLifecycle<S>
where
    S: SessionLifecycleStore,
{
    pub fn new(store: Arc<S>, runs: Arc<dyn SessionRunLifecycle>, clock: Arc<dyn Clock>) -> Self {
        Self {
            metadata: SessionMetadata::new(store, clock),
            runs,
        }
    }

    pub fn storage_root(&self) -> Option<PathBuf> {
        self.metadata.store.storage_root()
    }

    pub fn meta(&self, id: SessionId) -> Result<SessionMeta, LifecycleError> {
        self.metadata.meta(id)
    }

    /// See [`SessionMetadata::prompt_images`].
    pub fn prompt_images(&self, session: SessionId, references: &[ImageRef]) -> Vec<Image> {
        self.metadata.prompt_images(session, references)
    }

    /// The first user message journaled by an admitted request, excluding
    /// later turns and inherited history. A receipt-only request has no item.
    pub fn admitted_prompt_item(
        &self,
        id: SessionId,
        request: RequestId,
    ) -> Result<Option<ItemId>, LifecycleError> {
        if self.metadata.store.is_quarantined(id)? {
            return Err(self.metadata.unknown_session(id));
        }
        let entries = self
            .metadata
            .store
            .entries(&id)?
            .ok_or_else(|| self.metadata.unknown_session(id))?;
        let mut active = None;
        for entry in entries {
            match entry {
                SessionEntry::RunTransaction(transaction) => match transaction.command() {
                    RunCommand::CommandAdmitted {
                        request_id, lease, ..
                    } => active = (*request_id == request).then_some(*lease),
                    RunCommand::CommandSettled { lease, .. } if active == Some(*lease) => {
                        return Ok(None);
                    }
                    _ => {}
                },
                SessionEntry::Event(event)
                    if active.is_some() && matches!(event.kind, EventKind::UserPrompt { .. }) =>
                {
                    return Ok(event.env.item);
                }
                _ => {}
            }
        }
        Ok(None)
    }

    /// Creation authority remains readable for deleted ancestors of successors.
    pub fn profiles(&self, id: SessionId) -> Result<SessionProfiles, LifecycleError> {
        Ok(self.metadata.raw_meta(id)?.profiles)
    }

    /// Read the current durable goal for an attached consumer.
    pub fn goal(&self, id: SessionId) -> Result<Option<GoalRecord>, LifecycleError> {
        self.metadata.goal(id)
    }

    /// Read the same durable plan used by live consumers.
    pub fn plan(&self, id: SessionId) -> Result<crate::plan::Plan, LifecycleError> {
        Ok(self.metadata.state(id)?.plan)
    }

    /// Derive tree metadata without retaining a second lineage authority.
    pub fn lineage_info(
        &self,
        id: SessionId,
    ) -> Result<Option<SessionLineageInfo>, LifecycleError> {
        let state = self.metadata.state(id)?;
        let Some(lineage) = state.lineage else {
            return Ok(None);
        };
        let steps = walk_lineage(
            &*self.metadata.store,
            lineage,
            &mut std::collections::HashSet::from([id]),
            LineageEdges::ForksAndCompactions,
        )?;
        let source = steps.first().expect("a lineage has a source").source;
        let parent = self.metadata.state(source)?;
        let cutoff = match lineage {
            SessionLineage::Fork { at_seq, .. } => Some(at_seq),
            SessionLineage::Compaction { .. } => None,
        };
        let at_message = if let Some(cutoff) = cutoff {
            // A turn has several messages but one settled cutoff. Use its last
            // visible message as the canonical marker, also for tip forks.
            self.metadata
                .store
                .entries(&source)?
                .ok_or_else(|| self.metadata.unknown_session(source))?
                .into_iter()
                .filter_map(|entry| match entry {
                    SessionEntry::Event(event)
                        if event.env.seq <= cutoff
                            && matches!(
                                event.kind,
                                EventKind::UserPrompt { .. } | EventKind::AssistantMessage { .. }
                            ) =>
                    {
                        event.env.item
                    }
                    _ => None,
                })
                .next_back()
        } else {
            None
        };
        Ok(Some(SessionLineageInfo {
            lineage,
            root: steps.last().expect("a lineage has a root").source,
            at_message,
            source_deleted: parent.deleted,
        }))
    }

    /// Hide a session the caller refused to open (see
    /// [`SessionLifecycleStore::quarantine`]).
    pub fn quarantine(&self, id: SessionId) -> Result<(), LifecycleError> {
        Ok(self.metadata.store.quarantine(id)?)
    }

    pub fn create(&self, root: PathBuf) -> Result<CreatedSession, LifecycleError> {
        self.create_with_id(SessionId::new(), root)
    }

    pub fn create_with_id(
        &self,
        id: SessionId,
        root: PathBuf,
    ) -> Result<CreatedSession, LifecycleError> {
        self.create_with_profiles(id, root, SessionProfiles::default())
    }

    /// Publish the session and its creation authority in one durable record.
    pub fn create_with_profiles(
        &self,
        id: SessionId,
        root: PathBuf,
        profiles: SessionProfiles,
    ) -> Result<CreatedSession, LifecycleError> {
        let publication =
            self.metadata
                .store
                .publish_session(id, &root, self.metadata.clock.now(), profiles)?;
        if let LifecyclePublication::NotPublished { diagnostic } = &publication {
            return Err(LifecycleError::NotPublished(diagnostic.clone()));
        }
        Ok(CreatedSession { id, publication })
    }

    pub fn list(
        &self,
        cursor: Option<&SessionCursor>,
        limit: usize,
        root: Option<&Path>,
    ) -> Result<SessionPage, LifecycleError> {
        let limit = NonZeroUsize::new(limit)
            .ok_or(LifecycleError::InvalidLimit)?
            .get();
        let after = cursor.map(SessionCursor::decode).transpose()?;
        if after
            .as_ref()
            .is_some_and(|value| value.root.as_deref() != root)
        {
            return Err(LifecycleError::InvalidCursor);
        }
        let keyset = after.as_ref().map(|after| (after.created, after.id));
        let mut items = match self.metadata.store.catalogue_page(
            root,
            CatalogueOrder::Created,
            keyset,
            limit.saturating_add(1),
        )? {
            Some(items) => items,
            None => self.scan_catalogue(root, CatalogueOrder::Created, keyset)?,
        };
        let has_more = items.len() > limit;
        items.truncate(limit);
        let next_cursor = has_more.then(|| {
            SessionCursor::new(
                root,
                items.last().expect("a non-zero full page has a last row"),
            )
        });
        Ok(SessionPage { items, next_cursor })
    }

    /// Up to `limit` rows most recently updated first, then by id, after the
    /// session `after` at its current place. One catalogue query: a store
    /// index orders by `updated`, so no page reads the whole catalogue.
    ///
    /// A cursor session that is gone, or that `root` does not list, is an
    /// invalid cursor.
    pub fn list_recent(
        &self,
        after: Option<SessionId>,
        limit: usize,
        root: Option<&Path>,
    ) -> Result<RecentPage, LifecycleError> {
        let limit = NonZeroUsize::new(limit)
            .ok_or(LifecycleError::InvalidLimit)?
            .get();
        let keyset = match after {
            None => None,
            Some(id) => {
                let meta = self
                    .metadata
                    .store
                    .listed_meta(id)?
                    .ok_or(LifecycleError::InvalidCursor)?;
                if root.is_some_and(|root| meta.workspace_root != root) {
                    return Err(LifecycleError::InvalidCursor);
                }
                Some((meta.updated, id))
            }
        };
        let order = CatalogueOrder::Updated;
        let mut items = match self.metadata.store.catalogue_page(
            root,
            order,
            keyset,
            limit.saturating_add(1),
        )? {
            Some(items) => items,
            None => self.scan_catalogue(root, order, keyset)?,
        };
        let has_more = items.len() > limit;
        items.truncate(limit);
        Ok(RecentPage { items, has_more })
    }

    /// The catalogue of a store without an index: every manifest, filtered
    /// and sorted here.
    fn scan_catalogue(
        &self,
        root: Option<&Path>,
        order: CatalogueOrder,
        after: Option<(Timestamp, SessionId)>,
    ) -> Result<Vec<SessionMeta>, LifecycleError> {
        let mut items = self.metadata.store.list()?;
        items.retain(|meta| root.is_none_or(|root| meta.workspace_root == root));
        // The catalogue omits deleted sessions (`SessionStore::list`), so no
        // event log is read here: the cost follows the manifest count.
        let mut visible = Vec::with_capacity(items.len());
        for meta in items {
            if !self.metadata.store.is_quarantined(meta.id)? {
                visible.push(meta);
            }
        }
        let mut items = visible;
        items.sort_by(|left, right| {
            order
                .key(right)
                .cmp(&order.key(left))
                .then_with(|| left.id.cmp(&right.id))
        });
        if let Some((at, id)) = after {
            items.retain(|meta| {
                let key = order.key(meta);
                key < at || (key == at && meta.id > id)
            });
        }
        Ok(items)
    }

    /// Hold and lineage of one listed row. Reads no event log when the store
    /// keeps these facts beside the catalogue row.
    pub fn listed_row(
        &self,
        meta: &SessionMeta,
    ) -> Result<(HoldState, Option<SessionLineageInfo>), LifecycleError> {
        let id = meta.id;
        let store = &self.metadata.store;
        let facts = store.listed_facts(id)?;
        let hold = match facts {
            Some(facts) if facts.deleted => return Err(LifecycleError::Deleted),
            Some(facts) => hold_state(facts.pause),
            None => self.hold(id)?,
        };
        match self.listed_lineage(meta, facts.and_then(|facts| facts.lineage_anchor)) {
            // Lineage is optional display data. An absent ancestor must not
            // hide a locally readable row or imply that its source was deleted.
            Err(LifecycleError::UnknownSession { session, .. }) if session != id => {
                tracing::warn!(session = %id, ancestor = %session, "session/list omitted unavailable lineage for a readable session");
                Ok((hold, None))
            }
            result => result.map(|lineage| (hold, lineage)),
        }
    }

    fn listed_lineage(
        &self,
        meta: &SessionMeta,
        anchor: Option<LineageAnchor>,
    ) -> Result<Option<SessionLineageInfo>, LifecycleError> {
        let id = meta.id;
        let store = &self.metadata.store;
        let Some(lineage) = meta.lineage else {
            return Ok(None);
        };
        let Some(anchor) = anchor else {
            let mut visited = std::collections::HashSet::from([id]);
            let mut edge = lineage;
            let root = loop {
                let (SessionLineage::Fork { source, .. }
                | SessionLineage::Compaction { source, .. }) = edge;
                if !visited.insert(source) {
                    return Err(ReplayError::Cycle { session: source }.into());
                }
                let parent = store
                    .listed_meta(source)?
                    .ok_or_else(|| self.metadata.unknown_session(source))?;
                match parent.lineage {
                    Some(next) => edge = next,
                    None => break source,
                }
            };
            let at_message = match lineage {
                SessionLineage::Fork { source, at_seq, .. } => {
                    store.listed_message_at(source, at_seq)?
                }
                SessionLineage::Compaction { .. } => None,
            };
            let anchor = LineageAnchor { root, at_message };
            if let Err(error) = store.cache_lineage_anchor(id, anchor) {
                tracing::warn!(session = %id, %error, "lineage anchor could not be cached");
            }
            return self.listed_lineage(meta, Some(anchor));
        };
        let (SessionLineage::Fork { source, .. } | SessionLineage::Compaction { source, .. }) =
            lineage;
        let source_deleted = match store.listed_facts(source)? {
            Some(source_facts) => source_facts.deleted,
            None => self.metadata.state(source)?.deleted,
        };
        Ok(Some(SessionLineageInfo {
            lineage,
            root: anchor.root,
            at_message: anchor.at_message,
            source_deleted,
        }))
    }

    pub async fn load(
        &self,
        id: SessionId,
        root: &Path,
    ) -> Result<SessionAttachment, LifecycleError> {
        self.activate(id, root, Some(LineageEdges::Forks)).await
    }

    /// Replay the logical conversation, including its compacted epochs.
    pub async fn load_conversation(
        &self,
        id: SessionId,
        root: &Path,
    ) -> Result<SessionAttachment, LifecycleError> {
        self.activate(id, root, Some(LineageEdges::ForksAndCompactions))
            .await
    }

    pub async fn resume(
        &self,
        id: SessionId,
        root: &Path,
    ) -> Result<SessionAttachment, LifecycleError> {
        self.activate(id, root, None).await
    }

    pub async fn attach(
        &self,
        id: SessionId,
        root: &Path,
    ) -> Result<SessionAttachment, LifecycleError> {
        self.resume(id, root).await
    }

    async fn activate(
        &self,
        id: SessionId,
        root: &Path,
        replay: Option<LineageEdges>,
    ) -> Result<SessionAttachment, LifecycleError> {
        let meta = self.metadata.raw_meta(id)?;
        if meta.workspace_root != root {
            return Err(LifecycleError::RootMismatch {
                stored: meta.workspace_root,
                requested: root.to_path_buf(),
            });
        }
        // Without a replay request only the child activity is read from the
        // journal, so no state snapshot is built per event.
        let (state, mut frames, child_events) = if replay.is_some() {
            let (state, frames) = self.metadata.replay(id)?;
            (state, frames, None)
        } else {
            let (state, events) = self.metadata.reduce_with_child_activity(id)?;
            (state, Vec::new(), Some(events))
        };
        if state.deleted {
            return Err(LifecycleError::Deleted);
        }
        if replay.is_some() {
            self.metadata.hydrate_prompt_images(id, &mut frames);
        }
        self.metadata
            .store
            .note_opened(id, self.metadata.clock.now())?;
        if self.runs.activity(id).await? == SessionActivity::Uncertain {
            return Err(LifecycleError::EffectUncertain);
        }
        // Another connection may have quarantined the session while activity
        // was awaited; the check inside `replay` ran before that.
        if self.metadata.store.is_quarantined(id)? {
            return Err(self.metadata.unknown_session(id));
        }
        let child_activity = child_events.unwrap_or_else(|| {
            frames
                .iter()
                .filter(|frame| {
                    matches!(
                        frame.event,
                        PublicEvent::ChildLifecycle { .. } | PublicEvent::TurnCompleted { .. }
                    )
                })
                .map(|frame| frame.event.clone())
                .collect()
        });
        if let Some(edges) = replay
            && let Some(lineage) = state.lineage
        {
            let steps = walk_lineage(
                &*self.metadata.store,
                lineage,
                &mut std::collections::HashSet::from([id]),
                edges,
            )?;
            let mut crossed_fork = false;
            let mut continued = starts_with_checkpoint(&frames);
            let mut epochs = Vec::with_capacity(steps.len() + 1);
            epochs.push(frames);
            for step in steps {
                let (cutoff, recovered) = match step.edge {
                    SessionLineage::Fork { at_seq, .. } => {
                        crossed_fork = true;
                        (at_seq, false)
                    }
                    SessionLineage::Compaction { source_seq, .. } => (source_seq, continued),
                };
                let (_, mut ancestor) = self.metadata.replay_prefix(step.source, Some(cutoff))?;
                self.metadata
                    .hydrate_prompt_images(step.source, &mut ancestor);
                continued = starts_with_checkpoint(&ancestor);
                if recovered {
                    suppress_recovered_overflow(&mut ancestor);
                }
                if crossed_fork {
                    for frame in &mut ancestor {
                        frame.inherited = true;
                    }
                }
                epochs.push(ancestor);
            }
            frames = epochs.into_iter().rev().flatten().collect();
        }
        let context_window = ManifestEvidence::rebuild(&*self.metadata.store, &id)?
            .generations()
            .last()
            .and_then(|generation| generation.capabilities().max_context_tokens);
        Ok(SessionAttachment {
            id,
            root: root.to_path_buf(),
            meta,
            context_window,
            context: state.context,
            monetary_cost: state.monetary_cost().copied(),
            replay: if replay.is_some() { frames } else { Vec::new() },
            child_activity,
        })
    }

    pub async fn fork(&self, source: SessionId) -> Result<CreatedSession, LifecycleError> {
        self.fork_as(source, SessionId::new()).await
    }

    /// Fork under a target id the caller already holds, so it can keep the
    /// child out of sight from the moment the fork is published.
    pub async fn fork_as(
        &self,
        source: SessionId,
        target: SessionId,
    ) -> Result<CreatedSession, LifecycleError> {
        let _source_lease = self.require_inactive(source).await?;
        self.metadata.meta(source)?;
        let state = self.metadata.reduce_prefix(source, None)?;
        let prepared = PreparedFork::new(source, &state, self.metadata.clock.now())?;
        let publication = self.publish_prepared_fork(target, &prepared)?;
        Ok(CreatedSession {
            id: target,
            publication: publication.into(),
        })
    }

    /// Fork a settled tip, or an immutable completed prefix while the source is busy.
    pub async fn fork_for_prompt(
        &self,
        source: SessionId,
    ) -> Result<CreatedSession, LifecycleError> {
        let _lease = match self.require_inactive(source).await {
            Ok(lease) => Some(lease),
            Err(LifecycleError::LeaseHeld | LifecycleError::Active) => None,
            Err(error) => return Err(error),
        };
        self.metadata.meta(source)?;
        let at = self.metadata.clock.now();
        let prepared = if _lease.is_some() {
            let state = self.metadata.state(source)?;
            PreparedFork::for_prompt(source, &state, at).ok()
        } else {
            None
        };
        let prepared = match prepared {
            Some(prepared) => prepared,
            None => {
                let state = self.completed_prefix(source)?;
                PreparedFork::for_prompt(source, &state, at)?
            }
        };
        let id = SessionId::new();
        let publication = self.publish_prepared_fork(id, &prepared)?;
        Ok(CreatedSession {
            id,
            publication: publication.into(),
        })
    }

    /// Fork an inactive source at its tip, as [`Self::fork_as`] does, or a
    /// busy source at its last successfully completed turn. A turn that is
    /// still being written is never copied, and the fork does not wait for it.
    pub async fn fork_settled_as(
        &self,
        source: SessionId,
        target: SessionId,
    ) -> Result<CreatedSession, LifecycleError> {
        let lease = match self.require_inactive(source).await {
            Ok(lease) => Some(lease),
            Err(LifecycleError::LeaseHeld | LifecycleError::Active) => None,
            Err(error) => return Err(error),
        };
        self.metadata.meta(source)?;
        let state = match &lease {
            Some(_) => self.metadata.reduce_prefix(source, None)?,
            None => self.completed_prefix(source)?,
        };
        let prepared = PreparedFork::new(source, &state, self.metadata.clock.now())?;
        let publication = self.publish_prepared_fork(target, &prepared)?;
        drop(lease);
        Ok(CreatedSession {
            id: target,
            publication: publication.into(),
        })
    }

    /// The source state up to its last successfully completed turn: a prefix
    /// a running writer only appends after, so it is immutable without the
    /// writer lease.
    fn completed_prefix(&self, source: SessionId) -> Result<SessionState, LifecycleError> {
        let entries = self
            .metadata
            .store
            .entries(&source)?
            .ok_or_else(|| self.metadata.unknown_session(source))?;
        let cutoff = entries
            .iter()
            .rev()
            .find_map(|entry| match entry {
                SessionEntry::Event(event)
                    if matches!(event.kind, EventKind::TurnCompleted { ok: true, .. }) =>
                {
                    Some(event.env.seq)
                }
                _ => None,
            })
            .ok_or(ForkError::NoCompletedTurn)?;
        self.metadata.reduce_prefix(source, Some(cutoff))
    }

    /// Fork at a visible user or assistant message without taking the source writer lease.
    pub async fn fork_at(
        &self,
        source: SessionId,
        message: ItemId,
    ) -> Result<CreatedSession, LifecycleError> {
        self.fork_at_as(source, message, SessionId::new()).await
    }

    /// Fork at a message under an id the adapter can hide during admission.
    pub async fn fork_at_as(
        &self,
        source: SessionId,
        message: ItemId,
        target: SessionId,
    ) -> Result<CreatedSession, LifecycleError> {
        let prepared = self.prepare_fork_at(source, message)?;
        let publication = self.publish_prepared_fork(target, &prepared)?;
        Ok(CreatedSession {
            id: target,
            publication: publication.into(),
        })
    }

    /// Resolve an item through visible fork ancestry, stopping at a compaction checkpoint.
    pub fn prepare_fork_at(
        &self,
        mut source: SessionId,
        message: ItemId,
    ) -> Result<PreparedFork, LifecycleError> {
        let mut cutoff = None;
        let mut visited = std::collections::HashSet::new();
        loop {
            if !visited.insert(source) {
                return Err(ReplayError::Cycle { session: source }.into());
            }
            if self.metadata.store.is_quarantined(source)? {
                return Err(self.metadata.unknown_session(source));
            }
            let entries = self
                .metadata
                .store
                .entries(&source)?
                .ok_or_else(|| self.metadata.unknown_session(source))?;
            let mut events = Vec::new();
            let mut seq = Seq::ZERO;
            for entry in entries {
                if let SessionEntry::Event(event) = entry {
                    if cutoff.is_some_and(|cutoff| event.env.seq > cutoff) {
                        break;
                    }
                    if event.env.seq != seq.next() {
                        return Err(LifecycleError::Replay(ReplaySourceError::CorruptSession {
                            session: source,
                            reason: "semantic event sequence is not contiguous".into(),
                        }));
                    }
                    events.push(event);
                }
            }
            match PreparedFork::after_message(source, &events, message, self.metadata.clock.now()) {
                Ok(prepared) => return Ok(prepared),
                Err(ForkError::UnknownItem) => {
                    let state = SessionState::replay(events);
                    match state.lineage {
                        Some(crate::session::SessionLineage::Fork {
                            source: ancestor,
                            at_seq,
                            neutral: false,
                        }) => {
                            source = ancestor;
                            cutoff = Some(at_seq);
                        }
                        _ => return Err(ForkError::UnknownItem.into()),
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Publish a settled fork prepared under the caller's authority or from an immutable prefix.
    pub fn publish_prepared_fork(
        &self,
        target: SessionId,
        prepared: &PreparedFork,
    ) -> Result<TargetPublication, LifecycleError> {
        // Keep verified bytes alive through publication. Source journals are append-only;
        // their references retain the immutable blobs on subsequent writer recovery.
        let _pinned = ReplayContext::new(&*self.metadata.store, &*self.metadata.store)
            .replay_lineage(prepared.seed().lineage())?;
        let publication = self.metadata.store.publish_fork(target, prepared.seed());
        if !publication.switch_target() {
            return Err(LifecycleError::NotPublished(
                publication
                    .diagnostic()
                    .unwrap_or("fork was not published")
                    .to_owned(),
            ));
        }
        Ok(publication)
    }

    pub async fn delete(&self, id: SessionId) -> Result<LifecyclePublication, LifecycleError> {
        self.delete_with_force(id, false).await
    }

    /// Force acknowledges uncertain effects, never a live writer or a hold.
    /// History remains intact for descendants and audit.
    pub async fn delete_with_force(
        &self,
        id: SessionId,
        force: bool,
    ) -> Result<LifecyclePublication, LifecycleError> {
        let append = self.lifecycle_lease(id)?;
        let state = self.metadata.state(id)?;
        if state.deleted {
            return Ok(LifecyclePublication::Published);
        }
        if self.metadata.hold(id)? != HoldState::Running {
            return Err(LifecycleError::Held);
        }
        match self.runs.activity(id).await? {
            SessionActivity::Active => return Err(LifecycleError::Active),
            SessionActivity::LeaseHeld => return Err(LifecycleError::LeaseHeld),
            SessionActivity::Uncertain if !force => return Err(LifecycleError::EffectUncertain),
            _ => {}
        }
        let entries = self
            .metadata
            .store
            .entries(&id)?
            .ok_or_else(|| self.metadata.unknown_session(id))?;
        let status = entries.iter().rev().find_map(|entry| match entry {
            SessionEntry::RunTransaction(transaction) => Some(transaction.status()),
            _ => None,
        });
        if !force
            && matches!(
                status,
                Some(
                    crate::run::RunStatus::Uncertain
                        | crate::run::RunStatus::Running
                        | crate::run::RunStatus::Cancelling
                )
            )
        {
            return Err(LifecycleError::EffectUncertain);
        }
        let expected = state.last_seq;
        let event = lifecycle_event(
            expected,
            self.metadata.clock.now(),
            EventKind::SessionDeleted,
        );
        let publication = append.compare_and_append_lifecycle(expected, event)?;
        require_publication(publication.clone())?;
        Ok(publication)
    }

    /// Ask this session to stop at its next boundary and hold there.
    ///
    /// Two paths and one meaning. A session with a turn running is told
    /// through the run seam and answers `Pending`: the turn owns the writer
    /// lease, so it is the only party that may record the boundary, and it
    /// records it when it gets there. A session with nothing running has
    /// already reached one, so the boundary is written here under an inactive
    /// lease and the answer is `Paused`.
    ///
    /// The order matters. The run seam is asked first, so a turn that starts
    /// between the two steps sees the hold rather than slipping past a lease
    /// check that found nothing to stop.
    pub async fn pause(
        &self,
        id: SessionId,
        request: RequestId,
    ) -> Result<HoldState, LifecycleError> {
        self.metadata.meta(id)?;
        // Before the run is signalled, not after: a request this session has
        // already paused under has been acted on once, and delivering it to a
        // turn again would stop a turn nobody asked to stop.
        if self.metadata.receipts(id)?.paused(request) {
            return Ok(HoldState::Paused);
        }
        if self.runs.hold(id, request).await? {
            return Ok(HoldState::Pending);
        }
        let append = self.require_inactive(id).await?;
        let expected = self.metadata.state(id)?.last_seq;
        self.metadata.pause(append.as_ref(), expected, request)
    }

    /// Release a hold that is durably in place.
    ///
    /// `release` and not `resume`, which this type already uses for
    /// `session/resume` — reattaching a client to a session. The two are
    /// unrelated: one gives a connection a view, the other lets a stopped
    /// session run again. The wire name stays `_ego/resume` because the ADR
    /// ratified it; the collision is only in Rust.
    ///
    /// Only ever the idle path: [`SessionMetadata::release`] refuses anything
    /// but a session that is durably paused, and a durably paused session by
    /// definition has no turn left to hold the lease.
    pub async fn release(
        &self,
        id: SessionId,
        request: RequestId,
    ) -> Result<HoldState, LifecycleError> {
        self.metadata.meta(id)?;
        // Before the lease, so a release whose reply was lost is answered
        // again even though the session has since been given more work — the
        // lease would have refused it as active and reported the opposite of
        // what happened.
        if self.metadata.receipts(id)?.resumed(request) {
            return Ok(HoldState::Running);
        }
        let append = self.require_inactive(id).await?;
        let expected = self.metadata.state(id)?.last_seq;
        self.metadata.release(append.as_ref(), expected, request)
    }

    /// The hold this session is under right now.
    pub fn hold(&self, id: SessionId) -> Result<HoldState, LifecycleError> {
        self.metadata.hold(id)
    }

    /// Acquisition is shared; each operation keeps its own activity policy.
    /// In particular, delete can explicitly acknowledge uncertainty, but never
    /// a foreign owner or a busy retained turn guard.
    fn lifecycle_lease(
        &self,
        id: SessionId,
    ) -> Result<Box<dyn InactiveSessionLease + '_>, LifecycleError> {
        Ok(match self.metadata.store.borrow_retained_lease(id)? {
            Some(lease) => lease,
            None => self.metadata.store.acquire_inactive_lease(id)?,
        })
    }

    async fn require_inactive(
        &self,
        id: SessionId,
    ) -> Result<Box<dyn InactiveSessionLease + '_>, LifecycleError> {
        let lease = self.lifecycle_lease(id)?;
        match self.runs.activity(id).await? {
            SessionActivity::Inactive => {}
            SessionActivity::LeaseHeld => return Err(LifecycleError::LeaseHeld),
            SessionActivity::Active => return Err(LifecycleError::Active),
            SessionActivity::Uncertain => return Err(LifecycleError::EffectUncertain),
        }
        Ok(lease)
    }

    pub async fn close(&self, id: SessionId) -> Result<ClosedSession, LifecycleError> {
        self.metadata.meta(id)?;
        match self.runs.cancel_and_settle(id).await {
            Err(LifecycleError::EffectUncertain)
                if self.runs.activity(id).await? == SessionActivity::Uncertain =>
            {
                // Abandon the session without claiming its effect was resolved.
                // Keep the run log intact and durably prevent later activation.
                self.quarantine(id)?;
                Ok(ClosedSession {
                    id,
                    cancelled: false,
                })
            }
            result => result,
        }
    }
}

/// The reduction's hold, in the vocabulary a host is answered in.
fn hold_state(pause: PauseState) -> HoldState {
    match pause {
        PauseState::Running => HoldState::Running,
        PauseState::Requested { .. } => HoldState::Pending,
        PauseState::Paused { .. } => HoldState::Paused,
    }
}

fn lifecycle_event(previous: Seq, at: Timestamp, kind: EventKind) -> DomainEvent {
    let mut seq = previous;
    seq.next();
    DomainEvent {
        env: Envelope {
            seq,
            id: EventId::new(),
            turn: TurnId::new(),
            item: None,
            parent: None,
            ts: at,
            producer: Producer::Main,
        },
        kind,
    }
}

const OPERATOR_TEXT_MAX_BYTES: usize = 1024;

fn validate_operator_text(text: String) -> Result<String, LifecycleError> {
    let text = text.trim().to_owned();
    if text.is_empty() || text.len() > OPERATOR_TEXT_MAX_BYTES || text.chars().any(char::is_control)
    {
        return Err(LifecycleError::InvalidText);
    }
    Ok(text)
}

fn require_publication(publication: LifecyclePublication) -> Result<(), LifecycleError> {
    match publication {
        LifecyclePublication::NotPublished { diagnostic } => {
            Err(LifecycleError::NotPublished(diagnostic))
        }
        LifecyclePublication::Published
        | LifecyclePublication::PublishedWithProjectionWarning { .. }
        | LifecyclePublication::PublishedDurabilityUncertain { .. } => Ok(()),
    }
}
