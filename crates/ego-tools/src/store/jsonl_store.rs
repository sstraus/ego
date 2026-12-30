//! `JsonlStore`: the filesystem `SessionStore` — a JSONL event log plus a
//! JSON manifest, per session directory (`ARCHITECTURE.md` ).
//!
//! ```text
//! <root>/<session-id>/
//!     manifest.json      # private RunManifest, replaced atomically
//!     events.jsonl        # the log; first line is a versioned header record
//! ```

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use ego_core::compact::{CompactionTargetError, CompactionTargetFacts, CompactionTargetPort};
use ego_core::event::domain::{DomainEvent, EventKind, GenerationRole};
use ego_core::event::hook::HookCatalogueEvidence;
use ego_core::event::id::{ItemId, Producer, Seq, SessionId};
use ego_core::event::time::Timestamp;
use ego_core::evidence::{
    ConfigProvenance, EvidenceError, EvidenceKey, EvidenceLogSource, EvidenceRecord, EvidenceWrite,
    ManifestEvidence, ManifestEvidenceError, RunContextEvidence, RunInvocationId,
};
use ego_core::generator::attempt::AttemptRef;
use ego_core::permit::ExecObservation;
use ego_core::run::{RunAppend, RunCommand, RunRevision, RunTransaction};
use ego_core::session::{
    ReplaySource, ReplaySourceError, SessionBlobSource, SessionLineage, TargetPublication,
    TargetSeed,
};
use ego_core::session_lifecycle::{
    CatalogueOrder, InactiveSessionLease, LeasedLifecycleAppend, LifecycleAppendError,
    LifecycleError, LifecyclePublication, LineageAnchor, ListedFacts, SessionLifecycleStore,
};
use ego_core::state::{PauseState, SessionState};
use ego_core::store::blob::{BlobError, BlobRef, BlobStore};
use ego_core::store::codec::{
    CodecError, Header, StoreLine, StoreRecord, decode_line, encode_header, encode_record,
    is_readable_codec,
};
use ego_core::store::session_store::{
    SessionEntry, SessionMeta, SessionProfiles, SessionStore, StoreError,
};
use fd_lock::RwLock;
use futures::stream::{self, BoxStream};

use super::blob::SessionBlobStore;
use super::catalogue::{SessionTable, discard_if_corrupt};
use super::io::{AtomicReplacePublication, SessionLogWriter, StoreIo, tmp_path_for};
use super::lease::Lease;
use super::snapshot::{self, LogPrefix, SnapshotRejection};
use super::writer::OpenError;

// Bound replay work by applied event count, independently of session activity.
const SNAPSHOT_EVERY: usize = 500;

/// Filesystem-private cache projection. The public store port exposes only
/// [`SessionMeta`]; execution and admitted-hook evidence remain internal log
/// facts, projected here only for bounded catalogue reads and recovery.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RunManifest {
    #[serde(flatten)]
    meta: SessionMeta,
    /// Actual named account selected in the journal, never inferred from config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    connection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    execution: Option<ExecObservation>,
    #[serde(default)]
    hooks: HookCatalogueEvidence,
    #[serde(default)]
    evidence: ManifestEvidence,
    #[serde(default)]
    deleted: bool,
    /// Hold state, kept so a listing reads no log. Absent in a manifest written
    /// before this field existed; the first listing derives and persists it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pause: Option<PauseState>,
    /// Root and cutoff message of `meta.lineage`, derived once on first listing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lineage_anchor: Option<LineageAnchor>,
}

/// Catalogue-only decoding. Do not flatten `SessionMeta` here: serde's
/// flattened-field buffer would materialize the ignored execution evidence.
#[derive(serde::Deserialize)]
struct CatalogueManifest {
    #[serde(default)]
    profiles: SessionProfiles,
    id: SessionId,
    workspace_root: PathBuf,
    model: Option<String>,
    created: Timestamp,
    updated: Timestamp,
    title: Option<String>,
    summary: Option<String>,
    #[serde(default)]
    summary_failures: u32,
    lineage: Option<SessionLineage>,
    #[serde(default)]
    deleted: bool,
    pause: Option<PauseState>,
    lineage_anchor: Option<LineageAnchor>,
}

impl CatalogueManifest {
    fn meta(self) -> SessionMeta {
        SessionMeta {
            profiles: self.profiles,
            id: self.id,
            workspace_root: self.workspace_root,
            model: self.model,
            created: self.created,
            updated: self.updated,
            title: self.title,
            summary: self.summary,
            summary_failures: self.summary_failures,
            lineage: self.lineage,
        }
    }
}

#[derive(Default)]
struct CatalogueMarkers {
    messages: Vec<(Seq, ItemId)>,
    models: Vec<(Seq, String)>,
    lineage: Vec<(Seq, SessionLineage)>,
}

struct CatalogueLog {
    revision: Option<super::FileRevision>,
    meta: SessionMeta,
    pause: PauseState,
    deleted: bool,
    clean: bool,
    markers: CatalogueMarkers,
}

impl RunManifest {
    fn ci_context(evidence: &ManifestEvidence) -> Option<&RunContextEvidence> {
        evidence.run_contexts().iter().find(|context| {
            matches!(
                context.config(),
                ConfigProvenance::Resolved { profile: Some(profile) } if ego_core::config::is_ci(Some(&profile.name))
            )
        })
    }

    fn omit_ci_prose(&mut self, log_evidence: Option<&ManifestEvidence>) {
        if Self::ci_context(&self.evidence).is_some()
            || log_evidence.is_some_and(|evidence| Self::ci_context(evidence).is_some())
        {
            self.meta.title = None;
            self.meta.summary = None;
        }
    }

    /// History belongs to events.jsonl. Keep the latest admission and Main
    /// admission, current context, and one sticky CI provenance receipt so
    /// later non-CI activity cannot expose prose from a formerly CI session.
    fn bound_evidence(&mut self) -> Result<(), StoreError> {
        let latest_context = self.evidence.run_contexts().last();
        let latest_generation = self.evidence.generations().last();
        let latest_main = self
            .evidence
            .generations()
            .iter()
            .rfind(|admission| admission.role() == GenerationRole::Main);
        let ci = Self::ci_context(&self.evidence);
        let records = self
            .evidence
            .run_contexts()
            .iter()
            .filter(|context| Some(*context) == latest_context || Some(*context) == ci)
            .cloned()
            .map(EvidenceRecord::RunContext)
            .chain(
                self.evidence
                    .generations()
                    .iter()
                    .filter(|admission| {
                        Some(*admission) == latest_generation || Some(*admission) == latest_main
                    })
                    .cloned()
                    .map(EvidenceRecord::GenerationAdmission),
            )
            .collect::<Vec<_>>();
        self.evidence = ManifestEvidence::from_records(&records)
            .map_err(|error| invalid_log(error.to_string()))?;
        Ok(())
    }
}

#[derive(Clone)]
struct LogManifestFacts {
    connection: Option<String>,
    profiles: SessionProfiles,
    created: Timestamp,
    workspace_root: PathBuf,
    last_ts: Option<Timestamp>,
    model: Option<String>,
    lineage: Option<SessionLineage>,
    execution: Option<ExecObservation>,
    hooks: HookCatalogueEvidence,
    evidence: ManifestEvidence,
    title: Option<String>,
    summary: Option<String>,
    summary_failures: u32,
    deleted: bool,
    pause: PauseState,
}

fn meta_from_log_facts(id: SessionId, facts: &LogManifestFacts) -> SessionMeta {
    SessionMeta {
        profiles: facts.profiles.clone(),
        id,
        workspace_root: facts.workspace_root.clone(),
        model: facts.model.clone(),
        created: facts.created,
        updated: facts.last_ts.unwrap_or(facts.created),
        title: facts.title.clone(),
        summary: facts.summary.clone(),
        summary_failures: facts.summary_failures,
        lineage: facts.lineage,
    }
}

/// Lease-local evidence facts derived from the repaired valid prefix.
/// The session log remains the only authority and this value is never stored.
#[derive(Debug, Default)]
pub(super) struct EvidenceIndex {
    records: HashMap<EvidenceKey, EvidenceRecord>,
    attempt_owners: HashMap<AttemptRef, RunInvocationId>,
}

impl EvidenceIndex {
    fn from_records(id: SessionId, records: Vec<EvidenceRecord>) -> Result<Self, StoreError> {
        let mut index = Self::default();
        for record in records {
            if let Some(error) = record.current_schema_error() {
                return Err(invalid_log(error.to_string()));
            }
            let key = record.key();
            if key.session() != id || index.records.contains_key(&key) {
                return Err(invalid_log(
                    "conflicting evidence key in the valid session prefix",
                ));
            }
            if let EvidenceKey::GenerationAdmission {
                session,
                invocation,
                attempt,
            } = key.clone()
            {
                if let EvidenceRecord::GenerationAdmission(admission) = &record
                    && let Some(digest) = admission.tool_catalogue()
                    && !index.records.contains_key(&EvidenceKey::ToolCatalogue {
                        session,
                        digest: digest.clone(),
                    })
                {
                    return Err(invalid_log(
                        "generation evidence precedes its tool catalogue",
                    ));
                }
                let context = EvidenceKey::RunContext {
                    session,
                    invocation,
                };
                if !index.records.contains_key(&context) {
                    return Err(invalid_log(
                        "generation evidence precedes its run context in the valid prefix",
                    ));
                }
                if index
                    .attempt_owners
                    .insert(attempt, invocation)
                    .is_some_and(|owner| owner != invocation)
                {
                    return Err(invalid_log(
                        "one attempt is owned by two invocations in the valid prefix",
                    ));
                }
            }
            index.records.insert(key, record);
        }
        Ok(index)
    }
}

#[derive(Debug, Clone, Copy)]
struct RunLogState {
    revision: Option<RunRevision>,
    last_position: Seq,
}

/// What [`JsonlStore::recover`] actually had to repair.
///
/// Returned rather than swallowed because "we silently rewrote your session
/// log" is not something a store should do invisibly: a caller decides
/// whether dropping N events is routine (the last append was interrupted)
/// or alarming (half the session vanished). Every field is zero/false on
/// the overwhelmingly common path where nothing was wrong.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Repair {
    /// Bytes cut from a torn tail.
    pub truncated_bytes: u64,
    /// Lines those bytes contained — a torn final line counts as one.
    pub dropped_lines: usize,
    /// Whether the manifest was rewritten from the log.
    pub manifest_rebuilt: bool,
    /// Whether a scratch file orphaned mid-`replace_atomic` was removed.
    pub removed_tmp: bool,
}

impl Repair {
    /// Whether anything at all was repaired.
    pub fn is_clean(&self) -> bool {
        *self == Self::default()
    }
}

/// Check the log's header line and return the offset just past it.
///
/// **Separate from the tail scan below, and the separation is the point.**
/// The header is not a candidate for repair. A prefix scan that rejects the
/// line at index 0 has established a valid prefix of zero bytes, and a
/// caller that then truncates to that length deletes the entire session —
/// which is what this store did, reporting it as an ordinary `Repair`. See
/// `ARCHITECTURE.md`.
///
/// So the header is answered here, before anything is allowed to remove a
/// byte. `read` and `recover` both come through this function so the two
/// cannot drift on what a readable header is.
///
/// `Ok(None)` is the one case where damaged-header bytes may still be thrown
/// away: no newline anywhere means the file is a single unterminated line, so
/// by this store's own durability rule there is no complete header **and no
/// record can exist under it** — nothing to lose. That is an interrupted
/// first append, the ordinary way a session dies before it begins, and
/// refusing it would leave a brand-new session permanently unopenable over
/// bytes that never held an event. Every other damaged header has a
/// terminated line, and therefore may have records beneath it.
fn decoded_header(bytes: &[u8]) -> Result<Option<(Header, usize)>, StoreError> {
    let Some(offset) = bytes.iter().position(|&b| b == b'\n') else {
        return Ok(None);
    };
    match decode_line(&bytes[..offset]) {
        Ok(StoreLine::Header(header)) => Ok(Some((header, offset + 1))),
        Ok(StoreLine::Record(_) | StoreLine::Unknown(_)) => Err(StoreError::MissingHeader),
        Err(e) => Err(StoreError::UnreadableHeader {
            reason: e.to_string(),
        }),
    }
}

fn header_end(bytes: &[u8]) -> Result<Option<usize>, StoreError> {
    match decoded_header(bytes)? {
        Some((header, end)) if is_readable_codec(header.v) => Ok(Some(end)),
        // ADR §3. Nothing compared `v` before, so a log written by a later
        // build was read as though it were this version's.
        Some((header, _)) => Err(StoreError::UnsupportedLog { found: header.v }),
        None => Ok(None),
    }
}

/// The end of the last *complete, valid* record line in `bytes`, plus how
/// many lines were rejected from there on. `start` is [`header_end`]'s
/// offset: the header is already validated and is never a repair candidate.
///
/// A line counts as durable only if it is terminated by a newline: a final
/// line without one is by definition a half-finished append, which is the
/// single most likely crash artefact for an append-only log. Beyond that,
/// every line must decode — checksum included — and must be a recognised
/// record or a syntactically valid unknown line. Unknown lines are immutable
/// bytes owned by a newer codec; recovery preserves them rather than treating
/// them as torn tail.
///
/// The scan stops at the *first* rejected line rather than skipping it and
/// resuming, and everything after it is dropped too. That is deliberate: a
/// gap in an append-only log means the byte stream desynchronised, so
/// "valid" lines after the gap are not trustworthy neighbours — they are
/// bytes that happened to parse.
fn valid_prefix(bytes: &[u8], start: usize) -> (usize, usize) {
    let mut end = start;
    for (range, record) in records(bytes, start, UnknownPolicy::Preserve) {
        if record.is_err() {
            break;
        }
        end = range.end;
    }

    // Count what is being discarded, in lines rather than just bytes, so a
    // caller can tell "the last append was cut short" (1) from "the log
    // desynchronised early" (many).
    let dropped = if end < bytes.len() {
        bytes[end..].split(|&b| b == b'\n').count() - usize::from(bytes.ends_with(b"\n"))
    } else {
        0
    };
    (end, dropped)
}

fn invalid_log(message: impl Into<String>) -> StoreError {
    StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        message.into(),
    ))
}

fn lifecycle_publication(
    publication: AtomicReplacePublication,
    manifest_diagnostic: Option<String>,
) -> LifecyclePublication {
    match publication {
        AtomicReplacePublication::PublishedDurably => match manifest_diagnostic {
            Some(diagnostic) => LifecyclePublication::PublishedWithProjectionWarning { diagnostic },
            None => LifecyclePublication::Published,
        },
        AtomicReplacePublication::PublishedDurabilityUncertain { diagnostic } => {
            let diagnostic = match manifest_diagnostic {
                Some(manifest) => format!("{diagnostic}; {manifest}"),
                None => diagnostic,
            };
            LifecyclePublication::PublishedDurabilityUncertain { diagnostic }
        }
    }
}

enum RecordError {
    Codec(CodecError),
    Torn,
    Header,
    Position { expected: Seq, actual: Seq },
    Unknown(String),
}

impl std::fmt::Display for RecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Codec(error) => error.fmt(f),
            Self::Torn => f.write_str("session log has a torn tail"),
            Self::Header => f.write_str("session log contains a second header"),
            Self::Position { expected, actual } => write!(
                f,
                "session record position is not contiguous: expected {expected:?}, found {actual:?}"
            ),
            Self::Unknown(reason) => write!(f, "unknown session record: {reason}"),
        }
    }
}

impl From<RecordError> for StoreError {
    fn from(error: RecordError) -> Self {
        match error {
            RecordError::Codec(error) => Self::Codec(error),
            error => invalid_log(error.to_string()),
        }
    }
}

#[derive(Clone, Copy)]
enum UnknownPolicy {
    /// Recovery must not truncate an opaque complete physical record. It
    /// cannot replay it, but can distinguish it from a torn write.
    Preserve,
    Reject,
}

fn records(
    bytes: &[u8],
    start: usize,
    unknown: UnknownPolicy,
) -> impl Iterator<
    Item = (
        std::ops::Range<usize>,
        Result<Option<StoreRecord>, RecordError>,
    ),
> + '_ {
    let mut end = start;
    bytes[start..]
        .split_inclusive(|&byte| byte == b'\n')
        .map(move |line| {
            let at = end;
            end += line.len();
            let record = match line.strip_suffix(b"\n") {
                None => Err(RecordError::Torn),
                Some(line) => match decode_line(line) {
                    Ok(StoreLine::Record(record)) => Ok(Some(record)),
                    Ok(StoreLine::Unknown(_)) if matches!(unknown, UnknownPolicy::Preserve) => {
                        Ok(None)
                    }
                    Ok(StoreLine::Unknown(_)) => {
                        Err(RecordError::Unknown("unrecognized record shape".to_owned()))
                    }
                    Ok(StoreLine::Header(_)) => Err(RecordError::Header),
                    Err(error) => Err(RecordError::Codec(error)),
                },
            };
            (at..end, record)
        })
}

fn entries(
    bytes: &[u8],
    start: usize,
    mut position: Seq,
) -> impl Iterator<Item = (usize, Seq, Result<SessionEntry, RecordError>)> + '_ {
    records(bytes, start, UnknownPolicy::Reject).map(move |(range, record)| {
        // The streaming reader can report one corrupt line and decode the
        // next physical slot. Strict projections stop at the first error.
        let expected = position.next();
        let entry = record.and_then(|record| {
            let record = record.expect("strict records reject opaque lines");
            if record.seq != expected {
                return Err(RecordError::Position {
                    expected,
                    actual: record.seq,
                });
            }
            serde_json::from_str(record.payload.get())
                .map_err(|error| RecordError::Unknown(error.to_string()))
        });
        (range.start, expected, entry)
    })
}

/// A `SessionId`'s value, as a plain hyphenated UUID string.
///
/// `SessionId` is a single-field tuple struct with a derived `Serialize`
/// impl, so serde treats it as a newtype and serialises it exactly as its
/// inner `Uuid` would — a plain string, no wrapper. That is the only public
/// way this crate has to read a `SessionId`'s value (its field is private,
/// with no accessor), so round-tripping through serde to name a session's
/// directory is deliberate, not a workaround.
fn session_dir_name(id: &SessionId) -> String {
    match serde_json::to_value(id).expect("SessionId always serialises") {
        serde_json::Value::String(s) => s,
        other => unreachable!("SessionId did not serialise as a JSON string: {other}"),
    }
}

/// Full session snapshots can clear an account; sparse run choices inherit it.
fn apply_connection_selection(selected: &mut Option<String>, entry: &SessionEntry) {
    match entry {
        SessionEntry::Event(event) => {
            if let EventKind::SessionSelectionsSelected { selections } = &event.kind {
                *selected = selections.connection().map(str::to_owned);
            }
        }
        SessionEntry::RunTransaction(transaction) => {
            if let Some(connection) = transaction.selections().connection() {
                *selected = Some(connection.to_owned());
            }
        }
        _ => {}
    }
}

/// The manifest facts derived from a valid log prefix.
///
/// Only ever called on a prefix [`valid_prefix`] has already accepted, so
/// every physical line here is checksummed. Payload decoding is deliberately
/// stricter: an unknown typed entry refuses projection so recovery never
/// rewrites cache state from an authority this build cannot interpret.
#[derive(Clone)]
struct ManifestProjection {
    facts: LogManifestFacts,
    state: SessionState,
    evidence_records: Vec<EvidenceRecord>,
    reachable_blobs: Vec<BlobRef>,
}

impl ManifestProjection {
    fn new(header: &Header) -> Self {
        Self {
            facts: LogManifestFacts {
                connection: None,
                profiles: header.profiles.clone(),
                created: header.created,
                workspace_root: header.workspace_root.clone(),
                last_ts: None,
                model: None,
                lineage: None,
                execution: None,
                hooks: HookCatalogueEvidence::default(),
                evidence: ManifestEvidence::default(),
                title: None,
                summary: None,
                summary_failures: 0,
                deleted: false,
                pause: PauseState::Running,
            },
            state: SessionState::default(),
            evidence_records: Vec::new(),
            reachable_blobs: Vec::new(),
        }
    }

    fn apply(&mut self, entry: SessionEntry, reduce_event: bool) {
        apply_connection_selection(&mut self.facts.connection, &entry);
        match entry {
            SessionEntry::Event(event) => {
                self.reachable_blobs.extend(event.kind.blob_references());
                self.facts.last_ts = Some(event.env.ts);
                if reduce_event {
                    self.state.apply(&event);
                }
                match event.kind {
                    EventKind::SessionDeleted => self.facts.deleted = true,
                    EventKind::CompactionSeeded {
                        source,
                        source_seq,
                        prompt_revision,
                        ..
                    } => {
                        self.facts.lineage = Some(SessionLineage::Compaction {
                            source,
                            source_seq,
                            prompt_revision,
                        })
                    }
                    EventKind::Forked {
                        source,
                        at_seq,
                        neutral,
                        ..
                    } => {
                        self.facts.lineage = Some(SessionLineage::Fork {
                            source,
                            at_seq,
                            neutral,
                        })
                    }
                    EventKind::ExecutionObserved { observation, .. } => {
                        self.facts.execution = Some(observation)
                    }
                    EventKind::HookCatalogueAdmitted { descriptors } => {
                        self.facts.hooks = descriptors
                    }
                    _ => {}
                }
            }
            SessionEntry::ModelSelected(_) => {}
            SessionEntry::NoticeDelivered(notice) => {
                self.facts.last_ts = Some(notice.delivered_at);
            }
            SessionEntry::RunTransaction(transaction) => {
                self.facts.last_ts = Some(transaction.observed_at());
            }
            SessionEntry::Evidence(record) => {
                self.facts.last_ts.get_or_insert(self.facts.created);
                if let EvidenceRecord::GenerationAdmission(admission) = &record
                    && admission.role() == GenerationRole::Main
                {
                    self.facts.model = Some(admission.target().canonical_model().0.clone());
                }
                self.evidence_records.push(record);
            }
        }
    }

    fn facts(&self) -> Result<LogManifestFacts, StoreError> {
        self.facts_for(&self.state)
    }

    fn facts_for(&self, state: &SessionState) -> Result<LogManifestFacts, StoreError> {
        let mut facts = self.facts.clone();
        facts.evidence = ManifestEvidence::from_records(&self.evidence_records)
            .map_err(|error| invalid_log(error.to_string()))?;
        facts.title = state.title.clone();
        facts.summary = state.summary.clone();
        facts.summary_failures = state.summary_failures;
        facts.pause = state.pause;
        Ok(facts)
    }
}

fn log_manifest_facts(log: &[u8]) -> Result<Option<LogManifestFacts>, StoreError> {
    log_manifest_facts_and_messages(log, None)
}

fn log_manifest_facts_and_messages(
    log: &[u8],
    mut markers: Option<&mut CatalogueMarkers>,
) -> Result<Option<LogManifestFacts>, StoreError> {
    let Some((header, start)) = decoded_header(log)? else {
        return Ok(None);
    };
    let mut projection = ManifestProjection::new(&header);
    let mut sequence = Seq::ZERO;
    for (_, position, entry) in entries(log, start, Seq::ZERO) {
        let entry = entry.map_err(|error| match error {
            RecordError::Unknown(reason) => invalid_log(format!(
                "session {} has an unknown payload at physical record {position}: {reason}",
                header.session,
            )),
            error => error.into(),
        })?;
        if let Some(markers) = markers.as_deref_mut() {
            match &entry {
                SessionEntry::Event(event) => {
                    sequence = sequence.max(event.env.seq);
                    match &event.kind {
                        EventKind::UserPrompt { .. } | EventKind::AssistantMessage { .. } => {
                            if let Some(item) = event.env.item {
                                markers.messages.push((event.env.seq, item));
                            }
                        }
                        EventKind::Forked {
                            source,
                            at_seq,
                            neutral,
                            ..
                        } => markers.lineage.push((
                            sequence,
                            SessionLineage::Fork {
                                source: *source,
                                at_seq: *at_seq,
                                neutral: *neutral,
                            },
                        )),
                        EventKind::CompactionSeeded {
                            source,
                            source_seq,
                            prompt_revision,
                            ..
                        } => markers.lineage.push((
                            sequence,
                            SessionLineage::Compaction {
                                source: *source,
                                source_seq: *source_seq,
                                prompt_revision: *prompt_revision,
                            },
                        )),
                        _ => {}
                    }
                }
                SessionEntry::Evidence(EvidenceRecord::GenerationAdmission(admission))
                    if admission.role() == GenerationRole::Main =>
                {
                    markers
                        .models
                        .push((sequence, admission.target().canonical_model().0.clone()));
                }
                _ => {}
            }
        }
        projection.apply(entry, true);
    }
    projection.facts().map(Some)
}

/// Validated prefix retained only under a live writer lease. Local appends
/// advance its file signature; unobserved changes force an authoritative scan.
struct RunCursor {
    signature: super::FileRevision,
    offset: u64,
    header: Header,
    run: RunLogState,
    projection: ManifestProjection,
}

impl RunCursor {
    fn reduce_suffix(&mut self, bytes: &[u8]) -> Result<(), StoreError> {
        reduce_run_records(bytes, &mut self.run, &mut self.projection, 0)?;
        self.offset += bytes.len() as u64;
        Ok(())
    }
}

fn reduce_run_records(
    bytes: &[u8],
    run: &mut RunLogState,
    projection: &mut ManifestProjection,
    skip_bytes: usize,
) -> Result<usize, StoreError> {
    let mut applied = 0;
    for (offset, position, entry) in entries(bytes, 0, run.last_position) {
        let entry = entry?;
        run.last_position = position;
        let reduce_event = offset >= skip_bytes;
        if let SessionEntry::RunTransaction(transaction) = &entry {
            let expected = run
                .revision
                .map(RunRevision::next)
                .unwrap_or(RunRevision::new(1));
            if transaction.revision() != expected {
                return Err(invalid_log("run transaction revisions are not contiguous"));
            }
            run.revision = Some(transaction.revision());
        }
        if reduce_event && matches!(entry, SessionEntry::Event(_)) {
            applied += 1;
        }
        projection.apply(entry, reduce_event);
    }
    Ok(applied)
}

/// Exists only while the session writer lease is held. The mutex orders local
/// mutations; the retained advisory-lock descriptor still locks each operation,
/// not the lifetime of the session (readers must remain able to replay it).
pub(super) struct AppendState {
    lock: RwLock<std::fs::File>,
    cursor: AppendCursor,
}

struct CachedWriter {
    id: SessionId,
    cursor: AppendCursor,
    reachable_blobs: Vec<BlobRef>,
}

pub(super) struct IndexedOpen {
    pub state: SessionState,
    pub repair: Repair,
    pub snapshot: Option<SnapshotRejection>,
    pub appender: Arc<Mutex<AppendState>>,
    pub reachable_blobs: Vec<BlobRef>,
    pub evidence_index: EvidenceIndex,
}

enum ProjectionInvalidation {
    Discard,
    Retain,
}

#[derive(Default)]
struct AppendCursor {
    run: Option<RunCursor>,
    next: Option<Seq>,
    log: Option<Box<dyn SessionLogWriter>>,
    // Derived by the existing reducer, never an authority separate from the log.
    // This avoids replaying the growing log for every turn-boundary synopsis.
    state: Option<SessionState>,
    events_since_snapshot: usize,
    log_prefix: LogPrefix,
    snapshot_revision: Option<super::FileRevision>,
    snapshot_rejection: Option<SnapshotRejection>,
}

struct SnapshotReplay {
    state: SessionState,
    rejection: Option<SnapshotRejection>,
    applied: usize,
    prefix: Option<LogPrefix>,
}

impl AppendCursor {
    fn record_appended(&mut self, position: Seq, line: &[u8], entry: SessionEntry) {
        if let Some(run) = &mut self.run
            && run.offset == self.log_prefix.end as u64
        {
            // The leased reducer is already current. Advance the other facts
            // alongside it so a warm reopen does not read or reduce these records.
            run.projection.apply(entry, false);
            run.run.last_position = position;
            run.offset += line.len() as u64 + 1;
        }
        self.log_prefix.append_line(line);
    }
}

/// The filesystem `SessionStore`. Real I/O goes through the injected
/// [`StoreIo`], so tests can wrap it (e.g. to count fsyncs) without faking
/// the filesystem itself.
pub struct JsonlStore {
    root: PathBuf,
    workspace: PathBuf,
    pid_index_home: Option<PathBuf>,
    appenders: Mutex<HashMap<SessionId, Weak<Mutex<AppendState>>>>,
    pub(super) retained_owners: Mutex<HashMap<SessionId, Weak<super::writer::SessionOwner>>>,
    writer_cache: Mutex<Option<CachedWriter>>,
    catalogue_logs: Mutex<HashMap<SessionId, Arc<CatalogueLog>>>,
    pub(super) io: Arc<dyn StoreIo>,
}

/// A stable last-use ordering for one resume picker. Published timestamps are
/// overlaid with pending writes; only page candidates need journal validation.
pub struct ResumeListing {
    candidates: std::vec::IntoIter<SessionId>,
}

impl ResumeListing {
    pub fn has_more(&self) -> bool {
        !self.candidates.as_slice().is_empty()
    }

    /// Skip unreadable, unpublished and unrelated sessions without taking a
    /// lock, repairing data, or emitting per-session diagnostics.
    pub fn next_page(
        &mut self,
        store: &JsonlStore,
        workspace: Option<&std::path::Path>,
        exclude: Option<SessionId>,
        limit: usize,
        keep: impl Fn(&SessionMeta) -> bool,
    ) -> Vec<SessionMeta> {
        let mut page = Vec::new();
        while page.len() < limit {
            let Some(id) = self.candidates.next() else {
                break;
            };
            if Some(id) == exclude {
                continue;
            }
            let Ok(Some(manifest)) = store.read_catalogue_manifest(&id) else {
                continue;
            };
            if manifest.id != id
                || workspace.is_some_and(|root| manifest.workspace_root != root)
                || manifest.deleted
            {
                continue;
            }
            if !matches!(store.io.exists(&store.quarantine_path(&id)), Ok(false)) {
                continue;
            }
            // A manifest is a display cache, not proof that a journal is readable.
            // Read one immutable snapshot; a torn or concurrent append is absent
            // from this listing, never repaired or protected with a writer lock.
            let Ok(Some(facts)) = store.local_lifecycle_facts(id) else {
                continue;
            };
            if facts.deleted || workspace.is_some_and(|root| facts.workspace_root != root) {
                continue;
            }
            let mut meta = meta_from_log_facts(id, &facts);
            if meta.model.is_none() {
                meta.model = manifest.model;
            }
            if keep(&meta) {
                page.push(meta);
            }
        }
        page
    }
}

impl JsonlStore {
    /// Build a store rooted at `root` (e.g. `~/.ego/sessions`), creating new
    /// sessions on behalf of `workspace`, and performing its I/O through
    /// `io`.
    ///
    /// **`workspace` is required, and it is only ever written.** It is
    /// stamped into the header of a session this store *creates* and is read
    /// back from the header of every session it lists — so `list` still
    /// returns sessions belonging to every workspace, and filtering to one is
    /// the caller's question, not this constructor's. One store serves one
    /// process, and a process has exactly one workspace: `run.rs` applies
    /// `-C DIR` before anything reads a path, so there is a single notion of
    /// "here".
    ///
    /// It must already be canonical. This type does not resolve it — that
    /// would be a second canonicaliser to keep in step with `run.rs`'s, and
    /// `AGENTS.md`'s reuse-first rule says one. A path that has not been
    /// through `std::fs::canonicalize` will not compare equal to the same
    /// directory reached through a symlink or through `/var` instead of
    /// `/private/var`, and the failure is a session that quietly does not
    /// belong to the workspace it was created in.
    pub fn new(
        root: impl Into<PathBuf>,
        workspace: impl Into<PathBuf>,
        io: Box<dyn StoreIo>,
    ) -> Self {
        Self {
            root: root.into(),
            workspace: workspace.into(),
            pid_index_home: None,
            appenders: Mutex::new(HashMap::new()),
            retained_owners: Mutex::new(HashMap::new()),
            writer_cache: Mutex::new(None),
            catalogue_logs: Mutex::new(HashMap::new()),
            io: Arc::from(io),
        }
    }

    /// Publish a host PID index for writer leases under this ego home.
    pub fn with_pid_index(mut self, home: PathBuf) -> Self {
        self.pid_index_home = Some(home);
        self
    }

    pub(super) fn index_lease(
        &self,
        lease: &Lease,
        id: &SessionId,
        pid: u32,
    ) -> std::io::Result<()> {
        if let Some(home) = &self.pid_index_home {
            lease.publish_pid_index(home, pid, id, &self.workspace, self.io.as_ref())?;
        }
        Ok(())
    }

    /// Open the immutable evidence CAS without leasing or replaying the session writer.
    pub fn probe_evidence_store(
        &self,
        session: SessionId,
        hard_cap: u64,
    ) -> Result<super::SessionEvidenceStore, ego_core::store::evidence::EvidenceError> {
        super::SessionEvidenceStore::unleased_with_io(
            &self.root,
            session,
            hard_cap,
            Arc::clone(&self.io),
        )
    }

    /// Resume uses log last-write time as last use, with descending ID ties.
    /// This deliberately differs from the authoritative updated order of `list_readable`.
    pub fn resume_listing(&self) -> Result<ResumeListing, StoreError> {
        self.resume_candidates(None, None)
    }

    pub fn resume_candidates(
        &self,
        workspace: Option<&std::path::Path>,
        matching: Option<&HashSet<SessionId>>,
    ) -> Result<ResumeListing, StoreError> {
        if let Some(ids) = matching {
            let mut ranked: Vec<_> = ids
                .iter()
                .filter_map(|id| Some((self.log_revision(id).ok()??.modified, *id)))
                .collect();
            ranked.sort_unstable_by(|a, b| b.cmp(a));
            return Ok(ResumeListing {
                candidates: ranked
                    .into_iter()
                    .map(|(_, id)| id)
                    .collect::<Vec<_>>()
                    .into_iter(),
            });
        }
        if let Some(ids) = self.resume_order(workspace) {
            return Ok(ResumeListing {
                candidates: ids.into_iter(),
            });
        }
        let mut candidates = Vec::new();
        for dir in self.io.list_dirs(&self.root)? {
            let Some(id) = dir
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.parse::<SessionId>().ok())
            else {
                continue;
            };
            let Ok(Some(revision)) = self.io.file_revision(&self.log_path(&id)) else {
                continue;
            };
            candidates.push((revision.modified, id));
        }
        candidates.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.to_string().cmp(&a.1.to_string()))
        });
        Ok(ResumeListing {
            candidates: candidates
                .into_iter()
                .map(|(_, id)| id)
                .collect::<Vec<_>>()
                .into_iter(),
        })
    }

    /// An invalidation hint for a live follower, not a substitute for replay validation.
    pub fn log_revision(&self, id: &SessionId) -> std::io::Result<Option<super::FileRevision>> {
        self.io.file_revision(&self.log_path(id))
    }

    /// Read one visible session from its authoritative log, not its manifest.
    /// Deleted and quarantined sessions are absent from the resumable catalogue.
    pub fn readable_meta(&self, id: &SessionId) -> Result<Option<SessionMeta>, StoreError> {
        match self.readable_meta_existing(id) {
            Err(StoreError::NotFound) => Ok(None),
            result => result,
        }
    }

    fn readable_meta_existing(&self, id: &SessionId) -> Result<Option<SessionMeta>, StoreError> {
        // Do not create a directory for a session that does not exist.
        if !self.io.exists(&self.log_path(id))? {
            return Err(StoreError::NotFound);
        }
        // A journal append can be visible before its final newline. Take the
        // same short lock as appenders before interpreting the snapshot.
        let mut lock = self.open_events_lock(id)?;
        let _guard = lock.write()?;
        if self.io.exists(&self.quarantine_path(id))? {
            return Ok(None);
        }
        let facts = self.lifecycle_facts(*id)?.ok_or(StoreError::NotFound)?;
        Ok((!facts.deleted).then(|| meta_from_log_facts(*id, &facts)))
    }

    /// Conversational search is a derived cache beside the authoritative logs.
    pub fn history(self: &Arc<Self>) -> super::HistoryIndex {
        super::HistoryIndex::new(self.root.join("search.sqlite"), Arc::clone(self))
    }

    /// The directory holding this store's session journals.
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    /// Enumerate local logs for cleanup, without depending on readable ancestors.
    /// Quarantine hides sessions from resume, not from an owner's explicit cleanup.
    pub fn cleanup_inventory(
        &self,
        unreadable: &mut dyn FnMut(SessionId, StoreError),
    ) -> Result<Vec<SessionMeta>, StoreError> {
        self.scan_session_meta(unreadable, |id| {
            let mut lock = self.open_events_lock(id)?;
            let _guard = lock.write()?;
            Ok(self
                .local_lifecycle_facts(*id)?
                .filter(|facts| !facts.deleted)
                .map(|facts| meta_from_log_facts(*id, &facts)))
        })
    }

    fn scan_session_meta(
        &self,
        unreadable: &mut dyn FnMut(SessionId, StoreError),
        mut read_meta: impl FnMut(&SessionId) -> Result<Option<SessionMeta>, StoreError>,
    ) -> Result<Vec<SessionMeta>, StoreError> {
        let mut metas = Vec::new();
        for dir in self.io.list_dirs(&self.root)? {
            let Some(id) = dir
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.parse::<SessionId>().ok())
            else {
                continue;
            };
            match read_meta(&id) {
                Ok(Some(meta)) => metas.push(meta),
                Ok(None) => {}
                Err(error) => unreadable(id, error),
            }
        }
        Ok(metas)
    }

    /// Permanently remove a directory only while its authoritative format is unsupported.
    /// This destructive OS operation never treats corruption as format incompatibility.
    pub fn remove_incompatible(&self, id: &SessionId) -> Result<bool, StoreError> {
        let dir = self.session_dir(id);
        if !std::fs::symlink_metadata(&dir)?.file_type().is_dir() {
            return Err(StoreError::Io(std::io::Error::other(
                "session is not a real directory",
            )));
        }
        let _lease = Lease::probe(&self.lease_path(id))?
            .ok_or_else(|| StoreError::Io(std::io::Error::other("session has an active writer")))?;
        let mut lock = self.open_events_lock(id)?;
        let _guard = lock.write()?;
        match self.local_lifecycle_facts(*id) {
            Err(StoreError::UnsupportedLog { .. }) => {
                std::fs::remove_dir_all(dir)?;
                Ok(true)
            }
            Ok(_) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(super) fn session_dir(&self, id: &SessionId) -> PathBuf {
        self.root.join(session_dir_name(id))
    }

    pub(super) fn log_path(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("events.jsonl")
    }

    /// Present once a refused session was hidden without its writer lease.
    fn quarantine_path(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("quarantined")
    }

    fn manifest_path(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("manifest.json")
    }

    fn events_lock_path(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("events.lock")
    }

    pub(super) fn open_events_lock(
        &self,
        id: &SessionId,
    ) -> Result<RwLock<std::fs::File>, StoreError> {
        match self.open_events_lock_in_session(id) {
            Ok(lock) => Ok(lock),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(self.session_dir(id))?;
                Ok(self.open_events_lock_in_session(id)?)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Open the events lock without creating a missing session directory.
    pub(super) fn open_events_lock_in_session(
        &self,
        id: &SessionId,
    ) -> std::io::Result<RwLock<std::fs::File>> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.events_lock_path(id))?;
        Ok(RwLock::new(file))
    }

    fn retain_cursor(
        &self,
        id: &SessionId,
        cursor: AppendCursor,
    ) -> Result<Arc<Mutex<AppendState>>, StoreError> {
        self.register_appender(id, self.open_events_lock(id)?, cursor)
    }

    fn register_appender(
        &self,
        id: &SessionId,
        lock: RwLock<std::fs::File>,
        cursor: AppendCursor,
    ) -> Result<Arc<Mutex<AppendState>>, StoreError> {
        let state = Arc::new(Mutex::new(AppendState { lock, cursor }));
        let mut appenders = self
            .appenders
            .lock()
            .map_err(|_| invalid_log("append registry poisoned"))?;
        appenders.retain(|_, state| state.strong_count() != 0);
        appenders.insert(*id, Arc::downgrade(&state));
        Ok(state)
    }

    fn appender(&self, id: &SessionId) -> Result<Option<Arc<Mutex<AppendState>>>, StoreError> {
        Ok(self
            .appenders
            .lock()
            .map_err(|_| invalid_log("append registry poisoned"))?
            .get(id)
            .and_then(Weak::upgrade))
    }

    /// A cursor rebuilt from a replay hashes the whole log into its prefix, so a torn
    /// last line would be bound to a snapshot that full replay does not reproduce.
    /// `recover` repairs the tail; a cursor never rebuilds over it.
    fn require_complete_tail(log: &[u8]) -> Result<(), StoreError> {
        if log.last().is_some_and(|byte| *byte != b'\n') {
            return Err(invalid_log(
                "session log ends in a torn line; recover it before appending",
            ));
        }
        Ok(())
    }

    fn read_run_cursor(
        &self,
        id: &SessionId,
        prefix: &mut LogPrefix,
    ) -> Result<Option<RunCursor>, StoreError> {
        let path = self.log_path(id);
        let Some(signature) = self.io.file_revision(&path).ok().flatten() else {
            return Ok(None);
        };
        let bytes = self.io.read(&path)?.ok_or(StoreError::NotFound)?;
        Self::require_complete_tail(&bytes)?;
        let (header, offset) = decoded_header(&bytes)?.ok_or(StoreError::MissingHeader)?;
        if !is_readable_codec(header.v) {
            return Err(StoreError::UnsupportedLog { found: header.v });
        }
        if header.session != *id {
            return Err(StoreError::WrongSession {
                expected: header.session,
                asked: *id,
            });
        }
        let mut run = RunCursor {
            signature,
            offset: offset as u64,
            projection: ManifestProjection::new(&header),
            header,
            run: RunLogState {
                revision: None,
                last_position: Seq::ZERO,
            },
        };
        run.reduce_suffix(&bytes[offset..])?;
        *prefix = LogPrefix::from_bytes(&bytes);
        Ok(Some(run))
    }

    fn sync_run_cursor(&self, id: &SessionId, run: &mut RunCursor) -> Result<(), StoreError> {
        if run.offset != run.signature.length {
            let suffix = self
                .io
                .read_from(&self.log_path(id), run.offset)?
                .ok_or(StoreError::NotFound)?;
            run.reduce_suffix(&suffix)?;
        }
        Ok(())
    }

    pub(super) fn cache_writer(
        &self,
        id: SessionId,
        appender: &Mutex<AppendState>,
        reachable_blobs: Vec<BlobRef>,
    ) {
        let Ok(mut state) = appender.lock() else {
            return;
        };
        if state.cursor.run.is_none() || state.cursor.state.is_none() {
            return;
        }
        let mut cursor = std::mem::take(&mut state.cursor);
        // Never keep descriptors alive after their writer lease is released.
        cursor.log = None;
        if let Ok(mut cache) = self.writer_cache.lock() {
            *cache = Some(CachedWriter {
                id,
                cursor,
                reachable_blobs,
            });
        }
    }

    pub(super) fn open_indexed_writer(
        &self,
        id: &SessionId,
    ) -> Result<Option<IndexedOpen>, StoreError> {
        let Some(mut cached) = self
            .writer_cache
            .lock()
            .map_err(|_| invalid_log("writer cache poisoned"))?
            .take()
        else {
            return Ok(None);
        };
        if cached.id != *id {
            return Ok(None);
        }
        let mut lock = self.open_events_lock(id)?;
        let _guard = lock.write()?;
        self.validate_run_cursor(id, &mut cached.cursor);
        let Some(run) = cached.cursor.run.as_mut() else {
            return Ok(None);
        };
        match self.io.file_revision(&self.snapshot_path(id)) {
            Ok(revision) if revision == cached.cursor.snapshot_revision => {}
            _ => return Ok(None),
        }
        // A failed evidence append may have left a torn suffix. A cache miss
        // must run ordinary repair, not turn a repairable tail into an open error.
        if self.sync_run_cursor(id, run).is_err() {
            return Ok(None);
        }
        let mut repair = Repair::default();
        let tmp = tmp_path_for(&self.manifest_path(id));
        if self.io.exists(&tmp)? {
            self.io.remove_file(&tmp)?;
            repair.removed_tmp = true;
        }
        let state = cached
            .cursor
            .state
            .as_ref()
            .expect("cached writer state")
            .clone();
        repair.manifest_rebuilt =
            self.rebuild_manifest_from_facts(id, run.projection.facts_for(&state)?, None)?;
        let evidence_index =
            EvidenceIndex::from_records(*id, run.projection.evidence_records.clone())?;
        cached
            .reachable_blobs
            .extend(run.projection.reachable_blobs.iter().cloned());
        cached.reachable_blobs.extend(state.blob_references());
        let mut seen = HashSet::new();
        cached
            .reachable_blobs
            .retain(|reference| seen.insert(reference.clone()));
        let mut position = run.run.last_position;
        cached.cursor.next = Some(position.next());
        let snapshot = cached.cursor.snapshot_rejection.clone();
        let appender = self.retain_cursor(id, cached.cursor)?;
        Ok(Some(IndexedOpen {
            state,
            repair,
            snapshot,
            appender,
            reachable_blobs: cached.reachable_blobs,
            evidence_index,
        }))
    }

    pub(super) fn rebuild_writer(&self, id: &SessionId) -> Result<IndexedOpen, OpenError> {
        let mut lock = self.open_events_lock(id).map_err(OpenError::Recover)?;
        let guard = lock
            .write()
            .map_err(|error| OpenError::Recover(error.into()))?;
        let mut repair = Repair::default();
        let snapshot_revision = self
            .io
            .file_revision(&self.snapshot_path(id))
            .ok()
            .flatten();
        let Some(bytes) = self
            .repair_log(id, &mut repair)
            .map_err(OpenError::Recover)?
        else {
            drop(guard);
            let state = SessionState::default();
            let appender = self
                .register_appender(
                    id,
                    lock,
                    AppendCursor {
                        state: Some(state.clone()),
                        snapshot_revision,
                        ..AppendCursor::default()
                    },
                )
                .map_err(|source| OpenError::Resume { source, repair })?;
            return Ok(IndexedOpen {
                state,
                repair,
                snapshot: None,
                appender,
                reachable_blobs: Vec::new(),
                evidence_index: EvidenceIndex::default(),
            });
        };
        let resume_error = |source| OpenError::Resume { source, repair };
        let (header, start) = decoded_header(&bytes)
            .and_then(|header| header.ok_or(StoreError::MissingHeader))
            .map_err(resume_error)?;
        if header.session != *id {
            return Err(resume_error(StoreError::WrongSession {
                expected: header.session,
                asked: *id,
            }));
        }
        let mut projection = ManifestProjection::new(&header);
        let (skip, rejection, prefix) =
            match snapshot::read_seed(&self.snapshot_path(id), id, &bytes, start) {
                Ok(seed) => {
                    projection.state = seed.state;
                    (seed.prefix.end - start, None, Some(seed.prefix))
                }
                Err(rejection) => (0, Some(rejection), None),
            };
        let mut run = RunLogState {
            revision: None,
            last_position: Seq::ZERO,
        };
        let events_since_snapshot =
            reduce_run_records(&bytes[start..], &mut run, &mut projection, skip)
                .map_err(resume_error)?;
        repair.manifest_rebuilt = self
            .rebuild_manifest_from_facts(id, projection.facts().map_err(resume_error)?, None)
            .map_err(resume_error)?;
        let resume_error = |source| OpenError::Resume { source, repair };
        let evidence_index = EvidenceIndex::from_records(*id, projection.evidence_records.clone())
            .map_err(resume_error)?;
        let state = projection.state.clone();
        let mut reachable_blobs = projection.reachable_blobs.clone();
        reachable_blobs.extend(state.blob_references());
        let mut next = run.last_position;
        let next = next.next();
        let signature = self.io.file_revision(&self.log_path(id)).ok().flatten();
        let mut log_prefix = prefix.unwrap_or_default();
        log_prefix.extend_to(&bytes);
        let cursor = AppendCursor {
            next: Some(next),
            events_since_snapshot,
            state: Some(state.clone()),
            log_prefix,
            snapshot_revision,
            snapshot_rejection: rejection.clone(),
            run: signature.map(|signature| RunCursor {
                signature,
                offset: bytes.len() as u64,
                header,
                run,
                projection,
            }),
            ..AppendCursor::default()
        };
        drop(guard);
        let appender = self
            .register_appender(id, lock, cursor)
            .map_err(resume_error)?;
        Ok(IndexedOpen {
            state,
            repair,
            snapshot: rejection,
            appender,
            reachable_blobs,
            evidence_index,
        })
    }

    pub(super) fn indexed_reachable_blobs(
        &self,
        id: &SessionId,
    ) -> Result<Option<Vec<BlobRef>>, StoreError> {
        let Some(appender) = self.appender(id)? else {
            return Ok(None);
        };
        let mut state = appender
            .lock()
            .map_err(|_| invalid_log("session appender poisoned"))?;
        let AppendState { lock, cursor } = &mut *state;
        let _guard = lock.write()?;
        self.validate_run_cursor(id, cursor);
        let Some(mut run) = cursor.run.take() else {
            return Ok(None);
        };
        if let Err(error) = self.sync_run_cursor(id, &mut run) {
            *cursor = AppendCursor::default();
            return Err(error);
        }
        let reachable = run.projection.reachable_blobs.clone();
        cursor.run = Some(run);
        Ok(Some(reachable))
    }

    fn validate_run_cursor(&self, id: &SessionId, cursor: &mut AppendCursor) {
        // This check must resolve the path: fstat on a retained descriptor
        // cannot detect an atomic replacement at events.jsonl.
        if let Some(run) = &cursor.run
            && self
                .io
                .file_revision(&self.log_path(id))
                .ok()
                .flatten()
                .as_ref()
                != Some(&run.signature)
        {
            *cursor = AppendCursor::default();
        }
    }

    fn appended_revision(
        &self,
        id: &SessionId,
        cursor: &AppendCursor,
    ) -> Option<super::FileRevision> {
        cursor
            .log
            .as_ref()
            .and_then(|log| log.file_revision().ok().flatten())
            .or_else(|| self.io.file_revision(&self.log_path(id)).ok().flatten())
    }

    fn advance_run_signature(&self, id: &SessionId, cursor: &mut AppendCursor) {
        if cursor.run.is_some() {
            let revision = self.appended_revision(id, cursor);
            match revision {
                Some(signature) => {
                    cursor.run.as_mut().expect("indexed cursor").signature = signature
                }
                None => cursor.run = None,
            }
        }
    }

    /// Serialize one complete log mutation and its manifest projection.
    /// This is deliberately distinct from the long-held session writer lease.
    fn with_events_lock<T>(
        &self,
        id: &SessionId,
        projection: ProjectionInvalidation,
        operation: impl FnOnce() -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        self.with_events_cursor(id, projection, |_| operation())
    }

    fn with_events_cursor<T>(
        &self,
        id: &SessionId,
        projection: ProjectionInvalidation,
        operation: impl FnOnce(Option<&mut AppendCursor>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        if let Some(state) = self.appender(id)? {
            let mut state = state
                .lock()
                .map_err(|_| invalid_log("session appender poisoned"))?;
            let AppendState { lock, cursor } = &mut *state;
            let _guard = lock.write()?;
            self.validate_run_cursor(id, cursor);
            // Any mutation can change the inode or physical position.
            cursor.next = None;
            cursor.log = None;
            if matches!(projection, ProjectionInvalidation::Discard) {
                *cursor = AppendCursor::default();
            }
            let result = operation(Some(cursor));
            if result.is_ok() {
                self.advance_run_signature(id, cursor);
            } else {
                *cursor = AppendCursor::default();
            }
            result
        } else {
            let mut lock = self.open_events_lock(id)?;
            let _guard = lock.write()?;
            operation(None)
        }
    }

    /// Retain the index from the first record without rereading the new log.
    fn index_new_log(&self, id: &SessionId, cursor: &mut AppendCursor, header: Header, end: usize) {
        cursor.run = self
            .appended_revision(id, cursor)
            .map(|signature| RunCursor {
                signature,
                offset: end as u64,
                projection: ManifestProjection::new(&header),
                header,
                run: RunLogState {
                    revision: None,
                    last_position: Seq::ZERO,
                },
            });
    }

    fn run_log_state(&self, bytes: &[u8], start: usize) -> Result<RunLogState, StoreError> {
        let mut revision = None;
        let mut last_position = Seq::ZERO;
        for (_, position, entry) in entries(bytes, start, Seq::ZERO) {
            let entry = entry?;
            last_position = position;
            let transaction = match entry {
                SessionEntry::RunTransaction(transaction) => transaction,
                SessionEntry::Event(_) => continue,
                SessionEntry::Evidence(_)
                | SessionEntry::NoticeDelivered(_)
                | SessionEntry::ModelSelected(_) => continue,
            };
            let expected = revision
                .map(RunRevision::next)
                .unwrap_or_else(|| RunRevision::new(1));
            if transaction.revision() != expected {
                return Err(invalid_log("run transaction revisions are not contiguous"));
            }
            revision = Some(transaction.revision());
        }
        Ok(RunLogState {
            revision,
            last_position,
        })
    }

    /// Publish the complete first log image for a typed target.
    ///
    /// The phase-aware replace is the authority boundary: before rename the
    /// source may remain active and retry; after rename the target is visible
    /// and must be selected even when the directory durability barrier or the
    /// derived manifest cache reports a failure.
    pub(super) fn publish_target(&self, id: &SessionId, seed: &TargetSeed) -> TargetPublication {
        self.with_events_lock(id, ProjectionInvalidation::Discard, || {
            Ok(self.publish_target_already_locked(id, seed))
        })
        .unwrap_or_else(|error| TargetPublication::NotPublished {
            diagnostic: format!("the target lock could not be acquired: {error}"),
        })
    }

    fn publish_target_already_locked(
        &self,
        id: &SessionId,
        seed: &TargetSeed,
    ) -> TargetPublication {
        let event = seed.event();
        let events: Vec<_> = seed.events().collect();
        let mut first = Seq::ZERO;
        first.next();
        let valid_kind = match (&event.kind, seed.lineage()) {
            (
                EventKind::Forked {
                    source,
                    at_seq,
                    neutral,
                    ..
                },
                SessionLineage::Fork {
                    source: lineage_source,
                    at_seq: lineage_seq,
                    neutral: lineage_neutral,
                },
            ) => {
                event.env.item.is_none()
                    && *source == lineage_source
                    && *at_seq == lineage_seq
                    && *neutral == lineage_neutral
            }
            (
                EventKind::CompactionSeeded {
                    source,
                    source_seq,
                    prompt_revision,
                    ..
                },
                SessionLineage::Compaction {
                    source: lineage_source,
                    source_seq: lineage_seq,
                    prompt_revision: lineage_revision,
                },
            ) => {
                event.env.item.is_some()
                    && *source == lineage_source
                    && *source_seq == lineage_seq
                    && *prompt_revision == lineage_revision
            }
            _ => false,
        };
        let trailing = events.get(1..).unwrap_or_default();
        // Generation choices precede metadata and carry no source effect authority.
        // A neutral fork must pin its target model and optional target account.
        let neutral = matches!(event.kind, EventKind::Forked { neutral: true, .. });
        let (metadata_trailing, valid_selection) = match trailing.first().map(|event| &event.kind) {
            Some(EventKind::SessionSelectionsSelected { selections }) => {
                let minimal = ego_core::run::RunSelections::empty()
                    .with_connection(selections.connection().map(str::to_owned));
                let valid = match seed.lineage() {
                    SessionLineage::Fork { .. } if neutral => selections
                        .model()
                        .zip(selections.thinking())
                        .is_some_and(|(model, thinking)| {
                            *selections == minimal.with_model_and_thinking(model.clone(), thinking)
                        }),
                    SessionLineage::Fork { .. } => *selections == selections.for_fork_prompt(),
                    SessionLineage::Compaction { .. } => {
                        selections.connection().is_some() && *selections == minimal
                    }
                };
                (&trailing[1..], valid)
            }
            _ => (trailing, !neutral),
        };
        // Only compaction continues explicit owner sandbox authority. Forks
        // cannot publish these receipts through their metadata suffix.
        let owner_count = if matches!(event.kind, EventKind::CompactionSeeded { .. }) {
            metadata_trailing
                .iter()
                .take_while(|event| matches!(event.kind, EventKind::SandboxOwnerGranted { .. }))
                .count()
        } else {
            0
        };
        let metadata_trailing = &metadata_trailing[owner_count..];
        // Compaction and fork both continue the source's live session roots as
        // owner-approval receipts in the same atomic seed image, directly after
        // any owner sandbox grants and before descriptive metadata.
        let root_count = metadata_trailing
            .iter()
            .take_while(|event| matches!(event.kind, EventKind::SessionRootGranted { .. }))
            .count();
        let metadata_trailing = &metadata_trailing[root_count..];
        // Only compaction hands live background execs to its successor,
        // directly after the session roots that authorised them.
        let exec_count = if matches!(event.kind, EventKind::CompactionSeeded { .. }) {
            metadata_trailing
                .iter()
                .take_while(|event| matches!(event.kind, EventKind::DetachedExecStarted { .. }))
                .count()
        } else {
            0
        };
        let metadata_trailing = &metadata_trailing[exec_count..];
        let is_title = |event: &&DomainEvent| {
            matches!(
                &event.kind,
                EventKind::SessionTitleChanged { title: Some(_) }
            )
        };
        let is_goal = |event: &&DomainEvent| {
            matches!(
                &event.kind,
                EventKind::GoalSet {
                    derived_from: Some(_),
                    ..
                }
            )
        };
        // Context metadata is an ordered suffix of the same atomic seed,
        // never an arbitrary additional conversation record.
        let (metadata, context) = match metadata_trailing.iter().position(|event| {
            matches!(
                event.kind,
                EventKind::ContextRequested { .. } | EventKind::ContextCooldown { .. }
            )
        }) {
            Some(index) => metadata_trailing.split_at(index),
            None => (metadata_trailing, &[][..]),
        };
        let valid_context = match context {
            [] => true,
            [cooldown] => matches!(cooldown.kind, EventKind::ContextCooldown { .. }),
            [request, consumed, cooldown] => {
                matches!(request.kind, EventKind::ContextRequested { .. })
                    && matches!(consumed.kind, EventKind::ContextRequestConsumed)
                    && matches!(cooldown.kind, EventKind::ContextCooldown { .. })
            }
            _ => false,
        };
        // Fork pins, then the worklist continuation, end the producer's suffix.
        // Compaction carries its pins inside the checkpoint seed instead.
        let (metadata, valid_pins) = match metadata.last().map(|event| &event.kind) {
            Some(EventKind::PinsChanged { constraints }) => (
                &metadata[..metadata.len() - 1],
                matches!(event.kind, EventKind::Forked { .. })
                    && !constraints.is_default()
                    && constraints.validate().is_ok(),
            ),
            _ => (metadata, true),
        };
        let metadata = match metadata.last().map(|event| &event.kind) {
            Some(EventKind::WorklistContinuation { text, .. }) if text.is_empty() => {
                &metadata[..metadata.len() - 1]
            }
            _ => metadata,
        };
        let (metadata, valid_plan) = match metadata.last() {
            Some(event) if matches!(event.kind, EventKind::PlanUpdated { .. }) => {
                let valid = match &event.kind {
                    EventKind::PlanUpdated {
                        update:
                            update @ (ego_core::plan::PlanUpdate::Replace { .. }
                            | ego_core::plan::PlanUpdate::Restore { .. }),
                    } => ego_core::plan::Plan::default().apply(update).is_ok(),
                    _ => false,
                };
                (&metadata[..metadata.len() - 1], valid)
            }
            _ => (metadata, true),
        };
        // Goal state follows its inherited allowance in the canonical seed.
        // Validate its identity before removing it from the descriptive suffix.
        let (metadata, valid_goal_transition) = match metadata.last() {
            Some(transition) if matches!(transition.kind, EventKind::GoalTransitioned { .. }) => {
                let valid = match (metadata.iter().rev().nth(1), &transition.kind) {
                    (Some(allowance), EventKind::GoalTransitioned { id, transition }) => {
                        matches!(&allowance.kind, EventKind::GoalAllowanceInherited { id: inherited, .. } if id == inherited)
                            && match transition {
                                ego_core::goal::GoalTransition::Waiting { .. } => true,
                                ego_core::goal::GoalTransition::Blocked { .. }
                                | ego_core::goal::GoalTransition::Cancelled {
                                    cancelled_by: ego_core::goal::GoalOwner::Operator,
                                } => matches!(seed.lineage(), SessionLineage::Compaction { .. }),
                                _ => false,
                            }
                    }
                    _ => false,
                };
                (&metadata[..metadata.len() - 1], valid)
            }
            _ => (metadata, true),
        };
        let valid_shape = valid_selection
            && valid_context
            && valid_pins
            && valid_plan
            && valid_goal_transition
            && match metadata {
                [] => true,
                [only] => is_title(only) || is_goal(only),
                [title, goal] if is_title(title) => is_title(title) && is_goal(goal),
                [goal, allowance] => {
                    is_goal(goal)
                        && matches!((&goal.kind, &allowance.kind), (EventKind::GoalSet { id, .. }, EventKind::GoalAllowanceInherited { id: inherited, .. }) if id == inherited)
                }
                [title, goal, allowance] => {
                    is_title(title)
                        && is_goal(goal)
                        && matches!((&goal.kind, &allowance.kind), (EventKind::GoalSet { id, .. }, EventKind::GoalAllowanceInherited { id: inherited, .. }) if id == inherited)
                }
                _ => false,
            };
        let mut expected_seq = first;
        let mut previous_id = event.env.id;
        let valid_chain = trailing.iter().all(|trailing| {
            expected_seq.next();
            let valid = trailing.env.seq == expected_seq
                && trailing.env.parent == Some(previous_id)
                && trailing.env.turn == event.env.turn
                && trailing.env.item.is_none()
                && trailing.env.ts == event.env.ts
                && trailing.env.producer == Producer::Main;
            previous_id = trailing.env.id;
            valid
        });
        let valid_seed = event.env.seq == first
            && event.env.parent.is_none()
            && event.env.producer == Producer::Main
            && valid_kind
            && valid_shape
            && valid_chain;
        if !valid_seed {
            return TargetPublication::NotPublished {
                diagnostic: "a target requires one canonical typed sequence-1 seed event"
                    .to_string(),
            };
        }

        let log_path = self.log_path(id);
        match self.io.exists(&log_path) {
            Ok(false) => {}
            Ok(true) => {
                return TargetPublication::NotPublished {
                    diagnostic: "the target already has an event log".to_string(),
                };
            }
            Err(error) => {
                return TargetPublication::NotPublished {
                    diagnostic: format!("the target could not be inspected: {error}"),
                };
            }
        }

        let header = Header::new(*id, event.env.ts, self.workspace.clone());
        let mut log = encode_header(&header);
        log.push(b'\n');
        let mut position = Seq::ZERO;
        for event in events {
            let record = match encode_record(position.next(), &SessionEntry::Event(event.clone())) {
                Ok(record) => record,
                Err(error) => {
                    return TargetPublication::NotPublished {
                        diagnostic: format!("the target seed could not be encoded: {error}"),
                    };
                }
            };
            log.extend_from_slice(&record);
            log.push(b'\n');
        }

        self.invalidate_history(id);
        let publication = match self.io.replace_atomic_publication(&log_path, &log) {
            Ok(publication) => publication,
            Err(error) => {
                return TargetPublication::NotPublished {
                    diagnostic: format!("the target was not published: {error}"),
                };
            }
        };

        let manifest_diagnostic = self
            .rebuild_manifest_from_log(id, &log, Some(event.env.ts))
            .err()
            .map(|error| format!("manifest cache update failed: {error}"));
        match publication {
            super::io::AtomicReplacePublication::PublishedDurably => {
                TargetPublication::PublishedDurably {
                    diagnostic: manifest_diagnostic,
                }
            }
            super::io::AtomicReplacePublication::PublishedDurabilityUncertain { diagnostic } => {
                let diagnostic = match manifest_diagnostic {
                    Some(manifest) => format!("{diagnostic}; {manifest}"),
                    None => diagnostic,
                };
                TargetPublication::PublishedDurabilityUncertain { diagnostic }
            }
        }
    }

    /// Read and parse `id`'s manifest, or `None` if it does not exist yet.
    /// Read only the cheap manifest projection in parallel. Recovery stays on
    /// the caller so several damaged sessions cannot hydrate large logs at once.
    fn catalogue_candidate(
        &self,
        dir: &std::path::Path,
    ) -> Option<Result<(SessionMeta, bool), String>> {
        match self.io.exists(&dir.join("events.jsonl")) {
            Ok(true) => {}
            Ok(false) => return None,
            Err(error) => {
                tracing::warn!(dir = %dir.display(), reason = %error,
                    "skipping session whose log existence could not be checked");
                return None;
            }
        }
        Some(match self.io.read(&dir.join("manifest.json")) {
            Ok(Some(bytes)) => serde_json::from_slice::<CatalogueManifest>(&bytes)
                .map_err(|error| error.to_string())
                .and_then(|manifest| {
                    if dir
                        .file_name()
                        .is_some_and(|name| name == &*session_dir_name(&manifest.id))
                    {
                        let deleted = manifest.deleted;
                        Ok((manifest.meta(), deleted))
                    } else {
                        Err("the manifest names a different session".to_owned())
                    }
                }),
            Ok(None) => Err("the manifest is missing".to_owned()),
            Err(error) => Err(error.to_string()),
        })
    }

    fn read_catalogue_manifest(
        &self,
        id: &SessionId,
    ) -> Result<Option<CatalogueManifest>, StoreError> {
        self.io
            .read(&self.manifest_path(id))?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(StoreError::Manifest))
            .transpose()
    }

    fn read_manifest(&self, id: &SessionId) -> Result<Option<RunManifest>, StoreError> {
        match self.io.read(&self.manifest_path(id))? {
            None => Ok(None),
            Some(bytes) => {
                let manifest = serde_json::from_slice(&bytes).map_err(StoreError::Manifest)?;
                Ok(Some(manifest))
            }
        }
    }

    pub(super) fn snapshot_path(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("snapshot.json")
    }

    fn publish_snapshot(
        &self,
        id: &SessionId,
        state: &SessionState,
        prefix: &LogPrefix,
    ) -> Result<(), StoreError> {
        let bytes =
            snapshot::encode(*id, state, prefix).map_err(|error| invalid_log(error.to_string()))?;
        let path = self.snapshot_path(id);
        // The lease (or the events lock for an explicit snapshot) excludes
        // another publisher, so an orphan from a crashed write is disposable.
        self.io.remove_file(&tmp_path_for(&path))?;
        self.io.replace_atomic_private(&path, &bytes)?;
        Ok(())
    }

    /// Rebuild the state from a verified checkpoint and the later log events.
    pub fn resume(
        &self,
        id: &SessionId,
    ) -> Result<(SessionState, Option<SnapshotRejection>), StoreError> {
        let log = self
            .io
            .read(&self.log_path(id))?
            .ok_or(StoreError::NotFound)?;
        let replay = self.replay_for_resume(id, &log)?;
        Ok((replay.state, replay.rejection))
    }

    fn replay_for_resume(&self, id: &SessionId, log: &[u8]) -> Result<SnapshotReplay, StoreError> {
        let start = header_end(log)?.ok_or(StoreError::MissingHeader)?;
        let (mut state, offset, rejection, prefix) =
            match snapshot::read_seed(&self.snapshot_path(id), id, log, start) {
                Ok(seed) => (seed.state, seed.prefix.end, None, Some(seed.prefix)),
                Err(rejection) => (SessionState::default(), start, Some(rejection), None),
            };
        let mut applied = 0;
        // A verified snapshot pins its exact prefix bytes. Recover the
        // physical position from the last frame without re-decoding old events.
        let after = if offset == start {
            Seq::ZERO
        } else {
            let tail = log[start..offset - 1]
                .rsplit(|&byte| byte == b'\n')
                .next()
                .unwrap_or_default();
            match decode_line(tail)? {
                StoreLine::Record(record) => record.seq,
                _ => {
                    return Err(invalid_log(
                        "snapshot prefix ends in an unrecognized record",
                    ));
                }
            }
        };
        for (_, _, entry) in entries(log, offset, after) {
            match entry {
                Ok(SessionEntry::Event(event)) => {
                    state.apply(&event);
                    applied += 1;
                }
                Ok(_) => {}
                Err(RecordError::Torn) => break,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(SnapshotReplay {
            state,
            rejection,
            applied,
            prefix,
        })
    }

    /// Every event in `id`'s log. A failed record makes the reachable-blob
    /// set incomplete, so garbage collection must stop rather than guess.
    pub(super) fn read_events(&self, id: &SessionId) -> Result<Vec<DomainEvent>, StoreError> {
        let stream = SessionStore::read(self, id)?;
        futures::executor::block_on(async {
            use futures::{TryStreamExt, future::ready};
            stream
                .try_filter_map(|entry| {
                    ready(Ok(match entry {
                        SessionEntry::Event(event) => Some(event),
                        _ => None,
                    }))
                })
                .try_collect()
                .await
        })
    }

    /// Bring `id`'s on-disk state back to something every later read can
    /// trust, and report what had to change.
    ///
    /// This is the recovery half of `ARCHITECTURE.md`  and
    /// `plans/m0a-contracts.md` Step 6, and it must be run before a session
    /// is read or appended to after a crash. It is idempotent: running it on
    /// an already-clean session returns a clean [`Repair`] and touches
    /// nothing, so a caller can run it unconditionally on open rather than
    /// having to first work out whether a crash happened — which is not
    /// knowable from the outside anyway.
    ///
    /// The three kill points, in the order they are repaired:
    ///
    /// 1. **Orphan scratch file** — a crash between `replace_atomic`'s write
    ///    and its rename leaves `manifest.json.tmp` behind. Removed first,
    ///    so a later manifest rebuild cannot trip over a stale one.
    /// 2. **Torn tail** — the log is truncated to its last complete, valid,
    ///    checksummed line (see [`valid_prefix`]).
    /// 3. **Stale or unreadable manifest** — projected from the valid log
    ///    prefix. This repairs both the ordinary "missing fsync window" and
    ///    an execution observation cached in the manifest whose log event was
    ///    removed with a damaged tail. The log is the authority; the manifest
    ///    is a derived cache.
    ///
    /// Note the deliberate absence of a fourth: an orphaned *lease* needs no
    /// repair here. The advisory lock behind `Lease` is owned by the open
    /// file description, so the kernel drops it when the holder's descriptor
    /// closes — including on `SIGKILL` — and a stale PID/heartbeat record is
    /// handled by `Lease::acquire`'s takeover path, not by rewriting files.
    /// Deleting a lease file here would be actively wrong: it would evict a
    /// *live* writer.
    pub fn recover(&self, id: &SessionId) -> Result<Repair, StoreError> {
        if !self.io.exists(&self.session_dir(id))? {
            return Ok(Repair::default());
        }
        self.with_events_lock(id, ProjectionInvalidation::Discard, || {
            self.recover_already_locked(id)
        })
    }

    fn recover_already_locked(&self, id: &SessionId) -> Result<Repair, StoreError> {
        let mut repair = Repair::default();
        if let Some(bytes) = self.repair_log(id, &mut repair)? {
            repair.manifest_rebuilt = self.rebuild_manifest_from_log(id, &bytes, None)?;
        }
        Ok(repair)
    }

    fn repair_log(
        &self,
        id: &SessionId,
        repair: &mut Repair,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let manifest_path = self.manifest_path(id);
        let tmp_path = tmp_path_for(&manifest_path);
        if self.io.exists(&tmp_path)? {
            self.io.remove_file(&tmp_path)?;
            repair.removed_tmp = true;
        }

        let log_path = self.log_path(id);
        let Some(mut bytes) = self.io.read(&log_path)? else {
            // No log at all: nothing to repair, and nothing to rebuild a
            // manifest from. Not an error — `recover` is safe to call on a
            // session id that was never written.
            return Ok(None);
        };

        // Before any truncation, and it must stay before: this is the one
        // question whose wrong answer costs the whole log rather than a torn
        // tail. An error here leaves the bytes exactly as they were found.
        // `None` is the interrupted first append — see `header_end` — where
        // truncating to nothing is right because there is nothing under it.
        let decoded = decoded_header(&bytes)?;
        let start = decoded.as_ref().map(|(_, end)| *end).unwrap_or(0);

        if let Some((header, _)) = decoded.as_ref()
            && !is_readable_codec(header.v)
        {
            return Err(StoreError::UnsupportedLog { found: header.v });
        }

        let (valid_len, dropped_lines) = valid_prefix(&bytes, start);
        // Reject unrecognized complete records before making a repair. An
        // older reader must not rewrite a log that it cannot safely replay.
        for (_, _, entry) in entries(&bytes[..valid_len], start, Seq::ZERO) {
            entry?;
        }
        if valid_len < bytes.len() {
            repair.truncated_bytes = (bytes.len() - valid_len) as u64;
            repair.dropped_lines = dropped_lines;
            tracing::warn!(
                session = %session_dir_name(id),
                truncated_bytes = repair.truncated_bytes,
                dropped_lines = repair.dropped_lines,
                "repairing a torn session log tail"
            );
            self.invalidate_history(id);
            self.io.truncate(&log_path, valid_len as u64)?;
        }

        bytes.truncate(valid_len);
        Ok(Some(bytes))
    }

    /// Project the authoritative valid log prefix back into the private
    /// manifest. The comparison covers the observation as well as metadata:
    /// repair may remove an `ExecutionObserved` event without changing the
    /// surviving last event's timestamp relative to the cached manifest.
    fn rebuild_manifest_from_log(
        &self,
        id: &SessionId,
        log: &[u8],
        opened: Option<Timestamp>,
    ) -> Result<bool, StoreError> {
        let Some(facts) = self.catalogue_facts(log)? else {
            return Ok(false);
        };

        self.rebuild_manifest_from_facts(id, facts, opened)
    }

    fn rebuild_manifest_from_facts(
        &self,
        id: &SessionId,
        mut facts: LogManifestFacts,
        opened: Option<Timestamp>,
    ) -> Result<bool, StoreError> {
        if facts.model.is_none() {
            facts.model = self.inherited_model(facts.lineage)?;
        }

        self.write_manifest_from_facts(id, facts, opened)
    }

    fn write_manifest_from_facts(
        &self,
        id: &SessionId,
        facts: LogManifestFacts,
        opened: Option<Timestamp>,
    ) -> Result<bool, StoreError> {
        // A manifest that fails to parse is treated exactly like a missing
        // one — it is a derived cache, and the log can regenerate it — but
        // an I/O error is propagated, because "cannot read this path" is
        // not evidence about the manifest's contents.
        let previous = match self.read_manifest(id) {
            Ok(previous) => previous,
            Err(StoreError::Manifest(_)) => None,
            Err(e) => return Err(e),
        };

        let projected_meta = meta_from_log_facts(*id, &facts);
        let manifest_lineage = projected_meta.lineage;
        let meta = SessionMeta {
            profiles: projected_meta.profiles,
            id: projected_meta.id,
            // From the log header, for exactly the reason `created` is —
            // and this is the whole point of the field being there. Carrying
            // it forward from the previous manifest, as this line used to,
            // meant a session whose manifest was lost came back without a
            // workspace and silently left the one it belonged to. The
            // recovery path that loses the manifest is the one directly
            // above.
            workspace_root: projected_meta.workspace_root,
            // Main-generation evidence owns the model, including inherited
            // evidence at the durable lineage cutoff before the first turn.
            model: projected_meta.model,
            // `created` comes from the log header rather than the old
            // manifest: the header is written once, at session creation, and
            // never rewritten, whereas this manifest is a derived cache that
            // a rebuild can lose — so the header is the better authority for
            // a value that must never drift.
            //
            // This comment used to add "and is checksum-protected". It is
            // not: `encode_header` is a plain `serde_json::to_vec`
            // (`codec.rs:186-190`) and the checksum covers `StoreRecord`
            // only, which makes the header the *least* protected line in the
            // file. The conclusion survives on the write-once clause alone;
            // the deleted clause was never checked.
            created: projected_meta.created,
            updated: projected_meta.updated,
            title: projected_meta.title,
            summary: projected_meta.summary,
            summary_failures: projected_meta.summary_failures,
            lineage: projected_meta.lineage,
        };
        let mut manifest = RunManifest {
            meta,
            connection: facts.connection,
            execution: facts.execution,
            hooks: facts.hooks,
            evidence: facts.evidence,
            deleted: facts.deleted,
            pause: Some(facts.pause),
            // A lineage edge never changes, so its derived anchor stays valid.
            lineage_anchor: previous
                .as_ref()
                .filter(|previous| previous.meta.lineage == manifest_lineage)
                .and_then(|previous| previous.lineage_anchor),
        };
        manifest.omit_ci_prose(None);
        manifest.bound_evidence()?;
        if previous.as_ref() == Some(&manifest) {
            return Ok(false);
        }

        // `append` rewrites the manifest only at boundaries, so after any
        // ordinary session the cached `updated` trails the last event. That
        // is the steady state, not damage: refresh it, but do not report it
        // as a repair. A manifest *ahead* of its log is not lag: the log
        // lost events the manifest saw.
        let only_updated_trails = previous.as_ref().is_some_and(|previous| {
            let mut current = manifest.clone();
            current.meta.updated = previous.meta.updated;
            // A manifest from before `pause` existed gains it here: not damage.
            let predates_pause = previous.pause.is_none();
            current.pause = previous.pause;
            // Full-history evidence was the old cache projection, not damage.
            let mut bounded_previous = previous.clone();
            if bounded_previous.bound_evidence().is_err() {
                return false;
            }
            let predates_bounds = bounded_previous.evidence != previous.evidence;
            current == bounded_previous
                && (previous.meta.updated < manifest.meta.updated
                    || predates_pause
                    || (predates_bounds && previous.meta.updated == manifest.meta.updated))
        });
        if !only_updated_trails {
            tracing::warn!(
                session = %session_dir_name(id),
                "rebuilding a session manifest from its authoritative log"
            );
        }
        let bytes = serde_json::to_vec(&manifest).expect("RunManifest always serialises");
        self.io.replace_atomic(&self.manifest_path(id), &bytes)?;
        self.note_catalogue(&manifest.meta, manifest.deleted, opened);
        Ok(!only_updated_trails)
    }

    /// Replace `id`'s manifest, carrying its `created`/`title` and projected
    /// evidence forward from whatever was there before and updating `updated`
    /// to `ev`'s envelope timestamp. Model identity is re-derived from that
    /// evidence rather than trusted as an independent cache fact.
    fn write_manifest(
        &self,
        id: &SessionId,
        ev: &DomainEvent,
        is_new_session: bool,
        projected: Option<&SessionState>,
    ) -> Result<(), StoreError> {
        let previous = self.read_manifest(id)?;
        // A missing cache is not evidence of an empty catalogue. Consult the
        // current authoritative log once while recreating it for an existing
        // session; a newly-created session has no earlier facts to recover,
        // and reading back the header and event just appended would turn its
        // first append into an unnecessary whole-log read.
        let refresh_synopsis = matches!(
            ev.kind,
            EventKind::TurnCompleted { .. }
                | EventKind::CompactionSeeded { .. }
                | EventKind::ContextCompacted { .. }
                | EventKind::Compacted { .. }
        );
        let is_pause_event = matches!(
            ev.kind,
            EventKind::SessionPauseRequested { .. }
                | EventKind::SessionPaused { .. }
                | EventKind::SessionResumed { .. }
        );
        let log_facts = if (previous.is_none() && !is_new_session)
            || ((refresh_synopsis || is_pause_event) && projected.is_none())
        {
            match self.io.read(&self.log_path(id))? {
                Some(bytes) => self.catalogue_facts(&bytes)?,
                None => None,
            }
        } else {
            None
        };
        let workspace_root = if is_new_session {
            self.workspace.clone()
        } else {
            previous
                .as_ref()
                .map(|manifest| manifest.meta.workspace_root.clone())
                .or_else(|| log_facts.as_ref().map(|facts| facts.workspace_root.clone()))
                .ok_or(StoreError::MissingHeader)?
        };
        let meta = SessionMeta {
            profiles: previous
                .as_ref()
                .map(|manifest| manifest.meta.profiles.clone())
                .or_else(|| log_facts.as_ref().map(|facts| facts.profiles.clone()))
                .unwrap_or_default(),
            id: *id,
            // Only an ordinary event-first session takes the constructor's
            // workspace. Once a header exists, preserve its projection: a
            // run-first header was authored from the admitted RunRoot and a
            // differently configured store must not overwrite that fact.
            workspace_root,
            model: previous
                .as_ref()
                .and_then(|manifest| {
                    manifest
                        .evidence
                        .generations()
                        .iter()
                        .rfind(|admission| admission.role() == GenerationRole::Main)
                        .map(|admission| admission.target().canonical_model().0.clone())
                })
                .or_else(|| log_facts.as_ref().and_then(|facts| facts.model.clone()))
                .map(|model| Ok(Some(model)))
                .unwrap_or_else(|| {
                    self.inherited_model(previous.as_ref().and_then(|m| m.meta.lineage))
                })?,
            created: previous
                .as_ref()
                .map(|m| m.meta.created)
                .or_else(|| log_facts.as_ref().map(|facts| facts.created))
                .unwrap_or(ev.env.ts),
            updated: ev.env.ts,
            title: match &ev.kind {
                EventKind::SessionTitleChanged { title } => title.clone(),
                _ => projected
                    .and_then(|state| state.title.clone())
                    .or_else(|| log_facts.as_ref().and_then(|facts| facts.title.clone()))
                    .or_else(|| {
                        previous
                            .as_ref()
                            .and_then(|manifest| manifest.meta.title.clone())
                    }),
            },
            summary: projected
                .and_then(|state| state.summary.clone())
                .or_else(|| log_facts.as_ref().and_then(|facts| facts.summary.clone()))
                .or_else(|| {
                    previous
                        .as_ref()
                        .and_then(|manifest| manifest.meta.summary.clone())
                }),
            summary_failures: projected
                .map(|state| state.summary_failures)
                .unwrap_or_else(|| {
                    log_facts.as_ref().map_or_else(
                        || {
                            previous
                                .as_ref()
                                .map_or(0, |manifest| manifest.meta.summary_failures)
                        },
                        |facts| facts.summary_failures,
                    )
                }),
            lineage: match &ev.kind {
                EventKind::CompactionSeeded {
                    source,
                    source_seq,
                    prompt_revision,
                    ..
                } => Some(SessionLineage::Compaction {
                    source: *source,
                    source_seq: *source_seq,
                    prompt_revision: *prompt_revision,
                }),
                EventKind::Forked {
                    source,
                    at_seq,
                    neutral,
                    ..
                } => Some(SessionLineage::Fork {
                    source: *source,
                    at_seq: *at_seq,
                    neutral: *neutral,
                }),
                _ => previous
                    .as_ref()
                    .and_then(|manifest| manifest.meta.lineage)
                    .or_else(|| log_facts.as_ref().and_then(|facts| facts.lineage)),
            },
        };
        let execution = match &ev.kind {
            EventKind::ExecutionObserved { observation, .. } => Some(observation.clone()),
            _ => previous
                .as_ref()
                .and_then(|manifest| manifest.execution.clone())
                .or_else(|| log_facts.as_ref().and_then(|facts| facts.execution.clone())),
        };
        let hooks = match &ev.kind {
            EventKind::HookCatalogueAdmitted { descriptors } => descriptors.clone(),
            _ => previous
                .as_ref()
                .map(|manifest| manifest.hooks.clone())
                .or_else(|| log_facts.as_ref().map(|facts| facts.hooks.clone()))
                .unwrap_or_default(),
        };
        let evidence = previous
            .as_ref()
            .map(|manifest| manifest.evidence.clone())
            .or_else(|| log_facts.as_ref().map(|facts| facts.evidence.clone()))
            .unwrap_or_default();
        let pause = projected
            .map(|state| state.pause)
            .or_else(|| log_facts.as_ref().map(|facts| facts.pause))
            .or_else(|| previous.as_ref().and_then(|manifest| manifest.pause))
            .or(is_new_session.then_some(PauseState::Running));
        let lineage_anchor = previous
            .as_ref()
            .filter(|previous| previous.meta.lineage == meta.lineage)
            .and_then(|previous| previous.lineage_anchor);
        let connection = match &ev.kind {
            EventKind::SessionSelectionsSelected { selections } => {
                selections.connection().map(str::to_owned)
            }
            _ => previous
                .as_ref()
                .and_then(|manifest| manifest.connection.clone())
                .or_else(|| {
                    log_facts
                        .as_ref()
                        .and_then(|facts| facts.connection.clone())
                }),
        };
        let mut manifest = RunManifest {
            meta,
            connection,
            execution,
            hooks,
            evidence,
            deleted: matches!(ev.kind, EventKind::SessionDeleted)
                || previous.as_ref().is_some_and(|manifest| manifest.deleted)
                || log_facts.as_ref().is_some_and(|facts| facts.deleted),
            pause,
            lineage_anchor,
        };
        manifest.omit_ci_prose(log_facts.as_ref().map(|facts| &facts.evidence));
        manifest.bound_evidence()?;
        let bytes = serde_json::to_vec(&manifest).expect("RunManifest always serialises");
        self.io.replace_atomic(&self.manifest_path(id), &bytes)?;
        self.note_catalogue(
            &manifest.meta,
            manifest.deleted,
            is_new_session.then_some(ev.env.ts),
        );
        Ok(())
    }

    fn next_physical_position(
        &self,
        log_path: &std::path::Path,
        id: &SessionId,
    ) -> Result<Seq, StoreError> {
        let header_line = self
            .io
            .read_first_line(log_path)?
            .ok_or_else(|| invalid_log("an existing session log is empty"))?;
        let header = match decode_line(&header_line)? {
            StoreLine::Header(header) => header,
            StoreLine::Record(_) | StoreLine::Unknown(_) => {
                return Err(StoreError::MissingHeader);
            }
        };
        if !is_readable_codec(header.v) {
            return Err(StoreError::UnsupportedLog { found: header.v });
        }
        if header.session != *id {
            return Err(StoreError::WrongSession {
                expected: header.session,
                asked: *id,
            });
        }

        let tail = self
            .io
            .read_last_line(log_path)?
            .ok_or_else(|| invalid_log("an existing session log is empty"))?;
        match decode_line(&tail)? {
            StoreLine::Record(record) => {
                let mut position = record.seq;
                Ok(position.next())
            }
            StoreLine::Header(_) => {
                let mut position = Seq::ZERO;
                Ok(position.next())
            }
            StoreLine::Unknown(_) => {
                Err(invalid_log("cannot append after an unknown session record"))
            }
        }
    }

    fn inspect_evidence_log(
        &self,
        id: &SessionId,
        bytes: &[u8],
    ) -> Result<(Vec<EvidenceRecord>, Seq), StoreError> {
        let (header, start) = decoded_header(bytes)?.ok_or(StoreError::MissingHeader)?;
        if !is_readable_codec(header.v) {
            return Err(StoreError::UnsupportedLog { found: header.v });
        }
        if header.session != *id {
            return Err(StoreError::WrongSession {
                expected: header.session,
                asked: *id,
            });
        }

        let mut evidence = Vec::new();
        let mut last_position = Seq::ZERO;
        for (_, position, entry) in entries(bytes, start, Seq::ZERO) {
            if let SessionEntry::Evidence(record) = entry? {
                evidence.push(record);
            }
            last_position = position;
        }
        Ok((evidence, last_position))
    }

    pub(super) fn write_evidence(
        &self,
        id: &SessionId,
        index: &Mutex<EvidenceIndex>,
        key: EvidenceKey,
        record: EvidenceRecord,
    ) -> Result<EvidenceWrite, EvidenceError> {
        let map_store = |error: StoreError| EvidenceError::Store {
            key: key.clone(),
            diagnostic: error.to_string(),
        };
        self.with_events_cursor(id, ProjectionInvalidation::Retain, |cursor| {
            let mut index = index
                .lock()
                .map_err(|_| invalid_log("lease-local evidence index lock is poisoned"))?;
            Ok(self.write_evidence_already_locked(id, &mut index, key.clone(), record, cursor))
        })
        .map_err(map_store)?
    }

    fn write_evidence_already_locked(
        &self,
        id: &SessionId,
        index: &mut EvidenceIndex,
        key: EvidenceKey,
        record: EvidenceRecord,
        cursor: Option<&mut AppendCursor>,
    ) -> Result<EvidenceWrite, EvidenceError> {
        if key != record.key() || key.session() != *id {
            return Err(EvidenceError::Store {
                key,
                diagnostic: "evidence key, payload, and lease-held session do not agree".to_owned(),
            });
        }
        if let Some(error) = record.current_schema_error() {
            return Err(error);
        }
        if let Some(previous) = index.records.get(&key) {
            if previous == &record {
                return Ok(EvidenceWrite::AlreadyRecorded);
            }
            return Err(EvidenceError::idempotency_conflict(
                key,
                previous.digest(),
                record.digest(),
            ));
        }
        if let EvidenceRecord::GenerationAdmission(admission) = &record
            && let Some(digest) = admission.tool_catalogue()
            && !index.records.contains_key(&EvidenceKey::ToolCatalogue {
                session: *id,
                digest: digest.clone(),
            })
        {
            return Err(EvidenceError::Store {
                key: key.clone(),
                diagnostic: "generation evidence requires its durable tool catalogue".to_owned(),
            });
        }
        if let EvidenceKey::GenerationAdmission {
            session,
            invocation,
            attempt,
        } = &key
        {
            let context = EvidenceKey::RunContext {
                session: *session,
                invocation: *invocation,
            };
            if !index.records.contains_key(&context) {
                return Err(EvidenceError::RunContextRequired { key: record.key() });
            }
            if let Some(owner) = index.attempt_owners.get(attempt)
                && owner != invocation
            {
                return Err(EvidenceError::AttemptOwnershipConflict {
                    session: *session,
                    attempt: *attempt,
                    existing_invocation: *owner,
                    requested_invocation: *invocation,
                });
            }
        }

        let log_path = self.log_path(id);
        let is_new_session = !self
            .io
            .exists(&log_path)
            .map_err(|error| EvidenceError::Store {
                key: key.clone(),
                diagnostic: error.to_string(),
            })?;
        let position = if is_new_session {
            let mut first = Seq::ZERO;
            first.next()
        } else {
            self.next_physical_position(&log_path, id)
                .map_err(|error| EvidenceError::Store {
                    key: key.clone(),
                    diagnostic: error.to_string(),
                })?
        };
        let entry = SessionEntry::Evidence(record.clone());
        let line = encode_record(position, &entry).map_err(|error| EvidenceError::Store {
            key: key.clone(),
            diagnostic: error.to_string(),
        })?;

        self.invalidate_history(id);
        let publication = if !is_new_session {
            if let Err(error) = self.io.append_line(&log_path, &line) {
                if let Some(cursor) = cursor {
                    *cursor = AppendCursor::default();
                }
                return Err(EvidenceError::Store {
                    key,
                    diagnostic: error.to_string(),
                });
            }
            if let Some(cursor) = cursor {
                cursor.record_appended(position, &line, entry);
            }
            index.records.insert(key.clone(), record.clone());
            if let EvidenceKey::GenerationAdmission {
                invocation,
                attempt,
                ..
            } = &key
            {
                index.attempt_owners.insert(*attempt, *invocation);
            }
            match self.io.fsync(&log_path) {
                Ok(()) => AtomicReplacePublication::PublishedDurably,
                Err(error) => {
                    return Err(EvidenceError::DurabilityUncertain {
                        key,
                        diagnostic: error.to_string(),
                    });
                }
            }
        } else {
            let header = Header::new(*id, Timestamp::EPOCH, self.workspace.clone());
            let mut image = encode_header(&header);
            image.push(b'\n');
            let header_end = image.len();
            image.extend_from_slice(&line);
            image.push(b'\n');
            let publication = self
                .io
                .replace_atomic_publication(&log_path, &image)
                .map_err(|error| EvidenceError::Store {
                    key: key.clone(),
                    diagnostic: error.to_string(),
                })?;
            if let Some(cursor) = cursor {
                cursor.log_prefix = LogPrefix::from_bytes(&image[..header_end]);
                self.index_new_log(id, cursor, header, header_end);
                cursor.record_appended(position, &line, entry);
            }
            index.records.insert(key.clone(), record.clone());
            if let EvidenceKey::GenerationAdmission {
                invocation,
                attempt,
                ..
            } = &key
            {
                index.attempt_owners.insert(*attempt, *invocation);
            }
            publication
        };

        if let AtomicReplacePublication::PublishedDurabilityUncertain { diagnostic } = publication {
            return Err(EvidenceError::DurabilityUncertain { key, diagnostic });
        }
        match self.write_evidence_manifest(id, &record, is_new_session) {
            Ok(_) => Ok(EvidenceWrite::Published),
            Err(error) => Ok(EvidenceWrite::PublishedWithProjectionWarning {
                diagnostic: error.to_string(),
            }),
        }
    }

    fn write_evidence_manifest(
        &self,
        id: &SessionId,
        record: &EvidenceRecord,
        is_new_session: bool,
    ) -> Result<(), StoreError> {
        let previous = self.read_manifest(id)?;
        let mut manifest = match &previous {
            Some(manifest) => manifest.clone(),
            None if is_new_session => RunManifest {
                meta: SessionMeta {
                    profiles: Default::default(),
                    id: *id,
                    workspace_root: self.workspace.clone(),
                    model: None,
                    created: Timestamp::EPOCH,
                    updated: Timestamp::EPOCH,
                    title: None,
                    summary: None,
                    summary_failures: 0,
                    lineage: None,
                },
                connection: None,
                execution: None,
                hooks: HookCatalogueEvidence::default(),
                evidence: ManifestEvidence::default(),
                deleted: false,
                pause: Some(PauseState::Running),
                lineage_anchor: None,
            },
            None => {
                return Err(StoreError::Io(std::io::Error::other(
                    "manifest cache disappeared while the writer lease was held",
                )));
            }
        };
        let mut records = manifest
            .evidence
            .run_contexts()
            .iter()
            .cloned()
            .map(EvidenceRecord::RunContext)
            .chain(
                manifest
                    .evidence
                    .generations()
                    .iter()
                    .cloned()
                    .map(EvidenceRecord::GenerationAdmission),
            )
            .collect::<Vec<_>>();
        records.push(record.clone());
        manifest.evidence = ManifestEvidence::from_records(&records)
            .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))?;
        if let EvidenceRecord::GenerationAdmission(admission) = record
            && admission.role() == GenerationRole::Main
        {
            manifest.meta.model = Some(admission.target().canonical_model().0.clone());
        }
        manifest.omit_ci_prose(None);
        manifest.bound_evidence()?;
        // Tool catalogue evidence lives only in the log; admitting it again
        // must not republish a byte-identical catalogue/current-context cache.
        if previous.as_ref() == Some(&manifest) {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&manifest).expect("RunManifest always serialises");
        self.io.replace_atomic(&self.manifest_path(id), &bytes)?;
        Ok(())
    }

    fn append_already_locked(
        &self,
        id: &SessionId,
        ev: &DomainEvent,
        cursor: &mut AppendCursor,
    ) -> Result<(), StoreError> {
        let log_path = self.log_path(id);
        let is_new_session = cursor.next.is_none() && !self.io.exists(&log_path)?;
        let position = match cursor.next {
            Some(next) => next,
            None if is_new_session => {
                let mut first = Seq::ZERO;
                first.next()
            }
            None => self.next_physical_position(&log_path, id)?,
        };
        let entry = SessionEntry::Event(ev.clone());
        let record_line = encode_record(position, &entry)?;
        self.invalidate_history(id);
        let header = is_new_session.then(|| Header::new(*id, ev.env.ts, self.workspace.clone()));
        let header_line = header.as_ref().map(encode_header);
        let is_root_authority = matches!(
            ev.kind,
            EventKind::SandboxOwnerGranted { .. }
                | EventKind::SessionRootGranted { .. }
                | EventKind::PermanentRootGrantPending { .. }
                | EventKind::PermanentRootGranted { .. }
                | EventKind::RootRevoked { .. }
        );
        if is_root_authority {
            // A crash must expose either the old complete receipt set or the new one.
            // Close the retained descriptor so subsequent appends cannot target the old inode.
            cursor.log = None;
            let mut image = if let Some(header) = &header_line {
                let mut image = header.clone();
                image.push(b'\n');
                image
            } else {
                self.io.read(&log_path)?.ok_or(StoreError::NotFound)?
            };
            image.extend_from_slice(&record_line);
            image.push(b'\n');
            // StoreIo's atomic contract includes scratch fsync, rename and parent fsync.
            self.io.replace_atomic(&log_path, &image)?;
        } else {
            if cursor.log.is_none() {
                cursor.log = self.io.open_session_log(&log_path)?;
            }
            let mut append_line = |line: &[u8]| -> Result<(), StoreError> {
                match cursor.log.as_mut() {
                    Some(log) => log.append_line(line)?,
                    None => self.io.append_line(&log_path, line)?,
                }
                Ok(())
            };
            if let Some(header) = &header_line {
                append_line(header)?;
            }
            append_line(&record_line)?;
        }
        if cursor.state.is_some() {
            if let Some((header, line)) = header.zip(header_line) {
                cursor.log_prefix.append_line(&line);
                self.index_new_log(id, cursor, header, cursor.log_prefix.end);
            }
            cursor.record_appended(position, &record_line, entry);
        }
        if let Some(state) = cursor.state.as_mut() {
            state.apply(ev);
        }
        let mut next = position;
        cursor.next = Some(next.next());

        let is_turn_boundary = matches!(
            ev.kind,
            EventKind::TurnCompleted { .. } | EventKind::ContextCompacted { .. }
        );
        let is_execution_observation = matches!(ev.kind, EventKind::ExecutionObserved { .. });
        let is_execution_measurement = matches!(ev.kind, EventKind::ExecutionMeasured { .. });
        let is_hook_admission = matches!(ev.kind, EventKind::HookCatalogueAdmitted { .. });
        let is_hook_invocation = matches!(
            ev.kind,
            EventKind::HookLifecycleReached { .. }
                | EventKind::HookInvocationStarted { .. }
                | EventKind::HookInvocationSettled { .. }
        );
        let is_skill_admission = matches!(
            ev.kind,
            EventKind::SkillCatalogueAdmitted { .. }
                | EventKind::SkillInstructionAdmitted { .. }
                | EventKind::SkillResourceAdmitted { .. }
        );
        let is_queue_boundary = matches!(
            ev.kind,
            EventKind::PromptQueued { .. }
                | EventKind::HostCommandQueued { .. }
                | EventKind::QueuedHostCommandRemoved { .. }
                | EventKind::PromptDeliveryExpedited { .. }
                | EventKind::QueuedSkillStarted { .. }
                | EventKind::PromptRetracted { .. }
                | EventKind::UserPrompt {
                    queued_prompt: Some(_),
                    ..
                }
        );
        let is_connection_selection =
            matches!(ev.kind, EventKind::SessionSelectionsSelected { .. });
        let requires_sync = is_turn_boundary
            || is_connection_selection
            || is_execution_observation
            || is_execution_measurement
            || is_hook_admission
            || is_hook_invocation
            || is_skill_admission
            || is_queue_boundary;
        if requires_sync {
            match cursor.log.as_ref() {
                Some(log) => log.fsync()?,
                None => self.io.fsync(&log_path)?,
            }
        }

        let is_pause_event = matches!(
            ev.kind,
            EventKind::SessionPauseRequested { .. }
                | EventKind::SessionPaused { .. }
                | EventKind::SessionResumed { .. }
        );
        if (is_new_session && !is_hook_invocation)
            || is_connection_selection
            || is_pause_event
            || is_turn_boundary
            || is_execution_observation
            || is_hook_admission
        {
            self.write_manifest(id, ev, is_new_session, cursor.state.as_ref())?;
        }

        if let Some(state) = cursor.state.as_ref() {
            cursor.events_since_snapshot += 1;
            if cursor.events_since_snapshot >= SNAPSHOT_EVERY {
                cursor.events_since_snapshot = 0;
                let result = (|| {
                    if !is_root_authority && !requires_sync {
                        match cursor.log.as_ref() {
                            Some(log) => log.fsync()?,
                            None => self.io.fsync(&log_path)?,
                        }
                    }
                    self.publish_snapshot(id, state, &cursor.log_prefix)
                })();
                match result {
                    Ok(()) => {
                        cursor.snapshot_revision = self
                            .io
                            .file_revision(&self.snapshot_path(id))
                            .ok()
                            .flatten();
                        cursor.snapshot_rejection = None;
                    }
                    Err(error) => {
                        tracing::warn!(session = %id, %error, "session snapshot could not be published");
                    }
                }
            }
        }

        Ok(())
    }

    fn publish_initial_run(
        &self,
        session: &SessionId,
        expected_revision: Option<RunRevision>,
        transaction: RunTransaction,
        log_path: &std::path::Path,
    ) -> Result<RunAppend, StoreError> {
        let first_admission = matches!(
            transaction.command(),
            RunCommand::CommandAdmitted {
                expected_revision: None,
                start: true,
                ..
            }
        );
        if expected_revision.is_some()
            || transaction.revision() != RunRevision::new(1)
            || !first_admission
        {
            return Err(StoreError::NotFound);
        }

        let header = Header::new(
            *session,
            transaction.observed_at(),
            transaction.root().as_path().to_path_buf(),
        );
        let mut image = encode_header(&header);
        image.push(b'\n');
        let mut record_seq = Seq::ZERO;
        let record_seq = record_seq.next();
        image.extend_from_slice(&encode_record(
            record_seq,
            &SessionEntry::RunTransaction(transaction.clone()),
        )?);
        image.push(b'\n');

        self.invalidate_history(session);
        match self.io.replace_atomic_publication(log_path, &image)? {
            AtomicReplacePublication::PublishedDurably => {
                if let Err(error) =
                    self.rebuild_manifest_from_log(session, &image, Some(header.created))
                {
                    tracing::warn!(
                        session = %session_dir_name(session),
                        error = %error,
                        "run transaction committed but its manifest projection failed"
                    );
                }
                Ok(RunAppend::Committed {
                    revision: transaction.revision(),
                })
            }
            AtomicReplacePublication::PublishedDurabilityUncertain { diagnostic } => {
                if let Err(error) =
                    self.rebuild_manifest_from_log(session, &image, Some(header.created))
                {
                    tracing::warn!(
                        session = %session_dir_name(session),
                        error = %error,
                        "uncertain run publication also failed its manifest projection"
                    );
                }
                Ok(RunAppend::CommittedDurabilityUncertain { diagnostic })
            }
        }
    }

    fn run_successor(
        state: &RunLogState,
        expected_revision: Option<RunRevision>,
        transaction: &RunTransaction,
    ) -> Result<std::ops::ControlFlow<RunAppend, RunRevision>, StoreError> {
        let committed = match expected_revision {
            None => {
                if let Some(actual) = state.revision {
                    return Ok(std::ops::ControlFlow::Break(RunAppend::Conflict { actual }));
                }
                let first_admission = matches!(
                    transaction.command(),
                    RunCommand::CommandAdmitted {
                        expected_revision: None,
                        start: true,
                        ..
                    }
                );
                if transaction.revision() != RunRevision::new(1) || !first_admission {
                    return Err(invalid_log(
                        "durable session adoption requires a revision-one initial admission",
                    ));
                }
                RunRevision::new(1)
            }
            Some(expected) => {
                if state.revision != Some(expected) {
                    return state.revision.map_or(Err(StoreError::NotFound), |actual| {
                        Ok(std::ops::ControlFlow::Break(RunAppend::Conflict { actual }))
                    });
                }
                expected.next()
            }
        };
        if transaction.revision() != committed {
            return Err(invalid_log(
                "run transaction revision is not the expected successor",
            ));
        }

        Ok(std::ops::ControlFlow::Continue(committed))
    }

    fn compare_and_append_run_cached(
        &self,
        session: &SessionId,
        expected_revision: Option<RunRevision>,
        transaction: RunTransaction,
    ) -> Result<RunAppend, StoreError> {
        let cached = self
            .writer_cache
            .lock()
            .map_err(|_| invalid_log("writer cache poisoned"))?
            .take();
        let Some(mut cached) = cached else {
            return self.with_events_lock(session, ProjectionInvalidation::Discard, || {
                self.compare_and_append_run_already_locked(session, expected_revision, transaction)
            });
        };
        if cached.id != *session {
            *self
                .writer_cache
                .lock()
                .map_err(|_| invalid_log("writer cache poisoned"))? = Some(cached);
            return self.with_events_lock(session, ProjectionInvalidation::Discard, || {
                self.compare_and_append_run_already_locked(session, expected_revision, transaction)
            });
        }
        let mut lock = self.open_events_lock(session)?;
        let _guard = lock.write()?;
        self.validate_run_cursor(session, &mut cached.cursor);
        if cached.cursor.run.is_none() {
            return self.compare_and_append_run_already_locked(
                session,
                expected_revision,
                transaction,
            );
        }
        let result = self.compare_and_append_run_leased(
            session,
            expected_revision,
            transaction,
            &mut cached.cursor,
        );
        cached.cursor.log = None;
        if result.is_ok() {
            // Cache failure cannot turn a published transaction into an error.
            if let Ok(mut slot) = self.writer_cache.lock() {
                *slot = Some(cached);
            }
        }
        result
    }

    fn compare_and_append_run_leased(
        &self,
        session: &SessionId,
        expected_revision: Option<RunRevision>,
        transaction: RunTransaction,
        cursor: &mut AppendCursor,
    ) -> Result<RunAppend, StoreError> {
        if transaction.run_id().session_id() != *session {
            return Err(StoreError::WrongSession {
                expected: transaction.run_id().session_id(),
                asked: *session,
            });
        }
        self.validate_run_cursor(session, cursor);
        let path = self.log_path(session);
        if cursor.run.is_none() && self.io.file_revision(&path).ok().flatten().is_none() {
            // Non-filesystem adapters and an initial publication keep the original path.
            *cursor = AppendCursor::default();
            return self.compare_and_append_run_already_locked(
                session,
                expected_revision,
                transaction,
            );
        }
        let mut run = match cursor.run.take() {
            Some(mut run) => {
                self.sync_run_cursor(session, &mut run)?;
                run
            }
            None => {
                let run = self
                    .read_run_cursor(session, &mut cursor.log_prefix)?
                    .ok_or(StoreError::NotFound)?;
                // The prefix now covers the whole log, so the reducer state must
                // cover it too: a retained state could miss an event appended
                // by another process since the cursor was reset.
                cursor.state = Some(run.projection.state.clone());
                run
            }
        };
        if run.header.session != *session {
            return Err(StoreError::WrongSession {
                expected: run.header.session,
                asked: *session,
            });
        }
        if run.header.workspace_root.as_path() != transaction.root().as_path() {
            return Err(invalid_log(
                "run transaction root does not match the session header",
            ));
        }
        if let std::ops::ControlFlow::Break(outcome) =
            Self::run_successor(&run.run, expected_revision, &transaction)?
        {
            cursor.run = Some(run);
            return Ok(outcome);
        }
        let position = run.run.last_position.next();
        let entry = SessionEntry::RunTransaction(transaction.clone());
        let line = encode_record(position, &entry)?;
        if cursor.log.is_none() {
            cursor.log = self.io.open_session_log(&path)?;
        }
        self.invalidate_history(session);
        match cursor.log.as_mut() {
            Some(log) => log.append_line(&line)?,
            None => self.io.append_line(&path, &line)?,
        }
        cursor.log_prefix.append_line(&line);
        run.run.revision = Some(transaction.revision());
        run.projection.apply(entry, true);
        run.offset += line.len() as u64 + 1;
        let mut next = position;
        cursor.next = Some(next.next());
        // Run transactions are not domain events. Preserve the exact reducer
        // retained by the writer, including a validated snapshot's seed state.
        if cursor.state.is_none() {
            cursor.state = Some(run.projection.state.clone());
        }
        let durability = match cursor.log.as_ref() {
            Some(log) => log.fsync(),
            None => self.io.fsync(&path),
        };
        let state = cursor
            .state
            .as_ref()
            .expect("run append has a reducer state");
        let projection = run
            .projection
            .facts_for(state)
            .and_then(|facts| self.rebuild_manifest_from_facts(session, facts, None));
        if let Err(error) = projection {
            tracing::warn!(session = %session_dir_name(session), error = %error,
                "run transaction committed but its manifest projection failed");
        }
        if let Some(signature) = self.appended_revision(session, cursor) {
            run.signature = signature;
            cursor.run = Some(run);
        }
        match durability {
            Ok(()) => Ok(RunAppend::Committed {
                revision: transaction.revision(),
            }),
            Err(error) => Ok(RunAppend::CommittedDurabilityUncertain {
                diagnostic: error.to_string(),
            }),
        }
    }

    fn compare_and_append_run_already_locked(
        &self,
        session: &SessionId,
        expected_revision: Option<RunRevision>,
        transaction: RunTransaction,
    ) -> Result<RunAppend, StoreError> {
        if transaction.run_id().session_id() != *session {
            return Err(StoreError::WrongSession {
                expected: transaction.run_id().session_id(),
                asked: *session,
            });
        }

        let log_path = self.log_path(session);
        let existing = self.io.read(&log_path)?;
        if existing.is_none() {
            return self.publish_initial_run(session, expected_revision, transaction, &log_path);
        }

        let bytes = existing.expect("checked above");
        Self::require_complete_tail(&bytes)?;
        let (header, start) = decoded_header(&bytes)?.ok_or(StoreError::MissingHeader)?;
        if !is_readable_codec(header.v) {
            return Err(StoreError::UnsupportedLog { found: header.v });
        }
        if header.session != *session {
            return Err(StoreError::WrongSession {
                expected: header.session,
                asked: *session,
            });
        }
        if header.workspace_root.as_path() != transaction.root().as_path() {
            return Err(invalid_log(
                "run transaction root does not match the session header",
            ));
        }
        let state = self.run_log_state(&bytes, start)?;
        if let std::ops::ControlFlow::Break(outcome) =
            Self::run_successor(&state, expected_revision, &transaction)?
        {
            return Ok(outcome);
        }

        let mut record_seq = state.last_position;
        let record_seq = record_seq.next();
        let line = encode_record(
            record_seq,
            &SessionEntry::RunTransaction(transaction.clone()),
        )?;
        self.invalidate_history(session);
        self.io.append_line(&log_path, &line)?;
        let mut published = bytes;
        published.extend_from_slice(&line);
        published.push(b'\n');
        if let Err(error) = self.io.fsync(&log_path) {
            if let Err(manifest_error) = self.rebuild_manifest_from_log(session, &published, None) {
                tracing::warn!(
                    session = %session_dir_name(session),
                    error = %manifest_error,
                    "uncertain run append also failed its manifest projection"
                );
            }
            return Ok(RunAppend::CommittedDurabilityUncertain {
                diagnostic: error.to_string(),
            });
        }

        if let Err(error) = self.rebuild_manifest_from_log(session, &published, None) {
            tracing::warn!(
                session = %session_dir_name(session),
                error = %error,
                "run transaction committed but its manifest projection failed"
            );
        }
        Ok(RunAppend::Committed {
            revision: transaction.revision(),
        })
    }
}

struct InactiveLifecycleAppend<'a> {
    store: &'a JsonlStore,
    id: SessionId,
    _lease: Lease,
}

impl LeasedLifecycleAppend for InactiveLifecycleAppend<'_> {
    fn session_id(&self) -> SessionId {
        self.id
    }

    fn compare_and_append_lifecycle(
        &self,
        expected: Seq,
        event: DomainEvent,
    ) -> Result<LifecyclePublication, LifecycleAppendError> {
        self.store
            .compare_and_append_lifecycle_leased(self.id, expected, event)
    }
}

impl InactiveSessionLease for InactiveLifecycleAppend<'_> {}

impl SessionStore for JsonlStore {
    fn open_writer_lease(
        &self,
        id: &SessionId,
        now: ego_core::event::time::Timestamp,
    ) -> Result<ego_core::store::session_store::SessionWriterLease<'_>, StoreError> {
        let opened = self
            .open_writer(
                id,
                super::LeaseInputs {
                    pid: std::process::id(),
                    now,
                    stale_after: std::time::Duration::from_secs(60),
                    // Kernel lease release handles dead processes. Never steal a live lock.
                    is_alive: &|_| true,
                },
            )
            .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))?;
        Ok(ego_core::store::session_store::SessionWriterLease {
            state: opened.state,
            writer: Box::new(opened.writer),
        })
    }

    fn append(&self, id: &SessionId, ev: &DomainEvent) -> Result<(), StoreError> {
        if let Some(state) = self.appender(id)? {
            let mut state = state
                .lock()
                .map_err(|_| invalid_log("session appender poisoned"))?;
            let AppendState { lock, cursor } = &mut *state;
            let _guard = lock.write()?;
            self.validate_run_cursor(id, cursor);
            if cursor.state.is_none() {
                if let Some(log) = self.io.read(&self.log_path(id))? {
                    Self::require_complete_tail(&log)?;
                    let replay = self.replay_for_resume(id, &log)?;
                    cursor.log_prefix = replay.prefix.unwrap_or_default();
                    cursor.log_prefix.extend_to(&log);
                    cursor.state = Some(replay.state);
                    cursor.events_since_snapshot = replay.applied;
                } else {
                    cursor.state = Some(SessionState::default());
                }
            }
            let result = self.append_already_locked(id, ev, cursor);
            if result.is_err() {
                // A failed write may have left a torn tail. Revalidate before
                // any retry instead of advancing a speculative cached cursor.
                *cursor = AppendCursor::default();
            } else {
                self.advance_run_signature(id, cursor);
            }
            result
        } else {
            self.with_events_lock(id, ProjectionInvalidation::Discard, || {
                self.append_already_locked(id, ev, &mut AppendCursor::default())
            })
        }
    }

    fn read(
        &self,
        id: &SessionId,
    ) -> Result<BoxStream<'static, Result<SessionEntry, StoreError>>, StoreError> {
        let bytes = self
            .io
            .read(&self.log_path(id))?
            .ok_or(StoreError::NotFound)?;
        // The same check `recover` makes, through the same function, so a
        // header one of them accepts cannot be one the other rejects. An
        // unterminated first line is `None` there because it costs nothing to
        // discard; here it is simply not a header, which is what it always
        // was to a reader.
        let start = header_end(&bytes)?.ok_or(StoreError::MissingHeader)?;
        let entries: Vec<_> = entries(&bytes, start, Seq::ZERO)
            .map(|(_, _, entry)| entry.map_err(StoreError::from))
            .collect();

        Ok(Box::pin(stream::iter(entries)))
    }

    fn compare_and_append_run(
        &self,
        session: &SessionId,
        expected_revision: Option<RunRevision>,
        transaction: RunTransaction,
    ) -> Result<RunAppend, StoreError> {
        if let Some(appender) = self.appender(session)? {
            let mut state = appender
                .lock()
                .map_err(|_| invalid_log("session appender poisoned"))?;
            let AppendState { lock, cursor } = &mut *state;
            let _guard = lock.write()?;
            let result =
                self.compare_and_append_run_leased(session, expected_revision, transaction, cursor);
            if result.is_err() {
                *cursor = AppendCursor::default();
            }
            result
        } else {
            self.compare_and_append_run_cached(session, expected_revision, transaction)
        }
    }

    /// Inspect each authoritative log independently, without trusting or changing manifests.
    /// Store-wide enumeration errors remain fatal; per-session errors are reported by ID.
    fn list_readable(
        &self,
        unreadable: &mut dyn FnMut(SessionId, StoreError),
    ) -> Result<Vec<SessionMeta>, StoreError> {
        // A lease can create a directory before the first log publication.
        // Use the named lookup's absence semantics, not its internal NotFound.
        self.scan_session_meta(unreadable, |id| self.readable_meta(id))
    }

    fn list(&self) -> Result<Vec<SessionMeta>, StoreError> {
        let dirs = self.io.list_dirs(&self.root)?;
        let mut metas = Vec::new();
        for (meta, deleted) in self.catalogue_entries(dirs)? {
            // A quarantined session is refused for good, so no catalogue
            // reader may see it, whichever of manifest or log named it.
            if self.io.exists(&self.quarantine_path(&meta.id))? {
                continue;
            }
            if !deleted {
                metas.push(meta);
            }
        }
        Ok(metas)
    }
}

impl JsonlStore {
    /// The catalogue entry of every readable session in `dirs`, deleted ones
    /// included.
    fn catalogue_entries(
        &self,
        dirs: Vec<PathBuf>,
    ) -> Result<Vec<(SessionMeta, bool)>, StoreError> {
        // The live profile is dominated by opening independent manifest files,
        // not JSON decoding. Bound I/O concurrency rather than parallelizing
        // full-log recovery.
        let chunk_size = dirs.len().div_ceil(8).max(1);
        let candidates = std::thread::scope(|scope| {
            let readers: Vec<_> = dirs
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || {
                        chunk
                            .iter()
                            .map(|dir| self.catalogue_candidate(dir))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            readers
                .into_iter()
                .map(|reader| {
                    reader
                        .join()
                        .map_err(|_| invalid_log("catalogue reader panicked"))
                })
                .collect::<Result<Vec<_>, _>>()
        })?;
        Ok(dirs
            .into_iter()
            .zip(candidates.into_iter().flatten())
            .filter_map(|(dir, cached)| self.catalogue_entry(&dir, cached?))
            .collect())
    }

    /// Resolve one catalogue candidate read by [`Self::catalogue_candidate`].
    fn catalogue_entry(
        &self,
        dir: &std::path::Path,
        cached: Result<(SessionMeta, bool), String>,
    ) -> Option<(SessionMeta, bool)> {
        // The manifest is a derived cache and the log is the authority,
        // so a session whose manifest is missing, unreadable or corrupt
        // is still listed — from its log, without editing anything on
        // disk. A directory with no readable log either is skipped.
        let (meta, deleted) = match cached {
            Ok(listed) => listed,
            Err(reason) => match self.meta_from_log_prefix(dir) {
                Some(listed) => listed,
                None => {
                    if self.io.exists(&dir.join("events.jsonl")).unwrap_or(false) {
                        tracing::warn!(
                            dir = %dir.display(),
                            reason = %reason,
                            "skipping session with neither a usable manifest nor a usable log"
                        );
                    }
                    return None;
                }
            },
        };
        // The id in the manifest has to be the id in the path, because
        // every other method here goes the other way: `read`, `append`
        // and `meta` all derive the directory from the id
        // (`session_dir`). An entry whose two halves disagree is an id
        // this method would hand out and those methods would then look
        // for somewhere else — `ego ls` printing a session `ego resume`
        // cannot open, or, if a directory of that name does exist,
        // opening a different session than the one listed.
        //
        // Nothing this crate writes can produce the mismatch; a person
        // copying a session directory to keep a snapshot can, and that
        // is exactly when a wrong answer would be trusted. Skipped
        // rather than repaired for the same reason the two arms above
        // are: `list` reports what is on disk and never edits it, and
        // which of the two names is the true one is not knowable from
        // here.
        if dir
            .file_name()
            .is_none_or(|name| name != &*session_dir_name(&meta.id))
        {
            tracing::warn!(
                dir = %dir.display(),
                manifest_id = %session_dir_name(&meta.id),
                "skipping session whose manifest names a different id than its directory"
            );
            return None;
        }
        Some((meta, deleted))
    }

    pub(super) fn session_table_path(&self) -> PathBuf {
        self.root.join("history.sqlite")
    }

    /// Keep the session table current after a manifest write. The table is
    /// derived: a failed write leaves a stale row that a listing corrects.
    fn note_catalogue(&self, meta: &SessionMeta, deleted: bool, opened: Option<Timestamp>) {
        let path = self.session_table_path();
        if let Err(error) =
            SessionTable::open(&path).and_then(|table| table.upsert(meta, deleted, opened))
        {
            discard_if_corrupt(&path, &error);
            tracing::debug!(session = %meta.id, %error, "session table not updated");
        }
    }

    /// Add the sessions the table lacks, from their manifests, and drop the
    /// rows whose directory is gone. A complete table costs one directory read.
    pub(super) fn reconcile_catalogue(&self, table: &mut SessionTable) -> Result<(), PageError> {
        let mut known = table.ids()?;
        let mut missing = Vec::new();
        for dir in self.io.list_dirs(&self.root)? {
            let Some(id) = dir
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.parse::<SessionId>().ok())
            else {
                continue;
            };
            if !known.remove(&id.to_string()) {
                missing.push(dir);
            }
        }
        if !missing.is_empty() {
            let entries = self.catalogue_entries(missing)?;
            table.upsert_all(entries.iter().map(|(meta, deleted)| (meta, *deleted)))?;
        }
        if !known.is_empty() {
            table.remove_all(known.iter().map(String::as_str))?;
        }
        Ok(())
    }

    /// One page from the table, with visible metadata checked against the manifest.
    fn catalogue_page_from_table(
        &self,
        table: &mut SessionTable,
        root: Option<&std::path::Path>,
        order: CatalogueOrder,
        mut after: Option<(Timestamp, SessionId)>,
        limit: usize,
    ) -> Result<Vec<SessionMeta>, PageError> {
        self.reconcile_catalogue(table)?;
        if order == CatalogueOrder::Updated {
            if let Some((at, id)) = after {
                // Both the scan and its continuation use the published key.
                after = Some((table.recent_key(id)?.unwrap_or(at), id));
            } else {
                table.apply_recent_repairs()?;
            }
        }
        let mut items = Vec::new();
        while items.len() < limit {
            let wanted = limit - items.len();
            let rows = table.page(root, order, after, wanted)?;
            let exhausted = rows.len() < wanted;
            for (at, id) in rows {
                after = Some((at, id));
                let dir = self.session_dir(&id);
                let Some((meta, deleted)) = self
                    .catalogue_candidate(&dir)
                    .and_then(|cached| self.catalogue_entry(&dir, cached))
                else {
                    table.remove_all([id.to_string().as_str()])?;
                    continue;
                };
                let matches = !deleted
                    && (order == CatalogueOrder::Updated || meta.created == at)
                    && root.is_none_or(|root| meta.workspace_root == root);
                if !matches {
                    // Created is immutable; a different value means a replaced
                    // directory. Its corrected row is listed in its own place.
                    table.upsert(&meta, deleted, None)?;
                    continue;
                }
                if order == CatalogueOrder::Updated && meta.updated != at {
                    // Moving even a lookahead row can cross a returned cursor.
                    // Publish the correction when a fresh traversal starts.
                    table.defer_recent_repair(id, at, meta.updated)?;
                }
                if self.io.exists(&self.quarantine_path(&id))? {
                    continue;
                }
                items.push(meta);
            }
            if exhausted {
                break;
            }
        }
        Ok(items)
    }
}

/// Why a table page failed: the table itself, or the authoritative store.
pub(super) enum PageError {
    Table(rusqlite::Error),
    Store(StoreError),
}

impl From<rusqlite::Error> for PageError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Table(error)
    }
}

impl From<StoreError> for PageError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<std::io::Error> for PageError {
    fn from(error: std::io::Error) -> Self {
        Self::Store(error.into())
    }
}

impl JsonlStore {
    /// Read the stable account from the same authoritative stream as run selections.
    /// Legacy sessions have no account binding and are never assigned one by label.
    pub fn selected_connection(&self, session: &SessionId) -> Result<Option<String>, StoreError> {
        use futures::StreamExt;
        let stream = match SessionStore::read(self, session) {
            Ok(stream) => stream,
            Err(StoreError::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        let entries = futures::executor::block_on(stream.collect::<Vec<_>>());
        let mut selected = None;
        for entry in entries {
            apply_connection_selection(&mut selected, &entry?);
        }
        Ok(selected)
    }

    /// Read the last explicit model choice from the authoritative session stream.
    pub fn selected_model(
        &self,
        session: &SessionId,
    ) -> Result<Option<ego_core::config::ModelRef>, StoreError> {
        use futures::StreamExt;
        let entries =
            futures::executor::block_on(SessionStore::read(self, session)?.collect::<Vec<_>>());
        let mut selected = None;
        for entry in entries {
            let model = match entry? {
                SessionEntry::ModelSelected(model) => Some(model),
                SessionEntry::Event(event) => match event.kind {
                    ego_core::event::domain::EventKind::SessionSelectionsSelected {
                        selections,
                    } => selections.model().cloned(),
                    _ => None,
                },
                SessionEntry::RunTransaction(transaction) => {
                    transaction.selections().model().cloned()
                }
                _ => None,
            };
            if model.is_some() {
                selected = model;
            }
        }
        Ok(selected)
    }

    /// Read the last admitted sandbox level from the authoritative session stream.
    pub fn selected_sandbox(
        &self,
        session: &SessionId,
    ) -> Result<Option<ego_core::permit::Confinement>, StoreError> {
        use futures::StreamExt;
        let entries =
            futures::executor::block_on(SessionStore::read(self, session)?.collect::<Vec<_>>());
        let mut selected = None;
        for entry in entries {
            let sandbox = match entry? {
                SessionEntry::Event(event) => match event.kind {
                    ego_core::event::domain::EventKind::SessionSelectionsSelected {
                        selections,
                    } => selections.sandbox(),
                    _ => None,
                },
                SessionEntry::RunTransaction(transaction) => transaction.selections().sandbox(),
                _ => None,
            };
            if sandbox.is_some() {
                selected = sandbox;
            }
        }
        Ok(selected)
    }

    /// Publish an operator's model choice before acknowledging it to the host.
    pub fn record_model_selection(
        &self,
        session: &SessionId,
        model: ego_core::config::ModelRef,
    ) -> Result<(), StoreError> {
        self.append_non_event_record(session, SessionEntry::ModelSelected(model))
    }

    /// Persist ACP transport acceptance under the same short append lock as turns.
    /// No synthetic conversation turn or second evidence file is created.
    pub fn record_notice(
        &self,
        session: &SessionId,
        notice: ego_core::store::session_store::NoticeDelivery,
    ) -> Result<(), StoreError> {
        self.append_non_event_record(session, SessionEntry::NoticeDelivered(notice))
    }

    fn append_non_event_record(
        &self,
        session: &SessionId,
        entry: SessionEntry,
    ) -> Result<(), StoreError> {
        self.with_events_cursor(session, ProjectionInvalidation::Retain, |cursor| {
            let path = self.log_path(session);
            if !self.io.exists(&path)? {
                return Err(StoreError::NotFound);
            }
            let position = self.next_physical_position(&path, session)?;
            let line = encode_record(position, &entry)?;
            self.invalidate_history(session);
            self.io.append_line(&path, &line)?;
            if let Some(cursor) = cursor {
                cursor.record_appended(position, &line, entry);
            }
            self.io.fsync(&path)?;
            Ok(())
        })
    }
}

impl JsonlStore {
    fn lifecycle_facts(&self, id: SessionId) -> Result<Option<LogManifestFacts>, StoreError> {
        let Some(mut facts) = self.local_lifecycle_facts(id)? else {
            return Ok(None);
        };
        if facts.model.is_none() {
            facts.model = self.inherited_model(facts.lineage)?;
        }
        Ok(Some(facts))
    }

    fn local_lifecycle_facts(&self, id: SessionId) -> Result<Option<LogManifestFacts>, StoreError> {
        let Some(bytes) = self.read_local_lifecycle_log(id)? else {
            return Ok(None);
        };
        log_manifest_facts(&bytes)
    }

    fn local_lifecycle_projection(
        &self,
        id: SessionId,
    ) -> Result<Option<LogManifestFacts>, StoreError> {
        let revision = self.io.file_revision(&self.log_path(&id)).ok().flatten();
        let Some(bytes) = self.read_local_lifecycle_log(id)? else {
            return Ok(None);
        };
        let mut markers = CatalogueMarkers::default();
        let Some(facts) = log_manifest_facts_and_messages(&bytes, Some(&mut markers))? else {
            return Ok(None);
        };
        self.remember_catalogue_log(id, revision, &facts, markers, true)?;
        Ok(Some(facts))
    }

    fn cached_catalogue_log(&self, id: SessionId) -> Result<Option<Arc<CatalogueLog>>, StoreError> {
        let Some(revision) = self.io.file_revision(&self.log_path(&id)).ok().flatten() else {
            return Ok(None);
        };
        Ok(self
            .catalogue_logs
            .lock()
            .map_err(|_| invalid_log("catalogue cache poisoned"))?
            .get(&id)
            .filter(|cached| cached.revision.as_ref() == Some(&revision))
            .cloned())
    }

    fn remember_catalogue_log(
        &self,
        id: SessionId,
        revision: Option<super::FileRevision>,
        facts: &LogManifestFacts,
        markers: CatalogueMarkers,
        clean: bool,
    ) -> Result<Arc<CatalogueLog>, StoreError> {
        let projected = Arc::new(CatalogueLog {
            revision,
            meta: meta_from_log_facts(id, facts),
            pause: facts.pause,
            deleted: facts.deleted,
            clean,
            markers,
        });
        if projected.revision.is_some()
            && self.io.file_revision(&self.log_path(&id)).ok().flatten() == projected.revision
        {
            self.catalogue_logs
                .lock()
                .map_err(|_| invalid_log("catalogue cache poisoned"))?
                .insert(id, projected.clone());
        }
        Ok(projected)
    }

    /// A compact display snapshot, including the valid prefix of a torn log.
    /// It never repairs disk and cannot be used as restoration authority.
    fn catalogue_log(&self, id: SessionId) -> Result<Option<Arc<CatalogueLog>>, StoreError> {
        if let Some(cached) = self.cached_catalogue_log(id)? {
            return Ok(Some(cached));
        }
        let revision = self.io.file_revision(&self.log_path(&id)).ok().flatten();
        let Some(bytes) = self.io.read(&self.log_path(&id))? else {
            return Ok(None);
        };
        let (header, start) = decoded_header(&bytes)?.ok_or(StoreError::MissingHeader)?;
        if !is_readable_codec(header.v) {
            return Err(StoreError::UnsupportedLog { found: header.v });
        }
        if header.session != id {
            return Err(StoreError::WrongSession {
                expected: header.session,
                asked: id,
            });
        }
        let (valid_len, _) = valid_prefix(&bytes, start);
        let mut markers = CatalogueMarkers::default();
        let Some(facts) = log_manifest_facts_and_messages(&bytes[..valid_len], Some(&mut markers))?
        else {
            return Ok(None);
        };
        self.remember_catalogue_log(id, revision, &facts, markers, valid_len == bytes.len())
            .map(Some)
    }

    fn catalogue_inherited_model(
        &self,
        mut lineage: Option<SessionLineage>,
    ) -> Result<Option<String>, StoreError> {
        let mut visited = HashSet::new();
        while let Some(edge) = lineage {
            let (source, cutoff) = match edge {
                SessionLineage::Fork { source, at_seq, .. } => (source, at_seq),
                SessionLineage::Compaction {
                    source, source_seq, ..
                } => (source, source_seq),
            };
            if !visited.insert(source) {
                return Err(invalid_log("model projection encountered a lineage cycle"));
            }
            let Some(source) = self.catalogue_log(source)? else {
                return Ok(None);
            };
            if let Some((_, model)) = source
                .markers
                .models
                .iter()
                .rev()
                .find(|(seq, _)| *seq <= cutoff)
            {
                return Ok(Some(model.clone()));
            }
            lineage = source
                .markers
                .lineage
                .iter()
                .rev()
                .find(|(seq, _)| *seq <= cutoff)
                .map(|(_, edge)| *edge);
        }
        Ok(None)
    }

    fn catalogue_meta(&self, id: SessionId) -> Result<Option<(SessionMeta, bool)>, StoreError> {
        let Some(cached) = self.catalogue_log(id)? else {
            return Ok(None);
        };
        let mut meta = cached.meta.clone();
        if meta.model.is_none() {
            meta.model = self.catalogue_inherited_model(meta.lineage)?;
        }
        Ok(Some((meta, cached.deleted)))
    }

    fn read_local_lifecycle_log(&self, id: SessionId) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(bytes) = self.io.read(&self.log_path(&id))? else {
            return Ok(None);
        };
        let (header, start) = decoded_header(&bytes)?.ok_or(StoreError::MissingHeader)?;
        if !is_readable_codec(header.v) {
            return Err(StoreError::UnsupportedLog { found: header.v });
        }
        if header.session != id {
            return Err(StoreError::WrongSession {
                expected: header.session,
                asked: id,
            });
        }
        let (valid_len, _) = valid_prefix(&bytes, start);
        if valid_len != bytes.len() {
            return Err(invalid_log("session log has a corrupt or torn tail"));
        }
        Ok(Some(bytes))
    }

    fn catalogue_facts(&self, log: &[u8]) -> Result<Option<LogManifestFacts>, StoreError> {
        let Some(mut facts) = log_manifest_facts(log)? else {
            return Ok(None);
        };
        if facts.model.is_none() {
            facts.model = self.inherited_model(facts.lineage)?;
        }
        Ok(Some(facts))
    }

    /// Project the last main model visible at each durable ancestry cutoff.
    /// Target admissions take precedence; manifests never supply authority.
    fn inherited_model(
        &self,
        mut lineage: Option<SessionLineage>,
    ) -> Result<Option<String>, StoreError> {
        let mut visited = HashSet::new();
        while let Some(edge) = lineage {
            let (source, cutoff) = match edge {
                SessionLineage::Fork { source, at_seq, .. } => (source, at_seq),
                SessionLineage::Compaction {
                    source, source_seq, ..
                } => (source, source_seq),
            };
            if !visited.insert(source) {
                return Err(invalid_log("model projection encountered a lineage cycle"));
            }
            let Some(entries) = ReplaySource::entries(self, &source)
                .map_err(|error| invalid_log(error.to_string()))?
            else {
                return Ok(None);
            };
            lineage = None;
            let mut model = None;
            for entry in entries {
                match entry {
                    SessionEntry::Event(event) => {
                        if event.env.seq > cutoff {
                            break;
                        }
                        match event.kind {
                            EventKind::Forked {
                                source,
                                at_seq,
                                neutral,
                                ..
                            } => {
                                lineage = Some(SessionLineage::Fork {
                                    source,
                                    at_seq,
                                    neutral,
                                });
                            }
                            EventKind::CompactionSeeded {
                                source,
                                source_seq,
                                prompt_revision,
                                ..
                            } => {
                                lineage = Some(SessionLineage::Compaction {
                                    source,
                                    source_seq,
                                    prompt_revision,
                                });
                            }
                            _ => {}
                        }
                    }
                    SessionEntry::Evidence(EvidenceRecord::GenerationAdmission(admission))
                        if admission.role() == GenerationRole::Main =>
                    {
                        model = Some(admission.target().canonical_model().0.clone());
                    }
                    _ => {}
                }
            }
            if model.is_some() {
                return Ok(model);
            }
        }
        Ok(None)
    }

    /// The listing facts of the session in `dir`, projected from the valid
    /// prefix of its log. `None` when there is no readable log; a torn tail
    /// is ignored rather than refused, because listing never edits a session.
    fn meta_from_log_prefix(&self, dir: &std::path::Path) -> Option<(SessionMeta, bool)> {
        let id = dir.file_name()?.to_str()?.parse::<SessionId>().ok()?;
        self.catalogue_meta(id).ok()?
    }

    fn publish_empty_session_lifecycle(
        &self,
        id: SessionId,
        root: &std::path::Path,
        created: Timestamp,
        profiles: SessionProfiles,
    ) -> Result<LifecyclePublication, StoreError> {
        self.with_events_lock(&id, ProjectionInvalidation::Discard, || {
            let log_path = self.log_path(&id);
            if self.io.exists(&log_path)? {
                return Ok(LifecyclePublication::NotPublished {
                    diagnostic: "the session already has an event log".to_owned(),
                });
            }
            let mut header = Header::new(id, created, root.to_path_buf());
            header.profiles = profiles;
            let mut image = encode_header(&header);
            image.push(b'\n');
            self.invalidate_history(&id);
            let publication = self.io.replace_atomic_publication(&log_path, &image)?;
            let manifest_diagnostic = self
                .rebuild_manifest_from_log(&id, &image, Some(created))
                .err()
                .map(|error| {
                    tracing::warn!(
                        session = %session_dir_name(&id),
                        error = %error,
                        "created session is visible but its manifest projection failed"
                    );
                    format!("manifest cache update failed: {error}")
                });
            Ok(lifecycle_publication(publication, manifest_diagnostic))
        })
    }
}

impl JsonlStore {
    pub(super) fn compare_and_append_lifecycle_leased(
        &self,
        id: SessionId,
        expected: Seq,
        event: DomainEvent,
    ) -> Result<LifecyclePublication, LifecycleAppendError> {
        self.with_events_lock(&id, ProjectionInvalidation::Discard, || {
            let log_path = self.log_path(&id);
            let bytes = self.io.read(&log_path)?.ok_or(StoreError::NotFound)?;
            let (header, start) = decoded_header(&bytes)?.ok_or(StoreError::MissingHeader)?;
            if !is_readable_codec(header.v) {
                return Err(StoreError::UnsupportedLog { found: header.v });
            }
            if header.session != id {
                return Err(StoreError::WrongSession {
                    expected: header.session,
                    asked: id,
                });
            }
            let (valid_len, _) = valid_prefix(&bytes, start);
            if valid_len != bytes.len() {
                return Err(invalid_log("session log has a corrupt or torn tail"));
            }

            let mut semantic = Seq::ZERO;
            let mut physical = Seq::ZERO;
            for (_, position, entry) in entries(&bytes, start, Seq::ZERO) {
                let entry = entry?;
                physical = position;
                if let SessionEntry::Event(previous) = entry {
                    let wanted = semantic.next();
                    if previous.env.seq != wanted {
                        return Err(invalid_log("semantic event sequence is not contiguous"));
                    }
                }
            }
            if semantic != expected {
                return Ok(Err(LifecycleAppendError::Conflict));
            }
            let mut next_semantic = expected;
            let valid_event = event.env.seq == next_semantic.next()
                && event.env.item.is_none()
                && event.env.parent.is_none()
                && event.env.producer == Producer::Main
                && matches!(
                    &event.kind,
                    EventKind::SessionTitleChanged { .. }
                        | EventKind::SessionDeleted
                        | EventKind::GoalSet { .. }
                        | EventKind::GoalTransitioned { .. }
                        // A hold is written by whoever holds the writer lease,
                        // which is exactly this path: the two appends of the
                        // pause pair and the release that ends it.
                        | EventKind::SessionPauseRequested { .. }
                        | EventKind::SessionPaused { .. }
                        | EventKind::SessionPauseObserved { .. }
                        | EventKind::SessionResumed { .. }
                );
            if !valid_event {
                return Err(invalid_log("invalid lifecycle event append"));
            }

            let mut record = encode_record(physical.next(), &SessionEntry::Event(event))?;
            record.push(b'\n');
            self.invalidate_history(&id);
            let publication = self
                .io
                .replace_atomic_append_publication(&log_path, &bytes, &record)?;
            let mut image = bytes;
            image.extend_from_slice(&record);
            let manifest_diagnostic =
                self.rebuild_manifest_from_log(&id, &image, None)
                    .err()
                    .map(|error| {
                        tracing::warn!(
                            session = %session_dir_name(&id),
                            error = %error,
                            "lifecycle event is visible but its manifest projection failed"
                        );
                        format!("manifest cache update failed: {error}")
                    });
            Ok(Ok(lifecycle_publication(publication, manifest_diagnostic)))
        })
        .map_err(LifecycleAppendError::Store)?
    }
}

impl SessionLifecycleStore for JsonlStore {
    fn publish_session(
        &self,
        id: SessionId,
        root: &std::path::Path,
        created: Timestamp,
        profiles: SessionProfiles,
    ) -> Result<LifecyclePublication, StoreError> {
        self.publish_empty_session_lifecycle(id, root, created, profiles)
    }

    fn storage_root(&self) -> Option<PathBuf> {
        std::path::absolute(&self.root).ok()
    }

    fn lifecycle_meta(&self, id: SessionId) -> Result<Option<SessionMeta>, StoreError> {
        Ok(self
            .lifecycle_facts(id)?
            .map(|facts| meta_from_log_facts(id, &facts)))
    }

    fn borrow_retained_lease(
        &self,
        id: SessionId,
    ) -> Result<Option<Box<dyn InactiveSessionLease + '_>>, LifecycleAppendError> {
        self.retained_lifecycle_lease(id)
    }

    fn acquire_inactive_lease(
        &self,
        id: SessionId,
    ) -> Result<Box<dyn InactiveSessionLease + '_>, LifecycleAppendError> {
        Lease::probe(&self.lease_path(&id))
            .map_err(StoreError::from)?
            .map(|lease| {
                Box::new(InactiveLifecycleAppend {
                    store: self,
                    id,
                    _lease: lease,
                }) as Box<dyn InactiveSessionLease + '_>
            })
            .ok_or(LifecycleAppendError::LeaseHeld)
    }

    fn publish_fork(&self, id: SessionId, seed: &TargetSeed) -> TargetPublication {
        self.publish_target(&id, seed)
    }

    fn quarantine(&self, id: SessionId) -> Result<(), StoreError> {
        self.invalidate_history(&id);
        Ok(self.io.replace_atomic(&self.quarantine_path(&id), b"")?)
    }

    fn is_quarantined(&self, id: SessionId) -> Result<bool, StoreError> {
        Ok(self.io.exists(&self.quarantine_path(&id))?)
    }

    fn listed_facts(&self, id: SessionId) -> Result<Option<ListedFacts>, StoreError> {
        let listed = |manifest: &CatalogueManifest| {
            manifest.pause.map(|pause| ListedFacts {
                pause,
                deleted: manifest.deleted,
                lineage_anchor: manifest.lineage_anchor,
            })
        };
        // An unreadable manifest is a missing one: the log can regenerate it.
        if let Ok(Some(facts)) = self
            .read_catalogue_manifest(&id)
            .map(|m| m.as_ref().and_then(listed))
        {
            return Ok(Some(facts));
        }
        // Enumeration may already have projected a missing/corrupt manifest.
        // Reuse that same validated log snapshot without turning list into repair.
        if let Some(cached) = self.cached_catalogue_log(id)? {
            if !cached.clean {
                return Err(invalid_log("session log has a corrupt or torn tail"));
            }
            return Ok(Some(ListedFacts {
                pause: cached.pause,
                deleted: cached.deleted,
                lineage_anchor: None,
            }));
        }
        // A manifest without the fields predates them. Derive them once under
        // the append lock and persist, so the next listing reads no log.
        if !self.io.exists(&self.log_path(&id))? {
            return Ok(None);
        }
        let mut lock = self.open_events_lock(&id)?;
        let _guard = lock.write()?;
        let previous = self.read_catalogue_manifest(&id).ok().flatten();
        let Some(mut facts) = self.local_lifecycle_projection(id)? else {
            return Ok(None);
        };
        // Updating display facts must not reconstruct inherited execution evidence.
        // Existing model projection remains owned by the normal writer/recovery path.
        if facts.model.is_none() {
            facts.model = previous
                .as_ref()
                .and_then(|manifest| manifest.model.clone());
        }
        let (pause, deleted) = (facts.pause, facts.deleted);
        let rebuilt = if previous.is_some() {
            self.write_manifest_from_facts(&id, facts, None)
        } else {
            // With no usable metadata, recovery must still derive the inherited
            // model rather than persist an incomplete catalogue projection.
            self.rebuild_manifest_from_facts(&id, facts, None)
        };
        if let Err(error) = rebuilt {
            tracing::warn!(session = %session_dir_name(&id), %error, "listing could not persist the derived manifest facts");
        }
        let lineage_anchor = self
            .read_catalogue_manifest(&id)
            .ok()
            .flatten()
            .and_then(|manifest| manifest.lineage_anchor);
        Ok(Some(ListedFacts {
            pause,
            deleted,
            lineage_anchor,
        }))
    }

    fn catalogue_page(
        &self,
        root: Option<&std::path::Path>,
        order: CatalogueOrder,
        after: Option<(Timestamp, SessionId)>,
        limit: usize,
    ) -> Result<Option<Vec<SessionMeta>>, StoreError> {
        let path = self.session_table_path();
        let page = SessionTable::open(&path)
            .map_err(PageError::Table)
            .and_then(|mut table| {
                self.catalogue_page_from_table(&mut table, root, order, after, limit)
            });
        match page {
            Ok(items) => Ok(Some(items)),
            Err(PageError::Store(error)) => Err(error),
            Err(PageError::Table(error)) => {
                discard_if_corrupt(&path, &error);
                tracing::warn!(%error, "session table unavailable; listing from the manifests");
                Ok(None)
            }
        }
    }

    fn note_opened(&self, id: SessionId, at: Timestamp) -> Result<(), StoreError> {
        self.record_opened(id, at)?;
        let path = self.session_table_path();
        if let Err(error) = SessionTable::open(&path).and_then(|table| table.note_opened(id, at)) {
            discard_if_corrupt(&path, &error);
            tracing::debug!(session = %id, %error, "session table could not cache the recorded open time");
        }
        Ok(())
    }

    fn listed_meta(&self, id: SessionId) -> Result<Option<SessionMeta>, StoreError> {
        if !self.io.exists(&self.log_path(&id))? {
            return Ok(None);
        }
        if let Ok(Some(manifest)) = self.read_catalogue_manifest(&id)
            && manifest.id == id
        {
            return Ok(Some(manifest.meta()));
        }
        Ok(self.catalogue_meta(id)?.map(|(meta, _)| meta))
    }

    fn listed_message_at(
        &self,
        id: SessionId,
        cutoff: Seq,
    ) -> Result<Option<ItemId>, LifecycleError> {
        // This also warms a legacy source's hold facts, so a later page cannot
        // read the same log again merely to derive its pause state.
        self.listed_facts(id)?;
        let cached = self
            .catalogue_log(id)?
            .ok_or_else(|| LifecycleError::UnknownSession {
                session: id,
                store_root: self.storage_root(),
            })?;
        if !cached.clean {
            return Err(invalid_log("session log has a corrupt or torn tail").into());
        }
        Ok(cached
            .markers
            .messages
            .iter()
            .rev()
            .find(|(seq, _)| *seq <= cutoff)
            .map(|(_, item)| *item))
    }

    fn cache_lineage_anchor(&self, id: SessionId, anchor: LineageAnchor) -> Result<(), StoreError> {
        let mut lock = self.open_events_lock(&id)?;
        let _guard = lock.write()?;
        let Some(mut manifest) = self.read_manifest(&id)? else {
            return Ok(());
        };
        if manifest.meta.lineage.is_none() || manifest.lineage_anchor == Some(anchor) {
            return Ok(());
        }
        manifest.lineage_anchor = Some(anchor);
        manifest.bound_evidence()?;
        let bytes = serde_json::to_vec(&manifest).expect("RunManifest always serialises");
        Ok(self.io.replace_atomic(&self.manifest_path(&id), &bytes)?)
    }
}

impl ReplaySource for JsonlStore {
    fn lineage(&self, session: &SessionId) -> Result<Option<SessionLineage>, ReplaySourceError> {
        let Some(entries) = ReplaySource::entries(self, session)? else {
            return Ok(None);
        };
        let mut events = entries.into_iter().filter_map(|entry| match entry {
            SessionEntry::Event(event) => Some(event),
            SessionEntry::RunTransaction(_)
            | SessionEntry::Evidence(_)
            | SessionEntry::NoticeDelivered(_)
            | SessionEntry::ModelSelected(_) => None,
        });
        let Some(first_event) = events.next() else {
            return Ok(None);
        };
        let mut first = Seq::ZERO;
        first.next();
        let lineage = match first_event.kind {
            EventKind::CompactionSeeded {
                source,
                source_seq,
                prompt_revision,
                ..
            } => Some(SessionLineage::Compaction {
                source,
                source_seq,
                prompt_revision,
            }),
            EventKind::Forked {
                source,
                at_seq,
                neutral,
                ..
            } => Some(SessionLineage::Fork {
                source,
                at_seq,
                neutral,
            }),
            _ => None,
        };
        if lineage.is_some() && first_event.env.seq != first {
            return Err(ReplaySourceError::CorruptSession {
                session: *session,
                reason: "lineage is not the semantic sequence-1 event".to_string(),
            });
        }
        if events.any(|event| {
            matches!(
                event.kind,
                EventKind::CompactionSeeded { .. } | EventKind::Forked { .. }
            )
        }) {
            return Err(ReplaySourceError::CorruptSession {
                session: *session,
                reason: "lineage is not the unique first semantic event".to_string(),
            });
        }
        Ok(lineage)
    }

    fn entries(&self, session: &SessionId) -> Result<Option<Vec<SessionEntry>>, ReplaySourceError> {
        let Some(bytes) = self.read_log_bytes(session, 0)? else {
            return Ok(None);
        };
        decode_session_entries(session, &bytes).map(Some)
    }
}

impl JsonlStore {
    /// Read the committed log from `offset` under the short append lock and
    /// release the lock before any decoding, so a long decode never blocks an
    /// appender.
    fn read_log_bytes(
        &self,
        session: &SessionId,
        offset: u64,
    ) -> Result<Option<Vec<u8>>, ReplaySourceError> {
        let unavailable = |reason: String| ReplaySourceError::Unavailable {
            session: *session,
            reason,
        };
        if !self
            .io
            .exists(&self.log_path(session))
            .map_err(|error| unavailable(error.to_string()))?
        {
            return Ok(None);
        }
        // Share the short append lock, never the long-lived source writer lease.
        let lock = self
            .open_events_lock(session)
            .map_err(|error| unavailable(error.to_string()))?;
        let _guard = lock
            .read()
            .map_err(|error| unavailable(error.to_string()))?;
        let path = self.log_path(session);
        if offset == 0 {
            self.io.read(&path)
        } else {
            self.io.read_from(&path, offset)
        }
        .map_err(|error| unavailable(error.to_string()))
    }

    /// The entries committed after `cursor`, with the cursor to resume from.
    /// If this revision cannot be an append to the cursor's file, validate
    /// the entire log again.
    pub fn entries_after(
        &self,
        session: &SessionId,
        cursor: Option<EntryCursor>,
    ) -> Result<Option<(Vec<SessionEntry>, EntryCursor)>, ReplaySourceError> {
        let unavailable = |reason: String| ReplaySourceError::Unavailable {
            session: *session,
            reason,
        };
        let lock = match self.open_events_lock_in_session(session) {
            Ok(lock) => lock,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unavailable(error.to_string())),
        };
        let guard = lock
            .read()
            .map_err(|error| unavailable(error.to_string()))?;
        let Some(revision) = self
            .log_revision(session)
            .map_err(|error| unavailable(error.to_string()))?
        else {
            return Ok(None);
        };
        let usable = cursor.filter(|cursor| {
            revision.length >= cursor.offset && revision.may_append_to(&cursor.revision)
        });
        let path = self.log_path(session);
        let bytes = match &usable {
            Some(cursor) => self.io.read_from(&path, cursor.offset),
            None => self.io.read(&path),
        }
        .map_err(|error| unavailable(error.to_string()))?;
        drop(guard);
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let Some(cursor) = usable else {
            let entries = decode_session_entries(session, &bytes)?;
            let position = (0..entries.len()).fold(Seq::ZERO, |mut position, _| {
                position.next();
                position
            });
            let offset = bytes.len() as u64;
            return Ok(Some((
                entries,
                EntryCursor {
                    offset,
                    position,
                    revision,
                },
            )));
        };
        let (valid_len, _) = valid_prefix(&bytes, 0);
        if valid_len != bytes.len() {
            return Err(ReplaySourceError::CorruptSession {
                session: *session,
                reason: "session log has a corrupt or torn tail".to_owned(),
            });
        }
        let (entries, position) = decode_entry_lines(session, &bytes, cursor.position)?;
        let offset = cursor.offset + bytes.len() as u64;
        Ok(Some((
            entries,
            EntryCursor {
                offset,
                position,
                revision,
            },
        )))
    }
}

fn decode_session_entries(
    session: &SessionId,
    bytes: &[u8],
) -> Result<Vec<SessionEntry>, ReplaySourceError> {
    let (header, start) = decoded_header(bytes)
        .map_err(|error| ReplaySourceError::CorruptSession {
            session: *session,
            reason: error.to_string(),
        })?
        .ok_or_else(|| ReplaySourceError::CorruptSession {
            session: *session,
            reason: "session log has no complete header".to_string(),
        })?;
    if !is_readable_codec(header.v) || header.session != *session {
        return Err(ReplaySourceError::CorruptSession {
            session: *session,
            reason: "session log header has the wrong codec or identity".to_string(),
        });
    }
    let (valid_len, _) = valid_prefix(bytes, start);
    if valid_len != bytes.len() {
        return Err(ReplaySourceError::CorruptSession {
            session: *session,
            reason: "session log has a corrupt or torn tail".to_owned(),
        });
    }

    decode_entry_lines(session, &bytes[start..], Seq::ZERO).map(|(entries, _)| entries)
}

/// Where a reader stopped: the byte after its last complete record and that
/// record's physical position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryCursor {
    offset: u64,
    position: Seq,
    revision: super::FileRevision,
}

/// Decode complete record lines that follow position `after`. The last
/// position decoded comes back with them.
fn decode_entry_lines(
    session: &SessionId,
    bytes: &[u8],
    after: Seq,
) -> Result<(Vec<SessionEntry>, Seq), ReplaySourceError> {
    let mut decoded = Vec::new();
    let mut last = after;
    for (_, position, entry) in entries(bytes, 0, after) {
        decoded.push(entry.map_err(|error| match error {
            RecordError::Unknown(reason) => ReplaySourceError::UnknownEntry {
                session: *session,
                position,
                reason,
            },
            error => ReplaySourceError::CorruptSession {
                session: *session,
                reason: error.to_string(),
            },
        })?);
        last = position;
    }
    Ok((decoded, last))
}

impl CompactionTargetPort for JsonlStore {
    fn applied(
        &self,
        source: SessionId,
        request: ego_core::run::RequestId,
    ) -> Result<Option<CompactionTargetFacts>, CompactionTargetError> {
        self.with_events_lock(&source, ProjectionInvalidation::Retain, || {
            let Some(bytes) = self.io.read(&self.log_path(&source))? else {
                return Ok(None);
            };
            let entries = decode_session_entries(&source, &bytes)
                .map_err(|error| invalid_log(error.to_string()))?;
            for entry in entries {
                if let SessionEntry::Event(DomainEvent {
                    kind:
                        EventKind::ContextCompacted {
                            request_id,
                            source_seq,
                            prompt_revision,
                            ..
                        },
                    ..
                }) = entry
                    && request_id == request
                {
                    // A complete record can remain readable after append's sync failed.
                    // Confirm durability under the same lock before issuing a receipt.
                    self.io.fsync(&self.log_path(&source))?;
                    return Ok(Some(CompactionTargetFacts {
                        source,
                        source_seq,
                        prompt_revision,
                    }));
                }
            }
            Ok(None)
        })
        .map_err(compaction_target_error)
    }
}

fn compaction_target_error(error: StoreError) -> CompactionTargetError {
    CompactionTargetError {
        diagnostic: error.to_string(),
    }
}

impl EvidenceLogSource for JsonlStore {
    fn evidence_records(
        &self,
        session: &SessionId,
    ) -> Result<Vec<EvidenceRecord>, ManifestEvidenceError> {
        let map_store = |error: StoreError| ManifestEvidenceError::Store(error.to_string());
        let mut lock = self.open_events_lock(session).map_err(map_store)?;
        let _guard = lock
            .write()
            .map_err(|error| ManifestEvidenceError::Store(error.to_string()))?;
        let bytes = self
            .io
            .read(&self.log_path(session))
            .map_err(|error| ManifestEvidenceError::Store(error.to_string()))?
            .ok_or_else(|| ManifestEvidenceError::Store("session not found".to_owned()))?;
        let (records, _) = self
            .inspect_evidence_log(session, &bytes)
            .map_err(|error| ManifestEvidenceError::Store(error.to_string()))?;
        ManifestEvidence::from_records(&records)?;
        self.rebuild_manifest_from_log(session, &bytes, None)
            .map_err(|error| ManifestEvidenceError::Store(error.to_string()))?;
        Ok(records)
    }
}

impl SessionBlobSource for JsonlStore {
    fn read(
        &self,
        session: &SessionId,
        reference: &ego_core::store::blob::BlobRef,
    ) -> Result<Vec<u8>, BlobError> {
        let blobs = SessionBlobStore::unleased_with_io(
            &self.root,
            *session,
            reference.bytes.max(1),
            Arc::clone(&self.io),
        )?;
        BlobStore::read(&blobs, reference)
    }
}

#[cfg(test)]
mod run_cursor_tests;

#[cfg(test)]
#[path = "jsonl_snapshot_tests.rs"]
mod snapshot_tests;
