//! Durable session lineage, ancestor conversation replay, and target publication.

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::digest::sha256_hex;
use crate::event::domain::{DomainEvent, Envelope, EventKind};
use crate::event::id::{EventId, ItemId, Producer, Seq, SessionId, TurnId};
use crate::event::time::Timestamp;
use crate::generator::history::conversation_from_with_blob_reader;
use crate::generator::types::Conversation;
use crate::goal::{GoalRecord, GoalState};
use crate::state::{ItemKind, SessionState};
use crate::store::blob::{BlobError, BlobRef};
use crate::store::session_store::{SessionEntry, SessionStore};

/// The durable ancestry of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionLineage {
    Fork {
        source: SessionId,
        at_seq: Seq,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        neutral: bool,
    },
    Compaction {
        source: SessionId,
        source_seq: Seq,
        prompt_revision: u32,
    },
}

/// Failures produced by the durable replay adapter, before core policy is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplaySourceError {
    CorruptSession {
        session: SessionId,
        reason: String,
    },
    UnknownEntry {
        session: SessionId,
        position: Seq,
        reason: String,
    },
    Unavailable {
        session: SessionId,
        reason: String,
    },
}

impl fmt::Display for ReplaySourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CorruptSession { session, reason } => {
                write!(formatter, "session {session} is corrupt: {reason}")
            }
            Self::UnknownEntry {
                session,
                position,
                reason,
            } => {
                write!(
                    formatter,
                    "session {session} has an unknown entry at {position:?}: {reason}"
                )
            }
            Self::Unavailable { session, reason } => {
                write!(formatter, "session {session} could not be read: {reason}")
            }
        }
    }
}

impl std::error::Error for ReplaySourceError {}

/// Consumer-owned access to authoritative session lineage and entries.
pub trait ReplaySource: Send + Sync {
    fn lineage(&self, session: &SessionId) -> Result<Option<SessionLineage>, ReplaySourceError>;

    fn entries(&self, session: &SessionId) -> Result<Option<Vec<SessionEntry>>, ReplaySourceError>;
}

/// Consumer-owned access to a blob qualified by the session that owns it.
pub trait SessionBlobSource: Send + Sync {
    fn read(&self, session: &SessionId, reference: &BlobRef) -> Result<Vec<u8>, BlobError>;
}

/// A refusal to construct trusted ancestor conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayError {
    MissingSession {
        session: SessionId,
    },
    CorruptSession {
        session: SessionId,
        reason: String,
    },
    UnknownEntry {
        session: SessionId,
        position: Seq,
        reason: String,
    },
    MissingBlob {
        session: SessionId,
        reference: BlobRef,
    },
    CorruptBlob {
        session: SessionId,
        reference: BlobRef,
        reason: String,
    },
    Cycle {
        session: SessionId,
    },
    InvalidConversation {
        reason: String,
    },
}

impl fmt::Display for ReplayError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSession { session } => write!(formatter, "session {session} is missing"),
            Self::CorruptSession { session, reason } => {
                write!(formatter, "session {session} is corrupt: {reason}")
            }
            Self::UnknownEntry {
                session,
                position,
                reason,
            } => {
                write!(
                    formatter,
                    "session {session} has an unknown entry at {position:?}: {reason}"
                )
            }
            Self::MissingBlob { session, reference } => {
                write!(formatter, "session {session} is missing blob {reference}")
            }
            Self::CorruptBlob {
                session,
                reference,
                reason,
            } => write!(
                formatter,
                "session {session} has corrupt blob {reference}: {reason}"
            ),
            Self::Cycle { session } => {
                write!(formatter, "session lineage cycles through {session}")
            }
            Self::InvalidConversation { reason } => {
                write!(formatter, "ancestor conversation is invalid: {reason}")
            }
        }
    }
}

impl std::error::Error for ReplayError {}

pub(crate) fn map_source(error: ReplaySourceError) -> ReplayError {
    match error {
        ReplaySourceError::CorruptSession { session, reason }
        | ReplaySourceError::Unavailable { session, reason } => {
            ReplayError::CorruptSession { session, reason }
        }
        ReplaySourceError::UnknownEntry {
            session,
            position,
            reason,
        } => ReplayError::UnknownEntry {
            session,
            position,
            reason,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineageEdges {
    Forks,
    ForksAndCompactions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LineageStep {
    pub(crate) source: SessionId,
    pub(crate) edge: SessionLineage,
    pub(crate) lineage: Option<SessionLineage>,
}

pub(crate) fn walk_lineage<S: ReplaySource + ?Sized>(
    source: &S,
    mut edge: SessionLineage,
    visited: &mut HashSet<SessionId>,
    edges: LineageEdges,
) -> Result<Vec<LineageStep>, ReplayError> {
    let mut steps = Vec::new();
    loop {
        if edges == LineageEdges::Forks && !matches!(edge, SessionLineage::Fork { .. }) {
            break;
        }
        let ancestor = match edge {
            SessionLineage::Fork { source, .. } | SessionLineage::Compaction { source, .. } => {
                source
            }
        };
        if !visited.insert(ancestor) {
            return Err(ReplayError::Cycle { session: ancestor });
        }
        let lineage = source.lineage(&ancestor).map_err(map_source)?;
        steps.push(LineageStep {
            source: ancestor,
            edge,
            lineage,
        });
        let Some(next) = lineage else {
            break;
        };
        edge = next;
    }
    Ok(steps)
}

pub(crate) fn read_verified_blob<B: SessionBlobSource + ?Sized>(
    blobs: &B,
    session: SessionId,
    reference: &BlobRef,
) -> Result<Vec<u8>, ReplayError> {
    let bytes = blobs
        .read(&session, reference)
        .map_err(|error| match error {
            BlobError::NotFound { .. } => ReplayError::MissingBlob {
                session,
                reference: reference.clone(),
            },
            other => ReplayError::CorruptBlob {
                session,
                reference: reference.clone(),
                reason: other.to_string(),
            },
        })?;
    if bytes.len() as u64 != reference.bytes || sha256_hex(&bytes) != reference.id.as_str() {
        return Err(ReplayError::CorruptBlob {
            session,
            reference: reference.clone(),
            reason: "content identity or length does not match its reference".to_string(),
        });
    }
    Ok(bytes)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptRole {
    #[default]
    Plain,
    Root,
    Worker,
}

/// Stable system prompt inputs and instruction provenance for one durable epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSnapshot {
    pub epoch: EventId,
    pub base_identity: Option<String>,
    #[serde(default)]
    pub role: PromptRole,
    pub system: Option<crate::config::SystemPrompt>,
    /// The skill announcement in the `skill` tool description of this epoch.
    /// A resume or fork sends these entries again, so a later change of the
    /// skill catalogue does not change the cached tool block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<serde_json::Value>>,
    /// Original tool definitions for each reasoning dialect in this epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<PromptTools>>,
    /// Rendered role prose; an empty string records the plain role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_text: Option<String>,
}

/// The provider-visible tool definitions retained across requests to a dialect,
/// including tools first offered later in the current epoch.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PromptTools {
    pub dialect: Option<String>,
    pub descriptors: Vec<crate::generator::types::ToolDescriptor>,
}

/// The ancestor-only result of a lineage replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayedContext {
    lineage_root: SessionId,
    conversation: Conversation,
    prompt_snapshot: Option<PromptSnapshot>,
    session_pins: Vec<SessionId>,
    blob_pins: Vec<BlobRef>,
    state: SessionState,
}

impl ReplayedContext {
    pub fn lineage_root(&self) -> SessionId {
        self.lineage_root
    }
    pub fn prompt_snapshot(&self) -> Option<&PromptSnapshot> {
        self.prompt_snapshot.as_ref()
    }

    pub fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    pub(crate) fn recent_user_requests(&self) -> Vec<&str> {
        self.state.recent_user_requests()
    }

    pub fn session_pins(&self) -> &[SessionId] {
        &self.session_pins
    }

    pub fn blob_pins(&self) -> &[BlobRef] {
        &self.blob_pins
    }
}

/// Resolve durable lineage into provider conversation without mutating target state.
pub struct ReplayContext<'a> {
    source: &'a dyn ReplaySource,
    blobs: &'a dyn SessionBlobSource,
}

impl<'a> ReplayContext<'a> {
    pub fn new(source: &'a dyn ReplaySource, blobs: &'a dyn SessionBlobSource) -> Self {
        Self { source, blobs }
    }

    pub fn replay(&self, target: &SessionId) -> Result<ReplayedContext, ReplayError> {
        let Some(lineage) = self.source.lineage(target).map_err(map_source)? else {
            return Ok(ReplayedContext {
                lineage_root: *target,
                conversation: Conversation::new(Vec::new())
                    .expect("an empty conversation is valid"),
                prompt_snapshot: None,
                session_pins: Vec::new(),
                blob_pins: Vec::new(),
                state: SessionState::default(),
            });
        };

        let mut visited = HashSet::from([*target]);
        self.replay_from(lineage, &mut visited)
    }

    /// Resolve a lineage fact before its target is published.
    ///
    /// Fork creation uses this to prove the entire referenced prefix before
    /// the atomic publication boundary. The lineage value is the same opaque
    /// fact carried by [`TargetSeed`]; no target-local state is involved.
    pub fn replay_lineage(&self, lineage: SessionLineage) -> Result<ReplayedContext, ReplayError> {
        self.replay_from(lineage, &mut HashSet::new())
    }

    fn replay_from(
        &self,
        lineage: SessionLineage,
        visited: &mut HashSet<SessionId>,
    ) -> Result<ReplayedContext, ReplayError> {
        let lineage_root = walk_lineage(
            self.source,
            lineage,
            &mut visited.clone(),
            LineageEdges::ForksAndCompactions,
        )?
        .last()
        .expect("a lineage has a source")
        .source;
        let steps = walk_lineage(self.source, lineage, visited, LineageEdges::Forks)?;
        let session_pins = steps.iter().map(|step| step.source).collect();
        let mut strip_opaque = false;
        let frames: Vec<_> = steps
            .into_iter()
            .filter_map(|step| match step.edge {
                SessionLineage::Fork {
                    at_seq, neutral, ..
                } => {
                    strip_opaque |= neutral;
                    Some((step.source, at_seq, strip_opaque))
                }
                SessionLineage::Compaction { .. } => None,
            })
            .collect();

        let mut replay_seq = Seq::ZERO;
        let mut events = Vec::new();
        let mut blob_pins = Vec::new();
        let mut verified_blobs: HashMap<BlobRef, Vec<u8>> = HashMap::new();
        for (session, cutoff, strip_opaque) in frames.into_iter().rev() {
            let entries = self
                .source
                .entries(&session)
                .map_err(map_source)?
                .ok_or(ReplayError::MissingSession { session })?;
            for entry in entries {
                let SessionEntry::Event(mut event) = entry else {
                    continue;
                };
                if event.env.seq > cutoff {
                    continue;
                }

                if strip_opaque
                    && match &event.kind {
                        EventKind::ReasoningDelta { .. }
                        | EventKind::ReasoningState { .. }
                        | EventKind::ProviderContent { .. } => true,
                        EventKind::HostContextAppended { text, .. } => {
                            text.starts_with(crate::model_prompts::INSTRUCTION_CONTEXT_HEADER)
                        }
                        _ => false,
                    }
                {
                    continue;
                }

                for reference in event.kind.blob_references() {
                    let bytes = read_verified_blob(self.blobs, session, &reference)?;
                    if !blob_pins.contains(&reference) {
                        blob_pins.push(reference.clone());
                    }
                    verified_blobs.insert(reference, bytes);
                }

                match &mut event.kind {
                    EventKind::PromptQueued { images, .. }
                    | EventKind::UserPrompt { images, .. } => {
                        for image in images.iter() {
                            let reference = image.reference();
                            let bytes =
                                verified_blobs.get(reference).cloned().ok_or_else(|| {
                                    ReplayError::MissingBlob {
                                        session,
                                        reference: reference.clone(),
                                    }
                                })?;
                            image
                                .hydrate(bytes)
                                .map_err(|error| ReplayError::CorruptBlob {
                                    session,
                                    reference: reference.clone(),
                                    reason: error.to_string(),
                                })?;
                        }
                    }
                    _ => {}
                }

                event.env.seq = replay_seq.next();
                events.push(event);
            }
        }

        let state = SessionState::replay(events);
        let (conversation, repairs) = conversation_from_with_blob_reader(&state, &|reference| {
            verified_blobs
                .get(reference)
                .cloned()
                .ok_or_else(|| BlobError::NotFound {
                    reference: reference.id.clone(),
                })
        })
        .map_err(|error| ReplayError::InvalidConversation {
            reason: error.to_string(),
        })?;
        if !repairs.is_empty() {
            return Err(ReplayError::InvalidConversation {
                reason: format!(
                    "the ancestor conversation required repair: {}",
                    repairs
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
            });
        }
        Ok(ReplayedContext {
            lineage_root,
            prompt_snapshot: (!strip_opaque)
                .then(|| state.prompt_snapshot.clone())
                .flatten(),
            conversation,
            session_pins,
            blob_pins,
            state,
        })
    }
}

/// A canonical sequence-1 lineage event and any atomic target metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetSeed {
    event: DomainEvent,
    trailing_events: Vec<DomainEvent>,
    lineage: SessionLineage,
}

impl TargetSeed {
    pub fn fork(source: SessionId, at_seq: Seq, at: Timestamp) -> Self {
        let mut seq = Seq::ZERO;
        seq.next();
        Self {
            event: DomainEvent {
                env: Envelope {
                    seq,
                    id: EventId::new(),
                    turn: TurnId::new(),
                    item: None,
                    parent: None,
                    ts: at,
                    producer: Producer::Main,
                },
                kind: EventKind::Forked {
                    source,
                    at_seq,
                    snapshot: None,
                    neutral: false,
                },
            },
            trailing_events: Vec::new(),
            lineage: SessionLineage::Fork {
                source,
                at_seq,
                neutral: false,
            },
        }
    }

    /// Build the canonical sequence-one checkpoint seed consumed by a target
    /// store. Ordinary callers obtain this from `PreparedCompaction`; the
    /// constructor also lets outer adapters prove their publication contract
    /// without fabricating serialized records.
    pub fn compaction(
        source: SessionId,
        source_seq: Seq,
        prompt_revision: u32,
        checkpoint: String,
        at: Timestamp,
    ) -> Self {
        let mut seq = Seq::ZERO;
        seq.next();
        Self {
            event: DomainEvent {
                env: Envelope {
                    seq,
                    id: EventId::new(),
                    turn: TurnId::new(),
                    item: Some(ItemId::new()),
                    parent: None,
                    ts: at,
                    producer: Producer::Main,
                },
                kind: EventKind::CompactionSeeded {
                    source,
                    source_seq,
                    prompt_revision,
                    checkpoint,
                    latest_user_request: None,
                    earlier_user_requests: Vec::new(),
                    constraints: Default::default(),
                },
            },
            trailing_events: Vec::new(),
            lineage: SessionLineage::Compaction {
                source,
                source_seq,
                prompt_revision,
            },
        }
    }

    /// Pin only account continuity; source policy is not target authority.
    pub(crate) fn with_connection(mut self, connection: Option<&str>) -> Self {
        if let Some(id) = connection {
            self.push_trailing(EventKind::SessionSelectionsSelected {
                selections: crate::run::RunSelections::empty().with_connection(Some(id.to_owned())),
            });
        }
        self
    }

    pub(crate) fn with_owner_sandbox_grants(
        mut self,
        grants: &[crate::permit::SandboxGrant],
    ) -> Self {
        for grant in grants {
            self.push_trailing(EventKind::SandboxOwnerGranted {
                grant: grant.clone(),
            });
        }
        self
    }

    /// Carry the source's live session roots as durable owner-approval receipts.
    /// The caller passes the replayed source roots (revocations already applied),
    /// so a revoked root is never re-granted. They are pushed as trailing events of
    /// the same atomic target-log image as the lineage seed.
    pub(crate) fn with_session_roots(mut self, roots: &[crate::permit::ProfileRoot]) -> Self {
        for root in roots {
            self.push_trailing(EventKind::SessionRootGranted { root: root.clone() });
        }
        self
    }

    pub(crate) fn with_user_requests(
        mut self,
        latest: Option<String>,
        earlier: Vec<String>,
    ) -> Self {
        if let EventKind::CompactionSeeded {
            latest_user_request,
            earlier_user_requests,
            ..
        } = &mut self.event.kind
        {
            *latest_user_request = latest;
            *earlier_user_requests = earlier;
        }
        self
    }

    pub(crate) fn with_constraints(
        mut self,
        constraints: crate::compact::ConstraintLedger,
    ) -> Self {
        match &mut self.event.kind {
            EventKind::CompactionSeeded {
                constraints: ledger,
                ..
            } => *ledger = constraints,
            EventKind::Forked { .. } if !constraints.is_default() => {
                self.push_trailing(EventKind::PinsChanged { constraints });
            }
            _ => {}
        }
        self
    }

    fn with_prompt_snapshot(mut self, snapshot: Option<PromptSnapshot>) -> Self {
        if let EventKind::Forked {
            snapshot: inherited,
            ..
        } = &mut self.event.kind
        {
            *inherited = snapshot;
        }
        self
    }

    pub fn event(&self) -> &DomainEvent {
        &self.event
    }

    /// Carry a fork's inherited display title in the same atomic target-log
    /// image as its lineage seed. A missing title is the target default and
    /// therefore needs no second event.
    pub(crate) fn with_title(mut self, title: Option<String>) -> Self {
        let Some(title) = title else {
            return self;
        };
        self.push_trailing(EventKind::SessionTitleChanged { title: Some(title) });
        self
    }

    pub(crate) fn with_plan(mut self, plan: &crate::plan::Plan) -> Self {
        if !plan.steps.is_empty() || !plan.started.is_empty() {
            self.push_trailing(EventKind::PlanUpdated {
                update: crate::plan::PlanUpdate::Restore {
                    steps: plan.steps.clone(),
                    started: plan.started.clone(),
                },
            });
        }
        if let Some(completed) = &plan.continuation_completed {
            self.push_trailing(EventKind::WorklistContinuation {
                completed: completed.clone(),
                text: String::new(),
            });
        }
        self
    }

    /// Register background execs whose live process the host carries into
    /// this successor, so their settlement reaches its journal and model.
    pub(crate) fn with_detached_execs(mut self, ids: &[crate::event::id::DetachedExecId]) -> Self {
        for id in ids {
            self.push_trailing(EventKind::DetachedExecStarted { id: *id });
        }
        self
    }

    pub(crate) fn with_goal(mut self, goal: Option<&GoalRecord>) -> Self {
        let compacting = matches!(self.lineage, SessionLineage::Compaction { .. });
        let Some(goal) = goal.filter(|goal| {
            goal.state == GoalState::Active
                || (compacting && (goal.state == GoalState::Blocked || goal.automatic_work_paused))
        }) else {
            return self;
        };
        let id = crate::event::id::GoalId::new();
        self.push_trailing(EventKind::GoalSet {
            id,
            objective: goal.objective.clone(),
            owner: goal.owner,
            ceilings: goal.ceilings.clone(),
            derived_from: Some(goal.id),
        });
        self.push_trailing(EventKind::GoalAllowanceInherited {
            id,
            continuation_budget: goal.continuation_budget,
            continuation_turns: goal.continuation_turns,
        });
        let transition = match goal.state {
            GoalState::Active => goal
                .waiting_on
                .clone()
                .map(|reason| crate::goal::GoalTransition::Waiting { reason }),
            GoalState::Blocked => Some(crate::goal::GoalTransition::Blocked {
                reason: goal
                    .blocker_reason
                    .clone()
                    .unwrap_or_else(|| "operator action required".into()),
            }),
            GoalState::Cancelled if goal.automatic_work_paused => {
                Some(crate::goal::GoalTransition::Cancelled {
                    cancelled_by: crate::goal::GoalOwner::Operator,
                })
            }
            _ => None,
        };
        if let Some(transition) = transition {
            self.push_trailing(EventKind::GoalTransitioned { id, transition });
        }
        self
    }

    pub(crate) fn with_context_transition(
        mut self,
        request: Option<&crate::context::ContextRequest>,
        interval: Option<u32>,
    ) -> Self {
        if let Some(request) = request {
            self.push_trailing(EventKind::ContextRequested {
                request: request.clone(),
            });
            self.push_trailing(EventKind::ContextRequestConsumed);
        }
        if let Some(turns) = interval {
            self.push_trailing(EventKind::ContextCooldown { turns });
        }
        self
    }

    pub(crate) fn with_write_scope(mut self, scope: Option<&std::path::Path>) -> Self {
        let Some(scope) = scope else {
            return self;
        };
        if let Some(selections) =
            self.trailing_events
                .iter_mut()
                .rev()
                .find_map(|event| match &mut event.kind {
                    EventKind::SessionSelectionsSelected { selections } => Some(selections),
                    _ => None,
                })
        {
            if selections
                .write_scope()
                .is_none_or(|path| !path.starts_with(scope))
            {
                *selections = selections.clone().with_write_scope(scope.to_path_buf());
            }
        } else {
            self.push_trailing(EventKind::SessionSelectionsSelected {
                selections: crate::run::RunSelections::empty()
                    .with_write_scope(scope.to_path_buf()),
            });
        }
        self
    }

    fn push_trailing(&mut self, kind: EventKind) {
        let previous = self.trailing_events.last().unwrap_or(&self.event);
        let mut seq = previous.env.seq;
        seq.next();
        self.trailing_events.push(DomainEvent {
            env: Envelope {
                seq,
                id: EventId::new(),
                turn: self.event.env.turn,
                item: None,
                parent: Some(previous.env.id),
                ts: self.event.env.ts,
                producer: Producer::Main,
            },
            kind,
        });
    }

    /// The complete semantic prefix published for the target, beginning
    /// with the canonical lineage event.
    pub fn events(&self) -> impl Iterator<Item = &DomainEvent> {
        std::iter::once(&self.event).chain(self.trailing_events.iter())
    }

    pub fn lineage(&self) -> SessionLineage {
        self.lineage
    }
}

/// Publication outcome at the atomic target-log boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TargetPublication {
    NotPublished { diagnostic: String },
    PublishedDurably { diagnostic: Option<String> },
    PublishedDurabilityUncertain { diagnostic: String },
}

impl TargetPublication {
    pub fn switch_target(&self) -> bool {
        !matches!(self, Self::NotPublished { .. })
    }

    pub fn retry_safe(&self) -> bool {
        matches!(self, Self::NotPublished { .. })
    }

    pub fn diagnostic(&self) -> Option<&str> {
        match self {
            Self::NotPublished { diagnostic }
            | Self::PublishedDurabilityUncertain { diagnostic } => Some(diagnostic),
            Self::PublishedDurably { diagnostic } => diagnostic.as_deref(),
        }
    }
}

/// Consumer-owned target publication boundary, implemented by a lease-held store.
pub trait TargetStore: SessionStore {
    fn publish_target(&self, seed: &TargetSeed) -> TargetPublication;
}

/// A settled source prefix bound to one canonical fork seed. The seed carries the
/// source's title and active goal, so no entry point can publish a fork
/// without them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedFork {
    seed: TargetSeed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkError {
    AcceptedPrompt,
    PendingQuestion,
    LiveAttempt,
    UnansweredToolCall,
    UnknownItem,
    NotMessage,
    UnsettledTurn,
    NoCompletedTurn,
    CompactionBoundary,
}

impl fmt::Display for ForkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::AcceptedPrompt => "the source session has accepted prompt work",
            Self::PendingQuestion => "the source session has a pending question",
            Self::LiveAttempt => "the source session has a live generation attempt",
            Self::UnansweredToolCall => "the source boundary has an unanswered tool call",
            Self::UnknownItem => "the message id is not in the visible source conversation",
            Self::NotMessage => "the item id does not identify a user or assistant message",
            Self::UnsettledTurn => "the message belongs to an incomplete or failed turn",
            Self::NoCompletedTurn => {
                "the source session has no successfully completed turn to fork"
            }
            Self::CompactionBoundary => "a compaction checkpoint is not a message fork point",
        })
    }
}

impl std::error::Error for ForkError {}

impl PreparedFork {
    pub fn new(source: SessionId, state: &SessionState, at: Timestamp) -> Result<Self, ForkError> {
        Self::prepare(source, state, at, false)
    }

    pub(crate) fn for_prompt(
        source: SessionId,
        state: &SessionState,
        at: Timestamp,
    ) -> Result<Self, ForkError> {
        Self::prepare(source, state, at, true)
    }

    fn prepare(
        source: SessionId,
        state: &SessionState,
        at: Timestamp,
        pin_generation: bool,
    ) -> Result<Self, ForkError> {
        Self::check_tip(state)?;
        let mut seed = TargetSeed::fork(source, state.last_seq, at);
        if let Some(selections) = state.session_selections.as_ref() {
            if pin_generation {
                seed.push_trailing(EventKind::SessionSelectionsSelected {
                    selections: selections.for_fork_prompt(),
                });
            } else {
                seed = seed.with_connection(selections.connection());
            }
        }
        let seed = seed.with_prompt_snapshot(state.prompt_snapshot.clone());
        Ok(Self::with_tip_metadata(seed, state))
    }

    fn check_tip(state: &SessionState) -> Result<(), ForkError> {
        if !state.unacknowledged_prompts().is_empty() {
            return Err(ForkError::AcceptedPrompt);
        }
        if state.pending_question().is_some() {
            return Err(ForkError::PendingQuestion);
        }
        if !state.live_attempts.is_empty() {
            return Err(ForkError::LiveAttempt);
        }
        if state
            .items
            .values()
            .any(|item| item.kind == ItemKind::ToolCall && !item.completed)
        {
            return Err(ForkError::UnansweredToolCall);
        }
        Ok(())
    }

    fn with_tip_metadata(seed: TargetSeed, state: &SessionState) -> Self {
        Self {
            seed: seed
                .with_write_scope(
                    state
                        .session_selections
                        .as_ref()
                        .and_then(|s| s.write_scope()),
                )
                .with_session_roots(&state.session_roots)
                .with_title(state.title.clone())
                .with_goal(state.goal.as_ref())
                .with_plan(&state.plan)
                .with_constraints(state.constraints.clone()),
        }
    }

    /// Keep portable history but pin the target selection, not the source account or prompt.
    pub fn neutral(
        source: SessionId,
        state: &SessionState,
        at: Timestamp,
        selections: crate::run::RunSelections,
    ) -> Result<Self, ForkError> {
        Self::check_tip(state)?;
        if state.turns.values().any(|turn| !turn.completed) {
            return Err(ForkError::UnsettledTurn);
        }
        let mut seed = TargetSeed::fork(source, state.last_seq, at);
        if let EventKind::Forked { neutral, .. } = &mut seed.event.kind {
            *neutral = true;
        }
        if let SessionLineage::Fork { neutral, .. } = &mut seed.lineage {
            *neutral = true;
        }
        seed.push_trailing(EventKind::SessionSelectionsSelected { selections });
        Ok(Self::with_tip_metadata(seed, state))
    }

    /// Prepare the completed turn containing a message in this session's visible prefix.
    pub fn after_message(
        source: SessionId,
        events: &[DomainEvent],
        message: ItemId,
        at: Timestamp,
    ) -> Result<Self, ForkError> {
        let state = SessionState::replay(events.iter().cloned());
        let item = state.items.get(&message).ok_or(ForkError::UnknownItem)?;
        match item.kind {
            ItemKind::ContextCheckpoint => return Err(ForkError::CompactionBoundary),
            ItemKind::UserPrompt | ItemKind::Assistant => {}
            _ => return Err(ForkError::NotMessage),
        }
        let turn = state
            .turns
            .get(&item.turn)
            .ok_or(ForkError::UnsettledTurn)?;
        if !turn.completed || !turn.ok {
            return Err(ForkError::UnsettledTurn);
        }
        let boundary = events
            .iter()
            .rposition(|event| {
                event.env.turn == item.turn
                    && matches!(event.kind, EventKind::TurnCompleted { ok: true, .. })
            })
            .ok_or(ForkError::UnsettledTurn)?;
        let prefix = SessionState::replay(events[..=boundary].iter().cloned());
        Ok(Self {
            seed: TargetSeed::fork(source, prefix.last_seq, at)
                .with_connection(
                    prefix
                        .session_selections
                        .as_ref()
                        .and_then(|selections| selections.connection()),
                )
                .with_prompt_snapshot(prefix.prompt_snapshot.clone())
                // Authority is the source's current grants, not the prefix's.
                .with_write_scope(
                    state
                        .session_selections
                        .as_ref()
                        .and_then(|s| s.write_scope()),
                )
                .with_session_roots(&state.session_roots)
                .with_title(prefix.title.clone())
                .with_goal(prefix.goal.as_ref())
                .with_plan(&prefix.plan)
                .with_constraints(prefix.constraints.clone()),
        })
    }

    pub fn seed(&self) -> &TargetSeed {
        &self.seed
    }

    pub fn publish(&self, store: &dyn TargetStore) -> TargetPublication {
        store.publish_target(&self.seed)
    }
}

#[cfg(test)]
mod goal_seed_tests {
    use super::*;
    use crate::goal::{GoalOwner, GoalTransition};

    #[test]
    fn minimal_goal_compaction_preserves_operator_stop_and_block_with_pending_work() {
        for transition in [
            GoalTransition::Cancelled {
                cancelled_by: GoalOwner::Operator,
            },
            GoalTransition::Blocked {
                reason: "Needs operator action".into(),
            },
        ] {
            let id = crate::event::id::GoalId::new();
            let mut source = TargetSeed::compaction(
                SessionId::new(),
                Seq::ZERO,
                1,
                "source".into(),
                Timestamp::EPOCH,
            );
            source.push_trailing(EventKind::GoalSet {
                id,
                objective: "Verify a result".into(),
                owner: GoalOwner::Operator,
                ceilings: Default::default(),
                derived_from: None,
            });
            source.push_trailing(EventKind::GoalTransitioned { id, transition });
            let mut state = SessionState::replay(source.events().cloned());
            state.plan.steps.push(crate::plan::PlanStep {
                id: "check".into(),
                text: "Check result".into(),
                status: crate::plan::StepStatus::Pending,
                reason: None,
            });
            let seed = TargetSeed::compaction(
                SessionId::new(),
                state.last_seq,
                1,
                "successor".into(),
                Timestamp::EPOCH,
            )
            .with_goal(state.goal.as_ref())
            .with_plan(&state.plan);
            let successor = SessionState::replay(seed.events().cloned());
            assert_eq!(successor.plan.steps, state.plan.steps);
            let actual = successor.goal.as_ref().unwrap();
            let original = state.goal.as_ref().unwrap();
            assert_eq!(actual.state, original.state);
            assert_eq!(actual.derived_from, Some(id));
            assert_eq!(actual.blocker_reason, original.blocker_reason);
            assert_eq!(
                successor.automatic_work_paused(),
                state.automatic_work_paused()
            );
        }
    }
}
