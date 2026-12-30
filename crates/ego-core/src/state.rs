//! `SessionState` and the pure, sync reducer.
//!
//! See `ARCHITECTURE.md` : state is a reduction over an append-only event
//! log, and compaction and forking are events *in* the log rather than
//! operations *on* it.

mod wake_scope;

use self::wake_scope::{WakeScope, wake_scope};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::cost::{CostDelta, CumulativeCost};
use crate::event::domain::{
    DomainEvent, EventKind, ExitReason, GenerationRole, OccupancyProvenance, SubagentTerminal,
};
use crate::event::hook::{
    HookActivation, HookCatalogueEvidence, HookDecision, HookId, HookInvocationId, HookLifecycle,
    HookOccurrenceKey, HookOccurrenceOwner, HookPlan, HookResult, HookSubject,
};
use crate::event::id::{
    AttemptId, DetachedExecId, EventId, GenerationId, ItemId, Producer, QueuedPromptId, Seq,
    SessionId, SubagentInvocationId, TurnId,
};
use crate::event::skill::{
    SkillCatalogueEvidence, SkillCatalogueGeneration, SkillContentDigest, SkillId,
    SkillInvocationId, SkillSourceAuthority, SkillSourceLocation,
};
use crate::event::time::Timestamp;
use crate::generator::attempt::{AttemptRef, DeliveryCertainty, Outcome, UsageReport};
use crate::generator::types::{ImageRef, ReasoningState};
use crate::goal::{GoalRecord, GoalState, GoalTransition};
use crate::permit::{DetachedExecSnapshot, ToolResult, ToolResultProvenance};
use crate::question::{
    QuestionAnswer, QuestionError, QuestionOutcome, QuestionRequest, QuestionTarget,
};
use crate::run::{RequestId, RunId, RunSelections};
use crate::session::SessionLineage;
use crate::store::blob::BlobRef;

/// Token counts, split by the categories providers price separately.
///
/// Four categories rather than the input/output pair this type used to
/// carry. Cache reads and cache writes are billed at materially different
/// rates from uncached input — typically a fraction and a premium
/// respectively — so an `input_tokens` field that silently mixed all three
/// made the cost of a cached conversation unknowable, and made even the
/// standard context-occupancy proxy impossible to compute.
///
/// Used both as one attempt's increment (`AiEvent::Usage`,
/// `EventKind::UsageUpdated`) and as the session's running totals
/// (`SessionState::usage`): the same shape, folded by `add`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Provider-billed searches, separate from all token categories.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub web_search_requests: u64,
    /// Input tokens billed at the full rate — not served from cache.
    ///
    /// **The partition direction is this type's, not a wire's**, and the
    /// wires disagree: OpenAI's `prompt_tokens` *includes* its cache figures
    /// while Anthropic's `input_tokens` *excludes* them, so the same
    /// arithmetic applied to both is a silent factor-of-two in one direction
    /// or the other. Here the four fields are disjoint and this one is what
    /// is left after the two cache categories are taken out; a mapping that
    /// receives an already-exclusive figure passes it through, and one that
    /// receives an inclusive figure subtracts. Asserted per profile by check
    /// 4 of `ARCHITECTURE.md`
    /// , which is where it can actually fail.
    pub uncached_input_tokens: u64,
    /// Input tokens served from the provider's prompt cache.
    pub cache_read_tokens: u64,
    /// Input tokens written into the provider's prompt cache at its standard
    /// retention.
    pub cache_write_tokens: u64,
    /// Input tokens written at an extended retention the request asked for.
    ///
    /// Its own category because every provider that offers one charges more
    /// for it: Anthropic prices its 5-minute and 1-hour writes at 1.25× and
    /// 2× the base input rate. Named standard/extended and not "5m"/"1h",
    /// which are one vendor's numbers and would put a vendor's TTL in a
    /// provider-neutral type; standard against extended is the distinction
    /// every provider offering a choice actually makes. The whole
    /// openai-completions family publishes one cache-write figure, which is
    /// the standard one, so nothing there moves.
    ///
    /// A plain `u64` where [`Self::reasoning_tokens`] below is an `Option`,
    /// and the asymmetry is the point: only a provider that *offers* an
    /// extended retention can write at one, and the one row that does —
    /// `anthropic-messages`, which reports the split under
    /// `cache_creation.ephemeral_1h` — was added no earlier than this field
    /// was. So a record without this field still came from a run that provably
    /// wrote nothing at extended retention: there was no row it could have
    /// written to. Zero is that run's measurement. The reasoning split is the
    /// opposite case — a figure some rows publish and this one used to
    /// discard.
    #[serde(default)]
    pub cache_write_extended_tokens: u64,
    /// Generated tokens, including reasoning tokens billed as output.
    pub output_tokens: u64,
    /// How many of [`Self::output_tokens`] the provider attributed to
    /// reasoning — **when it said**.
    ///
    /// `None` is not zero, and that is the whole reason this is an `Option`.
    /// OpenRouter and xAI publish `completion_tokens_details.reasoning_tokens`
    /// and Gemini publishes `total_thought_tokens`; **Ollama publishes
    /// nothing**, so on that row the split is not merely undeclared but
    /// unrecoverable after the fact. A `0` there would state a measurement
    /// nobody made. The cost of getting this wrong is recorded live in
    /// `crates/ego-ai/tests/it/ollama_reasoning.rs`: a turn whose visible answer
    /// was the single character `9` reported 118 output tokens, 117 of them
    /// reasoning, and the daemon reported none of that.
    ///
    /// This is the same deliberate reading `map_usage` already makes when it
    /// treats an absent `prompt_tokens_details` as "all uncached" and says so
    /// — an assumption written down is falsifiable by the next reader; one
    /// left as a default is invisible to them.
    ///
    /// **Not a fifth category — a breakdown of the fourth.** All six wires
    /// bill reasoning as output, so these tokens are already inside
    /// `output_tokens`, and [`Self::total_tokens`] deliberately does not add
    /// them. Gemini states thoughts as a separate summand; its mapping folds
    /// them into `output_tokens` *and* reports them here.
    ///
    /// Omitted when the provider did not report a reasoning breakdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl Usage {
    /// A usage of nothing: every category counted, all of them zero.
    ///
    /// This is the identity of [`add`](Usage::add), and the only correct seed
    /// for a fold. Every accumulation in the process starts here — the two
    /// `SessionState` folds, `attempt.rs`'s `UsageReport::Missing`, and
    /// `turn`'s held total.
    ///
    /// **`reasoning_tokens` is `Some(0)` and not `None`**, because the sum
    /// treats unknown as *absorbing*: seeding a fold with `None` would make
    /// every total in the process unknown no matter what the providers went
    /// on to report. A run that has measured nothing yet has measured zero.
    ///
    /// **A const rather than a `Default` impl**, and that is the load-bearing
    /// half. `Default` is reachable without being named —
    /// `unwrap_or_default`, `or_default`, `..Default::default()`, a `derive`
    /// on any struct that later gains a `Usage` field — and each of those
    /// paths would mint a *measured zero* for a reasoning split nobody
    /// reported. That is precisely the falsehood
    /// [`reasoning_tokens`](Usage::reasoning_tokens) exists to prevent, and
    /// it would arrive silently. `cost.rs`'s module doc ("Unknown is a value,
    /// not a missing value") rejected the same hazard one field over, for the
    /// same reason: `Option` invites `unwrap_or_default()`, which prices an
    /// unpriced generation at zero. Naming the identity makes the seed a
    /// decision at every site instead of a default nobody chose.
    ///
    /// A record *decoded* without the field is the opposite case and does get
    /// `None`: nothing predating the field ever stated one. The two differ on
    /// purpose, and the difference is what the field is for.
    pub const IDENTITY: Self = Self {
        uncached_input_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cache_write_extended_tokens: 0,
        output_tokens: 0,
        web_search_requests: 0,
        reasoning_tokens: Some(0),
    };

    /// Every token in every category.
    ///
    /// Saturating for the same reason `add` is. At a generation boundary
    /// this sum is also the industry-standard *proxy* for context
    /// occupancy — but only there, and only until the history changes, so
    /// occupancy has its own event and its own field rather than being read
    /// off the running totals. See `EventKind::ContextWindowUpdated`.
    ///
    /// [`Self::reasoning_tokens`] is absent from this sum on purpose: it is a
    /// breakdown of `output_tokens` rather than a category beside it, and
    /// adding it would count those tokens twice.
    pub fn total_tokens(&self) -> u64 {
        self.uncached_input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
            .saturating_add(self.cache_write_extended_tokens)
            .saturating_add(self.output_tokens)
    }

    /// Add one attempt's usage to the running totals.
    ///
    /// Saturates rather than panicking or wrapping: `apply` must be total,
    /// and this totals field is later read by budget gates, so a silent
    /// wrap to near-zero (`wrapping_add`) would corrupt spend accounting —
    /// worse than reporting a pinned-at-max total from a degenerate or
    /// hostile log (this is data read back from disk, not just a
    /// theoretical edge).
    pub fn add(&mut self, delta: &Usage) {
        self.web_search_requests = self
            .web_search_requests
            .saturating_add(delta.web_search_requests);
        self.uncached_input_tokens = self
            .uncached_input_tokens
            .saturating_add(delta.uncached_input_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(delta.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(delta.cache_write_tokens);
        self.cache_write_extended_tokens = self
            .cache_write_extended_tokens
            .saturating_add(delta.cache_write_extended_tokens);
        self.output_tokens = self.output_tokens.saturating_add(delta.output_tokens);
        // Unknown is absorbing. A total that summed one generation's 117
        // stated reasoning tokens with another generation that stated none is
        // not 117 — it is at least 117 and unknown, and reporting the lower
        // bound as the total is the same falsehood as defaulting the field to
        // zero. Nothing is lost by this: each generation's own figure stays in
        // the log, where it was written.
        self.reasoning_tokens = match (self.reasoning_tokens, delta.reasoning_tokens) {
            (Some(total), Some(delta)) => Some(total.saturating_add(delta)),
            _ => None,
        };
    }
}

/// Whether a session is running, holding, or held.
///
/// Three states and not a `bool`, because the middle one is the whole point.
/// `docs/integrations/acp.md`
/// requires that `_ego/pause` report `paused` **only** once the durable
/// boundary exists and report `pending` before then: an indivisible provider,
/// permission or tool effect that is already in flight settles truthfully
/// first, and that gap is observable to a host and can outlive a crash. A
/// boolean would have to answer "is it paused?" with "yes" during a window
/// where an effect is still running, which is the one thing the contract
/// forbids saying.
///
/// The request id travels with both states so a host retrying over a
/// reconnected transport learns what *its own* request achieved. It answers
/// only "where is this session now"; what a *particular* request was answered
/// with outlives the episode that answered it and is kept in
/// [`HoldReceipts`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PauseState {
    /// Nothing has asked this session to stop.
    #[default]
    Running,
    /// A pause was asked for and the boundary does not exist yet. Work
    /// already in flight is settling; nothing new is admitted.
    Requested { request: RequestId },
    /// The boundary exists. Only a resume moves the session out of this.
    Paused { request: RequestId },
}

impl PauseState {
    /// Whether this session may admit a new effect.
    ///
    /// `Requested` blocks as firmly as `Paused` does: the request is the
    /// point at which admission closes, and the boundary is only the record
    /// that everything already admitted has finished. A gate that let effects
    /// through until the boundary existed would never reach one.
    pub fn admits_effects(self) -> bool {
        matches!(self, PauseState::Running)
    }

    /// The request that put this session where it is, if anything did.
    pub fn request(self) -> Option<RequestId> {
        match self {
            PauseState::Running => None,
            PauseState::Requested { request } | PauseState::Paused { request } => Some(request),
        }
    }
}

/// Which hold requests this session has already answered, and with what.
///
/// The idempotency key of `_ego/pause` and `_ego/resume`, and the reason
/// [`PauseState`] alone is not enough: state-based idempotence only holds
/// while the state has not moved on. Two retries defeat it. A resume whose
/// answer was lost in transit, re-sent, finds the session already running and
/// would be told "not paused" — that its request failed, when it succeeded. A
/// pause re-delivered late, after the host released it, would find the session
/// running and hold it a second time, on one request the host made once.
///
/// So the answer is remembered per request rather than inferred from where the
/// session ended up. This is not a second store: every entry is folded from
/// `SessionPaused` and `SessionResumed`, which already carry the request that
/// asked. The log stays the only authority and this is its index.
///
/// The key is `(session, operation, request)`. Session, because the request id
/// is session-bound at the wire and coupling two logs through a shared id
/// would let one session refuse work on account of another. Operation,
/// because a host is entitled to spend one id on a pause and the same id on
/// the resume that releases it; those are two requests, not one reused. The
/// ADR's "reuse with different bytes refuses" needs no fingerprint here: the
/// request body is `v`, `sessionId` and `requestId` and nothing else, so the
/// key *is* the body. A future field would change that and would have to bring
/// a fingerprint with it.
///
/// It grows and is not pruned, like `generations` below and for the same
/// reason: an entry that was dropped would be answered as though it had never
/// arrived, which is the behaviour this type exists to prevent. Holds are
/// human-paced acts, a handful per session, not per-token records.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldReceipts {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    paused: BTreeSet<RequestId>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    resumed: BTreeSet<RequestId>,
}

impl HoldReceipts {
    /// Whether this request already reached a durable paused boundary.
    ///
    /// Deliberately not true for a *pending* pause: nothing durable records
    /// one, and a host whose pause never landed should be able to ask again
    /// and have the ask reach the turn rather than be replayed away.
    pub fn paused(&self, request: RequestId) -> bool {
        self.paused.contains(&request)
    }

    /// Whether this request already released a hold.
    pub fn resumed(&self, request: RequestId) -> bool {
        self.resumed.contains(&request)
    }

    /// Whether this session has answered no hold request at all — the state a
    /// session that was never paused stays in, and the one worth omitting from
    /// a snapshot.
    pub fn is_empty(&self) -> bool {
        self.paused.is_empty() && self.resumed.is_empty()
    }
}

/// What the context window currently holds, as last reported.
///
/// `Option`, not a bare `u64` defaulting to zero: "nobody has told us yet"
/// and "the context is empty" are different facts, and the ACP contract
/// turns on exactly that difference — an agent must not send `UsageUpdate`
/// when occupancy is unknown, and a zero would be indistinguishable from a
/// fresh session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextWindow {
    pub used_tokens: Option<u64>,
    /// Where `used_tokens` came from. Kept beside the number so a consumer
    /// can tell a provider's authoritative answer from a local estimate.
    pub provenance: Option<OccupancyProvenance>,
    /// The window `used_tokens` is a fraction of, as the reporting
    /// generation stated it.
    ///
    /// Reduced with replace semantics like the numerator, and for the same
    /// reason: a session that moves onto a fallback model moves onto that
    /// model's ceiling, and a reader holding the previous one would render a
    /// fraction of the wrong whole. `None` while no generation has stated a
    /// window — either because none has reported yet, or because the model's
    /// facts carry no `max_context_tokens`.
    #[serde(default)]
    pub window: Option<u64>,
}

/// Per-turn state: whether, and how, it completed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnState {
    pub completed: bool,
    pub ok: bool,
    pub exit_reason: Option<ExitReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) interrupted_at: Option<Seq>,
    #[serde(default)]
    pub checkpoint_continued: bool,
    /// Background work this turn started. A user stop of this turn revokes
    /// only their automatic wakes, never those of earlier turns (1070-56ed).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub background_execs: BTreeSet<DetachedExecId>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub background_tasks: BTreeSet<SubagentInvocationId>,
}

/// What an item is, and therefore who authored it.
///
/// Not [`crate::public::ItemKind`], which answers a different question for a
/// different audience: that one collapses user and assistant into a single
/// `Message` (`CLI.md` ) and adds kinds that never become items here.
/// Rebuilding a conversation needs exactly the distinction the public one
/// throws away.
///
/// Decided by the first event that touches the item and never revised: an
/// item's author is settled when it is created. Without it a rebuilt history
/// cannot tell a user's prompt from the assistant's reply — all three of
/// `UserPrompt`, `AssistantMessage` and `ReasoningDelta` write the same
/// text field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    ContextCheckpoint,
    GoalContinuation,
    UserPrompt,
    Assistant,
    Reasoning,
    ToolCall,
    Question,
    DetachedExecNotification,
    HostContext,
}

/// Per-item state: accumulated text for messages, reasoning and tool calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemState {
    pub turn: TurnId,
    /// The `seq` of the event that created this item.
    ///
    /// [`SessionState::items`] is a `HashMap`, so the order items happened in
    /// has to be carried rather than iterated. Sorting by `ItemId` would
    /// *usually* agree — they are UUIDv7 — which is what makes it the wrong
    /// thing to rely on.
    pub seq: Seq,
    pub kind: ItemKind,
    #[serde(default)]
    pub context_command: bool,
    /// Explicit provenance from a host instruction record, never inferred from text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host_instruction: bool,
    /// A local preprocessing effect whose receipt is omitted from provider history.
    pub command_capture: bool,
    /// A member of an `mcp_batch` call: a real effect call that no provider
    /// ever issued, so replay never sends it.
    #[serde(default)]
    pub batch_member: Option<ItemId>,
    /// The exact event that admitted this item as a tool call.
    ///
    /// Kept separately from [`Self::seq`] because continuation causality
    /// names an event id, and a tool delta may create the item before the
    /// corresponding `ToolCallStarted` arrives. `None` means no tool start
    /// has been accepted for this item.
    pub tool_call_started: Option<EventId>,
    /// The provider's id for a tool call, when the record carried one.
    pub call_id: Option<String>,
    pub tool_name: Option<String>,
    /// A tool call's arguments.
    ///
    /// Its own field, and not shared with [`Self::text`]: `ToolCallCompleted`
    /// writes the output, and while the two lived in one field a *completed*
    /// call could no longer say what it had been called with — which is
    /// exactly what a rebuilt history needs from it.
    pub args: String,
    /// Message and reasoning text, plus any still-streaming tool delta. A
    /// completed tool's semantic result lives in [`Self::tool_result`].
    pub text: String,
    /// Pins at checkpoint creation; later pin edits must not rewrite this frame.
    #[serde(
        default,
        skip_serializing_if = "crate::compact::ConstraintLedger::is_default"
    )]
    pub checkpoint_constraints: crate::compact::ConstraintLedger,
    /// Verbatim source request carried only by a context checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_user_request: Option<String>,
    /// Earlier verbatim source inputs, in transcript order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier_user_requests: Vec<String>,
    /// Ordered durable image metadata for a user prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio: Vec<crate::generator::audio::AudioRef>,
    /// The final evidence returned by a completed tool call.
    pub tool_result: Option<ToolResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_timing: Option<crate::event::domain::ToolTiming>,
    /// A reasoning item's opaque continuation state, once its block closed.
    ///
    /// Its own field and not [`Self::text`]: the two are different values on
    /// every wire that mints state, and a block can carry one without the
    /// other in both directions — `redacted_thinking` has state and no
    /// readable text, and three of the six wires publish readable reasoning
    /// and mint nothing replayable. `None` means the block minted none, which
    /// is why a reasoning item with text alone is not replayed.
    #[serde(default)]
    pub reasoning_state: Option<ReasoningState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_content: Option<ReasoningState>,
    pub completed: bool,
    /// Observation time of the applied tool completion, not the later Stop call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<Timestamp>,
    pub ok: Option<bool>,
    /// The generation this item came out of, when the log says which.
    ///
    /// Derived, not recorded: no event carries this field. It is resolved
    /// from the envelope's causal parent through
    /// [`SessionState::generations`], which is why there is exactly one fact
    /// about attribution in the log and not two that can disagree.
    ///
    /// The full [`AttemptRef`] and not the generation alone: retries
    /// deliberately share a generation, so grouping by generation would merge
    /// a retried call with the attempt it replaced.
    ///
    /// Absent when the causal parent does not establish a generation.
    #[serde(default)]
    pub generation: Option<AttemptRef>,
}

pub(crate) const USER_INTERRUPTION_NOTICE: &str = "Runtime notice: The user interrupted the preceding turn. A tool call without a result may have run partially. Verify its state before relying on it.";

pub(crate) const INTERRUPTED_RESPONSE_MARKER: &str = "\n\n[interrupted]";

/// A runtime receipt emitted only after settling a failed provider attempt.
pub(crate) const PROVIDER_INTERRUPTION_NOTICE: &str = "Runtime notice: The preceding provider response was interrupted. Continue from the partial output already in this history without repeating it. Calls marked interrupted: not run were not executed; retain other recorded tool results. Provider-hosted work may have run; verify uncertain outcomes before repeating actions.";

/// Read the latest assistant text span in durable item order.
///
/// Reasoning and hosted provider blocks do not split the visible answer.
/// A prompt, tool call, host item, turn boundary or interrupted attempt does.
/// A reached Stop hook also bounds its response, even without feedback text.
/// Text that a response wrote after its own tool call is not part of the
/// response that follows the result.
/// Callers can exclude an inherited child prefix or restrict the turn before
/// this read; no missing text or response attribution is reconstructed.
pub fn last_assistant_response<'a>(
    state: &SessionState,
    items: impl IntoIterator<Item = &'a ItemState>,
) -> String {
    let mut items: Vec<_> = items.into_iter().collect();
    items.sort_unstable_by_key(|item| item.seq);
    let Some(end) = items
        .iter()
        .rposition(|item| item.kind == ItemKind::Assistant)
    else {
        return String::new();
    };
    let stopped_generations: HashSet<_> = state
        .hook_occurrences()
        .iter()
        .filter(|occurrence| {
            occurrence.turn() == items[end].turn
                && occurrence.key().lifecycle() == HookLifecycle::Stop
        })
        .filter_map(|occurrence| match occurrence.key().owner() {
            HookOccurrenceOwner::Generation { generation } => Some(*generation),
            _ => None,
        })
        .collect();
    let mut start = end;
    while start > 0 {
        let item = items[start - 1];
        if item.turn != items[end].turn
            || !matches!(item.kind, ItemKind::Assistant | ItemKind::Reasoning)
            || (item.generation != items[end].generation
                && item
                    .generation
                    .is_some_and(|attempt| stopped_generations.contains(&attempt.generation())))
            || (item.kind == ItemKind::Assistant
                && item.text.ends_with(INTERRUPTED_RESPONSE_MARKER))
        {
            break;
        }
        start -= 1;
    }
    if let Some(call) = start.checked_sub(1).map(|index| items[index])
        && call.kind == ItemKind::ToolCall
        && call.generation.is_some()
        && call.generation != items[end].generation
        && let Some(trailing) = items[start..end]
            .iter()
            .rposition(|item| item.generation == call.generation)
    {
        start += trailing + 1;
    }
    items[start..=end]
        .iter()
        .filter(|item| item.kind == ItemKind::Assistant)
        .map(|item| item.text.as_str())
        .collect()
}

impl ItemState {
    pub(crate) fn interruption_notice(turn: TurnId, seq: Seq) -> Self {
        let mut item = Self::new(turn, seq, ItemKind::HostContext);
        item.text = USER_INTERRUPTION_NOTICE.into();
        item
    }

    fn new(turn: TurnId, seq: Seq, kind: ItemKind) -> Self {
        Self {
            turn,
            seq,
            kind,
            context_command: false,
            host_instruction: false,
            command_capture: false,
            batch_member: None,
            tool_call_started: None,
            call_id: None,
            tool_name: None,
            args: String::new(),
            text: String::new(),
            checkpoint_constraints: Default::default(),
            latest_user_request: None,
            earlier_user_requests: Vec::new(),
            images: Vec::new(),
            audio: Vec::new(),
            tool_result: None,
            tool_timing: None,
            reasoning_state: None,
            provider_content: None,
            completed: false,
            completed_at: None,
            ok: None,
            generation: None,
        }
    }
}

/// A permission request or decision, in application order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionEvent {
    Requested {
        item: Option<ItemId>,
        description: String,
    },
    Amended {
        item: Option<ItemId>,
        tool: String,
    },
    Decided {
        item: Option<ItemId>,
        allowed: bool,
    },
}

/// One hook start accepted into a reached occurrence's immutable plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookOccurrenceStart {
    event: EventId,
    hook: HookId,
    invocation: HookInvocationId,
    activation: HookActivation,
}

impl HookOccurrenceStart {
    pub fn event(&self) -> EventId {
        self.event
    }

    pub fn hook(&self) -> HookId {
        self.hook
    }

    pub fn invocation(&self) -> HookInvocationId {
        self.invocation
    }

    pub fn activation(&self) -> HookActivation {
        self.activation
    }
}

/// Durable state of one lifecycle occurrence reached by its real owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReachedHookOccurrence {
    event: EventId,
    key: HookOccurrenceKey,
    subject: HookSubject,
    plan: HookPlan,
    producer: Producer,
    turn: TurnId,
    item: Option<ItemId>,
    starts: Vec<HookOccurrenceStart>,
}

impl ReachedHookOccurrence {
    pub fn event(&self) -> EventId {
        self.event
    }

    pub fn key(&self) -> &HookOccurrenceKey {
        &self.key
    }

    pub fn subject(&self) -> HookSubject {
        self.subject
    }

    pub fn plan(&self) -> &HookPlan {
        &self.plan
    }

    pub fn producer(&self) -> &Producer {
        &self.producer
    }

    pub fn turn(&self) -> TurnId {
        self.turn
    }

    pub fn item(&self) -> Option<ItemId> {
        self.item
    }

    pub fn starts(&self) -> &[HookOccurrenceStart] {
        &self.starts
    }

    pub fn replay_disposition(&self) -> HookReplayDisposition {
        if self.key.lifecycle().phase().is_pre_effect() {
            HookReplayDisposition::FailClosed
        } else {
            HookReplayDisposition::ObserverUncertain
        }
    }
}

/// A hook invocation that crossed its external-delivery boundary but has not
/// yet settled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveHookInvocation {
    occurrence: EventId,
    start: EventId,
    hook: HookId,
    lifecycle: HookLifecycle,
    subject: HookSubject,
    activation: HookActivation,
    turn: TurnId,
    item: Option<ItemId>,
}

impl LiveHookInvocation {
    pub fn occurrence(&self) -> EventId {
        self.occurrence
    }

    pub fn start(&self) -> EventId {
        self.start
    }

    pub fn hook(&self) -> HookId {
        self.hook
    }

    pub fn lifecycle(&self) -> HookLifecycle {
        self.lifecycle
    }

    pub fn subject(&self) -> HookSubject {
        self.subject
    }

    pub fn activation(&self) -> HookActivation {
        self.activation
    }

    pub fn turn(&self) -> TurnId {
        self.turn
    }

    pub fn item(&self) -> Option<ItemId> {
        self.item
    }

    /// Crossing the start boundary cannot prove whether an external handler
    /// received the invocation.
    pub fn delivery(&self) -> DeliveryCertainty {
        DeliveryCertainty::PossiblySent
    }

    pub fn replay_disposition(&self) -> HookReplayDisposition {
        if self.lifecycle.phase().is_pre_effect() {
            HookReplayDisposition::FailClosed
        } else {
            HookReplayDisposition::ObserverUncertain
        }
    }
}

/// What replay must do with an invocation whose settlement is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookReplayDisposition {
    FailClosed,
    ObserverUncertain,
}

/// One accepted settlement, retained in application order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookSettlement {
    event: EventId,
    occurrence: EventId,
    hook: HookId,
    invocation: HookInvocationId,
    result: HookResult,
    turn: TurnId,
    item: Option<ItemId>,
}

impl HookSettlement {
    pub fn event(&self) -> EventId {
        self.event
    }

    pub fn hook(&self) -> HookId {
        self.hook
    }

    pub fn occurrence(&self) -> EventId {
        self.occurrence
    }

    pub fn invocation(&self) -> HookInvocationId {
        self.invocation
    }

    pub fn result(&self) -> &HookResult {
        &self.result
    }

    pub fn turn(&self) -> TurnId {
        self.turn
    }

    pub fn item(&self) -> Option<ItemId> {
        self.item
    }
}

/// A subagent lifecycle event, in application order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubagentEvent {
    Requested {
        invocation: SubagentInvocationId,
        task: BlobRef,
        selections: Box<RunSelections>,
    },
    Spawned {
        invocation: SubagentInvocationId,
        child: RunId,
    },
    Settled {
        invocation: SubagentInvocationId,
        child: Option<RunId>,
        terminal: SubagentTerminal,
    },
}

/// Durable rendered skill evidence retained by the reducer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillInstructionEvent {
    #[serde(default)]
    pub seq: Seq,
    pub event: EventId,
    pub turn: TurnId,
    pub item: Option<ItemId>,
    pub parent: Option<EventId>,
    pub invocation: SkillInvocationId,
    pub skill: SkillId,
    pub catalogue_generation: SkillCatalogueGeneration,
    pub source: SkillSourceAuthority,
    pub location: SkillSourceLocation,
    pub source_digest: SkillContentDigest,
    pub admission: BlobRef,
    pub rendered: BlobRef,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// A skill state record. Boxing the instruction payload bounds the enum while
/// Serde preserves the same externally tagged object as the former struct
/// variant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SkillEvent {
    Instruction(Box<SkillInstructionEvent>),
    Resource {
        invocation: SkillInvocationId,
        skill: SkillId,
        location: SkillSourceLocation,
        content: BlobRef,
    },
}

/// A record of this session having been forked from another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkRecord {
    pub source: SessionId,
    pub at_seq: Seq,
}

/// The one durable human-input request that currently suspends a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingQuestion {
    item: ItemId,
    turn: TurnId,
    request_event: EventId,
    target: QuestionTarget,
    request: QuestionRequest,
}

/// A durable settlement retained for deterministic recovery until (and after)
/// the correlated pure tool result is observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettledQuestion {
    pending: PendingQuestion,
    settlement_event: EventId,
    outcome: QuestionOutcome,
}

/// An answered foreign question with an outcome in the session journal.
pub struct ForeignQuestionPublication {
    continuation_id: String,
    answer: QuestionAnswer,
}

impl ForeignQuestionPublication {
    pub fn continuation_id(&self) -> &str {
        &self.continuation_id
    }

    pub(crate) fn canonical_answer(&self) -> String {
        self.answer.model_text()
    }
}

impl SettledQuestion {
    pub fn item_id(&self) -> ItemId {
        self.pending.item
    }

    pub fn tool_call(&self) -> ItemId {
        self.pending.target.tool_call()
    }

    pub fn turn(&self) -> TurnId {
        self.pending.turn
    }

    pub fn outcome(&self) -> &QuestionOutcome {
        &self.outcome
    }

    pub fn settlement_event(&self) -> EventId {
        self.settlement_event
    }
}

impl PendingQuestion {
    pub fn item_id(&self) -> ItemId {
        self.item
    }

    pub fn turn(&self) -> TurnId {
        self.turn
    }

    pub fn request_event(&self) -> EventId {
        self.request_event
    }

    pub fn tool_call(&self) -> ItemId {
        self.target.tool_call()
    }

    pub fn target(&self) -> &QuestionTarget {
        &self.target
    }

    pub fn request(&self) -> &QuestionRequest {
        &self.request
    }
}

/// One not-yet-started sibling closed before a question suspends its turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiblingClosure {
    item: ItemId,
    seq: Seq,
}

impl SiblingClosure {
    pub fn item(&self) -> ItemId {
        self.item
    }

    pub fn seq(&self) -> Seq {
        self.seq
    }
}

/// The pure suspension plan consumed by the journal's existing sibling-close
/// path before control returns to a headless caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionSuspension {
    siblings: Vec<ItemId>,
    closures: Vec<SiblingClosure>,
}

impl QuestionSuspension {
    pub fn sibling_items(&self) -> &[ItemId] {
        &self.siblings
    }

    pub fn sibling_closures(&self) -> &[SiblingClosure] {
        &self.closures
    }
}

/// Everything resume needs to close the original pure model-tool call and
/// continue the turn that requested it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionContinuation {
    pub question: ItemId,
    pub turn: TurnId,
    pub original_turn: TurnId,
    pub tool_call: ItemId,
    pub tool_result: ToolResult,
    ok: bool,
}

impl QuestionContinuation {
    pub fn continues_original_turn(&self) -> bool {
        self.turn == self.original_turn
    }

    pub fn ok(&self) -> bool {
        self.ok
    }
}

/// One money observation, in the order it was applied.
///
/// One entry per `UsageUpdated`, not one per attempt: providers report usage
/// in increments, and giving each increment its own entry means accumulation
/// is just the fold, with no second addition rule for `CostDelta` to disagree
/// with [`CumulativeCost::add_delta`]. A correction collapses all of one
/// attempt's entries into a single revised one. See
/// `ARCHITECTURE.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Charge {
    /// Which durable generation fact owns this spend.
    pub attribution: ChargeAttribution,
    /// The tokens observed.
    pub usage: Usage,
    /// What those tokens cost, or why that is not known.
    pub cost: CostDelta,
}

/// Durable ownership of one ledger contribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChargeAttribution {
    /// Spend joined to the generation that originally opened its attempt.
    Generation {
        attempt: AttemptRef,
        role: GenerationRole,
        started_at: Timestamp,
    },
}

/// An attempt that has started and not yet settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveAttempt {
    /// The generation the attempt was started under. A settlement naming a
    /// different one is refused rather than silently re-attributed.
    pub generation: GenerationId,
    /// The accounting line this generation contributes to.
    pub role: GenerationRole,
    /// The original start observation time, retained across later bookings
    /// and corrections.
    pub started_at: Timestamp,
}

/// Why the reducer declined to apply an event's effect.
///
/// `apply` is total and returns `()`, so a refusal is *recorded*, never
/// signalled. The envelope bookkeeping (`last_seq`, `known_events`,
/// `unresolved_parents`) still happens — it describes the event's arrival,
/// not its meaning — and the variant's effect does not. This mirrors
/// `unresolved_parents`, which chose recording over rejecting for the same
/// reason: a reducer that panics on a hostile log cannot be replayed, and one
/// that drops events silently cannot be audited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    /// Named an attempt that was never started, or whose contribution was
    /// never booked.
    UnknownAttempt,
    /// Settled under a different generation than it was started under.
    GenerationMismatch,
    /// Named an attempt that has already settled.
    AlreadySettled,
    /// Started an attempt id that is already in flight. An `AttemptId` is
    /// minted once per journey to the wire, so a second start is a replayed
    /// or forged record.
    AlreadyStarted,
    /// A correction for an attempt that is still live. Corrections replace a
    /// finalised figure; a live one is still accumulating.
    NotSettled,
    /// The settlement's own usage report disagrees with what was booked for
    /// that attempt.
    ///
    /// Recorded, and the settlement still completes. The bookings are what
    /// the harness priced and charged a real budget gate for; the report is
    /// evidence about them. Discarding the booking because a late frame
    /// disagrees would let the provider rewrite what was already paid.
    UsageDisagreesWithSettlement,
    /// A hook invocation id is already live.
    HookInvocationAlreadyStarted,
    /// A hook invocation id has already settled and cannot be reopened.
    HookInvocationAlreadySettled,
    /// A settlement named an invocation that never started.
    HookInvocationUnknown,
    /// The subject correlation does not agree with the event envelope.
    HookSubjectMismatch,
    /// A hook-produced effect attempted to recursively start another hook.
    RecursiveHookInvocation,
    /// A settlement named a different hook than its start.
    HookInvocationHookMismatch,
    /// A settlement's turn differs from its start.
    HookInvocationTurnMismatch,
    /// A settlement's item differs from its start.
    HookInvocationItemMismatch,
    /// A settlement is not causally parented by its start event.
    HookInvocationParentMismatch,
    /// A settlement was not produced by the hook named by its start.
    HookProducerMismatch,
    /// Settlement feedback claimed a source other than the invoked hook.
    HookFeedbackSourceMismatch,
    /// An observer attempted to block an effect that had already settled.
    HookBlockAtObserver,
    /// Escalation was requested outside the sole `PreToolUse` owner.
    HookEscalationOutsidePreToolUse,
    /// The occurrence key was already reached and cannot be rebound.
    HookOccurrenceAlreadyReached,
    /// A start or settlement named no accepted reached occurrence.
    HookOccurrenceUnknown,
    /// The occurrence was not causally parented by its real owner event.
    HookOccurrenceParentMismatch,
    /// The occurrence plan contains an unknown hook or changes catalogue order.
    HookOccurrencePlanMismatch,
    /// A start did not name the next hook in the frozen occurrence plan.
    HookOccurrenceOrderMismatch,
    /// A start's producer differs from the producer that reached the occurrence.
    HookOccurrenceProducerMismatch,
    /// A start or settlement named a different reached occurrence.
    HookInvocationOccurrenceMismatch,
    /// A child fact named an invocation with no durable request.
    SubagentInvocationUnknown,
    /// One invocation was requested more than once.
    SubagentAlreadyRequested,
    /// One invocation was spawned more than once.
    SubagentAlreadySpawned,
    /// One invocation was settled more than once.
    SubagentAlreadySettled,
    /// A spawned or terminal child id disagreed with its admitted run.
    SubagentChildMismatch,
    /// Refusal/admission or success/failure facts formed an impossible terminal.
    SubagentTerminalMismatch,
}

/// An event whose effect the reducer declined to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub event: EventId,
    pub reason: RefusalReason,
}

/// One prompt accepted into the durable queue ledger.
///
/// Its class is deliberately not stored. The event's turn supplies the
/// durable context from which [`SessionState::pending_steers`] and
/// [`SessionState::queued_prompts`] project it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedPrompt {
    id: QueuedPromptId,
    text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    images: Vec<ImageRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    audio: Vec<crate::generator::audio::AudioRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skill: Option<crate::event::domain::QueuedSkill>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<crate::event::domain::QueuedHostCommand>,
    turn: TurnId,
    seq: Seq,
}

/// Durable queue facts projected from the session event log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueStatus {
    pub pending_steers: usize,
    pub queued: usize,
    pub interrupt_pending: bool,
}

impl QueuedPrompt {
    pub fn id(&self) -> QueuedPromptId {
        self.id
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn audio(&self) -> &[crate::generator::audio::AudioRef] {
        &self.audio
    }

    pub fn images(&self) -> &[ImageRef] {
        &self.images
    }

    /// The user skill command this entry runs as its own turn, if any.
    pub fn skill(&self) -> Option<&crate::event::domain::QueuedSkill> {
        self.skill.as_ref()
    }

    pub fn command(&self) -> Option<crate::event::domain::QueuedHostCommand> {
        self.command
    }

    pub fn turn(&self) -> TurnId {
        self.turn
    }

    pub fn seq(&self) -> Seq {
        self.seq
    }
}

/// The reduction of a `DomainEvent` log: the harness's entire semantic
/// state. Built exclusively by `apply`, which is pure and sync (ARCH §1, §4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionState {
    /// The sole prompt-cache deadline, reduced from admitted request policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<crate::usage::PromptCacheDeadline>,
    /// Passive lifetime evidence; replayed from admitted requests and settlements.
    #[serde(
        default,
        skip_serializing_if = "crate::usage::CacheLifetimeLearning::is_empty"
    )]
    pub cache_lifetime: crate::usage::CacheLifetimeLearning,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_profile: Option<crate::model_catalogue::ExecutionProfile>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub task_profiles: BTreeMap<ItemId, crate::model_catalogue::ExecutionProfile>,
    /// Per-configured-filter variables; new session identities start empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub protocol_filter_variables:
        BTreeMap<String, crate::generator::filter_state::FilterVariables>,
    /// Standing user registrations, reduced independently of model prose.
    #[serde(
        default,
        skip_serializing_if = "crate::compact::ConstraintLedger::is_default"
    )]
    pub constraints: crate::compact::ConstraintLedger,
    #[serde(default)]
    pub context_request: Option<crate::context::ContextRequest>,
    #[serde(default)]
    pub context_cooldown: u32,
    /// Latest admitted execution authority, reduced from the durable session log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_observation: Option<crate::permit::ExecObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_selections: Option<RunSelections>,
    /// Approved roots belong to this session, not to a fork or live process.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_roots: Vec<crate::permit::ProfileRoot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_sandbox_grants: Vec<crate::permit::SandboxGrant>,
    /// Terminal consent for a profile root, retained only for policy re-admission.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permanent_root_consents: Vec<crate::permit::PermanentRootConsent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_snapshot: Option<crate::session::PromptSnapshot>,
    /// The `seq` carried by the most recently applied event. `apply` trusts
    /// the caller's replay order and never reorders, clamps or rejects on
    /// this value — see `Seq`'s and `Timestamp`'s doc comments.
    pub last_seq: Seq,
    /// When the last turn completed, from that event's timestamp. Measures an
    /// absence across restarts (`crate::recap`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_completed_at: Option<Timestamp>,
    /// The tagged source boundary that created this fork or compaction target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<SessionLineage>,
    /// Mutable display metadata, reduced from the authoritative event stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Compact resume description derived from durable conversation events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Completed turns whose text could not produce a synopsis.
    #[serde(default)]
    pub summary_failures: u32,
    /// A soft-deleted session remains readable only for internal lineage replay.
    #[serde(default)]
    pub deleted: bool,
    /// Whether this session is running, has been asked to stop at its next
    /// safe boundary, or has reached one.
    #[serde(default)]
    pub pause: PauseState,
    /// What each `_ego/pause` and `_ego/resume` was answered with, kept past
    /// the episode that answered it so a retry is replayed and not re-run.
    #[serde(default, skip_serializing_if = "HoldReceipts::is_empty")]
    pub holds: HoldReceipts,
    /// The session's current goal, if one has been set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<GoalRecord>,
    #[serde(default)]
    pub plan: crate::plan::Plan,
    /// Historical task-owned rows for replay only. Live admission requires a running future.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub recorded_task_rows: BTreeSet<String>,
    /// Tool calls of the main agent since the plan was last updated; the plan tool itself
    /// is not counted. Derived from the journal only, so replay reproduces it.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub plan_calls_since_update: u32,
    /// Per-turn state, keyed by turn id.
    pub turns: HashMap<TurnId, TurnState>,
    /// Per-item state, keyed by item id.
    pub items: HashMap<ItemId, ItemState>,
    #[serde(default)]
    pub detached_execs: BTreeMap<DetachedExecId, Option<DetachedExecSnapshot>>,
    /// A user stop revokes automatic continuation, not access to the result.
    /// Identity-bound revocation survives subsequent explicit turns and replay.
    #[serde(default)]
    pub stopped_background_execs: BTreeSet<DetachedExecId>,
    #[serde(default)]
    pub stopped_background_tasks: BTreeSet<SubagentInvocationId>,
    /// The monitored lines already delivered for each background process, newest
    /// last and bounded, so a completion view never repeats them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub monitored_lines: BTreeMap<DetachedExecId, Vec<String>>,
    /// Every event id observed so far, used to resolve causal parents.
    pub known_events: HashSet<EventId>,
    /// Event ids whose declared causal parent has not (yet) been observed.
    /// `apply` is total: an unresolvable parent is recorded here rather than
    /// rejected or silently dropped.
    pub unresolved_parents: Vec<EventId>,
    /// Which attempt each accepted `GenerationStarted` opened, keyed by the
    /// event's own id — the table [`ItemState::generation`] is resolved
    /// through.
    ///
    /// Only accepted starts are here. A start the reducer refused opened
    /// nothing, so an item naming it as parent belongs to no generation this
    /// state knows, and saying otherwise would attribute items to a record
    /// that was declined.
    ///
    /// Grows by one entry per admitted attempt and is not pruned, for the same
    /// reason [`Self::settled_attempts`] is not: a parent may be named long
    /// after the generation that wrote it settled.
    #[serde(default)]
    pub generations: HashMap<EventId, AttemptRef>,
    /// Running usage totals across the session. The fold of [`Self::charges`].
    pub usage: Usage,
    /// The running cost of the session, or why it is not known. The fold of
    /// [`Self::charges`].
    pub cost: CumulativeCost,
    /// Every money contribution, in application order.
    ///
    /// A `Vec` and not a map, and the order is load-bearing rather than
    /// incidental: `CumulativeCost::add_delta` is order-dependent twice over
    /// — the first `Known` delta fixes the settlement currency and the first
    /// `Unknown` reason is the one kept — so refolding an unordered
    /// collection can produce a different total from the original fold, and
    /// with a `HashMap` a different one on each replay. See the ADR for the
    /// worked counterexample.
    ///
    /// Grows by one entry per attempt and is not pruned: a correction can
    /// only replace a contribution that is still here. That is proportional
    /// to attempts, not to log length — a log holds many events per attempt —
    /// but it is unbounded over a session's life. The *lifecycle* state
    /// ([`Self::live_attempts`]) is the part bounded by live generations.
    pub charges: Vec<Charge>,
    /// Models whose cost anomaly has already been durably announced.
    #[serde(default)]
    pub cost_anomaly_models: HashSet<String>,
    /// Every attempt that has settled, and the generation it settled under.
    ///
    /// This is what makes "a correction for an unknown attempt is refused"
    /// answerable, and it is also why the memory cannot be bounded: refusing
    /// an unknown attempt means remembering every known one.
    pub settled_attempts: HashMap<AttemptId, GenerationId>,
    /// Attempts started and not yet settled. Cleared at settlement, so this
    /// is bounded by concurrent generations.
    pub live_attempts: HashMap<AttemptId, LiveAttempt>,
    /// Events whose effect was declined, in application order.
    pub refusals: Vec<Refusal>,
    /// The last reported context-window occupancy.
    pub context: ContextWindow,
    /// The journal position of the event that stated `context`. History items
    /// after it are the unsent delta of the next request.
    #[serde(default)]
    pub context_measured_seq: Seq,
    /// The position of the measurement before that one: tool results of calls
    /// issued since then were not in the measured request.
    #[serde(default)]
    pub context_prev_measured_seq: Seq,
    /// Permission requests and decisions, in application order.
    pub permissions: Vec<PermissionEvent>,
    /// The latest complete admitted hook catalogue.
    hook_catalogue: HookCatalogueEvidence,
    /// Real owner occurrences in durable reach order.
    hook_occurrences: Vec<ReachedHookOccurrence>,
    /// Hook invocations that started but have not settled.
    live_hooks: HashMap<HookInvocationId, LiveHookInvocation>,
    /// Accepted hook settlements, in application order.
    hook_settlements: Vec<HookSettlement>,
    /// Every invocation id that has settled, so it cannot be reopened.
    settled_hooks: HashSet<HookInvocationId>,
    /// Subagent lifecycle events, in application order.
    pub subagents: Vec<SubagentEvent>,
    #[serde(default)]
    pub delivered_subagents: BTreeMap<SubagentInvocationId, ItemId>,
    #[serde(default)]
    pub background_tasks: BTreeMap<SubagentInvocationId, crate::subagent::BackgroundTaskAuthority>,
    /// The latest complete admitted skill catalogue.
    skill_catalogue_generation: Option<SkillCatalogueGeneration>,
    skill_catalogue: SkillCatalogueEvidence,
    /// Rendered instruction and guarded resource facts, in application order.
    skill_events: Vec<SkillEvent>,
    /// Error messages, in application order.
    pub errors: Vec<String>,
    /// Non-hook errors used for turn termination diagnostics.
    #[serde(default)]
    pub non_hook_errors: Vec<String>,
    /// Compaction summaries, in application order.
    pub compactions: Vec<String>,
    #[serde(default)]
    pub last_compaction_request: Option<crate::run::RequestId>,
    /// Fork records, in application order.
    pub forks: Vec<ForkRecord>,
    /// Every unique queue acceptance, retained in authoritative event order.
    #[serde(default)]
    queued_prompt_ledger: Vec<QueuedPrompt>,
    /// Queue ids consumed by their first correlated `UserPrompt`, in
    /// consumption order. Duplicate correlations do not add another entry.
    #[serde(default)]
    consumed_prompts: Vec<QueuedPromptId>,
    /// Greatest accepted FIFO tail through which delivery was expedited.
    #[serde(default)]
    expedited_prompt_through: Option<QueuedPromptId>,
    /// The sole requested-but-unsettled human-input item.
    #[serde(default)]
    pending_question: Option<PendingQuestion>,
    /// Settlements are retained both for deterministic completion recovery
    /// and to distinguish duplicate resume from an identity never observed.
    #[serde(default)]
    settled_questions: HashMap<ItemId, SettledQuestion>,
    /// Foreign settlements by the event that can parent a resumed outcome.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    foreign_question_settlements: HashMap<EventId, ItemId>,
    /// Answers whose resumed outcome is present in this session journal.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    foreign_question_publications: HashMap<String, ItemId>,
    /// Turns whose not-yet-started sibling batch was closed for suspension.
    #[serde(default)]
    question_sibling_closures: HashMap<TurnId, Vec<SiblingClosure>>,
}

/// A session that has observed nothing.
///
/// Written out rather than derived for one field: `usage` seeds the fold and
/// must be [`Usage::IDENTITY`], which is a *measured* zero in every category
/// including the reasoning split. `Usage` deliberately has no `Default` impl
/// so that this choice cannot be made silently — see the const's doc — and
/// the price of that is this block. It is the intended price: a field added
/// here later will not compile until somebody says what an empty session's
/// value for it is.
impl Default for SessionState {
    fn default() -> Self {
        Self {
            prompt_cache: None,
            cache_lifetime: crate::usage::CacheLifetimeLearning::default(),
            execution_profile: None,
            task_profiles: BTreeMap::new(),
            constraints: Default::default(),
            context_request: None,
            context_cooldown: 0,
            execution_observation: None,
            session_selections: None,
            session_roots: Vec::new(),
            owner_sandbox_grants: Vec::new(),
            permanent_root_consents: Vec::new(),
            usage: Usage::IDENTITY,
            last_seq: Seq::default(),
            last_turn_completed_at: None,
            lineage: None,
            prompt_snapshot: None,
            title: None,
            summary: None,
            summary_failures: 0,
            deleted: false,
            pause: PauseState::Running,
            holds: HoldReceipts::default(),
            goal: None,
            plan: crate::plan::Plan::default(),
            recorded_task_rows: BTreeSet::new(),
            plan_calls_since_update: 0,
            turns: HashMap::default(),
            items: HashMap::default(),
            detached_execs: BTreeMap::default(),
            stopped_background_execs: BTreeSet::default(),
            stopped_background_tasks: BTreeSet::default(),
            monitored_lines: BTreeMap::default(),
            known_events: HashSet::default(),
            unresolved_parents: Vec::default(),
            generations: HashMap::default(),
            cost: CumulativeCost::default(),
            charges: Vec::default(),
            cost_anomaly_models: HashSet::default(),
            settled_attempts: HashMap::default(),
            live_attempts: HashMap::default(),
            refusals: Vec::default(),
            context: ContextWindow::default(),
            context_measured_seq: Seq::default(),
            context_prev_measured_seq: Seq::default(),
            permissions: Vec::default(),
            hook_catalogue: HookCatalogueEvidence::default(),
            hook_occurrences: Vec::default(),
            live_hooks: HashMap::default(),
            hook_settlements: Vec::default(),
            settled_hooks: HashSet::default(),
            subagents: Vec::default(),
            delivered_subagents: BTreeMap::new(),
            background_tasks: std::collections::BTreeMap::new(),
            skill_catalogue_generation: None,
            skill_catalogue: SkillCatalogueEvidence::default(),
            protocol_filter_variables: BTreeMap::default(),
            skill_events: Vec::default(),
            errors: Vec::default(),
            non_hook_errors: Vec::default(),
            compactions: Vec::default(),
            last_compaction_request: None,
            forks: Vec::default(),
            queued_prompt_ledger: Vec::default(),
            consumed_prompts: Vec::default(),
            expedited_prompt_through: None,
            pending_question: None,
            settled_questions: HashMap::default(),
            foreign_question_settlements: HashMap::default(),
            foreign_question_publications: HashMap::default(),
            question_sibling_closures: HashMap::default(),
        }
    }
}

impl SessionState {
    /// Complete money total, excluding sessions charged in policy-defined units.
    pub fn monetary_cost(&self) -> Option<&crate::cost::Money> {
        self.cost.known().filter(|_| {
            !self.charges.iter().any(|charge| {
                matches!(
                    &charge.cost,
                    CostDelta::Known {
                        attribution: crate::cost::CostAttribution::MeteringPolicy { .. },
                        ..
                    }
                )
            })
        })
    }

    /// What a replay frame needs from the state after one event: the plan,
    /// usage and cost, and only the item and turn that event names. A frame
    /// that kept the whole state made a replay hold every intermediate state
    /// at once, which grows with the square of the session.
    pub fn replay_slice(&self, item: Option<ItemId>, turn: Option<TurnId>) -> Self {
        Self {
            plan: self.plan.clone(),
            context: self.context,
            cost: self.cost.clone(),
            charges: self.charges.clone(),
            items: item
                .and_then(|id| self.items.get(&id).map(|state| (id, state.clone())))
                .into_iter()
                .collect(),
            turns: turn
                .and_then(|id| self.turns.get(&id).map(|state| (id, state.clone())))
                .into_iter()
                .collect(),
            ..Self::default()
        }
    }

    /// Last durable replacement context. Earlier transcript remains available
    /// for display, export and evidence, but is no longer provider input.
    pub fn context_checkpoint_seq(&self) -> Option<Seq> {
        self.items
            .values()
            .filter(|item| item.kind == ItemKind::ContextCheckpoint)
            .map(|item| item.seq)
            .max()
    }

    /// Verbatim user text, newest first, up to and including the latest checkpoint.
    pub(crate) fn recent_user_requests(&self) -> Vec<&str> {
        let mut items: Vec<_> = self
            .items
            .values()
            .filter(|item| {
                matches!(
                    item.kind,
                    ItemKind::UserPrompt | ItemKind::ContextCheckpoint
                )
            })
            .collect();
        items.sort_unstable_by_key(|item| std::cmp::Reverse(item.seq));
        let mut requests = Vec::new();
        for item in items {
            if item.kind == ItemKind::ContextCheckpoint {
                requests.extend(item.latest_user_request.as_deref());
                requests.extend(item.earlier_user_requests.iter().rev().map(String::as_str));
                break;
            }
            requests.push(item.text.as_str());
        }
        requests
    }

    fn refresh_synopsis(&mut self, turn: TurnId) {
        let prompt = self
            .items
            .values()
            .filter(|item| item.turn == turn && item.kind == ItemKind::UserPrompt)
            .min_by_key(|item| item.seq)
            .map(|item| item.text.as_str())
            .filter(|text| !text.trim().is_empty());
        let answer_text =
            last_assistant_response(self, self.items.values().filter(|item| item.turn == turn));
        let answer = (!answer_text.trim().is_empty()).then_some(answer_text.as_str());
        let (Some(prompt), Some(answer)) = (prompt, answer) else {
            self.summary_failures = self.summary_failures.saturating_add(1);
            return;
        };
        if self.title.is_none() {
            let first_prompt = self
                .items
                .values()
                .filter(|item| item.kind == ItemKind::UserPrompt)
                .filter(|item| !item.text.trim().is_empty())
                .min_by_key(|item| item.seq)
                .map_or(prompt, |item| item.text.as_str());
            self.title = Some(synopsis_excerpt(first_prompt, 80));
        }
        self.summary = Some(synopsis_excerpt(&format!("{prompt} — {answer}"), 300));
    }

    pub fn unsettled_detached_execs(&self) -> Vec<DetachedExecId> {
        self.detached_execs
            .iter()
            .filter_map(|(id, snapshot)| snapshot.is_none().then_some(*id))
            .collect()
    }
    /// Rebuild the pure state from durable events in their supplied order.
    pub fn replay(events: impl IntoIterator<Item = DomainEvent>) -> Self {
        let mut state = Self::default();
        for event in events {
            state.apply(&event);
        }
        state
    }

    pub fn turn(&self, turn: TurnId) -> Option<&TurnState> {
        self.turns.get(&turn)
    }

    pub fn pending_question(&self) -> Option<&PendingQuestion> {
        self.pending_question.as_ref().or_else(|| {
            // A durable answer can precede continuation acceptance/claim. Recovery
            // requires a fresh explicit resume; it never repeats an effect itself.
            self.settled_questions
                .values()
                .filter(|settled| {
                    matches!(settled.outcome, QuestionOutcome::Answered(_))
                        && matches!(
                            settled.pending.request.mode,
                            crate::question::QuestionMode::Round(_)
                        )
                        && matches!(
                            settled.pending.target,
                            QuestionTarget::ForeignContinuation { .. }
                        )
                        && self
                            .items
                            .get(&settled.pending.target.tool_call())
                            .is_some_and(|item| !item.completed)
                })
                .max_by_key(|settled| self.items.get(&settled.pending.item).map(|item| item.seq))
                .map(|settled| &settled.pending)
        })
    }

    pub fn settled_question(&self, question: ItemId) -> Option<&SettledQuestion> {
        self.settled_questions.get(&question)
    }

    pub fn foreign_question_publications(
        &self,
    ) -> impl Iterator<Item = ForeignQuestionPublication> + '_ {
        self.foreign_question_publications
            .iter()
            .filter_map(
                |(id, question)| match &self.settled_questions.get(question)?.outcome {
                    QuestionOutcome::Answered(answer) => Some(ForeignQuestionPublication {
                        continuation_id: id.clone(),
                        answer: answer.clone(),
                    }),
                    _ => None,
                },
            )
    }

    fn publish_foreign_question_outcome(&mut self, ev: &DomainEvent, tool_call: ItemId) {
        let Some((question, settled)) = ev
            .env
            .parent
            .and_then(|parent| self.foreign_question_settlement(parent))
        else {
            return;
        };
        if settled.pending.turn == ev.env.turn
            && matches!(settled.outcome, QuestionOutcome::Answered(_))
            && let QuestionTarget::ForeignContinuation {
                tool_call: target,
                continuation_id,
            } = &settled.pending.target
            && *target == tool_call
        {
            self.foreign_question_publications
                .insert(continuation_id.clone(), question);
        }
    }

    fn foreign_question_settlement(&self, event: EventId) -> Option<(ItemId, &SettledQuestion)> {
        let question = *self.foreign_question_settlements.get(&event)?;
        Some((question, self.settled_questions.get(&question)?))
    }

    /// Whether one durable answer settlement owns this exact foreign
    /// continuation lifecycle parent.
    pub(crate) fn owns_foreign_continuation_settlement(
        &self,
        continuation_id: &str,
        turn: TurnId,
        tool_call: ItemId,
        settlement: EventId,
    ) -> bool {
        self.foreign_question_settlement(settlement)
            .is_some_and(|(_, settled)| {
                settled.pending.turn == turn
                    && matches!(
                        &settled.pending.target,
                        QuestionTarget::ForeignContinuation {
                            tool_call: call,
                            continuation_id: candidate,
                        } if *call == tool_call && candidate == continuation_id
                    )
            })
    }

    /// Whether a foreign continuation question was ever settled for this
    /// tool call. A settled question proves the call was dispatched and then
    /// suspended, so it was never "not run".
    pub(crate) fn foreign_question_settled_for(&self, tool_call: ItemId) -> bool {
        self.settled_questions.values().any(|settled| {
            matches!(
                &settled.pending.target,
                QuestionTarget::ForeignContinuation { tool_call: call, .. } if *call == tool_call
            )
        })
    }

    /// Parse a resume value against the pending request without changing
    /// state. The caller persists `QuestionSettled` before applying anything.
    pub fn answer_pending(
        &self,
        question: ItemId,
        json: &str,
    ) -> Result<QuestionAnswer, QuestionError> {
        let pending = self.pending_for(question)?;
        let answer = QuestionAnswer::from_json(&pending.request, json)?;
        if let Some(settled) = self.settled_questions.get(&question)
            && settled.outcome != QuestionOutcome::Answered(answer.clone())
        {
            return Err(QuestionError::AlreadySettled);
        }
        Ok(answer)
    }

    /// Validate an already parsed answer and prepare the pure tool result for
    /// the original turn. Durable events remain the only mutation authority.
    pub fn resume_question(
        &self,
        question: ItemId,
        answer: QuestionAnswer,
    ) -> Result<QuestionContinuation, QuestionError> {
        let pending = self.pending_for(question)?;
        answer.validate_for(&pending.request)?;
        if matches!(&pending.target, QuestionTarget::ForeignContinuation { .. }) {
            return Err(QuestionError::ForeignContinuationRequired);
        }
        Ok(QuestionContinuation {
            question,
            turn: pending.turn,
            original_turn: pending.turn,
            tool_call: pending.target.tool_call(),
            tool_result: ToolResult::builtin(answer.model_text()),
            ok: true,
        })
    }

    fn pending_for(&self, question: ItemId) -> Result<&PendingQuestion, QuestionError> {
        match self.pending_question() {
            Some(pending) if pending.item == question => Ok(pending),
            Some(_) => Err(QuestionError::WrongQuestion),
            None if self.settled_questions.contains_key(&question) => {
                Err(QuestionError::AlreadySettled)
            }
            None => Err(QuestionError::NoPendingQuestion),
        }
    }

    /// Recreate the pure result for a settlement that survived a process exit
    /// before its correlated `ToolCallCompleted` was appended.
    pub fn complete_settled_question(
        &self,
        question: ItemId,
    ) -> Result<QuestionContinuation, QuestionError> {
        let settled = self
            .settled_questions
            .get(&question)
            .ok_or(QuestionError::NoPendingQuestion)?;
        if matches!(
            &settled.pending.target,
            QuestionTarget::ForeignContinuation { .. }
        ) {
            return Err(QuestionError::ForeignContinuationRequired);
        }
        if self
            .items
            .get(&settled.pending.target.tool_call())
            .is_some_and(|item| item.completed)
        {
            return Err(QuestionError::AlreadySettled);
        }
        let (ok, text) = match &settled.outcome {
            QuestionOutcome::Answered(answer) => (true, answer.model_text()),
            QuestionOutcome::Declined => (false, "question declined".to_string()),
            QuestionOutcome::Cancelled => (false, "question cancelled".to_string()),
            QuestionOutcome::Unavailable | QuestionOutcome::MemberCompleted { .. } => {
                return Err(QuestionError::NoPendingQuestion);
            }
        };
        Ok(QuestionContinuation {
            question,
            turn: settled.pending.turn,
            original_turn: settled.pending.turn,
            tool_call: settled.pending.target.tool_call(),
            tool_result: ToolResult::builtin(text),
            ok,
        })
    }

    /// Record the ordered sibling-close plan used before returning a durable
    /// question suspension. The journal turns this plan into ordinary failed
    /// `ToolCallCompleted` events.
    pub fn suspend_question(
        &mut self,
        question: ItemId,
        siblings: impl IntoIterator<Item = ItemId>,
    ) -> Result<QuestionSuspension, QuestionError> {
        let turn = self.pending_for(question)?.turn;
        let siblings: Vec<ItemId> = siblings.into_iter().collect();
        let mut seq = self.last_seq;
        let closures: Vec<SiblingClosure> = siblings
            .iter()
            .copied()
            .map(|item| SiblingClosure {
                item,
                seq: seq.next(),
            })
            .collect();
        self.question_sibling_closures
            .insert(turn, closures.clone());
        Ok(QuestionSuspension { siblings, closures })
    }

    pub fn not_started_siblings_closed(&self, turn: TurnId) -> bool {
        self.question_sibling_closures.contains_key(&turn)
    }

    pub fn has_turn_completed(&self, turn: TurnId) -> bool {
        self.turns.get(&turn).is_some_and(|state| state.completed)
    }

    pub fn refuse_new_prompt(&self, _turn: TurnId) -> Result<(), QuestionError> {
        if self.pending_question().is_some() {
            Err(QuestionError::PendingQuestion)
        } else {
            Ok(())
        }
    }

    /// Incomplete effect calls excluding the call intentionally waiting on the
    /// pending question and, when that call is an `mcp_batch` member, the
    /// outer batch call that owns it until the member settles.
    pub fn torn_tool_errors(&self) -> Vec<ItemId> {
        let pending_call = self
            .pending_question
            .as_ref()
            .map(|pending| pending.target.tool_call());
        let batch_owner = pending_call
            .and_then(|call| self.items.get(&call))
            .and_then(|item| item.batch_member);
        self.items
            .iter()
            .filter_map(|(id, item)| {
                (item.kind == ItemKind::ToolCall
                    && !item.completed
                    && Some(*id) != pending_call
                    && Some(*id) != batch_owner)
                    .then_some(*id)
            })
            .collect()
    }

    /// The terminal-facing queue projection. The reducer remains its sole
    /// owner; interactive control carries intents, not a second copy.
    pub fn queue_status(&self) -> QueueStatus {
        QueueStatus {
            pending_steers: self.pending_steers().len(),
            queued: self.queued_prompts().len(),
            interrupt_pending: self.interrupt_pending(),
        }
    }

    /// True after an operator stop until a new user request or operator goal.
    pub fn automatic_work_paused(&self) -> bool {
        self.goal
            .as_ref()
            .is_some_and(|goal| goal.automatic_work_paused)
    }

    /// Accepted prompts without a correlated consumption, in FIFO order.
    pub fn unacknowledged_prompts(&self) -> Vec<&QueuedPrompt> {
        self.pending_input()
            .filter(|entry| entry.command.is_none())
            .collect()
    }

    pub(crate) fn pending_input(&self) -> impl DoubleEndedIterator<Item = &QueuedPrompt> {
        self.queued_prompt_ledger
            .iter()
            .filter(|prompt| !self.consumed_prompts.contains(&prompt.id))
    }

    pub fn queued_host_command(
        &self,
        command: crate::event::domain::QueuedHostCommand,
    ) -> Option<QueuedPromptId> {
        self.pending_input()
            .find(|entry| entry.command == Some(command))
            .map(QueuedPrompt::id)
    }

    /// Unacknowledged input accepted while its regular turn was active.
    pub fn pending_steers(&self) -> Vec<&QueuedPrompt> {
        self.unacknowledged_prompts()
            .into_iter()
            .filter(|prompt| self.is_pending_steer(prompt))
            .collect()
    }

    /// Unacknowledged input accepted outside a steerable regular turn.
    pub fn queued_prompts(&self) -> Vec<&QueuedPrompt> {
        self.unacknowledged_prompts()
            .into_iter()
            .filter(|prompt| !self.is_pending_steer(prompt))
            .collect()
    }

    /// The greatest durable expedited FIFO tail accepted by this session.
    pub fn expedited_through(&self) -> Option<QueuedPromptId> {
        self.expedited_prompt_through
    }

    /// Whether an expedited prefix still contains unconsumed input.
    pub fn interrupt_pending(&self) -> bool {
        let Some(through) = self.expedited_prompt_through else {
            return false;
        };
        let Some(last) = self
            .queued_prompt_ledger
            .iter()
            .position(|prompt| prompt.id == through)
        else {
            return false;
        };
        self.queued_prompt_ledger[..=last]
            .iter()
            .any(|prompt| !self.consumed_prompts.contains(&prompt.id))
    }

    /// Whether `id` has one accepted consumption correlation.
    pub fn consumed_prompt_count(&self, id: QueuedPromptId) -> usize {
        usize::from(self.consumed_prompts.contains(&id))
    }

    /// Queue ids in the order their first consumption was observed.
    pub fn consumed_prompt_ids(&self) -> Vec<QueuedPromptId> {
        self.consumed_prompts.clone()
    }

    fn is_pending_steer(&self, prompt: &QueuedPrompt) -> bool {
        if prompt.skill.is_some() {
            return false;
        }
        let has_user_prompt = self
            .items
            .values()
            .any(|item| item.turn == prompt.turn && item.kind == ItemKind::UserPrompt);
        let completed = self
            .turns
            .get(&prompt.turn)
            .is_some_and(|turn| turn.completed);
        has_user_prompt && !completed
    }

    fn accept_prompt(
        &mut self,
        ev: &DomainEvent,
        id: QueuedPromptId,
        text: &str,
        images: &[ImageRef],
        audio: &[crate::generator::audio::AudioRef],
        skill: Option<&crate::event::domain::QueuedSkill>,
    ) {
        if self
            .queued_prompt_ledger
            .iter()
            .any(|prompt| prompt.id == id)
        {
            return;
        }
        self.queued_prompt_ledger.push(QueuedPrompt {
            id,
            text: text.to_string(),
            images: images.to_vec(),
            audio: audio.to_vec(),
            skill: skill.cloned(),
            command: None,
            turn: ev.env.turn,
            seq: ev.env.seq,
        });
    }

    pub(crate) fn can_expedite_prompt(&self, through: QueuedPromptId) -> bool {
        let Some(candidate) = self
            .queued_prompt_ledger
            .iter()
            .position(|prompt| prompt.id == through)
        else {
            return false;
        };
        let latest_unacknowledged = self.queued_prompt_ledger.iter().rposition(|prompt| {
            prompt.command.is_none() && !self.consumed_prompts.contains(&prompt.id)
        });
        if latest_unacknowledged != Some(candidate) {
            return false;
        }
        let current = self.expedited_prompt_through.and_then(|id| {
            self.queued_prompt_ledger
                .iter()
                .position(|prompt| prompt.id == id)
        });
        current.is_none_or(|current| candidate > current)
    }

    fn expedite_prompt(&mut self, through: QueuedPromptId) {
        if self.can_expedite_prompt(through) {
            self.expedited_prompt_through = Some(through);
        }
    }

    fn consume_prompt(&mut self, id: QueuedPromptId) {
        let accepted = self
            .queued_prompt_ledger
            .iter()
            .any(|prompt| prompt.id == id);
        if accepted && !self.consumed_prompts.contains(&id) {
            self.consumed_prompts.push(id);
        }
    }

    pub fn hook_catalogue(&self) -> &HookCatalogueEvidence {
        &self.hook_catalogue
    }

    pub fn live_hooks(&self) -> &HashMap<HookInvocationId, LiveHookInvocation> {
        &self.live_hooks
    }

    pub fn hook_occurrences(&self) -> &[ReachedHookOccurrence] {
        &self.hook_occurrences
    }

    pub fn hook_occurrence(&self, key: &HookOccurrenceKey) -> Option<&ReachedHookOccurrence> {
        self.hook_occurrences
            .iter()
            .find(|occurrence| occurrence.key() == key)
    }

    pub fn hook_occurrence_settlements(&self, event: EventId) -> Vec<&HookSettlement> {
        self.hook_settlements
            .iter()
            .filter(|settlement| settlement.occurrence == event)
            .collect()
    }

    pub fn hook_occurrence_is_closed(&self, event: EventId) -> bool {
        self.hook_occurrences
            .iter()
            .find(|occurrence| occurrence.event == event)
            .is_some_and(|occurrence| {
                self.hook_settlements
                    .iter()
                    .filter(|settlement| settlement.occurrence == event)
                    .count()
                    == occurrence.plan.len()
            })
    }

    pub fn hook_settlements(&self) -> &[HookSettlement] {
        &self.hook_settlements
    }

    pub fn skill_catalogue_generation(&self) -> Option<SkillCatalogueGeneration> {
        self.skill_catalogue_generation
    }

    pub fn skill_catalogue(&self) -> &SkillCatalogueEvidence {
        &self.skill_catalogue
    }

    pub fn skill_events(&self) -> &[SkillEvent] {
        &self.skill_events
    }

    /// Every structured reference the current snapshot keeps reachable.
    ///
    /// Semantic traversal belongs in core. The filesystem adapter receives
    /// only generic references and never learns about event variants.
    pub fn blob_references(&self) -> Vec<BlobRef> {
        let mut references = Vec::new();
        for prompt in &self.queued_prompt_ledger {
            references.extend(prompt.images.iter().map(|image| image.reference().clone()));
            references.extend(prompt.audio.iter().map(|audio| audio.reference().clone()));
        }
        for item in self.items.values() {
            references.extend(item.images.iter().map(|image| image.reference().clone()));
            references.extend(item.audio.iter().map(|audio| audio.reference().clone()));
            if let Some(result) = &item.tool_result {
                references.extend(
                    result
                        .images()
                        .iter()
                        .map(|image| image.reference().clone()),
                );
                references.extend(
                    result
                        .content
                        .iter()
                        .filter_map(|block| block.evidence_reference())
                        .map(|reference| reference.blob_ref()),
                );
                if let ToolResultProvenance::Foreign { result } = result.provenance() {
                    references.push(result.evidence_reference().blob_ref());
                }
            }
        }
        references.extend(
            self.hook_settlements
                .iter()
                .filter_map(|settlement| settlement.result().feedback())
                .map(|feedback| feedback.reference().blob_ref()),
        );
        for event in &self.subagents {
            match event {
                SubagentEvent::Requested { task, .. } => references.push(task.clone()),
                SubagentEvent::Settled { terminal, .. } => match terminal {
                    SubagentTerminal::Returned { final_message }
                    | SubagentTerminal::ReturnBlocked { final_message, .. } => {
                        references.push(final_message.clone());
                    }
                    SubagentTerminal::Refused { .. } | SubagentTerminal::Failed { .. } => {}
                },
                SubagentEvent::Spawned { .. } => {}
            }
        }
        for event in &self.skill_events {
            match event {
                SkillEvent::Instruction(instruction) => {
                    references.push(instruction.admission.clone());
                    references.push(instruction.rendered.clone());
                }
                SkillEvent::Resource { content, .. } => references.push(content.clone()),
            }
        }
        references
    }

    fn complete_turn(&mut self, turn_id: TurnId, ok: bool, exit_reason: ExitReason) {
        if self.items.values().any(|item| {
            item.turn == turn_id
                && matches!(
                    item.kind,
                    ItemKind::UserPrompt | ItemKind::Assistant | ItemKind::ToolCall
                )
        }) {
            self.context_cooldown = self.context_cooldown.saturating_sub(1);
        }
        if let Some(goal) = &mut self.goal {
            goal.clear_blocker_after_completed_turn(turn_id);
        }
        let turn = self.turns.entry(turn_id).or_default();
        turn.completed = true;
        turn.ok = ok;
        turn.exit_reason = Some(exit_reason);
        if ok {
            self.refresh_synopsis(turn_id);
        }
    }

    fn apply_goal(&mut self, ev: &DomainEvent) {
        match &ev.kind {
            EventKind::GoalSet {
                id,
                objective,
                owner,
                ceilings,
                derived_from,
            } => {
                let may_set = self.goal.as_ref().is_none_or(|goal| {
                    (goal.state != GoalState::Active || *owner == crate::goal::GoalOwner::Operator)
                        && goal.id != *id
                });
                if may_set {
                    self.goal = Some(GoalRecord {
                        id: *id,
                        objective: objective.clone(),
                        owner: *owner,
                        ceilings: ceilings.clone(),
                        derived_from: *derived_from,
                        created_seq: ev.env.seq,
                        state: GoalState::Active,
                        continuation_turns: 0,
                        continuation_budget: (*owner == crate::goal::GoalOwner::Automated)
                            .then_some(crate::goal::AUTOMATIC_CONTINUATION_LIMIT),
                        check_stop: None,
                        waiting_on: None,
                        released_wait: None,
                        blocker_reason: None,
                        blocker_observations: 0,
                        achieved_by: None,
                        achievement_evidence: None,
                        automatic_work_paused: false,
                        blocker_turns: Vec::new(),
                    });
                }
            }
            EventKind::GoalAllowanceInherited {
                id,
                continuation_budget,
                continuation_turns,
            } => {
                if let Some(goal) = self.goal.as_mut().filter(|goal| goal.id == *id) {
                    goal.continuation_budget = continuation_budget.or_else(|| {
                        (goal.owner == crate::goal::GoalOwner::Automated)
                            .then_some(crate::goal::AUTOMATIC_CONTINUATION_LIMIT)
                    });
                    goal.continuation_turns = *continuation_turns;
                }
            }
            EventKind::GoalCheckConfigured {
                id,
                continuation_budget,
            } => {
                if let Some(goal) = self.goal.as_mut().filter(|goal| {
                    goal.id == *id && goal.may_configure_allowance(*continuation_budget)
                }) {
                    goal.continuation_budget = Some(*continuation_budget);
                }
            }
            EventKind::GoalContinuation { id, text } => {
                if !self.goal.as_ref().is_some_and(|goal| {
                    goal.id == *id && goal.state == GoalState::Active && goal.waiting_on.is_none()
                }) {
                    return;
                }
                if let Some(goal) = self.goal.as_mut().filter(|goal| goal.id == *id) {
                    goal.continuation_turns = goal.continuation_turns.saturating_add(1);
                    goal.check_stop = None;
                }
                if let Some(item) = self.item_mut(ev, ItemKind::GoalContinuation) {
                    item.text = text.clone();
                }
            }
            EventKind::GoalCheckStopped { id, reason } => {
                if let Some(goal) = self.goal.as_mut().filter(|goal| goal.id == *id) {
                    goal.check_stop = Some(reason.clone());
                }
            }
            // Retired model rewrite events cannot change the requested outcome.
            // Keep decoding them so old journals remain readable.
            EventKind::GoalUpdated { .. } => {}
            EventKind::GoalTransitioned { id, transition } => {
                self.transition_goal(ev, id, transition)
            }
            _ => unreachable!("only goal events reach the goal reducer"),
        }
    }

    /// Apply one domain event to the state.
    ///
    /// Pure and sync: no I/O, no wall-clock reads, no randomness. Total: no
    /// input — including an unknown causal parent, an out-of-order `seq`, or
    /// a variant carrying empty/degenerate data — causes a panic.
    pub fn apply(&mut self, ev: &DomainEvent) {
        let _span = tracing::trace_span!(
            "apply",
            seq = ?ev.env.seq,
            event_id = ?ev.env.id,
            turn = ?ev.env.turn,
            item = ?ev.env.item,
            kind = ev.kind.name(),
        )
        .entered();

        self.last_seq = ev.env.seq;

        let parent_resolved = ev
            .env
            .parent
            .is_none_or(|parent| self.known_events.contains(&parent));
        if !parent_resolved {
            self.unresolved_parents.push(ev.env.id);
        }
        self.known_events.insert(ev.env.id);

        match &ev.kind {
            EventKind::ProtocolFilterVariablesSaved {
                session_id,
                namespace,
                expected_revision,
                state,
            } => {
                let key = format!("{session_id}:{namespace}");
                let current = self
                    .protocol_filter_variables
                    .get(&key)
                    .cloned()
                    .unwrap_or_default();
                if namespace.len() == 64
                    && namespace.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && current
                        .apply(*expected_revision, &state.values)
                        .is_ok_and(|next| next == *state)
                {
                    self.protocol_filter_variables.insert(key, state.clone());
                }
            }
            EventKind::PinsChanged { constraints } => {
                if constraints.validate().is_ok() {
                    self.constraints = constraints.clone();
                }
            }
            EventKind::SessionTitleChanged { title } => self.title = title.clone(),
            EventKind::SessionDeleted => self.deleted = true,
            // Total like every other arm, and the transitions it will not make
            // are as load-bearing as the ones it will. A second request while
            // one is already outstanding leaves the first standing, because
            // the first is the one the boundary will answer and overwriting it
            // would tell a retrying host its own request had been honoured. A
            // boundary for a request nothing asked for is ignored rather than
            // trusted: it can only come from a log that lost its request, and
            // reducing it would manufacture the very boundary the ADR says is
            // never manufactured.
            EventKind::SessionPauseRequested { request } => {
                if self.pause == PauseState::Running {
                    self.pause = PauseState::Requested { request: *request };
                }
            }
            EventKind::SessionPaused { request } => {
                if self.pause == (PauseState::Requested { request: *request }) {
                    self.pause = PauseState::Paused { request: *request };
                }
                // Recorded even when the boundary was ignored above. The
                // receipt answers "was this request already honoured", and a
                // boundary this reduction declined was still honoured by the
                // writer that appended it.
                self.holds.paused.insert(*request);
            }
            // The hold itself is untouched: this request was told about a
            // boundary it did not establish, and only the receipt is its own.
            EventKind::SessionPauseObserved { request } => {
                self.holds.paused.insert(*request);
            }
            // Unconditional, unlike the two above: a resume releases the
            // session whatever stage the pause had reached, including a
            // request whose boundary never arrived. Refusing to release a
            // pending pause would leave a session nothing could free.
            EventKind::SessionResumed { request } => {
                self.pause = PauseState::Running;
                self.holds.resumed.insert(*request);
            }
            EventKind::GoalSet { .. }
            | EventKind::GoalAllowanceInherited { .. }
            | EventKind::GoalCheckConfigured { .. }
            | EventKind::GoalContinuation { .. }
            | EventKind::GoalCheckStopped { .. }
            | EventKind::GoalUpdated { .. }
            | EventKind::GoalTransitioned { .. } => self.apply_goal(ev),
            EventKind::WorklistContinuation { completed, text } => {
                self.plan.continuation_completed = Some(completed.clone());
                if let Some(item) = self.item_mut(ev, ItemKind::HostContext) {
                    item.text = text.clone();
                }
            }
            EventKind::PlanUpdated { update } => {
                use crate::plan::{PlanUpdate, StepStatus};
                if self.plan.apply(update).is_ok() {
                    // Only a task start journals a parented InProgress step. An open
                    // tool call alone is not evidence that it acquired the row.
                    if ev.env.parent.is_some()
                        && let PlanUpdate::Step {
                            id,
                            status: StepStatus::InProgress,
                            ..
                        } = update
                    {
                        self.recorded_task_rows.insert(id.clone());
                    }
                    self.recorded_task_rows.retain(|id| {
                        self.plan
                            .steps
                            .iter()
                            .any(|step| &step.id == id && step.status == StepStatus::InProgress)
                    });
                    self.release_actionable_wait();
                }
                self.plan_calls_since_update = 0;
            }
            EventKind::CheckpointContinued => {
                self.turns
                    .entry(ev.env.turn)
                    .or_default()
                    .checkpoint_continued = true;
            }
            EventKind::ContextRequested { request } => {
                self.context_request = Some(request.clone());
            }
            EventKind::ContextRequestConsumed => {
                self.context_request = None;
            }
            EventKind::ContextCooldown { turns } => {
                self.context_cooldown = *turns;
            }
            EventKind::PromptQueued {
                audio,
                id,
                text,
                images,
                skill,
            } => self.accept_prompt(ev, *id, text, images, audio, skill.as_ref()),
            EventKind::HostCommandQueued { id, command } => {
                if self.queued_host_command(*command).is_none()
                    && !self
                        .queued_prompt_ledger
                        .iter()
                        .any(|entry| entry.id == *id)
                {
                    self.queued_prompt_ledger.push(QueuedPrompt {
                        id: *id,
                        text: String::new(),
                        images: Vec::new(),
                        audio: Vec::new(),
                        skill: None,
                        command: Some(*command),
                        turn: ev.env.turn,
                        seq: ev.env.seq,
                    });
                }
            }
            EventKind::QueuedHostCommandRemoved { id } => {
                self.queued_prompt_ledger
                    .retain(|entry| entry.id != *id || entry.command.is_none());
            }
            EventKind::PromptDeliveryExpedited { through } => self.expedite_prompt(*through),
            EventKind::QueuedSkillStarted { id } => self.consume_prompt(*id),
            EventKind::PromptRetracted { id } => {
                if self.pending_input().next_back().map(QueuedPrompt::id) == Some(*id) {
                    self.queued_prompt_ledger.retain(|prompt| prompt.id != *id);
                }
            }
            EventKind::UserPrompt {
                audio,
                text,
                images,
                queued_prompt,
            } => {
                let notice =
                    images.is_empty() && audio.is_empty() && crate::goal::wake_notice(text);
                if !notice {
                    self.plan.continuation_completed = None;
                }
                if let Some(goal) = &mut self.goal {
                    if !notice {
                        goal.automatic_work_paused = false;
                    }
                    goal.release_wait_for_input();
                }
                if let Some(id) = queued_prompt {
                    self.consume_prompt(*id);
                }
                if let Some(item) = self.item_mut(ev, ItemKind::UserPrompt) {
                    item.text = text.clone();
                    item.images = images.clone();
                    item.audio = audio.clone();
                }
            }
            // Opens the item, so its `seq` is the place the message began.
            EventKind::AssistantMessageStarted => {
                self.item_mut(ev, ItemKind::Assistant);
            }
            EventKind::AssistantMessage { text } => {
                if let Some(item) = self.item_mut(ev, ItemKind::Assistant) {
                    // A corrected text replaces the provider's item: an interrupted
                    // reply is replayed with its marker.
                    if item.text != *text {
                        item.provider_content = None;
                    }
                    item.text = text.clone();
                }
            }
            EventKind::ReasoningDelta { text } => {
                if let Some(item) = self.item_mut(ev, ItemKind::Reasoning) {
                    item.text.push_str(text);
                }
            }
            // Replace and not append: this is one block's whole state, and a
            // block that somehow reported twice reported a correction, not a
            // continuation. Concatenating two opaque blobs would produce a
            // third that no provider minted.
            EventKind::ProviderContent { state, visible } => {
                let kind = if *visible {
                    ItemKind::Assistant
                } else {
                    ItemKind::Reasoning
                };
                if let Some(item) = self.item_mut(ev, kind) {
                    item.provider_content = Some(state.clone());
                    item.completed = true;
                }
            }
            EventKind::ReasoningState { state } => {
                if let Some(item) = self.item_mut(ev, ItemKind::Reasoning) {
                    item.reasoning_state = Some(state.clone());
                }
            }
            EventKind::ContextCommandStarted { name, args } => {
                if let Some(item) = self.item_mut(ev, ItemKind::ToolCall) {
                    item.tool_call_started.get_or_insert(ev.env.id);
                    item.context_command = true;
                    item.tool_name = Some(name.clone());
                    item.args = args.clone();
                }
            }
            EventKind::CommandCaptureStarted { name, args } => {
                if let Some(item) = self.item_mut(ev, ItemKind::ToolCall) {
                    item.tool_call_started.get_or_insert(ev.env.id);
                    item.command_capture = true;
                    item.tool_name = Some(name.clone());
                    item.args = args.clone();
                }
            }
            EventKind::BatchMemberStarted {
                batch,
                index: _,
                name,
                args,
            } => {
                if let Some(item) = self.item_mut(ev, ItemKind::ToolCall) {
                    item.tool_call_started.get_or_insert(ev.env.id);
                    item.batch_member = Some(*batch);
                    item.tool_name = Some(name.clone());
                    item.args = args.clone();
                }
            }
            EventKind::ToolCallStarted {
                name,
                args,
                call_id,
            } => {
                // Only the main agent's own calls count toward a stale plan, and the plan
                // tool is the update itself.
                if ev.env.producer == crate::event::id::Producer::Main && name != "worklist" {
                    self.plan_calls_since_update = self.plan_calls_since_update.saturating_add(1);
                }
                if let Some(item) = self.item_mut(ev, ItemKind::ToolCall) {
                    item.tool_call_started.get_or_insert(ev.env.id);
                    item.tool_name = Some(name.clone());
                    item.args = args.clone();
                    item.call_id = call_id.clone();
                }
            }
            EventKind::ToolCallDelta { text } => {
                if let Some(item) = self.item_mut(ev, ItemKind::ToolCall) {
                    item.text.push_str(text);
                }
            }
            EventKind::ToolCallCompleted { ok, result } => {
                if let Some(item) = self.item_mut(ev, ItemKind::ToolCall) {
                    item.text.clear();
                    item.tool_result = Some(result.clone());
                    item.completed = true;
                    item.completed_at = Some(ev.env.ts);
                    item.ok = Some(*ok);
                    if let Some(tool_call) = ev.env.item {
                        self.publish_foreign_question_outcome(ev, tool_call);
                    }
                }
            }
            EventKind::ToolCallMeasured { timing } => {
                if let Some(item) = self.item_mut(ev, ItemKind::ToolCall) {
                    item.tool_timing = Some(*timing);
                }
            }
            EventKind::BackgroundTaskRequested {
                invocation,
                authority,
            } => {
                self.background_tasks
                    .entry(*invocation)
                    .or_insert_with(|| authority.clone());
                self.turns
                    .entry(ev.env.turn)
                    .or_default()
                    .background_tasks
                    .insert(*invocation);
            }
            EventKind::SubagentCompletionDelivered { invocation, text } => {
                if !self.background_tasks.contains_key(invocation)
                    || !self.subagents.iter().any(|event| matches!(event, SubagentEvent::Settled { invocation: found, .. } if found == invocation))
                {
                    return self.refuse(ev, RefusalReason::SubagentInvocationUnknown);
                }
                if !self.delivered_subagents.contains_key(invocation)
                    && let Some(id) = ev.env.item
                    && let Some(item) = self.item_mut(ev, ItemKind::HostContext)
                {
                    item.text = text.clone();
                    self.delivered_subagents.insert(*invocation, id);
                    if !self.stopped_background_tasks.contains(invocation) {
                        self.plan.continuation_completed = None;
                        if let Some(goal) = &mut self.goal {
                            goal.release_wait();
                        }
                    }
                }
            }
            EventKind::McpTaskResultDelivered { text, result } => {
                if ev.env.item.is_some_and(|id| !self.items.contains_key(&id))
                    && let Some(item) = self.item_mut(ev, ItemKind::HostContext)
                {
                    item.text = text.clone();
                    item.tool_result = result.clone();
                    self.plan.continuation_completed = None;
                    if let Some(goal) = &mut self.goal {
                        goal.release_wait();
                    }
                }
            }
            EventKind::HostContextAppended { text, instruction } => {
                if let Some(item) = self.item_mut(ev, ItemKind::HostContext) {
                    item.text = text.clone();
                    item.host_instruction = *instruction;
                }
            }
            EventKind::DetachedExecStarted { id } => {
                self.detached_execs.entry(*id).or_insert(None);
                self.turns
                    .entry(ev.env.turn)
                    .or_default()
                    .background_execs
                    .insert(*id);
            }
            EventKind::DetachedExecOutput { output } => {
                let new_delivery = ev.env.item.is_some_and(|id| !self.items.contains_key(&id))
                    && (!output.lines.is_empty() || output.omitted > 0);
                let kept = self.monitored_lines.entry(output.id).or_default();
                kept.extend(output.lines.iter().map(|line| line.text.clone()));
                let excess = kept.len().saturating_sub(MONITORED_LINES_KEPT);
                kept.drain(..excess);
                if matches!(self.detached_execs.get(&output.id), Some(None))
                    && let Some(item) = self.item_mut(ev, ItemKind::DetachedExecNotification)
                {
                    item.text = output.model_text();
                    if new_delivery && !self.stopped_background_execs.contains(&output.id) {
                        self.plan.continuation_completed = None;
                        if let Some(goal) = &mut self.goal {
                            goal.release_wait();
                        }
                    }
                }
            }
            EventKind::DetachedExecSettled { snapshot } => {
                if let Some(entry @ None) = self.detached_execs.get_mut(&snapshot.id)
                    && snapshot.outcome.is_some()
                {
                    *entry = Some(snapshot.clone());
                    if !self.stopped_background_execs.contains(&snapshot.id) {
                        self.plan.continuation_completed = None;
                        if let Some(goal) = &mut self.goal {
                            goal.release_wait();
                        }
                    }
                    if let Some(item) = self.item_mut(ev, ItemKind::DetachedExecNotification) {
                        item.text = snapshot.model_text();
                    }
                }
            }
            EventKind::QuestionRequested { request, target } => {
                self.request_question(ev, request, target);
                if let QuestionTarget::ForeignContinuation { tool_call, .. } = target
                    && self
                        .pending_question
                        .as_ref()
                        .is_some_and(|q| q.request_event == ev.env.id)
                {
                    self.publish_foreign_question_outcome(ev, *tool_call);
                }
            }
            EventKind::QuestionMemberSettled { key, answer } => {
                if let Some(pending) = self.pending_question.as_mut()
                    && ev.env.item == Some(pending.item)
                    && ev.env.turn == pending.turn
                    && ev.env.parent == Some(pending.request_event)
                    && matches!(pending.target, QuestionTarget::ForeignContinuation { .. })
                    && let crate::question::QuestionMode::Round(round) = &mut pending.request.mode
                {
                    let _ = round.complete_member(key, answer.clone());
                }
            }
            EventKind::QuestionSettled { outcome } => self.settle_question(ev, outcome),
            EventKind::PermissionRequested { escalation, .. } => {
                self.permissions.push(PermissionEvent::Requested {
                    item: ev.env.item,
                    description: escalation.to_string(),
                });
            }
            EventKind::PermissionAmended { tool } => {
                self.permissions.push(PermissionEvent::Amended {
                    item: ev.env.item,
                    tool: tool.clone(),
                });
            }
            // `by` is not reduced. State answers "what is this session's
            // shape now"; who authorised a call is a fact about one decision,
            // it is already in the log verbatim, and nothing reads
            // `permissions` to ask. Keeping it here would put an `Authority`
            // inside the snapshot for no consumer.
            EventKind::PermissionDecided { allowed, .. } => {
                if let Some(allowed) = allowed {
                    self.permissions.push(PermissionEvent::Decided {
                        item: ev.env.item,
                        allowed: *allowed,
                    });
                }
            }
            EventKind::TaskProfileSelected { profile } => {
                if let Some(item) = ev.env.item
                    && self
                        .items
                        .get(&item)
                        .is_some_and(|item| item.tool_name.as_deref() == Some("task"))
                {
                    self.task_profiles.insert(item, profile.clone());
                }
            }
            EventKind::GenerationStarted {
                profile,
                attempt,
                role,
                snapshot,
                cache,
            } => {
                self.start(ev, attempt, *role);
                if self.generations.contains_key(&ev.env.id)
                    && let Some(profile) = profile
                {
                    self.execution_profile = Some(profile.clone());
                }
                if *role != GenerationRole::SkillReview && self.generations.contains_key(&ev.env.id)
                {
                    let learned = if *role == GenerationRole::Main {
                        self.cache_lifetime
                            .start(cache.as_ref(), *attempt, ev.env.ts)
                    } else {
                        // Mirrored child requests can refresh a shared lineage prefix
                        // even when their accounting record omits cache metadata.
                        self.cache_lifetime = Default::default();
                        if self
                            .prompt_cache
                            .as_ref()
                            .is_some_and(|cache| cache.estimate.is_some())
                        {
                            self.prompt_cache = None;
                        }
                        None
                    };
                    // A mirrored charge cannot retime an authoritative request TTL.
                    if *role != GenerationRole::Subagent || cache.is_some() {
                        self.prompt_cache = cache
                            .as_ref()
                            .and_then(|request| {
                                crate::usage::PromptCacheDeadline::observe(
                                    self.prompt_cache.as_ref(),
                                    request,
                                    ev.env.ts,
                                )
                            })
                            .or(learned);
                    }
                }
                if self.generations.contains_key(&ev.env.id)
                    && let Some(snapshot) = snapshot
                {
                    self.prompt_snapshot = Some(snapshot.clone());
                }
            }
            EventKind::FallbackDecision { .. } | EventKind::PermanentRootGrantPending { .. } => {}
            EventKind::SessionSelectionsSelected { selections } => {
                self.session_selections = Some(selections.clone());
            }
            EventKind::SandboxOwnerGranted { grant } => {
                if !self.owner_sandbox_grants.contains(grant) {
                    self.owner_sandbox_grants.push(grant.clone());
                }
            }
            EventKind::SessionRootGranted { root } => {
                if !self.session_roots.contains(root) {
                    self.session_roots.push(root.clone());
                }
            }
            EventKind::PermanentRootGranted { consent } => {
                if !self.permanent_root_consents.contains(consent) {
                    self.permanent_root_consents.push(consent.clone());
                }
            }
            EventKind::RootRevoked { path } => {
                self.session_roots.retain(|root| root.path() != path);
                self.owner_sandbox_grants
                    .retain(|grant| &grant.path != path);
                self.permanent_root_consents
                    .retain(|consent| consent.root.path() != path);
            }
            EventKind::ExecutionObserved { observation, .. } => {
                self.execution_observation = Some(observation.clone());
            }
            EventKind::ExecutionMeasured { .. } => {}
            EventKind::JudgeResponse { .. }
            | EventKind::SandboxResidualDecided { .. }
            | EventKind::ProviderLimitsObserved { .. } => {}
            EventKind::CostAnomaly { model, .. } => {
                self.cost_anomaly_models.insert(model.clone());
            }
            EventKind::AttemptSettled { attempt, outcome } => self.settle(ev, attempt, outcome),
            EventKind::UsageUpdated {
                usage,
                cost_delta,
                attempt,
            } => self.book(ev, *attempt, usage, cost_delta),
            EventKind::UsageCorrected {
                attempt,
                usage,
                cost_delta,
            } => self.correct(ev, attempt, usage, cost_delta),
            EventKind::ContextWindowUpdated {
                used_tokens,
                provenance,
                window,
            } => {
                // Replace, never add: occupancy is a level, and a compaction
                // makes it go down. The window replaces too — a session that
                // moved onto a fallback model moved onto its ceiling — but a
                // record that states none leaves the last stated one standing,
                // because "this build wrote no window" is not "the window went
                // away".
                self.context_prev_measured_seq = self.context_measured_seq;
                self.context_measured_seq = ev.env.seq;
                self.context = ContextWindow {
                    used_tokens: Some(*used_tokens),
                    provenance: Some(*provenance),
                    window: window.or(self.context.window),
                };
            }
            EventKind::TurnCompleted { ok, exit_reason } => {
                match wake_scope(self.turns.get(&ev.env.turn), *exit_reason) {
                    WakeScope::AllOwned => {
                        self.stopped_background_execs
                            .extend(self.detached_execs.keys());
                        self.stopped_background_tasks
                            .extend(self.background_tasks.keys());
                    }
                    WakeScope::Turn(turn) => {
                        self.stopped_background_execs.extend(&turn.background_execs);
                        self.stopped_background_tasks.extend(&turn.background_tasks);
                    }
                    WakeScope::None => {}
                }
                self.last_turn_completed_at = Some(ev.env.ts);
                self.complete_turn(ev.env.turn, *ok, *exit_reason);
                if matches!(
                    exit_reason,
                    ExitReason::Cancelled(crate::event::domain::CancelCause::User)
                ) {
                    self.turns.entry(ev.env.turn).or_default().interrupted_at = Some(ev.env.seq);
                }
            }
            EventKind::CompactionSeeded {
                source,
                source_seq,
                prompt_revision,
                checkpoint,
                latest_user_request,
                earlier_user_requests,
                constraints,
            } => {
                self.constraints = constraints.clone();
                self.prompt_snapshot = None;
                self.lineage = Some(SessionLineage::Compaction {
                    source: *source,
                    source_seq: *source_seq,
                    prompt_revision: *prompt_revision,
                });
                let checkpoint_constraints = self.constraints.clone();
                if let Some(item) = self.item_mut(ev, ItemKind::ContextCheckpoint) {
                    item.checkpoint_constraints = checkpoint_constraints;
                    item.text = checkpoint.clone();
                    item.latest_user_request = latest_user_request.clone();
                    item.earlier_user_requests = earlier_user_requests.clone();
                    item.completed = true;
                    item.ok = Some(true);
                }
                self.summary = Some(synopsis_excerpt(checkpoint, 300));
            }
            EventKind::ContextCompacted {
                request_id,
                checkpoint,
                latest_user_request,
                earlier_user_requests,
                cooldown,
                ..
            } => {
                self.last_compaction_request = Some(*request_id);
                self.prompt_snapshot = None;
                self.context = ContextWindow::default();
                self.context_measured_seq = ev.env.seq;
                self.context_prev_measured_seq = ev.env.seq;
                self.prompt_cache = None;
                self.context_request = None;
                if let Some(turns) = cooldown {
                    self.context_cooldown = *turns;
                }
                let checkpoint_constraints = self.constraints.clone();
                if let Some(item) = self.item_mut(ev, ItemKind::ContextCheckpoint) {
                    item.checkpoint_constraints = checkpoint_constraints;
                    item.text = checkpoint.clone();
                    item.latest_user_request = latest_user_request.clone();
                    item.earlier_user_requests = earlier_user_requests.clone();
                    item.completed = true;
                    item.ok = Some(true);
                }
                self.summary = Some(synopsis_excerpt(checkpoint, 300));
            }
            EventKind::Compacted { summary } => {
                self.prompt_snapshot = None;
                self.summary = Some(synopsis_excerpt(summary, 300));
                self.compactions.push(summary.clone());
            }
            EventKind::Forked {
                source,
                at_seq,
                snapshot,
                neutral,
            } => {
                self.prompt_snapshot = snapshot.clone();
                self.lineage = Some(SessionLineage::Fork {
                    source: *source,
                    at_seq: *at_seq,
                    neutral: *neutral,
                });
                self.forks.push(ForkRecord {
                    source: *source,
                    at_seq: *at_seq,
                });
            }
            EventKind::HookCatalogueAdmitted { descriptors } => {
                self.hook_catalogue = descriptors.clone();
            }
            EventKind::HookLifecycleReached {
                occurrence,
                subject,
                plan,
            } => self.reach_hook(ev, occurrence, *subject, plan),
            EventKind::HookInvocationStarted { .. } => self.start_hook(ev),
            EventKind::HookInvocationSettled {
                occurrence,
                hook,
                invocation,
                result,
            } => self.settle_hook(ev, *occurrence, *hook, *invocation, result),
            EventKind::SubagentRequested {
                invocation,
                task,
                selections,
            } => self.request_subagent(ev, *invocation, task, selections),
            EventKind::SubagentSpawned { invocation, child } => {
                self.spawn_subagent(ev, *invocation, *child);
            }
            EventKind::SubagentSettled {
                invocation,
                child,
                terminal,
            } => {
                self.settle_subagent(ev, *invocation, *child, terminal);
            }
            EventKind::SkillCatalogueAdmitted {
                generation,
                descriptors,
            } => {
                self.skill_catalogue_generation = Some(*generation);
                self.skill_catalogue = descriptors.clone();
            }
            EventKind::SkillInstructionAdmitted {
                invocation,
                skill,
                catalogue_generation,
                source,
                location,
                source_digest,
                admission,
                rendered,
                model,
                effort,
            } => self
                .skill_events
                .push(SkillEvent::Instruction(Box::new(SkillInstructionEvent {
                    seq: ev.env.seq,
                    event: ev.env.id,
                    turn: ev.env.turn,
                    item: ev.env.item,
                    parent: ev.env.parent,
                    invocation: *invocation,
                    skill: *skill,
                    catalogue_generation: *catalogue_generation,
                    source: *source,
                    location: location.clone(),
                    source_digest: *source_digest,
                    admission: admission.clone(),
                    rendered: rendered.clone(),
                    model: model.clone(),
                    effort: effort.clone(),
                }))),
            EventKind::SkillResourceAdmitted {
                invocation,
                skill,
                location,
                content,
            } => self.skill_events.push(SkillEvent::Resource {
                invocation: *invocation,
                skill: *skill,
                location: location.clone(),
                content: content.clone(),
            }),
            EventKind::Error { message, .. } => {
                self.errors.push(message.clone());
                if !matches!(ev.env.producer, crate::event::id::Producer::Hook(_)) {
                    self.non_hook_errors.push(message.clone());
                }
            }
        }
    }

    fn request_question(
        &mut self,
        ev: &DomainEvent,
        request: &crate::question::QuestionRequest,
        target: &crate::question::QuestionTarget,
    ) {
        let Some(item) = ev.env.item else {
            return;
        };
        if request.validate().is_err()
            || (matches!(request.mode, crate::question::QuestionMode::Round(_))
                && matches!(target, QuestionTarget::ModelTool { .. }))
            || target.validate().is_err()
            || self.pending_question.is_some()
            || self.settled_questions.contains_key(&item)
        {
            return;
        }
        self.turns.entry(ev.env.turn).or_default();
        let _ = self.item_mut(ev, ItemKind::Question);
        self.pending_question = Some(PendingQuestion {
            item,
            turn: ev.env.turn,
            request_event: ev.env.id,
            target: target.clone(),
            request: request.clone(),
        });
    }

    fn settle_question(&mut self, ev: &DomainEvent, outcome: &crate::question::QuestionOutcome) {
        let Some(item) = ev.env.item else {
            return;
        };
        let Some(pending) = self.pending_question.as_ref() else {
            return;
        };
        let valid = pending.item == item
            && pending.turn == ev.env.turn
            && ev.env.parent == Some(pending.request_event)
            && match outcome {
                QuestionOutcome::Answered(answer) => answer.validate_for(&pending.request).is_ok(),
                QuestionOutcome::Declined | QuestionOutcome::Cancelled => true,
                // `Unavailable` is a host result, never a settlement:
                // it is exactly the state in which the request stays pending.
                QuestionOutcome::Unavailable | QuestionOutcome::MemberCompleted { .. } => false,
            };
        if valid && let Some(pending) = self.pending_question.take() {
            if let Some(question) = self.items.get_mut(&item) {
                question.completed = true;
                question.ok = Some(matches!(outcome, QuestionOutcome::Answered(_)));
            }
            if matches!(pending.target, QuestionTarget::ForeignContinuation { .. }) {
                self.foreign_question_settlements.insert(ev.env.id, item);
            }
            self.settled_questions.insert(
                item,
                SettledQuestion {
                    pending,
                    settlement_event: ev.env.id,
                    outcome: outcome.clone(),
                },
            );
        }
    }

    fn release_actionable_wait(&mut self) {
        if let Some(goal) = &mut self.goal
            && goal.state == GoalState::Active
            && goal.waiting_on.is_some()
            && !goal.automatic_work_paused
            && goal.check_stop.is_none()
            && self
                .plan
                .has_independent_work(|id| self.recorded_task_rows.contains(id))
        {
            goal.release_wait_for_input();
        }
    }

    fn transition_goal(
        &mut self,
        ev: &DomainEvent,
        id: &crate::event::id::GoalId,
        transition: &GoalTransition,
    ) {
        let Some(goal) = self.goal.as_mut().filter(|goal| goal.id == *id) else {
            return;
        };
        if goal.admits(transition).is_err() {
            return;
        }
        match transition {
            GoalTransition::Cancelled { cancelled_by } => {
                goal.automatic_work_paused = *cancelled_by == crate::goal::GoalOwner::Operator;
                goal.state = GoalState::Cancelled;
                goal.release_wait();
                goal.check_stop = Some("goal cancelled".into());
            }
            GoalTransition::AllowanceExtended { turns } => {
                // admits checked the positive increment and overflow before replay.
                goal.continuation_budget = Some(
                    goal.continuation_budget
                        .unwrap_or(20) // Historical extension before the first goal check.
                        + turns,
                );
                goal.check_stop = None;
                // An explicit operator grant is not undone by an idle reply.
                goal.released_wait = None;
            }
            GoalTransition::Waiting { reason } => {
                goal.release_wait();
                goal.waiting_on = Some(reason.clone());
                goal.check_stop = None;
                // Older journals could accept a wait with ready work already present.
                self.release_actionable_wait();
            }
            GoalTransition::Blocked { reason } => {
                goal.release_wait();
                goal.state = GoalState::Blocked;
                goal.check_stop = None;
                goal.blocker_reason = Some(reason.clone());
            }
            GoalTransition::BlockerObserved { reason } => {
                goal.observe_blocker(ev.env.turn, reason);
            }
            GoalTransition::Achieved {
                attested_by,
                evidence,
            } => {
                goal.state = GoalState::Achieved;
                goal.release_wait();
                goal.check_stop = None;
                goal.achieved_by = Some(*attested_by);
                goal.achievement_evidence = evidence.clone();
            }
        }
    }

    fn request_subagent(
        &mut self,
        ev: &DomainEvent,
        invocation: SubagentInvocationId,
        task: &BlobRef,
        selections: &RunSelections,
    ) {
        if self.subagents.iter().any(|event| match event {
            SubagentEvent::Requested {
                invocation: existing,
                ..
            }
            | SubagentEvent::Spawned {
                invocation: existing,
                ..
            }
            | SubagentEvent::Settled {
                invocation: existing,
                ..
            } => *existing == invocation,
        }) {
            return self.refuse(ev, RefusalReason::SubagentAlreadyRequested);
        }
        self.subagents.push(SubagentEvent::Requested {
            invocation,
            task: task.clone(),
            selections: Box::new(selections.clone()),
        });
    }

    fn spawn_subagent(&mut self, ev: &DomainEvent, invocation: SubagentInvocationId, child: RunId) {
        let requested = self.subagents.iter().any(|event| {
            matches!(event, SubagentEvent::Requested { invocation: existing, .. } if *existing == invocation)
        });
        if !requested {
            return self.refuse(ev, RefusalReason::SubagentInvocationUnknown);
        }
        if self.subagents.iter().any(|event| {
            matches!(event, SubagentEvent::Spawned { invocation: existing, .. } if *existing == invocation)
        }) {
            return self.refuse(ev, RefusalReason::SubagentAlreadySpawned);
        }
        if self.subagents.iter().any(|event| {
            matches!(event, SubagentEvent::Settled { invocation: existing, .. } if *existing == invocation)
        }) {
            return self.refuse(ev, RefusalReason::SubagentAlreadySettled);
        }
        if self.subagents.iter().any(|event| {
            matches!(event, SubagentEvent::Spawned { child: existing, .. } if *existing == child)
        }) {
            return self.refuse(ev, RefusalReason::SubagentChildMismatch);
        }
        self.subagents
            .push(SubagentEvent::Spawned { invocation, child });
    }

    fn settle_subagent(
        &mut self,
        ev: &DomainEvent,
        invocation: SubagentInvocationId,
        child: Option<RunId>,
        terminal: &SubagentTerminal,
    ) {
        let requested = self.subagents.iter().any(|event| {
            matches!(event, SubagentEvent::Requested { invocation: existing, .. } if *existing == invocation)
        });
        if !requested {
            return self.refuse(ev, RefusalReason::SubagentInvocationUnknown);
        }
        if self.subagents.iter().any(|event| {
            matches!(event, SubagentEvent::Settled { invocation: existing, .. } if *existing == invocation)
        }) {
            return self.refuse(ev, RefusalReason::SubagentAlreadySettled);
        }
        let spawned = self.subagents.iter().find_map(|event| match event {
            SubagentEvent::Spawned {
                invocation: existing,
                child,
            } if *existing == invocation => Some(*child),
            _ => None,
        });
        let valid = match terminal {
            SubagentTerminal::Refused { .. } => spawned.is_none() && child.is_none(),
            SubagentTerminal::Failed { settlement } => {
                !matches!(settlement, crate::run::RunSettlement::Completed)
                    && spawned.is_some()
                    && spawned == child
            }
            SubagentTerminal::Returned { .. } | SubagentTerminal::ReturnBlocked { .. } => {
                spawned.is_some() && spawned == child
            }
        };
        if !valid {
            return self.refuse(ev, RefusalReason::SubagentTerminalMismatch);
        }
        self.subagents.push(SubagentEvent::Settled {
            invocation,
            child,
            terminal: terminal.clone(),
        });
    }

    fn reach_hook(
        &mut self,
        ev: &DomainEvent,
        key: &HookOccurrenceKey,
        subject: HookSubject,
        plan: &HookPlan,
    ) {
        if !ev.env.producer.may_trigger_hooks() {
            return self.refuse(ev, RefusalReason::RecursiveHookInvocation);
        }
        if self.hook_occurrence(key).is_some() {
            return self.refuse(ev, RefusalReason::HookOccurrenceAlreadyReached);
        }
        if !hook_subject_matches_envelope(subject, ev.env.turn, ev.env.item) {
            return self.refuse(ev, RefusalReason::HookSubjectMismatch);
        }
        if let Err(reason) = hook_owner_matches_envelope(self, key, subject, ev) {
            return self.refuse(ev, reason);
        }
        if let HookOccurrenceOwner::Subagent { invocation } = key.owner()
            && !self.subagents.iter().any(|event| {
                matches!(
                    event,
                    SubagentEvent::Spawned {
                        invocation: existing,
                        ..
                    } if existing == invocation
                )
            })
        {
            return self.refuse(ev, RefusalReason::HookOccurrenceUnknown);
        }
        let catalogue = self.hook_catalogue.as_slice();
        let mut last_position = None;
        for entry in plan.as_slice() {
            let Some(position) = catalogue.iter().position(|descriptor| {
                descriptor.id() == entry.hook() && descriptor.activation() == entry.activation()
            }) else {
                return self.refuse(ev, RefusalReason::HookOccurrencePlanMismatch);
            };
            if last_position.is_some_and(|last| position <= last) {
                return self.refuse(ev, RefusalReason::HookOccurrencePlanMismatch);
            }
            last_position = Some(position);
        }
        self.hook_occurrences.push(ReachedHookOccurrence {
            event: ev.env.id,
            key: key.clone(),
            subject,
            plan: plan.clone(),
            producer: ev.env.producer.clone(),
            turn: ev.env.turn,
            item: ev.env.item,
            starts: Vec::new(),
        });
    }

    fn start_hook(&mut self, ev: &DomainEvent) {
        let EventKind::HookInvocationStarted {
            occurrence,
            hook,
            invocation,
            lifecycle,
            subject,
            activation,
        } = &ev.kind
        else {
            unreachable!("start_hook is called only for HookInvocationStarted")
        };
        let (occurrence, hook, invocation, lifecycle, subject, activation) = (
            *occurrence,
            *hook,
            *invocation,
            *lifecycle,
            *subject,
            *activation,
        );
        if self.settled_hooks.contains(&invocation) {
            return self.refuse(ev, RefusalReason::HookInvocationAlreadySettled);
        }
        if self.live_hooks.contains_key(&invocation) {
            return self.refuse(ev, RefusalReason::HookInvocationAlreadyStarted);
        }
        let Some(position) = self
            .hook_occurrences
            .iter()
            .position(|reached| reached.event == occurrence)
        else {
            return self.refuse(ev, RefusalReason::HookOccurrenceUnknown);
        };
        let reached = &self.hook_occurrences[position];
        let settled_count = self
            .hook_settlements
            .iter()
            .filter(|settlement| settlement.occurrence == occurrence)
            .count();
        if reached.starts.len() != settled_count {
            return self.refuse(ev, RefusalReason::HookOccurrenceOrderMismatch);
        }
        if ev.env.parent != Some(reached.event) {
            return self.refuse(ev, RefusalReason::HookOccurrenceParentMismatch);
        }
        if ev.env.producer != reached.producer {
            return self.refuse(ev, RefusalReason::HookOccurrenceProducerMismatch);
        }
        if lifecycle != reached.key.lifecycle()
            || subject != reached.subject
            || ev.env.turn != reached.turn
            || ev.env.item != reached.item
        {
            return self.refuse(ev, RefusalReason::HookInvocationOccurrenceMismatch);
        }
        let planned = reached.plan.as_slice().get(reached.starts.len());
        if planned
            .is_none_or(|planned| planned.hook() != hook || planned.activation() != activation)
        {
            return self.refuse(ev, RefusalReason::HookOccurrenceOrderMismatch);
        }
        self.hook_occurrences[position]
            .starts
            .push(HookOccurrenceStart {
                event: ev.env.id,
                hook,
                invocation,
                activation,
            });
        self.live_hooks.insert(
            invocation,
            LiveHookInvocation {
                occurrence,
                start: ev.env.id,
                hook,
                lifecycle,
                subject,
                activation,
                turn: ev.env.turn,
                item: ev.env.item,
            },
        );
    }

    fn settle_hook(
        &mut self,
        ev: &DomainEvent,
        occurrence: EventId,
        hook: HookId,
        invocation: HookInvocationId,
        result: &HookResult,
    ) {
        if self.settled_hooks.contains(&invocation) {
            return self.refuse(ev, RefusalReason::HookInvocationAlreadySettled);
        }
        let Some(live) = self.live_hooks.get(&invocation).cloned() else {
            return self.refuse(ev, RefusalReason::HookInvocationUnknown);
        };
        if occurrence != live.occurrence {
            return self.refuse(ev, RefusalReason::HookInvocationOccurrenceMismatch);
        }
        if hook != live.hook {
            return self.refuse(ev, RefusalReason::HookInvocationHookMismatch);
        }
        if ev.env.turn != live.turn {
            return self.refuse(ev, RefusalReason::HookInvocationTurnMismatch);
        }
        if ev.env.item != live.item {
            return self.refuse(ev, RefusalReason::HookInvocationItemMismatch);
        }
        if ev.env.parent != Some(live.start) {
            return self.refuse(ev, RefusalReason::HookInvocationParentMismatch);
        }
        if ev.env.producer != Producer::Hook(live.hook) {
            return self.refuse(ev, RefusalReason::HookProducerMismatch);
        }
        if result
            .feedback()
            .is_some_and(|feedback| feedback.hook() != live.hook)
        {
            return self.refuse(ev, RefusalReason::HookFeedbackSourceMismatch);
        }
        if let HookResult::Outcome { outcome } = result {
            if outcome.decision() == HookDecision::Block && live.lifecycle.phase().is_observer() {
                return self.refuse(ev, RefusalReason::HookBlockAtObserver);
            }
            if outcome.decision() == HookDecision::RequestEscalation
                && live.lifecycle != HookLifecycle::PreToolUse
            {
                return self.refuse(ev, RefusalReason::HookEscalationOutsidePreToolUse);
            }
        }

        self.live_hooks.remove(&invocation);
        self.settled_hooks.insert(invocation);
        self.hook_settlements.push(HookSettlement {
            event: ev.env.id,
            occurrence,
            hook,
            invocation,
            result: result.clone(),
            turn: ev.env.turn,
            item: ev.env.item,
        });
    }

    /// Decline an event's effect, recording why. See [`RefusalReason`].
    fn refuse(&mut self, ev: &DomainEvent, reason: RefusalReason) {
        tracing::debug!(
            event_id = ?ev.env.id,
            kind = ev.kind.name(),
            ?reason,
            "reducer refused an event's effect"
        );
        self.refusals.push(Refusal {
            event: ev.env.id,
            reason,
        });
    }

    /// Open an attempt's lifecycle.
    ///
    /// Starting an attempt id twice is refused rather than reopening it: an
    /// `AttemptId` is minted once per journey to the wire, so a second start
    /// is a replayed or forged record, and reopening a settled attempt would
    /// let its finalised contribution start accumulating again.
    fn start(&mut self, ev: &DomainEvent, attempt: &AttemptRef, role: GenerationRole) {
        if self.settled_attempts.contains_key(&attempt.attempt()) {
            return self.refuse(ev, RefusalReason::AlreadySettled);
        }
        if self.live_attempts.contains_key(&attempt.attempt()) {
            return self.refuse(ev, RefusalReason::AlreadyStarted);
        }
        self.live_attempts.insert(
            attempt.attempt(),
            LiveAttempt {
                generation: attempt.generation(),
                role,
                started_at: ev.env.ts,
            },
        );
        // Recorded only once the start stands, and kept after it settles: an
        // item may name this event as its parent at any point in the log.
        self.generations.insert(ev.env.id, *attempt);
    }

    /// Book one usage observation against the ledger.
    fn book(&mut self, ev: &DomainEvent, attempt: AttemptRef, usage: &Usage, cost: &CostDelta) {
        let id = attempt.attempt();
        if self.settled_attempts.contains_key(&id) {
            // Past settlement the figures are final. A later revision is a
            // `UsageCorrected`, which replaces; letting a stray `UsageUpdated`
            // add to a settled attempt is exactly the double count this
            // contract exists to prevent.
            return self.refuse(ev, RefusalReason::AlreadySettled);
        }
        let Some(live) = self.live_attempts.get(&id).copied() else {
            return self.refuse(ev, RefusalReason::UnknownAttempt);
        };
        if live.generation != attempt.generation() {
            return self.refuse(ev, RefusalReason::GenerationMismatch);
        }
        self.push_charge(
            ChargeAttribution::Generation {
                attempt,
                role: live.role,
                started_at: live.started_at,
            },
            *usage,
            cost.clone(),
        );
    }

    /// Close an attempt's lifecycle, finalising whatever it booked.
    fn settle(&mut self, ev: &DomainEvent, attempt: &AttemptRef, outcome: &Outcome) {
        let id = attempt.attempt();
        if self.settled_attempts.contains_key(&id) {
            return self.refuse(ev, RefusalReason::AlreadySettled);
        }
        let Some(live) = self.live_attempts.get(&id).copied() else {
            return self.refuse(ev, RefusalReason::UnknownAttempt);
        };
        if live.generation != attempt.generation() {
            // Left live on purpose: a settlement naming the wrong generation
            // says nothing about the attempt that really is in flight, so
            // closing it on that evidence would strand the real one.
            return self.refuse(ev, RefusalReason::GenerationMismatch);
        }
        self.live_attempts.remove(&id);
        self.settled_attempts.insert(id, attempt.generation());

        // Evidence, not a booking: the provider's own report is checked
        // against what was booked, and a disagreement is recorded without
        // rewriting figures a real budget gate was already charged for.
        let booked = self.booked_usage(id);
        let reported = match outcome.usage() {
            UsageReport::Reported(usage) => Some(usage),
            // A missing provider report is represented by one zero-token
            // bookkeeping entry. The cost retains whether that absence was a
            // definitely-unsent zero or an unknown possibly-sent charge.
            UsageReport::Missing if booked == Some(Usage::IDENTITY) => booked,
            UsageReport::Missing => None,
        };
        if booked != reported {
            self.refuse(ev, RefusalReason::UsageDisagreesWithSettlement);
        }
        if self.cache_lifetime.tracks(*attempt) {
            self.prompt_cache =
                self.cache_lifetime
                    .settle(*attempt, outcome, ev.env.ts, booked == reported);
        }
    }

    /// Replace one settled attempt's contribution with a revised figure.
    ///
    /// Every entry that attempt booked collapses into one: the first keeps
    /// its position in the ledger, because a correction revises where the
    /// spend happened rather than moving it to the end, and order decides
    /// both the settlement currency and which `Unknown` reason is kept.
    fn correct(&mut self, ev: &DomainEvent, attempt: &AttemptRef, usage: &Usage, cost: &CostDelta) {
        let id = attempt.attempt();
        if self.live_attempts.contains_key(&id) {
            // Still accumulating. "Replace" and "accumulate" racing for the
            // same figures is a total nobody can reproduce.
            return self.refuse(ev, RefusalReason::NotSettled);
        }
        let Some(generation) = self.settled_attempts.get(&id).copied() else {
            return self.refuse(ev, RefusalReason::UnknownAttempt);
        };
        if generation != attempt.generation() {
            return self.refuse(ev, RefusalReason::GenerationMismatch);
        }
        let booked: Vec<usize> = self.charge_positions(id).collect();
        let Some(&first) = booked.first() else {
            // Settled without booking anything. There is no contribution to
            // replace, and inventing one would let a correction conjure spend
            // out of nothing.
            return self.refuse(ev, RefusalReason::UnknownAttempt);
        };
        // A corrected usage report cannot leave empirical hit/loss evidence intact.
        self.cache_lifetime = crate::usage::CacheLifetimeLearning::default();
        if self
            .prompt_cache
            .as_ref()
            .is_some_and(|cache| cache.estimate.is_some())
        {
            self.prompt_cache = None;
        }
        self.charges[first].usage = *usage;
        self.charges[first].cost = cost.clone();
        for &at in booked[1..].iter().rev() {
            self.charges.remove(at);
        }
        self.refold();
    }

    /// Where `id`'s contributions sit in the ledger, in order.
    fn charge_positions(&self, id: AttemptId) -> impl Iterator<Item = usize> + '_ {
        self.charges
            .iter()
            .enumerate()
            .filter(move |(_, charge)| {
                matches!(
                    charge.attribution,
                    ChargeAttribution::Generation { attempt, .. }
                        if attempt.attempt() == id
                )
            })
            .map(|(at, _)| at)
    }

    /// Everything booked against `id`, or `None` if it booked nothing.
    fn booked_usage(&self, id: AttemptId) -> Option<Usage> {
        let mut total: Option<Usage> = None;
        for at in self.charge_positions(id) {
            total
                .get_or_insert(Usage::IDENTITY)
                .add(&self.charges[at].usage);
        }
        total
    }

    /// Append a contribution and fold it into the totals.
    ///
    /// Incremental, not a refold: appending at the end *is* the fold's next
    /// step, so the running totals stay exactly what a full pass would
    /// produce, and the ordinary path stays O(1). Only [`Self::correct`],
    /// which changes an entry that is not at the end, has to pay for a pass.
    fn push_charge(&mut self, attribution: ChargeAttribution, usage: Usage, cost: CostDelta) {
        self.usage.add(&usage);
        self.cost.add_delta(&cost);
        self.charges.push(Charge {
            attribution,
            usage,
            cost,
        });
    }

    /// Recompute the session totals from the ledger, in order.
    ///
    /// A full pass, not an adjustment. Subtraction is not available and would
    /// not be enough if it were: an `Unknown` contribution poisons the total
    /// and nobody knows how big it was, so the only way to clear one is to
    /// fold the ledger again without it. That is also the correction that
    /// matters most in practice — a provider that reported no usage, priced
    /// properly an hour later.
    ///
    /// O(n) per correction, and a log crafted to be all corrections replays
    /// in O(n²). See `POTENTIALS.md`.
    fn refold(&mut self) {
        let mut usage = Usage::IDENTITY;
        let mut cost = CumulativeCost::default();
        for charge in &self.charges {
            usage.add(&charge.usage);
            cost.add_delta(&charge.cost);
        }
        self.usage = usage;
        self.cost = cost;
    }

    /// The item this event names, creating it as `kind` if it is new.
    ///
    /// `None` when the envelope carries no item id — a degenerate but valid
    /// input that `apply` must not panic on.
    ///
    /// `kind` applies only on creation. A later event of a different kind
    /// against the same id does not re-author the item: `apply` is total and
    /// has to survive a hostile or torn log, and silently changing an item's
    /// author mid-stream is worse than keeping the first claim.
    ///
    /// [`ItemState::generation`] is resolved here and follows the same rule
    /// for the same reason: the first event that attributes the item is the
    /// one believed, so a later event naming a different generation as its
    /// parent cannot move an item into another turn.
    fn item_mut(&mut self, ev: &DomainEvent, kind: ItemKind) -> Option<&mut ItemState> {
        let item_id = ev.env.item?;
        let generation = ev
            .env
            .parent
            .and_then(|parent| self.generations.get(&parent).copied());
        let item = self
            .items
            .entry(item_id)
            .or_insert_with(|| ItemState::new(ev.env.turn, ev.env.seq, kind));
        if item.generation.is_none() {
            item.generation = generation;
        }
        Some(item)
    }
}

/// A UTF-8 byte ceiling bounds tokenizer output without depending on a model.
fn synopsis_excerpt(text: &str, max_bytes: usize) -> String {
    let plain = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut excerpt = String::new();
    for character in plain.chars() {
        if excerpt.len() + character.len_utf8() > max_bytes {
            break;
        }
        excerpt.push(character);
    }
    excerpt
}

fn hook_subject_matches_envelope(subject: HookSubject, turn: TurnId, item: Option<ItemId>) -> bool {
    match subject {
        HookSubject::Session => item.is_none(),
        HookSubject::Turn { turn: subject_turn } => subject_turn == turn && item.is_none(),
        HookSubject::Item { item: subject_item } => item == Some(subject_item),
    }
}

fn hook_owner_matches_envelope(
    state: &SessionState,
    key: &HookOccurrenceKey,
    subject: HookSubject,
    ev: &DomainEvent,
) -> Result<(), RefusalReason> {
    match key.owner() {
        HookOccurrenceOwner::Event { event } => (ev.env.parent == Some(*event))
            .then_some(())
            .ok_or(RefusalReason::HookSubjectMismatch),
        HookOccurrenceOwner::Item { item } => (ev.env.item == Some(*item)
            && subject == HookSubject::Item { item: *item })
        .then_some(())
        .ok_or(RefusalReason::HookSubjectMismatch),
        HookOccurrenceOwner::Session { .. } | HookOccurrenceOwner::Request { .. } => ev
            .env
            .item
            .is_none()
            .then_some(())
            .ok_or(RefusalReason::HookSubjectMismatch),
        HookOccurrenceOwner::Continuation { id } => {
            let HookSubject::Item { item } = subject else {
                return Err(RefusalReason::HookSubjectMismatch);
            };
            match key.lifecycle() {
                HookLifecycle::Elicitation => {
                    let Some(tool) = state.items.get(&item) else {
                        return Err(RefusalReason::HookSubjectMismatch);
                    };
                    if tool.kind != ItemKind::ToolCall {
                        return Err(RefusalReason::HookSubjectMismatch);
                    }
                    match tool.tool_call_started {
                        Some(started) if ev.env.parent == Some(started) => Ok(()),
                        Some(_) | None => Err(RefusalReason::HookOccurrenceParentMismatch),
                    }
                }
                HookLifecycle::ElicitationResult => ev
                    .env
                    .parent
                    .filter(|settlement| {
                        state.owns_foreign_continuation_settlement(
                            id,
                            ev.env.turn,
                            item,
                            *settlement,
                        )
                    })
                    .map(|_| ())
                    .ok_or(RefusalReason::HookOccurrenceParentMismatch),
                _ => Err(RefusalReason::HookSubjectMismatch),
            }
        }
        HookOccurrenceOwner::Generation { .. } | HookOccurrenceOwner::Subagent { .. } => Ok(()),
    }
}
/// Delivered monitor lines kept per process for completion de-duplication.
const MONITORED_LINES_KEPT: usize = 200;
