//! `PublicEvent`: the privacy-filtered, compatibility-governed projection of
//! the internal event log.
//!
//! See `ARCHITECTURE.md`  (four serialisations, one semantic model) and
//! `CLI.md` . A new internal event never becomes public automatically.

mod child;
pub mod transcript;
pub use child::{ChildIdentity, ChildOutcome, ChildPhase, project_child_lifecycle};

use serde::{Deserialize, Serialize};

use crate::budget::{Ledger, Metering};
use crate::cost::{CostDelta, Money, RateSource};
use crate::event::domain::{
    DomainEvent, EventKind, ExitReason, FallbackDecision, OccupancyProvenance,
};
use crate::event::id::{ItemId, Seq, SessionId, TurnId};
use crate::generator::types::ErrorKind;
use crate::question::{QuestionMode, QuestionOption, QuestionRequest, QuestionTarget};
use crate::state::Usage;

/// The current `PublicEvent` schema version, carried in `SessionStarted`'s
/// `v` field. `CLI.md` : "the schema is versioned in the header and
/// published".
///
/// **Incremented when the shape moves, not when the branch merges.** This
/// went 5 → 6 for two changes that ship together: `UsageUpdated`'s
/// `usage_delta`, which embeds [`Usage`] and so gained
/// `cache_write_extended_tokens` and `reasoning_tokens`, and
/// [`PublicEvent::Error`]'s new `kind`. One increment covers both because 6
/// describes a shape, not a changeset, and no consumer ever saw a 6 without
/// the second half. A version left behind is a claim a consumer acts on; a
/// version raised early is only an integer pending confirmation, and the two
/// are not equally wrong.
///
/// Version 7 adds the public question item and its structured report. The
/// durable codec stays at 7 because new event variants are additive.
/// Version 9 adds the closed question target to the public report. Version 10
/// adds the sanitized fallback decision event. Version 11 adds the live
/// provider retry status. Version 13 adds the optional CLI goal outcome report.
/// Version 14 adds the live provider retry dispatch transition.
/// Version 15 adds authoritative durable plan operations.
/// Version 16 adds transient child activity, keyed by its parent task item.
///
/// **The integer is re-derived at merge, never carried from here.** Three
/// branches move this constant — metering, permissions and this one — so the
/// number above is arithmetic on the base this branch forked from, not a
/// measurement of the merged tree. At merge: read the constant on the merge
/// base and add one. A value that is not what you expect means another branch
/// moved it too, and is a reason to stop and look rather than to overwrite.
// Version 17 adds the durable cost anomaly notice.
// Version 18 adds the closed pricing-source cause to cost anomalies.
// Version 19 adds typed child lifecycle identity and outcome.
// Version 20 adds the headless compaction lineage event.
// Version 21 adds worklist suspension causes and host-owned seed history.
// Version 22 adds the live expired-login event and the `AuthExpired` exit.
// Version 23 adds the transient provider reasoning-drop notice.
pub const PUBLIC_EVENT_VERSION: u32 = 23;

/// Shared diagnostic for interactive and headless surfaces.
pub fn reasoning_dropped_message(count: usize, reason: &str) -> String {
    let blocks = if count == 1 { "block" } else { "blocks" };
    format!("Provider dropped {count} reasoning {blocks} ({reason}).")
}

/// Shared warning text for terminal and ACP projections of the same notice.
pub fn cost_anomaly_message(
    model: &str,
    estimated_upper_bound: Option<&Money>,
    cause: Option<crate::cost::PricingUnavailable>,
) -> String {
    let detail = match estimated_upper_bound {
        Some(bound) => format!(
            "the reserved upper bound of {} {} counts against any configured cap; actual cost remains unknown",
            bound.amount, bound.currency
        ),
        None => "no usable price is available; any configured cap cannot cover this unpriced spend"
            .to_owned(),
    };
    let cause = cause
        .map(|cause| format!(" Price source: {cause}."))
        .unwrap_or_default();
    format!("Cost anomaly for {model}: {detail}.{cause} Continuing.")
}

/// The structured question payload shared by JSON completion and public
/// event projections. `id` is the `QuestionRequested` envelope item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionReport {
    pub id: ItemId,
    pub target: QuestionTarget,
    pub prompt: String,
    pub mode: QuestionMode,
    pub options: Vec<QuestionOption>,
    pub free_text: bool,
}

impl QuestionReport {
    pub fn from_request(id: ItemId, target: &QuestionTarget, request: &QuestionRequest) -> Self {
        Self {
            id,
            target: target.clone(),
            prompt: if matches!(request.mode, QuestionMode::Round(_)) {
                format!(
                    "{}; private member details are omitted from public output. Use an interactive terminal or a host with the required elicitation capability",
                    request.prompt
                )
            } else {
                request.prompt.clone()
            },
            mode: match &request.mode {
                QuestionMode::Round(_) => QuestionMode::Round(crate::question::ElicitationRound {
                    expires_at_ms: None,
                    requests: Default::default(),
                    completed: Default::default(),
                }),
                mode => mode.clone(),
            },
            options: request.options.clone(),
            free_text: request.free_text,
        }
    }
}

/// How a run came to load one instruction file.
///
/// Two values and not a boolean, because the difference decides what the file
/// is allowed to be: an ambient `AGENTS.md` is discovered under the trust gate
/// and refused if it is a symlink, while an explicit one was named by the
/// person running the command. A consumer reading a descriptor without this
/// cannot tell the workspace's claim from the user's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstructionSource {
    /// Discovered as [`INSTRUCTIONS_FILE`](crate::config::INSTRUCTIONS_FILE)
    /// somewhere between the workspace root and the working directory.
    Ambient,
    /// Named outright, with `--instructions FILE`.
    Explicit,
    /// The opt-in workspace memory file under `$EGO_HOME/memory/`.
    Memory,
}

/// One instruction file a run loaded, described but **never quoted**.
///
/// `internals/08-codex-critique.md` I2 asks for each path, digest and scope to be
/// recorded in the public start event, and asks for the *text* to stay out of
/// it. Those are one requirement, not two: the stream this rides is what a CI
/// job archives, and an `AGENTS.md` is one symlink away from being something
/// else — which is why `config::Refusal::Symlink` exists at all. A descriptor
/// proves which file contributed; it does not republish it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionDescriptor {
    /// Where the file was found.
    pub path: String,
    /// Lowercase hex SHA-256 of the bytes as read — the digest
    /// `config::load` already computed, carried rather than recomputed.
    ///
    /// It describes the file, not the prompt: the assembler frames what it
    /// sends, so a digest over the framed text would change with the framing
    /// and prove nothing about the repository. See
    /// `CLI.md`.
    pub sha256: String,
    /// How many bytes that digest covers.
    pub bytes: u64,
    /// The workspace-relative directory this file governs, `"."` at the root.
    /// A file named outside the workspace has no relative scope and reports
    /// the directory it lives in.
    pub scope: String,
    pub source: InstructionSource,
}

/// The item kinds carried by `item.*` events, per `CLI.md` .
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    /// A canonical context seed created by prompted compaction.
    ContextCheckpoint,
    /// A message the person running the command sent.
    ///
    /// Split from [`AgentMessage`](Self::AgentMessage), which used to share a
    /// single `Message` value with it. "A user *or* assistant message" is two
    /// facts wearing one name: a consumer holding an `ItemCompleted` could not
    /// say who wrote it, and the ACP projection needs to — v2 has `UserMessage`
    /// and `AgentMessage` as separate updates, so a projection reading this
    /// stream had no way to choose between them.
    UserMessage,
    /// A message the model produced.
    AgentMessage,
    /// A block of the model's reasoning/thinking.
    Reasoning,
    /// A tool call.
    Tool,
    /// A permission request/decision.
    Permission,
    /// A model-requested human-input item.
    Question,
    /// A subagent invocation.
    Subagent,
}

/// How a generation is metered, as the public stream spells it.
///
/// The three ways ego is paid for, and the reason a monetary budget binds
/// only the first: the other two have no per-token currency charge to
/// count against. Deliberately not carrying the rates — a public event
/// says how a run is billed, not what a provider's table contains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeteringKind {
    /// Metered in money, per token. A monetary budget binds.
    Currency,
    /// Paid for by a flat fee. No per-token currency charge exists.
    Subscription,
    /// Nobody is charging — a daemon serving its own weights.
    Unmetered,
}

/// What the configured ceiling actually does to a generation.
///
/// Three values and not an `Option<Money>`, because a flag that *appears* to
/// bind and does not is a false statement, and the two ways it fails to bind
/// are different: nobody set one, or one was set against a row no monetary
/// ceiling can reach. See `2026-08-21-a-run-with-no-ceiling.md` §10.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "effect", rename_all = "snake_case")]
pub enum CeilingEffect {
    /// No ceiling was configured, so nothing binds and no rates were looked
    /// up. The ordinary case: ego imposes no ceiling of its own (§4).
    None,
    /// A ceiling is in force at `limit`.
    Binds {
        limit: Money,
        /// The higher figure that was asked for, when an administrator's
        /// non-relaxable ceiling reduced it. §4 requires the clamp be
        /// **stated, not silent** — otherwise the flag reads as binding at a
        /// figure it does not.
        #[serde(skip_serializing_if = "Option::is_none")]
        clamped_from: Option<Money>,
    },
    /// A monetary ceiling was configured against a row no monetary ceiling
    /// can bind: its actual per-token currency charge is zero.
    Inapplicable {
        limit: Money,
        metering: MeteringKind,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSafetyStatus {
    Validated,
    Warning,
    Blocked,
}

/// The privacy-filtered, versioned JSONL wire event — `CLI.md` 's
/// three-level envelope: `session.started` / `turn.started|completed` /
/// `item.started|delta|completed`.
///
/// `SessionStarted`, `TurnStarted` and `MeteringSelected` have no
/// `DomainEvent` counterpart: nothing in `EventKind` (ARCH §1's exhaustive
/// internal set) marks the start of a session or a turn, or the choice of a
/// metering, because none of those is a fact the *reducer* establishes —
/// they are facts the harness that drives a session already knows, before
/// any domain event exists. So the harness constructs those three variants
/// directly; `project_public` below only ever returns the others, which do
/// each originate from a `DomainEvent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PublicEvent {
    /// Transient local policy diagnostic, separate from every conversation item.
    FilterNotice { turn: TurnId, text: String },
    /// Transient provider diagnostic, not journaled or replayed as context.
    ReasoningDropped {
        turn: TurnId,
        count: usize,
        reason: String,
    },
    SkillSafety {
        turn: TurnId,
        status: SkillSafetyStatus,
        location: String,
        reason: String,
    },
    /// Admitted child activity, alongside the existing parent item projection.
    /// Carries exact native identities and a closed outcome, never task or blob content.
    ChildLifecycle {
        turn: TurnId,
        item: ItemId,
        child: ChildIdentity,
        #[serde(flatten)]
        phase: ChildPhase,
    },
    /// A durable plan operation. Consumers fold it or read the accompanying reduction.
    PlanUpdated {
        turn: TurnId,
        update: crate::plan::PlanUpdate,
    },
    /// The header event: schema version and session-wide facts known once,
    /// at session start.
    SessionStarted {
        /// Schema version. Always `PUBLIC_EVENT_VERSION`.
        v: u32,
        session: SessionId,
        /// Feature detection by name, never version parsing (`CLI.md`
        /// ).
        capabilities: Vec<String>,
        /// MCP server load errors. Present only when non-empty — a CI gate
        /// is a presence check, not a length check.
        #[serde(skip_serializing_if = "Vec::is_empty", default)]
        mcp_errors: Vec<String>,
        /// Hook load errors. Present only when non-empty, same rule.
        #[serde(skip_serializing_if = "Vec::is_empty", default)]
        hook_errors: Vec<String>,
        /// What instructions this session was started with, described and
        /// never quoted. Present only when non-empty, same rule again: a run
        /// in a bare posture loaded nothing, and an absent key says so
        /// without a consumer having to compare a length.
        #[serde(skip_serializing_if = "Vec::is_empty", default)]
        instructions: Vec<InstructionDescriptor>,
    },
    /// The actual profile of an admitted generation. A foreground child's
    /// profile carries its parent task item; the parent's profile has no item.
    GenerationProfileSelected {
        turn: TurnId,
        item: Option<ItemId>,
        profile: crate::model_catalogue::ExecutionProfile,
    },
    /// Transient child activity on the existing parent publication stream.
    /// Keyed by the parent task item, never a child transcript or usage delta.
    /// `output_tokens` is the child's provider-reported cumulative output.
    ChildProgress {
        turn: TurnId,
        item: ItemId,
        activity: String,
        output_tokens: u64,
    },
    /// A headless run compacted `source` at `source_seq` and continues in
    /// `target`, whose own `SessionStarted` follows. The lineage is the same
    /// one the target session file records.
    SessionCompacted {
        source: SessionId,
        source_seq: Seq,
        target: SessionId,
    },
    /// A turn began.
    TurnStarted { turn: TurnId },
    /// How the generation about to run is metered.
    ///
    /// Emitted **per wire attempt**, not once per session, because a retry
    /// resolves its row afresh and a fallback can switch rows mid-turn — the same argument
    /// [`TurnCompleted`](Self::TurnCompleted)'s doc already makes for keeping
    /// usage off a turn-level event.
    ///
    /// It exists because a monetary `--budget` bounds nothing on a row that
    /// is not metered in currency: its actual per-token currency charge is zero. The operator asked for a
    /// ceiling and has to be told it does not bind — a silently vacuous flag
    /// is not an acceptable way to deliver that. The *token* form of
    /// `--budget` is unaffected and constrains such a row exactly as it
    /// constrains any other, which is what this event points an operator
    /// towards.
    ///
    /// Deliberately **not** a `SessionStarted.capabilities` entry: that field
    /// is feature detection by name, answered before any model is resolved,
    /// and how a particular generation is metered is neither a feature of the
    /// harness nor known at session start.
    MeteringSelected {
        turn: TurnId,
        /// Whether a monetary budget can bind this generation at all:
        /// [`MeteringKind::Currency`] binds, the other two do not.
        metering: MeteringKind,
        /// What the configured ceiling does to this generation.
        ceiling: CeilingEffect,
        /// What the ceiling rests on, when it rests on anything.
        rates: RateSource,
    },
    /// A transient provider failure will be retried after `delay_ms`.
    ///
    /// Live status, not a durable fact: the failed attempt is already in the
    /// log with its own error and settlement, and the wait in between is a
    /// harness decision a host shows while it lasts. So, like
    /// [`MeteringSelected`](Self::MeteringSelected), the harness publishes it
    /// directly and no `DomainEvent` records it; a replay never shows a wait
    /// that ended long ago.
    ///
    /// `attempt` counts retries from 1. `limit` applies only without a
    /// recovery horizon; recovery instead exposes its remaining time. `cause` is host-safe by construction (see
    /// [`AiEvent::ProviderFailure`](crate::generator::port::AiEvent::ProviderFailure)).
    /// The status ends when a later item, or the turn's completion, arrives.
    ProviderRetry {
        turn: TurnId,
        attempt: u32,
        limit: u32,
        /// Remaining long-outage horizon; `None` means the finite retry allowance applies.
        recovery_remaining_ms: Option<u64>,
        delay_ms: u64,
        kind: ErrorKind,
        /// The provider itself reported the failure (a capacity refusal),
        /// so the wait follows the capacity schedule, not connection backoff.
        capacity: bool,
        cause: String,
    },
    /// A previously announced provider wait ended and its next request is dispatching.
    /// Live presentation only, like `ProviderRetry`; never persisted or replayed.
    ProviderRetrying { turn: TurnId, attempt: u32 },
    /// The provider refused to refresh this login. When no fallback model
    /// resolves, the turn ends `AuthExpired`. Live only, like `ProviderRetry`:
    /// it names the account a host offers to renew, and a replay never shows it.
    LoginExpired {
        turn: TurnId,
        login: crate::generation_model_source::ExpiredLogin,
    },
    /// A fallback was sanitized or skipped before any network effect.
    FallbackDecision {
        turn: TurnId,
        candidate: crate::config::ModelRef,
        decision: FallbackDecision,
    },
    /// An item (message, reasoning block, tool call, permission request or
    /// subagent invocation) began.
    ItemStarted {
        turn: TurnId,
        item: ItemId,
        kind: ItemKind,
        /// The tool name, for `kind: tool`; absent for every other kind.
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// The tool call's arguments or the permission's description.
        /// Typed subagent lifecycle items carry no private task or blob detail.
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// A streamed increment of an item's content.
    ItemDelta {
        turn: TurnId,
        item: ItemId,
        kind: ItemKind,
        text: String,
    },
    /// An item finished.
    ItemCompleted {
        turn: TurnId,
        item: ItemId,
        kind: ItemKind,
        /// One outcome field, never a second status field beside it
        /// (`ARCHITECTURE.md` : "single `ok` field for outcomes").
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// A turn finished. Every `TurnCompleted` carries its own outcome; the
    /// *last* one in the stream is, by construction, the terminal event —
    /// no separate "final result" mechanism is needed (`CLI.md` : "no
    /// `--output-last-message` temp-file dance").
    ///
    /// Deliberately no usage field: turn completion is a turn *outcome*,
    /// while usage is observed at a *generation* boundary — a fallback
    /// chain can switch providers mid-turn and report several separately
    /// attributable usage events inside one turn. Usage rides its own
    /// `UsageUpdated` variant instead, so this event has exactly one
    /// concern (`ok` + `exit_reason`) and never a running total that could
    /// drift from `SessionState.usage`, the actual cumulative source of
    /// truth.
    TurnCompleted {
        turn: TurnId,
        ok: bool,
        exit_reason: ExitReason,
    },
    /// Cost could not be established. Estimates are not actual billed cost.
    CostAnomaly {
        turn: TurnId,
        model: String,
        estimated_upper_bound: Option<Money>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<crate::cost::PricingUnavailable>,
    },
    /// Incremental usage was reported.
    ///
    /// `usage_delta`, not `usage`: this is the increment observed at *this*
    /// generation boundary, never a cumulative total. A field named
    /// `usage` on a stable, compatibility-governed DTO reads as a running
    /// total to anyone who hasn't read this comment, and that misreading
    /// is expensive once it reaches budget or billing logic — so the name
    /// carries the semantics instead of relying on documentation alone.
    ///
    /// `cost_delta` is the price of *this* generation, and it rides the same
    /// event as the tokens rather than a separate one: the cost is the
    /// tokens priced, and separating them would let a consumer see a price
    /// it cannot attribute to any usage. It is an explicit
    /// `known`/`unknown` value, never an absent field, so a consumer cannot
    /// read "we could not price this" as "this was free".
    UsageUpdated {
        turn: TurnId,
        #[serde(skip_serializing_if = "Option::is_none")]
        item: Option<ItemId>,
        usage_delta: Usage,
        cost_delta: CostDelta,
    },
    /// The context window's occupancy changed.
    ///
    /// Public because it is the only honest source for "how full is the
    /// context" — it cannot be derived from the cumulative token totals,
    /// which recount prior history as input on every call and therefore
    /// diverge from occupancy from the second generation onward. Carries its
    /// `provenance` so a consumer can tell a provider's authoritative answer
    /// from a local estimate instead of treating every figure as equally
    /// solid.
    ContextWindowUpdated {
        turn: TurnId,
        used_tokens: u64,
        provenance: OccupancyProvenance,
    },
    /// An error occurred, possibly outside any single item.
    ///
    /// `kind` is what a consumer can act on; `message` is what it can show.
    /// Published unconditionally, including when it is
    /// [`ErrorKind::Unclassified`]: that value says "nobody classified this",
    /// which is a fact about the error and not an absence of one. Omitting it
    /// would leave a consumer unable to tell an unclassified error from an
    /// older stream that never carried the field, and reading a missing field
    /// as `Unclassified` is exactly the guess that
    /// [`ErrorKind`]'s fail-closed default exists to make unnecessary.
    Error {
        turn: TurnId,
        #[serde(skip_serializing_if = "Option::is_none")]
        item: Option<ItemId>,
        message: String,
        kind: ErrorKind,
    },
}

impl PublicEvent {
    /// Announce how the generation about to run is metered.
    ///
    /// The mapping from [`Metering`] lives here rather than at the one call
    /// site in the turn loop, so a second caller cannot spell it differently:
    /// this event is the only thing that tells an operator their monetary
    /// ceiling does not bind, and a version of it that said otherwise would
    /// be worse than no event at all.
    /// `ceiling` is derived from the gate's own [`Ledger`] rather than from
    /// whatever the caller believes it configured, so the event cannot claim
    /// a ceiling the gate is not holding, nor report an unclamped figure
    /// while the gate holds a clamped one.
    pub fn metering_selected(
        turn: TurnId,
        metering: &Metering,
        ledger: &Ledger,
        rates: &RateSource,
    ) -> Self {
        let kind = match metering {
            Metering::Currency { .. } => MeteringKind::Currency,
            Metering::Subscription { .. } => MeteringKind::Subscription,
            Metering::Unmetered { .. } => MeteringKind::Unmetered,
        };
        let ceiling = match ledger {
            Ledger::Unlimited => CeilingEffect::None,
            Ledger::Limited {
                limit,
                clamped_from,
                ..
            } => {
                // Asked of `Metering` rather than decided here, because
                // resolution asks the same question earlier to decide whether
                // to look any rates up at all
                // (`Metering::ceiling_needs_rates`). Two spellings of one
                // condition could drift into a build that skipped the lookup
                // and then announced that the ceiling binds.
                if metering.ceiling_needs_rates(ledger) {
                    CeilingEffect::Binds {
                        limit: *limit,
                        clamped_from: *clamped_from,
                    }
                } else {
                    // A monetary ceiling cannot reach a row with no per-token
                    // currency charge: this row adds no monetary spend. Said outright rather
                    // than left for the operator to infer from a limit that
                    // never fires.
                    CeilingEffect::Inapplicable {
                        limit: *limit,
                        metering: kind,
                    }
                }
            }
        };
        PublicEvent::MeteringSelected {
            turn,
            metering: kind,
            ceiling,
            rates: rates.clone(),
        }
    }
}

/// Project one internal `DomainEvent` onto the public wire contract.
///
/// Returns `None` for:
/// - internal-only event kinds that never leak into the public stream
///   (`Compacted`, `Forked`, and all three hook evidence events — none of
///   them is one of the seven public item kinds, and none belongs on the
///   three-level envelope);
/// - an item-shaped event (message/tool/permission/subagent content) whose
///   envelope carries no item id. `state.rs`'s reducer already tolerates
///   this degenerate case without panicking (`SessionState::item_mut`
///   returns `None`); `project_public` is equally total, dropping the event
///   rather than fabricating an item id or panicking.
pub fn project_public(ev: &DomainEvent) -> Option<PublicEvent> {
    let turn = ev.env.turn;
    let item = ev.env.item;

    match &ev.kind {
        EventKind::PlanUpdated { update } => Some(PublicEvent::PlanUpdated {
            turn,
            update: update.clone(),
        }),
        // The three pause records join them, and for a reason worth stating
        // rather than inheriting. A pause is answered on the channel the host
        // asked on: `_ego/pause` is idempotent by request id, so a host that
        // was told `pending` learns the boundary by asking again, and a host
        // that did not ask learns the turn stopped from its stop reason. A
        // `PublicEvent` variant would put one fact on a second versioned
        // surface — costing a `PUBLIC_EVENT_VERSION` bump — to tell nobody
        // anything they cannot already read. It is exported, because an audit
        // that cannot see a deliberate hold reads it as a crash.
        EventKind::WorklistContinuation { .. }
        | EventKind::ProtocolFilterVariablesSaved { .. }
        | EventKind::PinsChanged { .. }
        | EventKind::ContextRequested { .. }
        | EventKind::ContextCooldown { .. }
        | EventKind::ContextRequestConsumed
        | EventKind::SessionTitleChanged { .. }
        | EventKind::SessionDeleted
        | EventKind::SessionPauseRequested { .. }
        | EventKind::SessionPaused { .. }
        | EventKind::SessionPauseObserved { .. }
        | EventKind::SessionResumed { .. }
        | EventKind::GoalCheckConfigured { .. }
        | EventKind::GoalAllowanceInherited { .. }
        | EventKind::GoalContinuation { .. }
        | EventKind::GoalUpdated { .. }
        | EventKind::GoalSet { .. }
        | EventKind::GoalTransitioned { .. } => None,
        EventKind::DetachedExecStarted { .. }
        | EventKind::DetachedExecOutput { .. }
        | EventKind::DetachedExecSettled { .. }
        | EventKind::HostContextAppended { .. }
        | EventKind::McpTaskResultDelivered { .. } => None,
        EventKind::CompactionSeeded { checkpoint, .. }
        | EventKind::ContextCompacted { checkpoint, .. } => Some(PublicEvent::ItemCompleted {
            turn,
            item: item?,
            kind: ItemKind::ContextCheckpoint,
            ok: true,
            text: Some(checkpoint.clone()),
        }),
        EventKind::UserPrompt { text, .. } => Some(PublicEvent::ItemCompleted {
            turn,
            item: item?,
            kind: ItemKind::UserMessage,
            ok: true,
            text: Some(text.clone()),
        }),
        // Live hosts already saw the item's chunks; the completion follows.
        EventKind::AssistantMessageStarted => None,
        EventKind::AssistantMessage { text } => Some(PublicEvent::ItemCompleted {
            turn,
            item: item?,
            kind: ItemKind::AgentMessage,
            ok: true,
            text: Some(text.clone()),
        }),
        EventKind::ReasoningDelta { text } => Some(PublicEvent::ItemDelta {
            turn,
            item: item?,
            kind: ItemKind::Reasoning,
            text: text.clone(),
        }),
        // `call_id` is deliberately not projected. It is the *provider's*
        // correlation token, private to conversation replay; the public
        // surface identifies a tool call by the harness's own `ItemId`, and
        // adding a second identity to a versioned schema would be a
        // compatibility-governed change with no consumer asking for it.
        EventKind::ToolCallStarted { name, args, .. }
        | EventKind::ContextCommandStarted { name, args }
        | EventKind::CommandCaptureStarted { name, args }
        | EventKind::BatchMemberStarted { name, args, .. } => Some(PublicEvent::ItemStarted {
            turn,
            item: item?,
            kind: ItemKind::Tool,
            name: Some(name.clone()),
            text: Some(args.clone()),
        }),
        EventKind::ToolCallDelta { text } => Some(PublicEvent::ItemDelta {
            turn,
            item: item?,
            kind: ItemKind::Tool,
            text: text.clone(),
        }),
        EventKind::ToolCallCompleted { ok, result } => Some(PublicEvent::ItemCompleted {
            turn,
            item: item?,
            kind: ItemKind::Tool,
            ok: *ok,
            text: Some(result.model_text()),
        }),
        EventKind::QuestionRequested { request, target } => Some(PublicEvent::ItemStarted {
            turn,
            item: item?,
            kind: ItemKind::Question,
            name: Some(crate::question::ASK_QUESTION_TOOL.to_string()),
            text: Some(
                serde_json::to_string(&QuestionReport::from_request(item?, target, request))
                    .expect("a validated question report always serializes"),
            ),
        }),
        EventKind::QuestionMemberSettled { .. } => None,
        EventKind::QuestionSettled {
            outcome:
                crate::question::QuestionOutcome::Unavailable
                | crate::question::QuestionOutcome::MemberCompleted { .. },
        } => None,
        EventKind::QuestionSettled { outcome } => Some(PublicEvent::ItemCompleted {
            turn,
            item: item?,
            kind: ItemKind::Question,
            ok: matches!(outcome, crate::question::QuestionOutcome::Answered(_)),
            text: None,
        }),
        // `name` carries the tool, as it does for `ToolCallStarted`. It used
        // to be `None` because the internal event had no tool to give, not
        // because a permission item has no name.
        //
        // `escalation` is rendered rather than projected as fields: the op
        // and the path are structured *in the log*, where the audit reads
        // them, and `PublicEvent` is a compatibility-governed schema that
        // gains no permission vocabulary for a consumer that has not asked.
        EventKind::PermissionRequested { tool, escalation } => Some(PublicEvent::ItemStarted {
            turn,
            item: item?,
            kind: ItemKind::Permission,
            name: Some(tool.clone()),
            text: Some(escalation.to_string()),
        }),
        // Durable audit evidence only. The replacement is prepared and
        // classified as a fresh call; projecting this as a completed
        // permission item would falsely make an amendment look like a denial.
        EventKind::PermissionAmended { .. } => None,
        // `by` is likewise not projected, and this module's own governing
        // line is the whole reason: *a new internal event never becomes
        // public automatically*. Nothing reads an authority out of
        // `PublicEvent`, and `Verdict`'s rule applies unchanged — a field
        // whose only reader is unbuilt is a field nothing can be wrong about,
        // so it arrives with its reader.
        //
        // `2026-08-21-a-permit-nobody-can-widen.md` §7 expected the opposite
        // and priced a `PUBLIC_EVENT_VERSION` bump for it. What was wrong was
        // the assumed consumer, not the projection rule: 5→6 is paid by every
        // ACP host and every `--output jsonl` reader, for a field none of them
        // asks for.
        //
        // **`CLI.md`  does publish an authority, and that is the same rule
        // rather than an exception to it.** `Report.denied_by` reaches a
        // consumer through `RunTermination`, not through this projection —
        // `--output json` publishes to a `NullSink` and produces no events at
        // all — and it has a reader that §4.4 names: exit 3 offers three
        // opt-ins that act on different axes, and which one applies is the
        // authority. So the field arrived on the surface that asks for it and
        // not on the one that does not. Do not read this comment as "the
        // authority is never published"; read it as "this projection adds
        // nothing a consumer has not asked for". See
        // `2026-08-21-an-exit-code-that-names-who-refused.md`.
        //
        // **Not withheld for privacy, and the difference matters to whoever
        // reads this next.** `Source` is a six-value layer name
        // (`config/source.rs`) and `RuleId` is a truncated hash over the
        // canonical AST (`rule/id.rs`, "over the AST and never the input
        // text"), which discloses no pattern and is already the handle an
        // operator sees in a refusal. This projection publishes
        // `InstructionDescriptor::path`, an absolute path, so it plainly does
        // not withhold configuration. Reasoning from privacy here would send
        // the next reader to strip a `RuleId` out of a refusal, where it is
        // the one thing that tells them what to revoke.
        EventKind::PermissionDecided { allowed, .. } => allowed.and_then(|allowed| {
            item.map(|item| PublicEvent::ItemCompleted {
                turn,
                item,
                kind: ItemKind::Permission,
                ok: allowed,
                text: None,
            })
        }),
        // `attempt` is deliberately not projected: the public schema is
        // compatibility-governed and v1 has no field for it, so surfacing an
        // internal identity here would be a schema change for no consumer.
        EventKind::CostAnomaly {
            model,
            estimated_upper_bound,
            cause,
        } => Some(PublicEvent::CostAnomaly {
            turn,
            model: model.clone(),
            estimated_upper_bound: *estimated_upper_bound,
            cause: *cause,
        }),
        EventKind::UsageUpdated {
            usage, cost_delta, ..
        } => Some(PublicEvent::UsageUpdated {
            turn,
            item,
            usage_delta: *usage,
            cost_delta: cost_delta.clone(),
        }),
        EventKind::FallbackDecision {
            candidate,
            decision,
        } => Some(PublicEvent::FallbackDecision {
            turn,
            candidate: candidate.clone(),
            decision: decision.clone(),
        }),
        // `window` is deliberately not projected. It reaches consumers through
        // the reduction a sink is handed beside the event
        // (`ARCHITECTURE.md`), which is
        // where the only reader of it — the ACP `UsageUpdate` denominator —
        // already looks. Carrying it here as well would put the same fact on
        // two versioned surfaces that could then disagree, and would cost a
        // `PUBLIC_EVENT_VERSION` bump for a field no published consumer reads.
        EventKind::ContextWindowUpdated {
            used_tokens,
            provenance,
            window: _,
        } => Some(PublicEvent::ContextWindowUpdated {
            turn,
            used_tokens: *used_tokens,
            provenance: *provenance,
        }),
        EventKind::TurnCompleted { ok, exit_reason } => Some(PublicEvent::TurnCompleted {
            turn,
            ok: *ok,
            exit_reason: *exit_reason,
        }),
        // Never public, and this is a privacy decision rather than a
        // tidiness one. The blob is provider-private and opaque — ego does
        // not know what is encoded in it, which is precisely why it cannot
        // publish it. A consumer that needs to know the model reasoned has
        // the reasoning item and its deltas; nothing downstream can act on
        // the continuation token, and `CLI.md` 's rule is that a new
        // internal event never becomes public automatically.
        EventKind::ReasoningState { .. } | EventKind::ProviderContent { .. } => None,
        EventKind::PromptQueued { .. }
        | EventKind::HostCommandQueued { .. }
        | EventKind::QueuedHostCommandRemoved { .. }
        | EventKind::PromptDeliveryExpedited { .. }
        | EventKind::QueuedSkillStarted { .. }
        | EventKind::PromptRetracted { .. } => None,
        EventKind::Compacted { .. } => None,
        EventKind::Forked { .. } => None,
        EventKind::HookCatalogueAdmitted { .. }
        | EventKind::HookLifecycleReached { .. }
        | EventKind::HookInvocationStarted { .. }
        | EventKind::HookInvocationSettled { .. }
        | EventKind::BackgroundTaskRequested { .. }
        | EventKind::SubagentCompletionDelivered { .. }
        | EventKind::SubagentRequested { .. }
        | EventKind::SkillCatalogueAdmitted { .. }
        | EventKind::SkillInstructionAdmitted { .. }
        | EventKind::SkillResourceAdmitted { .. } => None,
        EventKind::SubagentSpawned { .. } => Some(PublicEvent::ItemStarted {
            turn,
            item: item?,
            kind: ItemKind::Subagent,
            name: None,
            text: None,
        }),
        EventKind::SubagentSettled { terminal, .. } => Some(PublicEvent::ItemCompleted {
            turn,
            item: item?,
            kind: ItemKind::Subagent,
            ok: matches!(
                terminal,
                crate::event::domain::SubagentTerminal::Returned { .. }
            ),
            text: None,
        }),
        // Passed through as classified, never re-derived. The adapter that
        // saw the provider's own answer is the only thing that could classify
        // it; this projection has the message and nothing else, and a
        // projection that sniffed the message for "rate limit" would be
        // inventing a classification the wire never made.
        EventKind::GoalCheckStopped { reason, .. } => Some(PublicEvent::Error {
            turn,
            item,
            message: reason.clone(),
            kind: crate::generator::types::ErrorKind::Unclassified,
        }),
        EventKind::Error { message, kind } => Some(PublicEvent::Error {
            turn,
            item,
            message: message.clone(),
            kind: *kind,
        }),

        // The attempt identity stays internal. A client consumes the actual
        // execution profile and the effects — usage, cost, occupancy — not
        // the harness's bookkeeping about which journey to the wire produced
        // them. `AttemptRef` is an identity core mints for its own accounting.
        // A correction is not a public event either: it does not add a
        // figure, it revises one, and what a client should see afterwards is
        // the corrected cumulative total, which the next `UsageUpdated` or
        // `ContextWindowUpdated` already carries.
        EventKind::TaskProfileSelected { profile } => {
            Some(PublicEvent::GenerationProfileSelected {
                turn,
                item,
                profile: profile.clone(),
            })
        }
        EventKind::GenerationStarted {
            profile: Some(profile),
            ..
        } => Some(PublicEvent::GenerationProfileSelected {
            turn,
            item: None,
            profile: profile.clone(),
        }),
        EventKind::GenerationStarted { profile: None, .. }
        | EventKind::CheckpointContinued
        | EventKind::AttemptSettled { .. }
        | EventKind::UsageCorrected { .. }
        | EventKind::ProviderLimitsObserved { .. }
        | EventKind::SessionSelectionsSelected { .. }
        | EventKind::SandboxOwnerGranted { .. }
        | EventKind::SessionRootGranted { .. }
        | EventKind::PermanentRootGrantPending { .. }
        | EventKind::PermanentRootGranted { .. }
        | EventKind::RootRevoked { .. }
        | EventKind::ExecutionObserved { .. }
        | EventKind::ExecutionMeasured { .. }
        | EventKind::JudgeResponse { .. }
        | EventKind::SandboxResidualDecided { .. } => None,
        EventKind::ToolCallMeasured { .. } => None,
    }
}
