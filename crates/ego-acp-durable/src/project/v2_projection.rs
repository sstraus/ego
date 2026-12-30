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
    exit: impl Into<super::TurnExit>,
    cancel_requested: bool,
    message: &str,
) -> v2::StateUpdate {
    let exit = exit.into();
    let failed = |kind: &str| {
        let message = if kind == KIND_CONTEXT_OVERFLOW {
            "The conversation exceeded the provider's context limit and could not be compacted. Start a new conversation or shorten the request.".to_owned()
        } else if message.is_empty() {
            format!("the turn stopped: {kind}")
        } else {
            message.to_owned()
        };
        v2::StopReason::Error(v2::ErrorStopReason::new().error(
            v2::Error::new(TURN_FAILED, message).data(super::failure_data(kind, &exit, None)),
        ))
    };
    let stop_reason = match settlement {
        Some(RunSettlement::Paused) => v2::StopReason::Other(v2::OtherStopReason::new(
            ego_acp::ns::PAUSED,
            IndexMap::new(),
        )),
        Some(RunSettlement::Cancelled { .. } | RunSettlement::CancelledBeforeStart) => {
            v2::StopReason::Cancelled
        }
        Some(RunSettlement::PermissionRequired { .. }) if cancel_requested => {
            v2::StopReason::Cancelled
        }
        // Without a settlement, v2 reports a missing run outcome even if an exit was seen.
        _ => failure_kind(settlement, settlement.and(exit.reason))
            .map_or_else(|| v2::StopReason::EndTurn, failed),
    };
    v2::StateUpdate::Idle(v2::IdleStateUpdate::new().stop_reason(stop_reason))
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
    Some(usage_snapshot_v2(used, size, state_after.monetary_cost()))
}

pub(crate) fn usage_snapshot_v2(used: u64, size: u64, cost: Option<&Money>) -> v2::SessionUpdate {
    let mut update = v2::UsageUpdate::new(used, size);
    if let Some(total) = cost {
        let (amount, currency) = acp_cost(total);
        update = update.cost(Some(v2::Cost::new(amount, currency)));
    }
    v2::SessionUpdate::UsageUpdate(update)
}

/// Project one `PublicEvent` onto ACP protocol v2's `SessionUpdate`.
///
/// See the module doc comment for the events with no v2 counterpart and why.
pub fn project_v2(event: &PublicEvent) -> Option<v2::SessionUpdate> {
    project_v2_with_history(event, None, None)
}

pub(super) fn project_v2_with_history(
    event: &PublicEvent,
    root: Option<&std::path::Path>,
    state: Option<&SessionState>,
) -> Option<v2::SessionUpdate> {
    match event {
        PublicEvent::ReasoningDropped { .. } => None,

        PublicEvent::CostAnomaly {
            turn,
            model,
            estimated_upper_bound,
            cause,
        } => Some(notice_v2(
            Some(&format!("cost-anomaly-{turn:?}-{model}")),
            &ego_core::public::cost_anomaly_message(model, estimated_upper_bound.as_ref(), *cause),
            v2::NoticeSeverity::Warning,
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
            ItemKind::Tool => Some(v2::SessionUpdate::ToolCallUpdate(tool_started_v2(
                *item,
                &ToolStart::new(name.as_deref()?, text.as_deref().unwrap_or_default()),
                root,
                ToolProjection::History,
            ))),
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
            ItemKind::Tool => {
                // Replay state retains the tool input after completion.
                let start = state
                    .and_then(|state| state.items.get(item))
                    .and_then(|tool| Some(ToolStart::new(tool.tool_name.as_deref()?, &tool.args)));
                Some(v2::SessionUpdate::ToolCallUpdate(tool_completed_v2(
                    *item,
                    *ok,
                    text.as_deref(),
                    start.as_ref(),
                    root,
                    ToolProjection::History,
                )))
            }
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
        | PublicEvent::LoginExpired { .. }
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
