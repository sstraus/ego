//! The turn loop: the one component that runs a turn and writes the log.
//!
//! See `ARCHITECTURE.md`. Named `turn` rather than
//! the plan's `loop`, which is a keyword and would spell every reference
//! `r#loop`.
//!
//! What a turn is, here: one user prompt, and then as many generations as it
//! takes to answer it — a generation that stops to call tools is followed by
//! their results and another generation, until one stops without calling
//! anything. `ARCHITECTURE.md` : this is thin async orchestration, and every
//! decision inside it is a pure function it calls.

mod admission;
mod batch;
mod call_args;
mod catalogue;
mod commands;
mod compaction;
mod compaction_fit;
mod context_capacity;
mod generation;
mod generation_request;
mod generation_runner;
mod toolless;
use generation_runner::{
    FilterStateScope, GenerationObservation, GenerationRunner, PreflightError,
};
pub use toolless::{ToollessGenerated, ToollessGenerationFailure, ToollessGenerationOwner};
mod goals;
mod lifecycle;
mod questions;
mod skill_invocation;
mod streaming;
mod tool_execution;
mod tool_permission;
mod turn_hooks;
pub use context_capacity::compaction_due;
mod control;
mod host_context;
mod identity;
mod instruction_request;
mod journal;
mod judge;
mod loop_guard;
mod managed_report;
mod mcp_catalogue;
mod mcp_registry;
mod policy;
mod recap;
mod remote_skill;
mod residual;
mod root_grant;
mod side_question;
mod skill_review;
pub use recap::{Recap, RecapFailure};
pub use root_grant::{RootGrantChoice, RootGrantPort, RootGrantRequest, RootTransitionApproval};
pub use side_question::{SideAnswer, SideQuestionFailure, SideQuestionPort};
pub use skill_review::SkillReviewCache;
mod task;
mod web_search_budget;
#[cfg(test)]
mod worklist_tests;
pub use task::{
    BackgroundTaskLaunch, BackgroundTaskPort, ChildDefaults, NamedAgent, child_activity,
    delegation_guidance,
};
mod tools;

/// One ordered durable user prompt, optionally consuming a queue acceptance.
type PendingPrompt = (
    String,
    Vec<crate::generator::types::ImageRef>,
    Vec<crate::generator::audio::AudioRef>,
    Option<crate::event::id::QueuedPromptId>,
);

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::future::{Either, select};

use crate::budget::{
    BudgetSynchronizationError, Metering, PricingQuote, SettlementSource, SharedBudgetError,
    SharedBudgetGate,
};
use crate::ceiling::tokens_reached;
use crate::compact::{
    COMPACTION_PROMPT, Checkpoint, CompactionBusy, CompactionError, PreparedCompaction,
    checkpoint_frame,
};
use crate::config::{Mode, ModelRef, SystemPrompt};
use crate::cost::{Money, RateSource};
use crate::event::domain::{
    CancelCause, EventKind, ExitReason, FallbackDecision, GenerationRole, JudgeInputRecord,
    OccupancyProvenance,
};
use crate::event::hook::{HookLifecycle, HookOccurrenceKey, HookSubject};
use crate::event::id::{
    EventId, GenerationId, ItemId, Producer, QueuedPromptId, SessionId, TurnId,
};
use crate::event::time::Clock;
use crate::evidence::{
    EvidenceAdmissionService, EvidenceStore, EvidenceWrite, GenerationAdmissionEvidence,
    GenerationTarget, PricingEvidence, RunInvocationId,
};
use crate::generation_model_source::{
    GenerationModelErrorClass, GenerationModelRequest, GenerationModelSource, GenerationProfile,
};
use crate::generator::attempt::DeliveryCertainty;
use crate::generator::attempt::{
    AttemptRef, AttemptStream, GenerationAttempt, UsageReport, settled_cost,
    settled_cost_for_delivery,
};
use crate::generator::capabilities::CapabilityGap;
use crate::generator::history::conversation_from_with_blobs;
use crate::generator::port::AiEvent;
use crate::generator::types::{
    ContentBlock, Conversation, ErrorKind, GenRequest, Message, Role, StopReason, ToolDescriptor,
};
use crate::hook::{
    HookCausality, HookEvent, HookInvocationBinding, HookOccurrence, HookRunError, HookToolCall,
    SessionHookRuntime, SessionHookState,
};
use crate::permit::ExecObservation;
use crate::permit::judge::{JudgeConfig, JudgeDecoder, JudgeInput, JudgeOutcome};
use crate::permit::{
    Authority, Classification, Pending, PolicyDenied, PolicyEngine, Resolution, ToolResult,
};
use crate::public::PublicEvent;
use crate::question::{Elicitor, QuestionAnswer, QuestionOutcome, QuestionTarget};
use crate::run::{Denial, DeniedBy, RequestId};
use crate::session::{PromptRole, PromptSnapshot};
use crate::sink::EventSink;
use crate::state::{SessionState, Usage};
use crate::store::evidence::EvidenceRef;
use crate::store::session_store::{SessionStore, StoreError};

/// What the model is told when the owner dialog for a root could not ask or finish.
/// The model has no other way to get the root: running `ego` itself would change the
/// owner's saved configuration without the owner choosing session or permanent.
const ROOT_DIALOG_UNAVAILABLE: &str = "No owner approval is possible now. Stop and report this to the owner; do not run ego commands to change roots, rules or configuration.";

/// A directly invoked skill or command is the user's whole request. Without
/// this line the instructions read as background data and a model may answer
/// that it received no request.
/// The model-visible name of the remote MCP skill tool.
pub const REMOTE_SKILL_TOOL: &str = "mcp_skill";

const DIRECT_SKILL_REQUEST: &str = "\nThe user invoked this skill or command directly. This is their request: carry out its instructions now.\n";

enum HookGateResult {
    Continue,
    Veto(String),
    Failure(String),
}

use catalogue::ToolCaptureAuthority;
pub use catalogue::{AdmittedToolSource, CapturedToolCatalogue, ToolCatalogueError};
use control::{BoundaryIntent, ControlBoundary, ControlIntent};
pub use control::{
    ControlError, InteractiveControl, InteractiveIngress, QueueStatus, RecalledPrompt,
    interactive_control,
};
pub use identity::{AgentIdentity, HostClient};
pub use journal::{Journal, SharedJournal, SharedJournalError};
pub use judge::{JudgeGeneration, JudgeGenerationResult};
pub use mcp_registry::{
    McpRegistryEvent, McpRegistryJournal, McpRegistryJournalError, McpRegistryJournalErrorKind,
    McpRegistryJournalOperation,
};
pub use policy::{
    GenerationPolicyCapture, GenerationPolicyCaptureError, GenerationPolicyCaptureStore,
    GenerationPolicyCaptureStoreError, GenerationPolicyCaptureStoreErrorKind,
    GenerationPolicyCaptureStoreOperation, GenerationPolicyDigest, GenerationPolicySnapshot,
};
use tools::{GenerationToolCatalogue, PreparedToolCall};
pub use tools::{ToolBatchError, ToolEffectPorts, Tools};

impl From<SharedJournalError> for CompactionError {
    fn from(error: SharedJournalError) -> Self {
        Self::Store(error.into())
    }
}

/// The final model-visible registry. Only `Effect` enters preparation,
/// permission policy, and guarded I/O; human input crosses its own typed port.
#[derive(Clone)]
pub enum RegisteredTool {
    Context,
    ModelCatalogue,
    Goal,
    Plan,
    Effect(Arc<dyn crate::permit::Tool>),
    HumanInput(Arc<dyn crate::question::HumanInputTool>),
    Skill(Arc<crate::skill::SkillCatalogue>),
    /// Skills served by MCP servers the owner opted in (SEP-2640). Built from
    /// one MCP capture, so it never outlives the servers that listed them.
    RemoteSkill(Arc<dyn crate::remote_skill::RemoteSkillCatalogue>),
    /// One isolated in-process child; children do not receive this entry.
    Task,
    History {
        source: Arc<dyn crate::history::SessionHistory>,
        tool: crate::history::HistoryTool,
    },
    /// The opt-in workspace memory; present only when the user turned it on.
    Memory(Arc<dyn crate::memory::MemoryStore>),
    /// The opt-in language servers; present only when the owner turned them on.
    CodeIntel(Arc<dyn crate::code_intel::CodeIntel>),
    /// The opt-in learned build-output recipes; present only when the owner
    /// turned them on. Its store also shortens later successful exec answers.
    BuildRecipe(Arc<dyn crate::build_recipe::BuildRecipeStore>),
    /// Several independent MCP calls behind one model call; built from the
    /// captured catalogue itself, never registered by a host.
    Batch(Arc<batch::BatchTool>),
    /// Stable model entry point for this generation's admitted MCP tools.
    Mcp(Arc<mcp_catalogue::McpCatalogue>),
}

impl RegisteredTool {
    pub fn descriptor(&self) -> crate::generator::types::ToolDescriptor {
        match self {
            Self::Context => crate::context::descriptor(),
            Self::ModelCatalogue => crate::model_catalogue::descriptor(),
            Self::Plan => crate::plan::descriptor(),
            Self::Goal => crate::goal::descriptor(),
            Self::Task => task::descriptor(),
            Self::Effect(tool) => {
                let descriptor = tool.descriptor();
                crate::generator::types::ToolDescriptor {
                    name: descriptor.name,
                    description: descriptor.description,
                    parameters: descriptor.schema.to_value(),
                }
            }
            Self::HumanInput(tool) => tool.descriptor(),
            Self::History { tool, .. } => tool.descriptor(),
            Self::Memory(_) => crate::memory::descriptor(),
            Self::CodeIntel(_) => crate::code_intel::descriptor(),
            Self::BuildRecipe(_) => crate::build_recipe::descriptor(),
            Self::Batch(tool) => tool.descriptor(),
            Self::Mcp(_) => mcp_catalogue::McpCatalogue::descriptor(),
            Self::RemoteSkill(catalogue) => crate::generator::types::ToolDescriptor {
                name: REMOTE_SKILL_TOOL.to_owned(),
                description: tools::remote_skill_description(catalogue.as_ref()),
                parameters: serde_json::json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind"],
                    "properties": {
                        "kind": { "type": "string", "enum": ["invoke", "read"] },
                        "name": { "type": "string", "description": "For invoke: a listed SERVER:NAME. Omit when you give server and uri." },
                        "server": { "type": "string", "description": "For invoke with uri, and for read: the MCP server label." },
                        "uri": { "type": "string", "description": "For invoke: the SKILL.md URI, also for a skill that is not listed. For read: a file URI the loaded skill's manifest lists." },
                        "arguments": { "type": "string", "description": "Optional for invoke. Omit for read." }
                    }
                }),
            },
            Self::Skill(catalogue) => crate::generator::types::ToolDescriptor {
                name: "skill".to_owned(),
                // Only immutable catalogue metadata belongs in this cached tool prefix.
                description: tools::skill_description(&tools::skill_announcement(catalogue)),
                // SkillOperation remains the closed admission contract for each kind.
                parameters: serde_json::json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind"],
                    "properties": {
                        "kind": { "type": "string", "enum": ["invoke", "read_resource"] },
                        "name": { "type": "string", "description": "Required for invoke; omit or use an empty string for read_resource." },
                        "arguments": { "type": "string", "description": "Optional for invoke; defaults to an empty string. Omit or use an empty string for read_resource." },
                        "bare": {
                            "type": "boolean",
                            "description": "For invoke only. Run without the workspace posture of this session: no project configuration, no project hooks. Omit to inherit it. For read_resource, omit or use false."
                        },
                        "invocation": { "type": "string", "description": "Required for read_resource; omit or use an empty string for invoke." },
                        "path": { "type": "string", "description": "Required for read_resource; omit or use an empty string for invoke." }
                    }
                }),
            },
        }
    }

    pub fn skill(catalogue: Arc<crate::skill::SkillCatalogue>) -> Self {
        Self::Skill(catalogue)
    }

    pub(crate) fn matches_name(&self, name: &str) -> bool {
        match self {
            Self::Skill(catalogue) => name == "skill" || catalogue.authorize_model(name).is_ok(),
            _ => self.descriptor().name == name,
        }
    }

    pub fn as_effect(&self) -> Option<&Arc<dyn crate::permit::Tool>> {
        match self {
            Self::Effect(tool) => Some(tool),
            Self::Context
            | Self::ModelCatalogue
            | Self::Goal
            | Self::Plan
            | Self::HumanInput(_)
            | Self::Skill(_)
            | Self::RemoteSkill(_)
            | Self::Task
            | Self::History { .. }
            | Self::Memory(_)
            | Self::CodeIntel(_)
            | Self::BuildRecipe(_)
            | Self::Batch(_)
            | Self::Mcp(_) => None,
        }
    }

    pub fn as_human_input(&self) -> Option<&Arc<dyn crate::question::HumanInputTool>> {
        match self {
            Self::HumanInput(tool) => Some(tool),
            Self::Context
            | Self::ModelCatalogue
            | Self::Goal
            | Self::Plan
            | Self::Effect(_)
            | Self::Skill(_)
            | Self::RemoteSkill(_)
            | Self::Task
            | Self::History { .. }
            | Self::Memory(_)
            | Self::CodeIntel(_)
            | Self::BuildRecipe(_)
            | Self::Batch(_)
            | Self::Mcp(_) => None,
        }
    }
}

impl From<Arc<dyn crate::permit::Tool>> for RegisteredTool {
    fn from(tool: Arc<dyn crate::permit::Tool>) -> Self {
        Self::Effect(tool)
    }
}

impl<T> From<Arc<T>> for RegisteredTool
where
    T: crate::permit::Tool + 'static,
{
    fn from(tool: Arc<T>) -> Self {
        Self::Effect(tool)
    }
}

/// A cooperative cancellation signal
/// (`ARCHITECTURE.md`).
///
/// A concrete type and not a trait: there is exactly one way to implement
/// "someone asked to stop", and a trait would buy an indirection for it. Not
/// `tokio_util::sync::CancellationToken` either — `ego-core` has no tokio
/// dependency, and this needs an atomic and a `clone`, not a runtime.
///
/// Checked at generation boundaries and wakes interruptible awaits. The stream
/// is still settled by its owner after interruption, preserving paid accounting.
#[derive(Clone)]
pub struct CancelToken(Arc<CancelSignal>);
struct CancelSignal {
    cause: AtomicU8,
    sender: std::sync::Mutex<Option<futures::channel::oneshot::Sender<CancelCause>>>,
    cancelled: futures::future::Shared<futures::future::BoxFuture<'static, CancelCause>>,
}
impl Default for CancelToken {
    fn default() -> Self {
        use futures::FutureExt;
        let (sender, receiver) = futures::channel::oneshot::channel();
        Self(Arc::new(CancelSignal {
            cause: AtomicU8::new(NOT_CANCELLED),
            sender: std::sync::Mutex::new(Some(sender)),
            cancelled: receiver
                .map(|result| result.unwrap_or(CancelCause::Host))
                .boxed()
                .shared(),
        }))
    }
}
impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CancelToken").field(&self.cause()).finish()
    }
}

const NOT_CANCELLED: u8 = 0;
const BY_USER: u8 = 1;
const BY_TIMEOUT: u8 = 2;
const BY_HOST: u8 = 3;

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the turn to stop at its next check, saying who is asking.
    ///
    /// **The first cause wins.** A `SIGINT` followed a moment later by a
    /// deadline is a run the user stopped, and reporting the timeout because
    /// it stored last would be the wrong account of what happened.
    pub fn cancel(&self, cause: CancelCause) {
        let code = match cause {
            CancelCause::User => BY_USER,
            CancelCause::Timeout => BY_TIMEOUT,
            CancelCause::Host => BY_HOST,
        };
        if self
            .0
            .cause
            .compare_exchange(NOT_CANCELLED, code, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
            && let Some(sender) = self.0.sender.lock().expect("cancel signal lock").take()
        {
            let _ = sender.send(cause);
        }
    }

    /// Wait without polling for the existing run cancellation signal.
    pub async fn cancelled(&self) -> CancelCause {
        self.0.cancelled.clone().await
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cause.load(Ordering::SeqCst) != NOT_CANCELLED
    }

    /// Why the turn was asked to stop, if it was.
    pub fn cause(&self) -> Option<CancelCause> {
        match self.0.cause.load(Ordering::SeqCst) {
            BY_USER => Some(CancelCause::User),
            BY_TIMEOUT => Some(CancelCause::Timeout),
            BY_HOST => Some(CancelCause::Host),
            _ => None,
        }
    }
}

/// A request that a running turn stop at its next boundary and stay stopped.
///
/// The in-memory half of a pause and the exact counterpart of
/// [`CancelToken`]. The durable half is `EventKind::SessionPauseRequested`
/// followed by `EventKind::SessionPaused`, which is what survives a
/// reconnect and what refuses the *next* turn; this is only what a turn
/// already in flight notices without re-reading its log at every step.
///
/// It carries the host's request id rather than a bare flag, for two
/// reasons that are really one: the boundary event has to name the request
/// it answers or `_ego/pause` cannot be idempotent, and a turn that stopped
/// has to be able to write that name without asking anyone.
///
/// No cause, where cancellation carries three. Cancellation has genuinely
/// different endings — 124 for a deadline, 130 for a `SIGINT` — and pause
/// has one: a host asked. A second reason to pause would be a second
/// control, not a second value here.
#[derive(Debug, Clone, Default)]
pub struct PauseToken(Arc<OnceLock<RequestId>>);

impl PauseToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the turn to stop at its next boundary, saying which request asks.
    ///
    /// **The first request wins**, for [`CancelToken::cancel`]'s reason: the
    /// boundary that eventually happens belongs to whoever asked for it
    /// first, and a later request that took credit for the stop would tell
    /// its caller a hold it never established is in place.
    pub fn pause(&self, request: RequestId) {
        let _ = self.0.set(request);
    }

    /// The request that asked this turn to stop, if one did.
    pub fn requested(&self) -> Option<RequestId> {
        self.0.get().copied()
    }
}

/// The generation settings a turn does not derive from its history.
#[derive(Debug, Clone)]
pub struct TurnConfig {
    /// An explicit retention request; absent uses the selected model's default.
    pub cache: Option<crate::generator::capabilities::CacheRetention>,
    /// The system prompt, prepended to every generation's conversation.
    ///
    /// Captured with the stable identity on the first admitted generation of
    /// an epoch. Resume/fork use the durable snapshot until explicit refresh
    /// or compaction. It is not replayed as a conversational message.
    /// Assembled by the harness —
    /// `config::system_prompt` for instructions, `SystemPrompt::verbatim` for
    /// `--system`.
    ///
    /// A [`SystemPrompt`] and not a `String`, so the text sent and the
    /// descriptors published in `PublicEvent::SessionStarted` are one value
    /// with one origin. A bare string would let a harness send one thing and
    /// publish the digest of another, and nothing could check it.
    pub system: Option<SystemPrompt>,
    /// Who the agent is, for the block every generation opens with. `None`
    /// sends no such block; every production harness supplies one.
    pub identity: Option<AgentIdentity>,
    /// A ceiling on this session's cumulative billed tokens.
    pub token_ceiling: Option<u64>,
    /// Additional delivery-safe attempts allowed for each model candidate.
    /// A host-selected recovery horizon supersedes this finite allowance.
    pub retry: u32,
    /// Ordered candidates considered after a safely-unsent failure or refusal.
    pub fallbacks: Vec<ModelRef>,
}

/// What ended a turn.
///
/// No event list. Events reach their consumer through the
/// [`EventSink`](crate::sink::EventSink) as they happen, because `CLI.md`
///  says *live* and a vector handed back here could only ever be a
/// batch. A caller that wants the batch anyway supplies a
/// [`CollectingSink`](crate::sink::CollectingSink) and takes it from there.
#[derive(Debug)]
pub struct TurnOutcome {
    pub turn: TurnId,
    pub ok: bool,
    pub exit_reason: ExitReason,
    /// What was refused and by whom, when `exit_reason` is
    /// [`ExitReason::PermissionRequired`]. `CLI.md`  requires the denied
    /// action in the result: a script handed exit 3 and no subject has been
    /// told nothing it can act on. §4.4's four remedies need the authority
    /// too, which is why this is one [`Denial`] and not a string.
    pub denied: Option<Denial>,
    /// Direct product result when the turn was a forked skill invocation.
    pub skill: Option<crate::skill::SkillInvocationOutcome>,
    /// Why the turn's last generation plan stopped on a provider failure,
    /// when `exit_reason` is [`ExitReason::Provider`] and the plan got that
    /// far. `None` for a provider failure decided before any attempt, such as
    /// a model that could not be resolved.
    pub provider_failure: Option<ProviderFailure>,
    /// Host-safe cause when a local generation guard stopped this turn.
    pub guard_failure: Option<String>,
    /// The terminating provider's host-safe cause, or a local refusal diagnostic.
    /// Never a raw provider body from the journal.
    pub usage_error: Option<String>,
}

/// A provider failure as the run reports it to a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFailure {
    /// What failed, once, in words a host may show: the provider's typed
    /// message when it sent one, otherwise a sentence chosen by the error
    /// class. Never a raw upstream body.
    pub cause: String,
    /// Whether the effect of the failed attempt is known.
    ///
    /// Known when the attempt emitted no output, or when the provider itself
    /// reported the failure: the turn ended, nothing more will arrive, and the
    /// session may take the next prompt. Unknown only when output had already
    /// arrived and the exchange was then lost, because nobody can say what the
    /// provider did with the rest.
    pub effect_known: bool,
}

/// A turn that could not be written down.
///
/// The only failure the loop reports to its caller. Everything else — a
/// refused budget, a provider error, a denied tool — is a fact *about* the
/// turn, so it goes in the log and comes back as an [`ExitReason`]. A store
/// failure is different in kind: the log is the product, and if it cannot be
/// written there is nothing to report through.
#[derive(Debug)]
pub struct TurnAbandoned {
    pub turn: TurnId,
    pub cause: StoreError,
    /// The state as it stood when the append failed — which still matches the
    /// durable log exactly, because [`Journal`] applies only after a
    /// successful append.
    pub state: SessionState,
}

/// One tool call the model asked for and the loop has not yet answered.
struct PendingCall {
    timing: crate::event::domain::ToolTiming,
    user_effect: Option<Arc<dyn crate::permit::Tool>>,
    /// True only for the native terminal's own shell input, never a model call.
    user_shell: bool,
    /// The item the call was logged against. `ToolCallCompleted` must name
    /// the same one, or the result attaches to nothing.
    item: ItemId,
    /// The `ToolCallStarted` event, named as the result's causal parent.
    started: EventId,
    selected: Option<Result<RegisteredTool, String>>,
    args: String,
    _catalogue_generation: Arc<str>,
    capture_authority: ToolCaptureAuthority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterruptDisposition {
    Return,
    AwaitEffect,
    RetryWait,
}

enum Controlled<T> {
    Completed(T),
    Interrupted,
    Failed(StoreError),
}

enum ControlRace<T> {
    Cancelled,
    Work(T),
    Intent(Option<ControlIntent>),
}

async fn receive_intent(control: &mut Option<&mut InteractiveControl>) -> Option<ControlIntent> {
    match control.as_deref_mut() {
        Some(control) => control.next().await,
        None => std::future::pending().await,
    }
}

/// The exec effect an await serves: the tool call it answers, its process
/// owner, and the mark a per-tool cancellation leaves for its result.
#[derive(Clone, Copy)]
struct ForegroundExec<'a> {
    item: ItemId,
    process: &'a dyn crate::permit::ProcessExecutor,
    cancelled: &'a std::sync::atomic::AtomicBool,
}

async fn apply_intent(
    journal: &SharedJournal<'_>,
    cancel: &CancelToken,
    control: &mut InteractiveControl,
    turn: TurnId,
    intent: ControlIntent,
    exec: Option<ForegroundExec<'_>>,
) -> Result<bool, StoreError> {
    let process = exec.map(|exec| exec.process);
    match intent {
        ControlIntent::RetryNow { reply } => {
            let _ = reply.send(Err(ControlError::Unavailable(
                "no provider retry wait is active".into(),
            )));
            Ok(false)
        }
        ControlIntent::Background { reply } => {
            let Some((process, id)) =
                process.and_then(|process| process.foreground_exec().map(|id| (process, id)))
            else {
                let _ = reply.send(Err(ControlError::Unavailable(
                    "no running exec to background".into(),
                )));
                return Ok(false);
            };
            if let Err(error) =
                journal.append(turn, None, None, EventKind::DetachedExecStarted { id })
            {
                cancel.cancel(CancelCause::Host);
                let _ = reply.send(Err(ControlError::Store(error.to_string())));
                return Err(error.into());
            }
            match process.detach_foreground(id) {
                Ok(()) => {
                    let _ = reply.send(Ok(id));
                }
                Err(error) => {
                    cancel.cancel(CancelCause::Host);
                    let _ = reply.send(Err(ControlError::Unavailable(error.to_string())));
                    return Err(StoreError::Io(std::io::Error::other(error.to_string())));
                }
            }
            Ok(false)
        }
        ControlIntent::CancelTool { item, reply } => {
            // Only this call's process stops; the turn's own token stays
            // untouched, so the turn answers the call and goes on.
            let cancelled = match exec.filter(|exec| exec.item == item) {
                Some(exec) => exec.process.cancel_foreground().map(|()| {
                    exec.cancelled.store(true, Ordering::SeqCst);
                }),
                None => Err(crate::permit::ProcessError::Invariant(
                    "another tool call is running".into(),
                )),
            };
            let _ = reply.send(cancelled.map_err(|error| {
                ControlError::Unavailable(format!(
                    "tool call {item} is not a running exec of this turn: {error}"
                ))
            }));
            Ok(false)
        }
        ControlIntent::Recall { reply } => {
            let prompt = journal
                .inspect(|state| state.pending_input().next_back().cloned())
                .map_err(StoreError::from)?;
            let Some(prompt) = prompt else {
                let _ = reply.send(Ok(None));
                return Ok(false);
            };
            if let Err(cause) = journal.append(
                turn,
                None,
                None,
                EventKind::PromptRetracted { id: prompt.id() },
            ) {
                let _ = reply.send(Err(ControlError::Store(cause.to_string())));
                return Err(cause.into());
            }
            control.refresh(
                journal
                    .inspect(SessionState::queue_status)
                    .map_err(StoreError::from)?,
            );
            let pending = journal
                .inspect(|state| {
                    state
                        .unacknowledged_prompts()
                        .into_iter()
                        .cloned()
                        .collect()
                })
                .map_err(StoreError::from)?;
            let _ = reply.send(Ok(Some(RecalledPrompt {
                prompt,
                queue: control.status(),
                pending,
            })));
            Ok(false)
        }
        ControlIntent::Submit {
            text,
            images,
            skill,
            reply,
        } => {
            let images = match control.stage_images(images).await {
                Ok(images) => images,
                Err(error) => {
                    let _ = reply.send(Err(error));
                    return Ok(false);
                }
            };
            let id = QueuedPromptId::new();
            match journal.append(
                turn,
                None,
                None,
                EventKind::PromptQueued {
                    audio: Vec::new(),
                    id,
                    text,
                    images,
                    skill,
                },
            ) {
                Ok(_) => {
                    control.refresh(
                        journal
                            .inspect(SessionState::queue_status)
                            .map_err(StoreError::from)?,
                    );
                    let _ = reply.send(Ok(control.status()));
                    Ok(false)
                }
                Err(cause) => {
                    let _ = reply.send(Err(ControlError::Store(cause.to_string())));
                    Err(cause.into())
                }
            }
        }
        ControlIntent::SubmitHostCommand { command, reply } => {
            if journal
                .inspect(|state| state.queued_host_command(command))
                .map_err(StoreError::from)?
                .is_none()
                && let Err(cause) = journal.append(
                    turn,
                    None,
                    None,
                    EventKind::HostCommandQueued {
                        id: QueuedPromptId::new(),
                        command,
                    },
                )
            {
                let _ = reply.send(Err(ControlError::Store(cause.to_string())));
                return Err(cause.into());
            }
            let _ = reply.send(Ok(control.status()));
            Ok(false)
        }
        ControlIntent::Interrupt { reply } => {
            let compact = journal
                .inspect(|state| {
                    state.queued_host_command(crate::event::domain::QueuedHostCommand::Compact)
                })
                .map_err(StoreError::from)?;
            if let Some(id) = compact
                && let Err(cause) =
                    journal.append(turn, None, None, EventKind::QueuedHostCommandRemoved { id })
            {
                let _ = reply.send(Err(ControlError::Store(cause.to_string())));
                return Err(cause.into());
            }
            let through = journal
                .inspect(|state| {
                    state
                        .unacknowledged_prompts()
                        .last()
                        .map(|prompt| prompt.id())
                })
                .map_err(StoreError::from)?;
            if let Some(through) = through
                && journal
                    .inspect(|state| state.can_expedite_prompt(through))
                    .map_err(StoreError::from)?
                && let Err(cause) = journal.append(
                    turn,
                    None,
                    None,
                    EventKind::PromptDeliveryExpedited { through },
                )
            {
                let _ = reply.send(Err(ControlError::Store(cause.to_string())));
                return Err(cause.into());
            }
            control.refresh(
                journal
                    .inspect(SessionState::queue_status)
                    .map_err(StoreError::from)?,
            );
            cancel.cancel(CancelCause::User);
            let _ = reply.send(Ok(control.status()));
            Ok(true)
        }
    }
}

async fn await_controlled<F, T>(
    journal: &SharedJournal<'_>,
    cancel: &CancelToken,
    control: &mut Option<&mut InteractiveControl>,
    turn: TurnId,
    work: F,
    disposition: InterruptDisposition,
    exec: Option<ForegroundExec<'_>>,
) -> Controlled<T>
where
    F: Future<Output = T>,
{
    let mut work = Box::pin(work);
    loop {
        let raced = {
            let intent = Box::pin(receive_intent(control));
            let completion = async {
                if disposition == InterruptDisposition::AwaitEffect {
                    return ControlRace::Work(work.as_mut().await);
                }
                match select(work.as_mut(), Box::pin(cancel.0.cancelled.clone())).await {
                    Either::Left((result, _)) => ControlRace::Work(result),
                    Either::Right(_) => ControlRace::Cancelled,
                }
            };
            match select(intent, Box::pin(completion)).await {
                Either::Left((intent, _)) => ControlRace::Intent(intent),
                Either::Right((race, _)) => race,
            }
        };
        match raced {
            ControlRace::Cancelled => return Controlled::Interrupted,
            ControlRace::Work(result) => return Controlled::Completed(result),
            ControlRace::Intent(None) => {
                *control = None;
            }
            ControlRace::Intent(Some(ControlIntent::RetryNow { reply }))
                if disposition == InterruptDisposition::RetryWait =>
            {
                let _ = reply.send(Ok(()));
                return Controlled::Interrupted;
            }
            ControlRace::Intent(Some(intent)) => {
                let applied = {
                    let coordinator = control
                        .as_deref_mut()
                        .expect("an intent came from an attached coordinator");
                    apply_intent(journal, cancel, coordinator, turn, intent, exec).await
                };
                match applied {
                    Ok(true) if disposition == InterruptDisposition::Return => {
                        return Controlled::Interrupted;
                    }
                    Ok(_) => {}
                    Err(cause) if disposition == InterruptDisposition::AwaitEffect => {
                        let _ = work.await;
                        return Controlled::Failed(cause);
                    }
                    Err(cause) => return Controlled::Failed(cause),
                }
            }
        }
    }
}

impl InteractiveControl {
    /// Drive cancellable setup before a turn loop owns this ingress.
    pub async fn during_setup<T>(
        &mut self,
        journal: &SharedJournal<'_>,
        cancel: &CancelToken,
        turn: TurnId,
        work: impl Future<Output = T>,
    ) -> Result<Option<T>, StoreError> {
        match await_controlled(
            journal,
            cancel,
            &mut Some(self),
            turn,
            work,
            InterruptDisposition::Return,
            None,
        )
        .await
        {
            Controlled::Completed(result) => Ok(Some(result)),
            Controlled::Interrupted => Ok(None),
            Controlled::Failed(error) => Err(error),
        }
    }
}

/// Where a session's events go, and who can stop it.
pub struct Session<'a> {
    pub id: SessionId,
    /// The session so far: `SessionState::default()` for a new one, a
    /// replayed state for a resumed one. Its `last_seq` is where the loop's
    /// numbering continues from.
    pub state: SessionState,
    pub store: &'a dyn SessionStore,
    pub evidence: &'a dyn EvidenceStore,
    pub clock: &'a dyn Clock,
    /// Where the public projection goes as it happens. A session-level
    /// concern beside the store and the clock, because it outlives any one
    /// turn: a host subscribes once and watches the whole session.
    pub sink: &'a dyn EventSink,
    /// Held by the caller, not minted here: whoever wants to stop a turn is
    /// by definition not the turn.
    pub cancel: CancelToken,
}

/// Supplies active pre-generation authority and one immutable generation capture.
pub trait GenerationPolicySource: Send + Sync {
    fn current(&self) -> Result<Arc<PolicyEngine>, String>;
    fn capture(&self) -> Result<GenerationPolicyCapture, String>;
    fn restore(
        &self,
        snapshot: Arc<GenerationPolicySnapshot>,
    ) -> Result<GenerationPolicyCapture, String>;
}

/// The run-owned inputs needed at every fresh generation boundary.
pub struct GenerationRuntime {
    pub source: Arc<dyn GenerationModelSource>,
    pub policy_source: Arc<dyn GenerationPolicySource>,
    pub gate: SharedBudgetGate,
    pub config: TurnConfig,
    pub admission: Arc<EvidenceAdmissionService>,
    pub invocation: RunInvocationId,
    /// Waits between two attempts of one generation plan.
    pub retry_pause: Arc<dyn RetryPause>,
}

/// The wait before a retried attempt.
///
/// A port because this crate owns no runtime that can sleep. The turn races
/// the returned future against cancellation and host intents, so an
/// implementation only waits and never needs to watch the turn.
pub trait RetryPause: Send + Sync {
    fn pause(&self, delay: Duration) -> futures::future::BoxFuture<'static, ()>;

    /// Monotonic time; deterministic runtimes can advance a virtual clock.
    fn now(&self) -> Instant {
        Instant::now()
    }

    /// Runtime-owned timer bounding a recovery attempt, not a stream-idle timer.
    fn deadline(&self, _deadline: Instant) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(futures::future::pending())
    }

    /// Downward jitter in basis points (0..=2500), sampled by the runtime.
    /// Deterministic runtimes can retain the upper bound.
    fn jitter_basis_points(&self) -> u16 {
        0
    }
}

/// The first backoff interval; each later retry doubles it (1, 2, 4, 8, 16
/// and 32 seconds for the six retries of the default plan).
pub const RETRY_BASE_DELAY: Duration = Duration::from_secs(1);

/// Ceiling for local exponential waits and finite-plan provider waits.
/// Recovery honors a longer provider wait, bounded by its remaining horizon.
pub const RETRY_MAX_DELAY: Duration = Duration::from_secs(120);

/// Waits before the first, second and third retry of a provider capacity
/// refusal; every later retry waits the last one. Boss decision (2026-11-02):
/// a capacity refusal retries the same model, slowly, and never another one.
pub const CAPACITY_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
];

/// Default recovery horizon for interactive and managed seats.
pub const PROVIDER_RECOVERY_HORIZON: Duration = Duration::from_secs(24 * 60 * 60);

/// The wait before retry number `retry` (1-based) of one candidate.
///
/// A provider-stated `Retry-After` replaces the exponential interval, because
/// it is the provider's own answer to when the next request can succeed.
/// `None` means the plan must not wait that long and stops.
pub fn retry_delay(retry: u32, retry_after: Option<Duration>) -> Option<Duration> {
    match retry_after {
        Some(stated) => (stated <= RETRY_MAX_DELAY).then_some(stated),
        None => Some(
            RETRY_BASE_DELAY
                .saturating_mul(1_u32 << retry.saturating_sub(1).min(16))
                .min(RETRY_MAX_DELAY),
        ),
    }
}

/// The wait before retry number `retry` (1-based) after a capacity refusal.
///
/// A longer provider-stated wait replaces the step; it is never shortened.
/// `None` means a finite plan must not wait that long and stops; a recovery
/// horizon (`bounded == false`) honors any stated wait.
pub fn capacity_retry_delay(
    retry: u32,
    retry_after: Option<Duration>,
    bounded: bool,
) -> Option<Duration> {
    let last = CAPACITY_RETRY_DELAYS[CAPACITY_RETRY_DELAYS.len() - 1];
    let step = usize::try_from(retry.saturating_sub(1))
        .ok()
        .and_then(|index| CAPACITY_RETRY_DELAYS.get(index).copied())
        .unwrap_or(last);
    match retry_after {
        Some(stated) if bounded && stated > last => None,
        Some(stated) => Some(stated.max(step)),
        None => Some(step),
    }
}

/// Apply SDK-style downward jitter only to the local exponential delay.
/// A provider-stated delay is never shortened.
pub fn retry_delay_with_jitter(
    retry: u32,
    retry_after: Option<Duration>,
    jitter_basis_points: u16,
) -> Option<Duration> {
    retry_delay(retry, retry_after).map(|delay| {
        if retry_after.is_some() {
            delay
        } else {
            delay.mul_f64(f64::from(10_000 - jitter_basis_points.min(2_500)) / 10_000.0)
        }
    })
}

/// The cause a host is told when a generation fails.
///
/// The provider's own typed words when it sent any; otherwise a sentence
/// chosen by the error class, because the operator-facing `Error.message` may
/// carry a raw upstream body that must not cross to a host.
fn provider_cause(reported: Option<&str>, kind: Option<ErrorKind>) -> String {
    match reported {
        Some(cause) => cause.to_owned(),
        None => match kind {
            Some(ErrorKind::Transient | ErrorKind::IdleTimeout) => {
                "the provider is temporarily unavailable or the network failed"
            }
            Some(ErrorKind::Refused) => "the provider refused the credential or the account",
            Some(ErrorKind::Invalid) => "the provider rejected the request",
            Some(ErrorKind::PolicyRejected) => "the local protocol filter rejected this attempt",
            Some(ErrorKind::LocalLimit) => "a local limit stopped the response",
            Some(ErrorKind::ContextOverflow) => "the provider context window is exhausted",
            Some(ErrorKind::Unclassified) | None => "the provider or the network failed",
        }
        .to_owned(),
    }
}

/// Stable host facts used only after policy reaches the optional judge seat.
#[derive(Clone)]
pub struct JudgeContext {
    pub confinement: crate::permit::RunConfinement,
    pub exec_caps: crate::permit::ExecCaps,
}

type TaskFamilyProfiles<'turn> = Arc<
    dyn Fn() -> Result<Vec<crate::model_catalogue::ActiveTaskProfile>, String>
        + Send
        + Sync
        + 'turn,
>;

// A waiting goal must not become an automatic managed-report reminder.
// This is a turn-boundary outcome, not durable goal state.
enum TurnContinuation {
    Goal {
        id: crate::event::id::GoalId,
        text: String,
    },
    Worklist(String),
    Report(String),
    OwnedEvidence,
}

/// Runs turns against one session. One `run` call is one turn.
pub struct TurnLoop<'session, 'turn> {
    session_id: SessionId,
    root_readmission: Option<TurnId>,
    journal: SharedJournal<'session>,
    source: Arc<dyn GenerationModelSource>,
    policy_source: Arc<dyn GenerationPolicySource>,
    evidence: &'session dyn EvidenceStore,
    admission: Arc<EvidenceAdmissionService>,
    invocation: RunInvocationId,
    gate: SharedBudgetGate,
    settlement_currency: crate::cost::CurrencyCode,
    config: TurnConfig,
    loop_guard: loop_guard::LoopGuard,
    prompt_snapshot: crate::session::PromptSnapshot,
    lineage_root: SessionId,
    judge: Option<JudgeContext>,
    /// Offline evaluation only: the judge instructions under test.
    main_model_identity: Option<ModelRef>,
    execution_profile: Option<crate::model_catalogue::ExecutionProfile>,
    task_family_profiles: Option<TaskFamilyProfiles<'turn>>,
    last_request: Option<GenRequest>,
    live_request: side_question::LiveRequest,
    last_generator: Option<Arc<dyn crate::generator::port::Generator>>,
    compaction_source_tools: Option<Vec<ToolDescriptor>>,
    analysis_cache: Option<(
        Arc<dyn crate::permit::analysis::PermissionAnalysisCache>,
        crate::config::Trust,
    )>,
    analysis_observation: Option<ExecObservation>,
    execution_observation: Option<(ExecObservation, Option<crate::store::evidence::EvidenceRef>)>,
    tools: Tools<'turn>,
    ancestor: Option<Box<crate::session::ReplayedContext>>,
    cancel: CancelToken,
    pause: PauseToken,
    control: Option<&'turn mut InteractiveControl>,
    elicitor: Option<Arc<dyn Elicitor>>,
    root_grants: Option<Arc<dyn RootGrantPort>>,
    foreign_question_port: Option<Arc<dyn crate::mcp::ForeignQuestionPort + 'turn>>,
    skill_review_enabled: bool,
    /// The host keeps the session's background processes across a
    /// compaction and hands them to the successor session.
    detached_exec_handover: bool,
    skill_review_cache: Option<Arc<dyn SkillReviewCache>>,
    /// The owner's stored remote skill consents (SEP-2640); absent means
    /// every remote skill asks, and nothing is remembered.
    remote_skill_consent: Option<Arc<dyn crate::remote_skill::RemoteSkillConsentStore + 'turn>>,
    /// Entries of remote skills loaded by this loop, held so a later read is
    /// resolved only to files their verified manifests list.
    held_remote_skills: Vec<crate::remote_skill::RemoteSkillEntry>,
    background_task_port: Option<Arc<dyn BackgroundTaskPort + 'turn>>,
    mcp_task_ledger: Option<Arc<crate::mcp::McpTaskLedger>>,
    skill_invocation_port: Option<Arc<dyn crate::skill::SkillInvocationPort + 'turn>>,
    inherited_effect_tools: Option<Arc<BTreeSet<String>>>,
    hook_binding: Option<HookBindingState<'session>>,
    hook_runtime: Option<SessionHookRuntime<'session>>,
    active_skill_scope: Option<crate::skill::ActiveSkillScope>,
    task_usage: Option<Arc<dyn Fn() -> Result<Usage, StoreError> + Send + Sync + 'turn>>,
    generation_role: GenerationRole,
    automatic_compaction: bool,
    compaction_threshold: crate::compact::ContextPercent,
    context_clear: bool,
    context_interval: u32,
    active_skill_invocations:
        BTreeMap<crate::event::skill::SkillInvocationId, crate::skill::SkillInvocation>,
    retry_pause: Arc<dyn RetryPause>,
    provider_recovery: Option<Duration>,
    recovery_deadline: Option<Instant>,
    /// Set when the last generation plan stopped on a provider failure.
    provider_failure: Option<ProviderFailure>,
    guard_failure: Option<String>,
    /// Journal error count at entry, so an earlier turn cannot supply the cause.
    turn_error_start: usize,
    goal_continuation_budget: Option<u32>,
    initial_goal: Option<String>,
    goal_ceilings: crate::ceiling::Ceilings,
    run_turns_left: Option<u32>,
    external_reprompt: bool,
    owned_work_wakes: bool,
    /// The parent context at the start of the last attempt that offered `task`.
    fork_seed: Option<Arc<ForkSeed>>,
    /// A forked task child answers its directive in exactly one turn.
    single_turn: bool,
    /// Hosted searches the current turn's usage reports counted. Owned by
    /// this loop, so a child agent's loop keeps its own count.
    web_searches: web_search_budget::WebSearchTally,
}

/// Everything a forked task child needs to send the parent's request prefix.
struct ForkSeed {
    state: SessionState,
    prompt_snapshot: crate::session::PromptSnapshot,
    lineage_root: SessionId,
    ancestor: Option<Box<crate::session::ReplayedContext>>,
}

struct HookBindingState<'session> {
    state: SessionHookState<'session>,
    binding: Arc<dyn HookInvocationBinding + 'session>,
    mcp: Option<Arc<dyn crate::mcp::McpRuntimeBinding>>,
}

// Keep the session/invocation binding explicit at each generation owner.
#[allow(clippy::too_many_arguments)]
fn admit_generation_evidence(
    session: SessionId,
    invocation: RunInvocationId,
    admission: &EvidenceAdmissionService,
    store: &dyn EvidenceStore,
    profile: &GenerationProfile,
    attempt: crate::generator::attempt::AttemptRef,
    role: GenerationRole,
    tools: &[ToolDescriptor],
) -> Result<(), StoreError> {
    let provider = profile
        .identity
        .0
        .split_once('/')
        .map_or(profile.identity.0.as_str(), |(provider, _)| provider)
        .to_owned();
    let pricing = match profile.rates.as_ref() {
        Some(rates) => PricingEvidence::Priced {
            source: "resolved_rates".to_owned(),
            revision: rates.quote.revision.clone(),
            metering: profile.metering.identity(),
        },
        None => PricingEvidence::Unpriced {
            source: "generation_profile".to_owned(),
            reason: profile.metering.identity().to_string(),
        },
    };
    let digest = admission
        .canonical_digest(&tools)
        .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))?;
    let catalogue =
        crate::evidence::EvidenceRecord::ToolCatalogue(crate::evidence::ToolCatalogueEvidence {
            version: crate::evidence::EVIDENCE_SCHEMA_VERSION,
            session,
            digest: digest.clone(),
            tools: tools.to_vec(),
        });
    store
        .write(catalogue.key(), catalogue)
        .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))?;
    let evidence = GenerationAdmissionEvidence::new(
        session,
        invocation,
        attempt,
        role,
        GenerationTarget::new(
            provider,
            profile.identity.clone(),
            profile.request_model.clone(),
        ),
        profile.capabilities.clone(),
        pricing,
    )
    .with_tool_catalogue(digest)
    .with_thinking(profile.thinking);
    match admission.admit_generation(store, evidence) {
        Ok(EvidenceWrite::PublishedWithProjectionWarning { diagnostic }) => {
            tracing::warn!(%diagnostic, "generation evidence manifest projection failed");
            Ok(())
        }
        Ok(EvidenceWrite::Published | EvidenceWrite::AlreadyRecorded) => Ok(()),
        Err(error) => Err(StoreError::Io(std::io::Error::other(error.to_string()))),
    }
}

impl<'session: 'turn, 'turn> TurnLoop<'session, 'turn> {
    /// Open a loop over a session.
    ///
    /// Three arguments rather than ten loose ones: a turn is a session, a
    /// model and a set of tools, and at ten positional parameters — four of
    /// which were `&dyn` — a call site said nothing about which was which.
    pub fn new(
        session: Session<'session>,
        runtime: GenerationRuntime,
        tools: Tools<'turn>,
    ) -> Result<Self, BudgetSynchronizationError> {
        let journal = SharedJournal::new(Journal::new(
            session.id,
            session.store,
            session.clock,
            session.sink,
            Producer::Main,
            session.state,
        ));
        Self::from_shared_journal(
            session.id,
            journal,
            session.evidence,
            session.cancel,
            runtime,
            tools,
        )
    }

    /// Open one turn-local coordinator over the session's existing journal.
    pub fn from_shared_journal(
        session_id: SessionId,
        journal: SharedJournal<'session>,
        evidence: &'session dyn EvidenceStore,
        cancel: CancelToken,
        runtime: GenerationRuntime,
        tools: Tools<'turn>,
    ) -> Result<Self, BudgetSynchronizationError> {
        let settlement_currency = runtime.gate.snapshot()?.currency();
        let mut prompt_snapshot = journal
            .inspect(|state| state.prompt_snapshot.clone())
            .map_err(|_| BudgetSynchronizationError)?
            .unwrap_or_else(|| PromptSnapshot {
                epoch: EventId::new(),
                base_identity: runtime
                    .config
                    .identity
                    .as_ref()
                    .map(AgentIdentity::stable_text),
                role: PromptRole::Plain,
                system: runtime.config.system.clone(),
                skills: None,
            });
        Self::supply_base_identity(&mut prompt_snapshot, runtime.config.identity.as_ref());
        Ok(Self {
            session_id,
            root_readmission: None,
            journal,
            source: runtime.source,
            policy_source: runtime.policy_source,
            evidence,
            admission: runtime.admission,
            invocation: runtime.invocation,
            gate: runtime.gate,
            settlement_currency,
            config: runtime.config,
            loop_guard: Default::default(),
            prompt_snapshot,
            lineage_root: session_id,
            judge: None,
            main_model_identity: None,
            execution_profile: None,
            task_family_profiles: None,
            last_request: None,
            live_request: side_question::LiveRequest::default(),
            last_generator: None,
            compaction_source_tools: None,
            analysis_cache: None,
            analysis_observation: None,
            execution_observation: None,
            tools,
            ancestor: None,
            cancel,
            pause: PauseToken::default(),
            control: None,
            elicitor: None,
            root_grants: None,
            foreign_question_port: None,
            skill_invocation_port: None,
            background_task_port: None,
            mcp_task_ledger: None,
            skill_review_enabled: false,
            detached_exec_handover: false,
            skill_review_cache: None,
            remote_skill_consent: None,
            held_remote_skills: Vec::new(),
            inherited_effect_tools: None,
            hook_binding: None,
            hook_runtime: None,
            active_skill_scope: None,
            active_skill_invocations: BTreeMap::new(),
            task_usage: None,
            generation_role: GenerationRole::Main,
            automatic_compaction: false,
            compaction_threshold: crate::compact::CompactionConfig::default().threshold,
            context_clear: false,
            context_interval: 10,
            retry_pause: runtime.retry_pause,
            provider_recovery: None,
            recovery_deadline: None,
            provider_failure: None,
            guard_failure: None,
            turn_error_start: 0,
            goal_continuation_budget: None,
            initial_goal: None,
            goal_ceilings: Default::default(),
            run_turns_left: None,
            external_reprompt: false,
            owned_work_wakes: false,
            fork_seed: None,
            single_turn: false,
            web_searches: web_search_budget::WebSearchTally::default(),
        })
    }

    /// Attach the stable host facts for the optional judge seat.
    pub fn with_judge(mut self, judge: JudgeContext) -> Self {
        self.judge = Some(judge);
        self
    }

    pub fn with_permission_analysis_cache(
        mut self,
        cache: Arc<dyn crate::permit::analysis::PermissionAnalysisCache>,
        trust: crate::config::Trust,
    ) -> Self {
        self.analysis_cache = Some((cache, trust));
        self
    }

    /// Attach one run observation, consumed before the first public turn event.
    pub fn with_execution_observation(
        mut self,
        observation: ExecObservation,
        probe_evidence: Option<crate::store::evidence::EvidenceRef>,
    ) -> Self {
        self.analysis_observation = Some(observation.clone());
        self.execution_observation = Some((observation, probe_evidence));
        self
    }

    /// A quiet, unfinished turn waiting for full host-owned root admission.
    pub fn root_readmission(&self) -> Option<TurnId> {
        self.root_readmission
    }

    pub fn with_interactive_control(mut self, control: &'turn mut InteractiveControl) -> Self {
        control.refresh(self.state().queue_status());
        control.open();
        self.control = Some(control);
        self
    }

    /// Attach the host-control channel that can ask this turn to pause.
    ///
    /// Optional where [`Session::cancel`] is a field, and the asymmetry is
    /// the truth: every run can be cancelled, and only a run serving a host
    /// that negotiated `_ego/pause` can be paused. A run with no such host
    /// holds the default token, which nobody can set.
    pub fn with_pause_token(mut self, pause: PauseToken) -> Self {
        self.pause = pause;
        self
    }

    /// Attach the session's sole human-input adapter.
    pub fn with_elicitor(mut self, elicitor: Arc<dyn Elicitor>) -> Self {
        self.tools.intervention = elicitor.intervention_available();
        self.elicitor = Some(elicitor);
        self
    }

    /// Only the interactive host may ask for a root after policy refusal.
    pub fn with_root_grants(mut self, grants: Arc<dyn RootGrantPort>) -> Self {
        self.root_grants = Some(grants);
        self
    }

    /// Attach the product's sole async fork owner.
    pub fn with_skill_invocation_port(
        mut self,
        port: Arc<dyn crate::skill::SkillInvocationPort + 'turn>,
    ) -> Self {
        self.skill_invocation_port = Some(port);
        self
    }

    /// Brief the root before it can issue its first delegation call.
    pub fn with_orchestration_guidance(mut self) -> Self {
        self.set_prompt_role(PromptRole::Root);
        self
    }

    /// Brief a worker before its first generation.
    pub fn with_internal_child_role(mut self) -> Self {
        self.set_prompt_role(PromptRole::Worker);
        self
    }

    fn set_prompt_role(&mut self, role: PromptRole) {
        if self.prompt_snapshot.role != role {
            self.prompt_snapshot.role = role;
            self.prompt_snapshot.epoch = EventId::new();
        }
    }

    fn supply_base_identity(snapshot: &mut PromptSnapshot, identity: Option<&AgentIdentity>) {
        // Older epochs stored a rendered identity. Rebuild the base from the
        // live configuration without importing role prose from that epoch.
        if snapshot.base_identity.is_none()
            && let Some(identity) = identity
        {
            snapshot.base_identity = Some(identity.stable_text());
            snapshot.epoch = EventId::new();
        }
    }

    fn budget_usage(&self) -> Result<Usage, StoreError> {
        // Without a token ceiling there is no reason to read the family journals.
        if self.config.token_ceiling.is_some() {
            if let Some(usage) = &self.task_usage {
                return usage();
            }
            if let Some(port) = &self.background_task_port
                && let Some(usage) = port.family_usage()?
            {
                return Ok(usage);
            }
        }
        Ok(self.state().usage)
    }

    /// Deliver settled MCP tasks at each generation boundary.
    pub fn with_mcp_task_ledger(mut self, port: Arc<crate::mcp::McpTaskLedger>) -> Self {
        self.mcp_task_ledger = Some(port);
        self
    }

    pub fn with_background_task_port(mut self, port: Arc<dyn BackgroundTaskPort + 'turn>) -> Self {
        self.background_task_port = Some(port);
        self
    }

    /// Apply an already-admitted parent effect ceiling to every generation.
    pub fn with_effect_tool_ceiling(mut self, tools: Arc<BTreeSet<String>>) -> Self {
        self.inherited_effect_tools = Some(tools);
        self
    }

    /// A host that manages this session sends its own reprompt for a turn that
    /// ends without the terminal report. One session never gets two reminders,
    /// so the managed-report reminder stays off (story 939-8c87).
    pub fn with_external_reprompt(mut self, external: bool) -> Self {
        self.external_reprompt = external;
        self
    }

    /// Native interactive hosts may wake on evidence collected at turn completion.
    /// Headless and ACP hosts leave this disabled and collect at their next generation.
    pub fn set_owned_work_wakes(&mut self, enabled: bool) {
        self.owned_work_wakes = enabled;
    }

    pub fn with_skill_review(mut self, enabled: bool) -> Self {
        self.skill_review_enabled = enabled;
        self
    }

    /// Declare that the host owns background processes beyond this session
    /// epoch, so a compaction may carry unsettled execs to its successor.
    pub fn with_detached_exec_handover(mut self, enabled: bool) -> Self {
        self.detached_exec_handover = enabled;
        self
    }

    /// Use the host's durable cache for clear skill verdicts.
    pub fn with_skill_review_cache(mut self, cache: Option<Arc<dyn SkillReviewCache>>) -> Self {
        self.skill_review_cache = cache;
        self
    }

    /// Remember remote skill consents in the owner's store.
    pub fn with_remote_skill_consent(
        mut self,
        store: Arc<dyn crate::remote_skill::RemoteSkillConsentStore + 'turn>,
    ) -> Self {
        self.remote_skill_consent = Some(store);
        self
    }

    pub fn journal(&self) -> SharedJournal<'session> {
        self.journal.clone()
    }

    pub fn toolless_generation_owner(&self) -> ToollessGenerationOwner<'session, 'turn> {
        ToollessGenerationOwner::new(
            self.session_id,
            self.journal.clone(),
            self.evidence,
            self.tools.evidence_store(),
            Arc::clone(&self.admission),
            self.invocation,
            self.gate.clone(),
        )
    }

    /// The handle that answers side questions beside this loop's turns.
    pub fn side_question_port(&self) -> side_question::SideQuestionPort<'session, 'turn> {
        side_question::SideQuestionPort::new(
            self.toolless_generation_owner(),
            self.live_request.clone(),
            Arc::clone(&self.source),
            self.main_model_identity.clone(),
        )
    }

    /// Apply newly discovered instructions at the next admitted generation.
    pub fn with_prompt_refresh(mut self) -> Self {
        self.prompt_snapshot = PromptSnapshot {
            epoch: EventId::new(),
            base_identity: self
                .config
                .identity
                .as_ref()
                .map(AgentIdentity::stable_text),
            role: self.prompt_snapshot.role,
            system: self.config.system.clone(),
            // A refresh starts a new prefix; it announces the live catalogue.
            skills: None,
        };
        self
    }

    /// Attach the verified fork history and its cutoff's stable prompt epoch.
    pub fn with_replayed_context(mut self, replayed: &crate::session::ReplayedContext) -> Self {
        self.lineage_root = replayed.lineage_root();
        if self.state().prompt_snapshot.is_none()
            && let Some(snapshot) = replayed.prompt_snapshot()
        {
            self.prompt_snapshot = snapshot.clone();
            Self::supply_base_identity(&mut self.prompt_snapshot, self.config.identity.as_ref());
        }
        self.ancestor = Some(Box::new(replayed.clone()));
        self
    }

    /// The session so far.
    pub fn state(&self) -> SessionState {
        self.journal
            .inspect(Clone::clone)
            .expect("turn loop journal inspection")
    }

    /// Take the session state back, to resume with a different loop.
    pub fn into_state(self) -> Result<SessionState, SharedJournalError> {
        let Self {
            journal,
            hook_binding,
            hook_runtime,
            foreign_question_port,
            ..
        } = self;
        drop(foreign_question_port);
        drop(hook_runtime);
        drop(hook_binding);
        journal.try_into_state()
    }
}

/// What running one tool call produced.
enum ToolOutcome {
    /// Approval is durable, but the host must replace the old effect owners.
    RootReadmission { result: ToolResult },
    /// It did not reach a guarded effect, and the model should read why.
    Answered { ok: bool, result: ToolResult },
    /// A guarded effect settled and owns a post-effect lifecycle point.
    Executed {
        status: ExecutionStatus,
        result: ToolResult,
        hook_call: HookToolCall,
    },
    /// A batch stopped at a permission denial or a successful blocked report.
    BatchStopped {
        denial: Option<Denial>,
        result: ToolResult,
    },
    /// The pure human-input result was already journalled with its settlement
    /// as causal parent.
    Recorded,
    /// The durable request remains pending and the turn is suspended.
    QuestionRequired,
    /// Policy refused it. A settled answer, and still not one for the model:
    /// telling it "denied" invites it to try a variant, which is a prompt loop
    /// run against a boundary.
    Refused { denial: PolicyDenied },
    /// Policy could not settle it and there is nobody here to ask.
    Unanswerable { pending: Box<Pending> },
    /// Judge admission failed for a cause that ends the whole turn.
    Ended(ExitReason),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecutionStatus {
    Completed,
    Failed,
    TaskStarted,
}

impl ExecutionStatus {
    fn from_ok(ok: bool) -> Self {
        if ok { Self::Completed } else { Self::Failed }
    }

    fn ok(self) -> bool {
        self != Self::Failed
    }
}

fn refused_tool(denial: &PolicyDenied) -> Denial {
    Denial {
        action: denial.to_string(),
        by: DeniedBy::Decided(denial.authority()),
    }
}

fn unanswerable_tool(pending: &Pending) -> Denial {
    Denial {
        action: format!(
            "{}{}",
            pending.request(),
            pending.request().remedies().unwrap_or_default()
        ),
        by: DeniedBy::Nobody,
    }
}

fn skill_store_error(error: crate::skill::SkillError) -> StoreError {
    StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        error.to_string(),
    ))
}

/// Remove the opaque provider state `target` does not accept. Provider
/// content that showed assistant text is reduced to that text; everything
/// else of the history stays.
fn drop_unaccepted_state(
    conversation: Conversation,
    target: &crate::generator::capabilities::ModelCapabilities,
) -> (Conversation, usize, Vec<String>) {
    let mut dropped_blocks = 0;
    let mut dialects = BTreeSet::new();
    let messages = Vec::<Message>::from(conversation)
        .into_iter()
        .filter_map(|mut message| {
            message.content = std::mem::take(&mut message.content)
                .into_iter()
                .filter_map(|block| {
                    if target.accepts_block(&block) {
                        return Some(block);
                    }
                    dropped_blocks += 1;
                    match block {
                        ContentBlock::Reasoning { state } => {
                            dialects.insert(state.dialect);
                            None
                        }
                        ContentBlock::ProviderContent { state, text } => {
                            dialects.insert(state.dialect);
                            text.map(|text| ContentBlock::Text { text })
                        }
                        _ => unreachable!("only blocks with provider state can be refused"),
                    }
                })
                .collect();
            (!message.content.is_empty()).then_some(message)
        })
        .collect();
    (
        Conversation::new(messages)
            .expect("removing provider state changes no conversation call/result invariant"),
        dropped_blocks,
        dialects.into_iter().collect(),
    )
}

/// TUIC's successful blocked report declares a user-wait boundary, not another
/// observation for the provider. Use admitted result identity, never result prose
/// or an arbitrary tool named `progress`, to recognize this host contract.
fn blocked_progress(args: &str, result: &ToolResult) -> bool {
    let crate::permit::ToolResultProvenance::Foreign { result } = result.provenance() else {
        return false;
    };
    if result.server() != "tuic" {
        return false;
    }
    let Ok(args) = serde_json::from_str::<serde_json::Value>(args) else {
        return false;
    };
    match result.tool() {
        "progress" => args["type"] == "blocked",
        "call_tool" => args["tool_name"] == "progress" && args["arguments"]["type"] == "blocked",
        _ => false,
    }
}

enum DriveOutcome {
    /// No live guard changes; the host resumes this turn after full admission.
    RootReadmission,
    /// A completed tool has explicitly handed control back to the user.
    WaitingForUser,
    Ended(ExitReason, Option<Denial>),
    QuestionRequired,
}

enum JudgeRun {
    Unavailable,
    Ended(ExitReason),
    Decided {
        outcome: JudgeOutcome,
        by: Authority,
    },
}

struct GenerationWalk {
    capture: GenerationPolicyCapture,
    catalogue: GenerationToolCatalogue,
    conversation: Conversation,
    next_attempt: AttemptRef,
    last_failure: Option<(EventId, StopReason, Vec<PendingCall>, Option<ErrorKind>)>,
    last_preflight_exit: ExitReason,
    primary_model: Option<ModelRef>,
    primary_capabilities: Option<crate::generator::capabilities::ModelCapabilities>,
}

enum RetryProgress {
    Retry,
    Cancelled,
    Finished,
}

/// What one generation did.
enum Generated {
    /// The turn is over, for a reason that is not the model's stop reason.
    Ended(ExitReason),
    /// A host-safe local guard failure whose cause must survive drive completion.
    GuardFailed(String),
    /// Sampling was interrupted after any calls already observed were
    /// journalled. None has run, so the caller must close all of them.
    Cancelled {
        cause: CancelCause,
        pending: Vec<PendingCall>,
    },
    /// The generation finished. `pending` is what it asked to call.
    Stopped {
        /// The exact immutable authority captured before this generation.
        capture: GenerationPolicyCapture,
        generation: GenerationId,
        terminal: EventId,
        reason: StopReason,
        pending: Vec<PendingCall>,
        /// How the provider classified its failure, when `reason` is
        /// [`StopReason::Error`]. Meaningless otherwise, and not read.
        error_kind: Option<ErrorKind>,
    },
}

/// A drained stream, handed back so it can be settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GenerationVisibility {
    Conversation,
    CompactionPrivate,
}

#[derive(Clone, Copy)]
struct DrainGeneration<'a> {
    event: EventId,
    metering: &'a Metering,
    quote: Option<&'a PricingQuote>,
    visibility: GenerationVisibility,
    catalogue: Option<&'a GenerationToolCatalogue>,
}

struct Drained {
    stream: AttemptStream,
    pending: Vec<PendingCall>,
    failure: Option<StoreError>,
    cancelled: bool,
    /// A provider `call_id` this session had already used, if one arrived.
    ///
    /// See the tool-use-history ADR §6. Held rather than raised so the stream
    /// still drains and the attempt still settles — it is already paid for —
    /// and separate from `failure`, which is *our* store breaking, because
    /// `CLI.md`  gives those two different exits.
    corrupt: Option<String>,
    /// The classification of the last error this generation reported, if it
    /// reported one.
    ///
    /// The *last* and not the first: the terminal frame follows the error
    /// that caused it — a wire format emits `Error` then `Stop(Error)` — so
    /// the most recent classification is the one describing how the
    /// generation ended. An earlier, recovered-from error does not decide
    /// the exit of a stream that went on to end some other way, and is never
    /// consulted, because this is only read when the stop reason is `Error`.
    error_kind: Option<ErrorKind>,
    /// The last generation error, retained for the compaction failure receipt.
    error_message: Option<String>,
    /// Text retained for a private generation and never projected as an item.
    private_text: String,
    /// Whether a private, tool-less generation nevertheless emitted a call.
    private_tool_use: bool,
    /// Whether this drain appended at least one charge for the attempt.
    accounting_booked: bool,
    /// Visible reasoning or provider content whose effects are not proven absent.
    /// Neither is safe to replay, even if delivery is claimed definitely unsent.
    replay_unsafe: bool,
    /// Text is recoverable only on interactive/ACP seats and without parsed tools.
    visible_text: bool,
    /// The final text item, retained so a recovered partial answer can be marked.
    message: Option<ItemId>,
    /// Opaque reasoning or parsed tools, which drain never dispatches. Their
    /// recovery allowance is one retry, within the existing budget and deadline.
    unrun_output: bool,
    /// The generation was aborted for a degenerate tool-argument flood.
    degenerate: bool,
    /// The last host-safe failure the provider itself reported, and its
    /// `Retry-After`, if it reported one.
    provider_failure: Option<(String, Option<Duration>)>,
    /// Whether that failure was a capacity refusal, which waits minutes.
    capacity: bool,
}
