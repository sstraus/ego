//! The ACP v2 projection, on the protocol v2 types of
//! `agent-client-protocol-schema` 1.22.0.
//!
//! v2 separates inserting a prompt from ending a turn: `session/prompt`
//! answers `messageId` once the prompt is in the session, and the turn ends
//! with a `state_update` whose state is `idle`. The end therefore comes from
//! the run's settlement, which the turn owner holds, and not from the
//! `TurnCompleted` event a run publishes per turn. [`project_v2`] maps
//! `TurnCompleted` to nothing and [`idle_v2`] builds the one `idle` a turn
//! ends with.

use super::*;
use ego_acp::errors::{KIND_CONTEXT_OVERFLOW, TURN_FAILED};
use ego_core::run::RunSettlement;

/// The stop reason a paused turn ends with: waiting for `_it.straus.ego/resume`, not
/// over. ACP has no standard value for it, so it is ego's extension value.
pub const PAUSED_STOP_REASON: &str = "_it.straus.ego/paused";

/// The `error.data.kind` of a turn that ended because of `exit`, or `None`
/// when `exit` is not a failure.
pub fn turn_failure_kind(exit: ExitReason) -> Option<&'static str> {
    match exit {
        ExitReason::Completed | ExitReason::Cancelled(_) | ExitReason::Paused => None,
        ExitReason::Budget => Some("budget"),
        ExitReason::Guard => Some("guard"),
        ExitReason::Provider => Some("provider"),
        ExitReason::ContextOverflow => Some(KIND_CONTEXT_OVERFLOW),
        ExitReason::Internal => Some("internal"),
        ExitReason::Usage => Some("usage"),
        ExitReason::PermissionRequired => Some("permission"),
    }
}

/// The `state_update` a settled v2 turn ends with.
///
/// - `settlement` is the run's terminal state;
/// - `exit` is the last turn's exit reason, when the run published one; it
///   names the cause a settlement cannot (budget, guard and provider failures
///   all settle as `Interrupted`);
/// - `cancel_requested` says the host cancelled while a permission was open,
///   which ends as `cancelled`, not as a refusal;
/// - `message` explains a failure.
///
/// v2 forbids an error response after insertion, so every failure is
/// `stopReason: error` with [`TURN_FAILED`] and `data.kind`.
pub fn idle_v2(
    settlement: Option<&RunSettlement>,
    exit: Option<ExitReason>,
    cancel_requested: bool,
    message: &str,
) -> v2::StateUpdate {
    let failed = |kind: &str| {
        let message = if kind == KIND_CONTEXT_OVERFLOW {
            "The conversation exceeded the provider's context limit and could not be compacted. Start a new conversation or shorten the request.".to_owned()
        } else if message.is_empty() {
            format!("the turn stopped: {kind}")
        } else {
            message.to_owned()
        };
        v2::StopReason::Error(
            v2::ErrorStopReason::new().error(
                v2::Error::new(TURN_FAILED, message).data(serde_json::json!({ "kind": kind })),
            ),
        )
    };
    let exit_kind = exit.and_then(turn_failure_kind);
    let stop_reason = match settlement {
        Some(RunSettlement::Paused) => v2::StopReason::Other(v2::OtherStopReason::new(
            PAUSED_STOP_REASON,
            IndexMap::new(),
        )),
        Some(RunSettlement::Cancelled { .. } | RunSettlement::CancelledBeforeStart) => {
            v2::StopReason::Cancelled
        }
        Some(RunSettlement::PermissionRequired { .. }) if cancel_requested => {
            v2::StopReason::Cancelled
        }
        Some(RunSettlement::PermissionRequired { .. }) => failed("permission"),
        Some(RunSettlement::Completed) => match exit_kind {
            Some(kind) => failed(kind),
            None => v2::StopReason::EndTurn,
        },
        Some(RunSettlement::ContextOverflow) => failed(KIND_CONTEXT_OVERFLOW),
        Some(RunSettlement::Interrupted { .. }) => failed(exit_kind.unwrap_or("internal")),
        Some(RunSettlement::Uncertain { .. }) => failed("uncertain"),
        None => failed("internal"),
    };
    v2::StateUpdate::Idle(v2::IdleStateUpdate::new().stop_reason(stop_reason))
}

/// The custom session update that carries one durable card during a v2
/// replay, for a client that opted in with `it.straus.ego/cardReplay`.
pub const CARD_UPDATE: &str = "_it.straus.ego/card";

/// The `_meta` capability a v2 client declares to receive durable cards in a
/// replay.
pub const CARD_REPLAY_CAPABILITY: &str = "it.straus.ego/cardReplay";

fn card_v2(id: String, text: &str, severity: &str) -> v2::SessionUpdate {
    v2::SessionUpdate::Other(v2::OtherSessionUpdate::new(
        CARD_UPDATE,
        IndexMap::from_iter([
            ("id".to_owned(), serde_json::json!(id)),
            ("text".to_owned(), serde_json::json!(text)),
            ("severity".to_owned(), serde_json::json!(severity)),
            ("action".to_owned(), serde_json::Value::Null),
        ]),
    ))
}

/// The history a v2 `session/resume` with `replayFrom: start` replays: the
/// messages, thoughts and tool calls the frames record, in order.
///
/// Standard `notice` updates are live only and never replayed. The durable
/// cards a v1 load shows as notices (a failed turn's diagnostic, a cost
/// anomaly) are replayed as [`CARD_UPDATE`] when `cards` is set, and dropped
/// otherwise. Child lifecycle facts are not transcript.
pub fn project_replay_v2(frames: &[ReplayFrame], cards: bool) -> Vec<v2::SessionUpdate> {
    prime_replayed_chunks(project_replay_frames_v2(frames, cards))
}

/// Put the whole-entity update with the chunked field emptied before the
/// first replayed chunk of each entity, as `session-setup.mdx` (Replay
/// contents) requires: a client may still hold content under that id, and
/// chunks only append.
fn prime_replayed_chunks(updates: Vec<v2::SessionUpdate>) -> Vec<v2::SessionUpdate> {
    let mut primed = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(updates.len());
    for update in updates {
        let primer = match &update {
            v2::SessionUpdate::AgentMessageChunk(chunk) => primed
                .insert(("agent_message", chunk.message_id.0.to_string()))
                .then(|| {
                    v2::SessionUpdate::AgentMessage(
                        v2::AgentMessage::new(chunk.message_id.clone()).content(Vec::new()),
                    )
                }),
            v2::SessionUpdate::AgentThoughtChunk(chunk) => primed
                .insert(("agent_thought", chunk.message_id.0.to_string()))
                .then(|| {
                    v2::SessionUpdate::AgentThought(
                        v2::AgentThought::new(chunk.message_id.clone()).content(Vec::new()),
                    )
                }),
            v2::SessionUpdate::ToolCallContentChunk(chunk) => primed
                .insert(("tool_call", chunk.tool_call_id.0.to_string()))
                .then(|| {
                    v2::SessionUpdate::ToolCallUpdate(
                        v2::ToolCallUpdate::new(chunk.tool_call_id.clone()).content(Vec::new()),
                    )
                }),
            _ => None,
        };
        out.extend(primer);
        out.push(update);
    }
    out
}

fn project_replay_frames_v2(frames: &[ReplayFrame], cards: bool) -> Vec<v2::SessionUpdate> {
    frames
        .iter()
        .enumerate()
        .filter_map(|(position, frame)| {
            match &frame.event {
                PublicEvent::Error {
                    turn,
                    item,
                    message,
                    ..
                } => cards.then(|| {
                    card_v2(
                        format!("replay-error-{turn:?}-{item:?}-{position}"),
                        message,
                        "error",
                    )
                }),
                PublicEvent::CostAnomaly {
                    turn,
                    model,
                    estimated_upper_bound,
                    cause,
                } => cards.then(|| {
                    card_v2(
                        format!("cost-anomaly-{turn:?}-{model}"),
                        &ego_core::public::cost_anomaly_message(
                            model,
                            estimated_upper_bound.as_ref(),
                            *cause,
                        ),
                        "warning",
                    )
                }),
                PublicEvent::ChildLifecycle { .. } => None,
                PublicEvent::PlanUpdated { .. } => Some(project_plan_v2(&frame.state.plan)),
                PublicEvent::ItemCompleted {
                    item,
                    kind: ItemKind::UserMessage,
                    text: Some(text),
                    ..
                } => Some(user_message_v2(*item, text, &frame.images)),
                event => project_v2(event),
            }
            .map(|mut update| {
                if frame.inherited {
                    mark_inherited_v2(&mut update);
                }
                update
            })
        })
        .collect()
}

/// The `state_update` a turn reports while it works.
pub fn running_v2() -> v2::StateUpdate {
    v2::StateUpdate::Running(v2::RunningStateUpdate::new())
}

/// The `state_update` a turn reports while it waits for the user (a
/// permission, an elicitation or a trust question).
pub fn requires_action_v2() -> v2::StateUpdate {
    v2::StateUpdate::RequiresAction(v2::RequiresActionStateUpdate::new())
}

/// Project one `PublicEvent` onto ACP v2, using the state it produced.
///
/// The v2 twin of [`project_acp_v1`]; `UsageUpdate` is the one variant whose
/// shape is identical in both protocol versions, so the rule is the same and
/// only the types differ.
pub fn project_acp_v2(
    event: &PublicEvent,
    state_after: &SessionState,
    caps: &ModelCapabilities,
) -> Option<v2::SessionUpdate> {
    if !needs_state(event) {
        return project_v2(event);
    }
    let (used, size) = usage_figures(state_after, caps)?;
    let mut update = v2::UsageUpdate::new(used, size);
    if let Some(total) = acp_visible_cost(state_after) {
        let (amount, currency) = acp_cost(total);
        update = update.cost(Some(v2::Cost::new(amount, currency)));
    }
    Some(v2::SessionUpdate::UsageUpdate(update))
}

/// Project one `PublicEvent` onto ACP protocol v2's `SessionUpdate`.
///
/// See the module doc comment for the events with no v2 counterpart and why.
pub fn project_v2(event: &PublicEvent) -> Option<v2::SessionUpdate> {
    match event {
        PublicEvent::CostAnomaly {
            turn,
            model,
            estimated_upper_bound,
            cause,
        } => Some(notice_v2(
            Some(&format!("cost-anomaly-{turn:?}-{model}")),
            &ego_core::public::cost_anomaly_message(model, estimated_upper_bound.as_ref(), *cause),
            v2::NoticeSeverity::Warning,
            None,
        )),

        PublicEvent::ChildLifecycle { .. } => project_child_v2(event),

        // The compaction continues the conversation in a successor durable
        // session, but on the wire it stays this session: the standard
        // reports it as a completed compaction of the same session id, and
        // the successor binding is the durable lineage, not a new id.
        PublicEvent::SessionCompacted { target, .. } => Some(v2::SessionUpdate::CompactionUpdate(
            v2::CompactionUpdate::new(target.to_string()).status(v2::CompactionStatus::Completed),
        )),

        PublicEvent::ItemStarted {
            item,
            kind,
            name,
            text,
            ..
        } => match kind {
            ItemKind::Tool => Some(v2::SessionUpdate::ToolCallUpdate(
                v2::ToolCallUpdate::new(item_id_string(*item))
                    .name(name.clone()?)
                    .title(name.clone()?)
                    .kind(tool_kind_v2(name.as_deref()?))
                    .status(v2::ToolCallStatus::Pending)
                    .raw_input(tool_raw_input(text.as_deref().unwrap_or(""))),
            )),
            ItemKind::UserMessage
            | ItemKind::AgentMessage
            | ItemKind::Reasoning
            | ItemKind::Permission
            | ItemKind::Subagent
            | ItemKind::ContextCheckpoint => None,
            ItemKind::Question => None,
        },

        PublicEvent::ItemDelta {
            item, kind, text, ..
        } => match kind {
            ItemKind::AgentMessage => Some(v2::SessionUpdate::AgentMessageChunk(
                v2::ContentChunk::new(text.clone().into(), item_id_string(*item)),
            )),
            ItemKind::Reasoning => Some(v2::SessionUpdate::AgentThoughtChunk(
                v2::ContentChunk::new(text.clone().into(), item_id_string(*item)),
            )),
            // v2 has a dedicated append-only primitive v1 lacks:
            // `ToolCallContentChunk` explicitly appends one
            // `ToolCallContent`, unlike `ToolCallUpdate.content`'s
            // whole-collection replace. So — unlike `project_v1` — this is
            // not `None`.
            ItemKind::Tool => Some(v2::SessionUpdate::ToolCallContentChunk(
                v2::ToolCallContentChunk::new(item_id_string(*item), text.clone()),
            )),
            ItemKind::UserMessage
            | ItemKind::Permission
            | ItemKind::Subagent
            | ItemKind::ContextCheckpoint => None,
            ItemKind::Question => None,
        },

        PublicEvent::ItemCompleted {
            item,
            kind,
            ok,
            text,
            ..
        } => match kind {
            // v2 has a first-class user message with replace semantics, so
            // unlike v1 this is an upsert rather than a chunk. Its id is the
            // `messageId` the `session/prompt` response returned.
            ItemKind::UserMessage => Some(user_message_v2(*item, text.as_deref()?, &[])),
            // v2's upserts have explicit patch semantics: "when an
            // `agent_message` update includes `content`, that array replaces
            // any content previously accumulated for the message, including
            // content from earlier chunks." This is exactly the primitive v1
            // lacks, so — unlike `project_v1` — this is not `None`.
            ItemKind::AgentMessage => Some(v2::SessionUpdate::AgentMessage(
                v2::AgentMessage::new(item_id_string(*item)).content(vec![text.clone()?.into()]),
            )),
            ItemKind::Tool => Some(v2::SessionUpdate::ToolCallUpdate(
                v2::ToolCallUpdate::new(item_id_string(*item))
                    .status(tool_status_v2(*ok))
                    .content(vec![text.clone().unwrap_or_default().into()]),
            )),
            ItemKind::Reasoning
            | ItemKind::Permission
            | ItemKind::Subagent
            | ItemKind::ContextCheckpoint => None,
            ItemKind::Question => None,
        },

        // A run may publish more than one `TurnCompleted`, and the one that
        // ends the work is the run's settlement, which only the turn owner
        // reads. It sends the single `idle` ([`idle_v2`]); projecting this
        // event too would end the turn twice, once without the failure
        // `kind` the settlement explains.
        PublicEvent::TurnCompleted { .. } => None,

        // See the module doc comment's "no counterpart in either version"
        // list. The two usage-shaped events need reduced state and are
        // handled by `project_acp_v2`.
        PublicEvent::GenerationProfileSelected { .. }
        | PublicEvent::ChildProgress { .. }
        | PublicEvent::SessionStarted { .. }
        | PublicEvent::TurnStarted { .. }
        | PublicEvent::MeteringSelected { .. }
        | PublicEvent::FallbackDecision { .. }
        | PublicEvent::ProviderRetry { .. }
        | PublicEvent::ProviderRetrying { .. }
        | PublicEvent::UsageUpdated { .. }
        | PublicEvent::ContextWindowUpdated { .. }
        | PublicEvent::Error { .. }
        | PublicEvent::PlanUpdated { .. }
        | PublicEvent::FilterNotice { .. }
        | PublicEvent::SkillSafety { .. } => None,
    }
}

pub(crate) fn tool_status_v2(ok: bool) -> v2::ToolCallStatus {
    match ok {
        true => v2::ToolCallStatus::Completed,
        false => v2::ToolCallStatus::Failed,
    }
}
