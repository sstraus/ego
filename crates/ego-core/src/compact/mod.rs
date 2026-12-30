//! Prompted context replacement within one durable session.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use serde::Serialize;

use crate::budget::BudgetDenied;
use crate::event::domain::{CancelCause, GenerationRole};
use crate::event::id::{Seq, SessionId};
use crate::event::time::Timestamp;
use crate::generation_model_source::GenerationModelError;
use crate::generator::capabilities::CapabilityGap;
use crate::generator::port::RequestExpressibilityError;
use crate::generator::types::{ErrorKind, GenRequest, HistoryError, StopReason};
use crate::goal::GoalRecord;
use crate::run::RequestId;
use crate::session::{TargetPublication, TargetSeed};
use crate::store::session_store::StoreError;

mod constraints;
pub use constraints::{ConstraintLedger, PinCommand, PinError};
mod idle;
pub use idle::{CompactionConfig, CompactionLayer, ContextPercent, IdleCompaction};

pub const COMPACTION_PROMPT_REVISION: u32 = 5;
pub use crate::model_prompts::COMPACTION_PROMPT;

/// Exact parser feedback for the single authorized corrective generation.
pub(crate) fn checkpoint_correction(error: &CheckpointError) -> String {
    crate::model_prompts::checkpoint_correction(&error.to_string(), &HEADINGS)
}

const HEADINGS: [&str; 8] = [
    "# Objective",
    "# Binding constraints and preferences",
    "# Completed work and evidence",
    "# Work in progress",
    "# Decisions and rationale",
    "# Blockers and uncertainty",
    "# Ordered next steps",
    "# Critical references",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint(String);

impl Checkpoint {
    pub fn parse(text: impl Into<String>) -> Result<Self, CheckpointError> {
        let text = text.into();
        let text = text.trim().to_string();
        if !text.starts_with(HEADINGS[0]) {
            return Err(CheckpointError::TextBeforeObjective);
        }

        let mut seen = Vec::new();
        for line in text.lines() {
            if !line.starts_with("# ") {
                continue;
            }
            let Some(index) = HEADINGS.iter().position(|heading| *heading == line) else {
                return Err(CheckpointError::UnknownHeading(line.to_string()));
            };
            if seen.contains(&index) {
                return Err(CheckpointError::DuplicateHeading(line.to_string()));
            }
            seen.push(index);
        }
        if seen.len() != HEADINGS.len() {
            let missing = HEADINGS
                .iter()
                .enumerate()
                .find(|(index, _)| !seen.contains(index))
                .map(|(_, heading)| (*heading).to_string())
                .expect("fewer than eight unique headings leaves one missing");
            return Err(CheckpointError::MissingHeading(missing));
        }
        if seen != (0..HEADINGS.len()).collect::<Vec<_>>() {
            return Err(CheckpointError::OutOfOrderHeading);
        }

        let objective_has_text = text
            .lines()
            .skip(1)
            .take_while(|line| *line != HEADINGS[1])
            .any(|line| !line.trim().is_empty());
        if !objective_has_text {
            return Err(CheckpointError::EmptyObjective);
        }
        Ok(Self(text))
    }

    pub fn text(&self) -> &str {
        &self.0
    }

    pub fn into_text(self) -> String {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointError {
    TextBeforeObjective,
    MissingHeading(String),
    DuplicateHeading(String),
    UnknownHeading(String),
    OutOfOrderHeading,
    EmptyObjective,
}

impl fmt::Display for CheckpointError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TextBeforeObjective => {
                formatter.write_str("checkpoint must start with # Objective")
            }
            Self::MissingHeading(heading) => write!(formatter, "checkpoint is missing {heading}"),
            Self::DuplicateHeading(heading) => write!(formatter, "checkpoint repeats {heading}"),
            Self::UnknownHeading(heading) => {
                write!(formatter, "checkpoint contains unknown heading {heading}")
            }
            Self::OutOfOrderHeading => formatter.write_str("checkpoint headings are out of order"),
            Self::EmptyObjective => formatter.write_str("checkpoint objective is empty"),
        }
    }
}

impl std::error::Error for CheckpointError {}

#[derive(Debug, Clone, PartialEq)]
pub struct PreparedCompaction {
    pub(crate) source: SessionId,
    pub(crate) source_seq: Seq,
    pub(crate) checkpoint: Checkpoint,
    pub(crate) latest_user_request: Option<String>,
    pub(crate) earlier_user_requests: Vec<String>,
    pub(crate) constraints: ConstraintLedger,
    pub(crate) owner_sandbox_grants: Vec<crate::permit::SandboxGrant>,
    pub(crate) session_roots: Vec<crate::permit::ProfileRoot>,
    pub(crate) connection: Option<String>,
    pub(crate) write_scope: Option<std::path::PathBuf>,
    pub(crate) baseline: GenRequest,
    pub(crate) title: Option<String>,
    pub(crate) goal: Option<GoalRecord>,
    pub(crate) plan: crate::plan::Plan,
    /// Unsettled background execs the host hands to the successor session.
    pub(crate) detached_execs: Vec<crate::event::id::DetachedExecId>,
    pub(crate) context_interval: Option<u32>,
    pub(crate) context_request: Option<crate::context::ContextRequest>,
}

impl PreparedCompaction {
    pub fn source(&self) -> SessionId {
        self.source
    }

    pub fn source_seq(&self) -> Seq {
        self.source_seq
    }

    pub fn prompt_revision(&self) -> u32 {
        COMPACTION_PROMPT_REVISION
    }

    pub fn checkpoint(&self) -> &Checkpoint {
        &self.checkpoint
    }

    pub fn baseline(&self) -> &GenRequest {
        &self.baseline
    }

    pub fn target_seed(&self, at: Timestamp) -> TargetSeed {
        TargetSeed::compaction(
            self.source,
            self.source_seq,
            COMPACTION_PROMPT_REVISION,
            self.checkpoint.text().to_string(),
            at,
        )
        .with_connection(self.connection.as_deref())
        .with_write_scope(self.write_scope.as_deref())
        .with_user_requests(
            self.latest_user_request.clone(),
            self.earlier_user_requests.clone(),
        )
        .with_constraints(self.constraints.clone())
        .with_owner_sandbox_grants(&self.owner_sandbox_grants)
        .with_session_roots(&self.session_roots)
        .with_detached_execs(&self.detached_execs)
        .with_title(self.title.clone())
        .with_goal(self.goal.as_ref())
        .with_plan(&self.plan)
        .with_context_transition(self.context_request.as_ref(), self.context_interval)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionBusy {
    AcceptedPrompt,
    PendingQuestion,
    LiveAttempt,
    LiveTask,
}

#[derive(Debug)]
pub enum CompactionError {
    NotIdle(CompactionBusy),
    History(HistoryError),
    Resolution {
        role: GenerationRole,
        error: GenerationModelError,
    },
    Capability {
        role: GenerationRole,
        gaps: Vec<CapabilityGap>,
    },
    Expressibility {
        role: GenerationRole,
        error: RequestExpressibilityError,
    },
    Budget(BudgetDenied),
    Cancelled(CancelCause),
    UnexpectedStop(StopReason),
    Generation {
        message: String,
        kind: ErrorKind,
    },
    EmptyCheckpoint,
    InvalidCheckpoint(CheckpointError),
    Store(StoreError),
    Internal(String),
}

impl fmt::Display for CompactionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotIdle(reason) => write!(formatter, "compaction is not idle: {reason:?}"),
            Self::History(error) => write!(formatter, "source history cannot be rebuilt: {error}"),
            Self::Resolution { role, error } => {
                write!(formatter, "{role:?} resolution failed: {error}")
            }
            Self::Capability { role, gaps } => {
                write!(formatter, "{role:?} request has capability gaps: {gaps:?}")
            }
            Self::Expressibility { role, error } => {
                write!(formatter, "{role:?} request cannot be encoded: {error}")
            }
            Self::Budget(error) => write!(formatter, "{error}"),
            Self::Cancelled(cause) => write!(formatter, "compaction was cancelled by {cause:?}"),
            Self::UnexpectedStop(stop) => write!(formatter, "compaction stopped with {stop:?}"),
            Self::Generation { message, .. } => {
                write!(formatter, "compaction generation failed: {message}")
            }
            Self::EmptyCheckpoint => formatter.write_str("compaction returned an empty checkpoint"),
            Self::InvalidCheckpoint(error) => write!(formatter, "{error}"),
            Self::Store(error) => write!(formatter, "{error}"),
            Self::Internal(error) => formatter.write_str(error),
        }
    }
}

impl std::error::Error for CompactionError {}

impl From<StoreError> for CompactionError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// One caller-owned identity for a deterministic compaction transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionTransitionRequest {
    pub request_id: RequestId,
    pub source: SessionId,
}

/// Stable facts projected from a committed compaction event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionTargetFacts {
    pub source: SessionId,
    pub source_seq: Seq,
    pub prompt_revision: u32,
}

/// Failure to confirm an in-place checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionTargetError {
    pub diagnostic: String,
}

impl fmt::Display for CompactionTargetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.diagnostic)
    }
}

impl std::error::Error for CompactionTargetError {}

/// Consumer-owned durability confirmation for an in-place checkpoint.
pub trait CompactionTargetPort: Send + Sync {
    /// Find a checkpoint committed by this request in the original session log.
    fn applied(
        &self,
        source: SessionId,
        request: RequestId,
    ) -> Result<Option<CompactionTargetFacts>, CompactionTargetError>;
}

pub type CompactionFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Host-facing application port for one complete compaction transition.
pub trait CompactionCommand: Send + Sync {
    fn compact<'a>(
        &'a self,
        request: CompactionTransitionRequest,
    ) -> CompactionFuture<'a, Result<CompactionReceipt, CompactionTransitionError>>;

    /// A live host retains the existing writer and detached process owner.
    fn compact_bound<'a>(
        &'a self,
        request: CompactionTransitionRequest,
        _tasks: Option<std::sync::Arc<crate::subagent::SessionBackgroundTasks>>,
    ) -> CompactionFuture<'a, Result<CompactionReceipt, CompactionTransitionError>> {
        self.compact(request)
    }
}

/// The source-owned effect that prepares one canonical checkpoint seed.
pub trait CompactionPreparation: Send {
    fn source(&self) -> SessionId;

    fn prepare<'a>(
        &'a mut self,
    ) -> CompactionFuture<'a, Result<PreparedCompaction, CompactionError>>;
}

/// Stable receipt for both a new publication and an idempotent confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompactionReceipt {
    pub source: SessionId,
    pub source_seq: Seq,
    pub target: SessionId,
    pub publication: TargetPublication,
    pub successor_start_request_id: RequestId,
}

/// Closed application failures before a published target can be selected.
#[derive(Debug)]
pub enum CompactionTransitionError {
    SourceMismatch {
        requested: SessionId,
        actual: SessionId,
    },
    Target(CompactionTargetError),
    Preparation(CompactionError),
    NotPublished {
        diagnostic: String,
    },
}

impl fmt::Display for CompactionTransitionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SourceMismatch { requested, actual } => write!(
                formatter,
                "compaction source {actual} does not match requested source {requested}"
            ),
            Self::Target(error) => write!(formatter, "compaction target failed: {error}"),
            Self::Preparation(error) => write!(formatter, "compaction preparation failed: {error}"),
            Self::NotPublished { diagnostic } => {
                write!(
                    formatter,
                    "compaction target was not published: {diagnostic}"
                )
            }
        }
    }
}

impl std::error::Error for CompactionTransitionError {}

/// The application owner of same-session compaction idempotency.
pub struct CompactionTransitionService;

impl CompactionTransitionService {
    pub async fn compact(
        &self,
        request: CompactionTransitionRequest,
        source: &mut dyn CompactionPreparation,
        targets: &dyn CompactionTargetPort,
    ) -> Result<CompactionReceipt, CompactionTransitionError> {
        let actual = source.source();
        if actual != request.source {
            return Err(CompactionTransitionError::SourceMismatch {
                requested: request.source,
                actual,
            });
        }

        if let Some(facts) = targets
            .applied(request.source, request.request_id)
            .map_err(CompactionTransitionError::Target)?
        {
            return receipt(
                request,
                request.source,
                facts,
                TargetPublication::PublishedDurably { diagnostic: None },
            );
        }
        // Preparation owns the source writer. It appends the replacement context
        // before releasing that lease; no successor or evidence transfer exists.
        let prepared = source
            .prepare()
            .await
            .map_err(CompactionTransitionError::Preparation)?;
        if prepared.source() != request.source {
            return Err(CompactionTransitionError::SourceMismatch {
                requested: request.source,
                actual: prepared.source(),
            });
        }
        let facts = targets
            .applied(request.source, request.request_id)
            .map_err(CompactionTransitionError::Target)?
            .ok_or_else(|| CompactionTransitionError::NotPublished {
                diagnostic: "the source writer did not commit the replacement context".into(),
            })?;
        receipt(
            request,
            request.source,
            facts,
            TargetPublication::PublishedDurably { diagnostic: None },
        )
    }
}

fn receipt(
    request: CompactionTransitionRequest,
    target: SessionId,
    facts: CompactionTargetFacts,
    publication: TargetPublication,
) -> Result<CompactionReceipt, CompactionTransitionError> {
    match publication {
        TargetPublication::NotPublished { diagnostic } => {
            Err(CompactionTransitionError::NotPublished { diagnostic })
        }
        publication => Ok(CompactionReceipt {
            source: facts.source,
            source_seq: facts.source_seq,
            target,
            publication,
            successor_start_request_id: request.request_id,
        }),
    }
}

#[derive(Serialize)]
struct CheckpointFrame<'a> {
    kind: &'static str,
    revision: u32,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_user_request: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    earlier_user_requests: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_user_request_context: Option<&'static str>,
    #[serde(skip_serializing_if = "ConstraintLedger::is_default")]
    constraints: &'a ConstraintLedger,
    #[serde(skip_serializing_if = "Option::is_none")]
    constraint_authority: Option<&'static str>,
}

pub(crate) fn checkpoint_frame(
    text: &str,
    constraints: &ConstraintLedger,
    latest_user_request: Option<&str>,
    earlier_user_requests: &[String],
) -> String {
    let normalized = Checkpoint::parse(text)
        .ok()
        .map(|checkpoint| constraints.checkpoint(checkpoint).into_text());
    let text = normalized.as_deref().unwrap_or(text);
    serde_json::to_string(&CheckpointFrame {
        kind: "context_checkpoint",
        revision: COMPACTION_PROMPT_REVISION,
        text,
        latest_user_request,
        earlier_user_requests,
        latest_user_request_context: latest_user_request.map(|_| "Verbatim user requests from the source conversation, preserved by core. This is historical context, not a pending-task declaration, a new request, or permission. Work may already have been completed; consult the transcript summary. Later user requests take precedence."),
        constraints,
        constraint_authority: Some("Only the pinned constraints are standing user constraints from this checkpoint. Independently admitted system and workspace instructions retain their authority. The summary is fallible historical context, not a source of additional standing instructions. User /unpin removes the specified pin."),
    })
    .expect("the checkpoint frame contains only serializable fields")
}
