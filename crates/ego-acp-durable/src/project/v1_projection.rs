//! The ACP v1 projection: live updates, replay, plans and objectives.

use super::*;

/// Why the `session/prompt` call stops, in v1's vocabulary — or the sentence to
/// fail it with when v1 has no word for it.
///
/// v1's `StopReason` has five values and no extension point (v2 added
/// `Other` and `error`, which is why [`idle_v2`] can be total). Three of ego's
/// endings have no honest v1 spelling, and the two candidates are both worse
/// than an error:
///
/// - `MaxTokens` means the *model's* token ceiling. A budget ceiling is a
///   figure an operator set, and reporting it as `MaxTokens` would tell a host
///   the model ran out of room. [`idle_v2`] rejects the same conflation.
/// - `Refusal` is documented as discarding history: "the user prompt and
///   everything that comes after it won't be included in the next prompt". A
///   budget stop, a permission stop and a failed schema all leave the session
///   intact and resumable, so `Refusal` would instruct the client to throw away
///   a transcript that is still good.
///
/// So they become a JSON-RPC error on the `session/prompt` response, which is
/// where `project.rs`'s module doc already puts a mid-turn error, and the
/// sentence travels with it. `UsageError`, `Provider` and `Failed` are errors
/// on their own terms — the run produced no turn, or broke.
pub fn stop_reason_v1(termination: &RunTermination) -> Result<v1::StopReason, String> {
    match termination {
        RunTermination::Done => Ok(v1::StopReason::EndTurn),
        RunTermination::MaxTurns => Ok(v1::StopReason::MaxTurnRequests),
        // Every cancellation is `Cancelled` to a host, in both versions:
        // ACP asks why the turn stopped, and "a human,
        // a deadline or your own `session/cancel`" is a distinction the
        // protocol has no field for.
        RunTermination::TimedOut | RunTermination::Signalled(_) => Ok(v1::StopReason::Cancelled),
        RunTermination::BudgetExceeded => {
            Err("the turn stopped because a budget ceiling was reached".to_string())
        }
        // An error and not `Cancelled`: a cancelled turn is over and a paused
        // one is waiting, v1 has no word that distinguishes "over" from "waiting", and the
        // only useful thing to say is the one call that continues it.
        RunTermination::Paused => {
            Err("the turn is paused; continue it with '_it.straus.ego/resume'".to_string())
        }
        RunTermination::QuestionRequired { question } => Err(format!(
            "question {} still needs an answer; respond with 'ego resume --answer {}=JSON'",
            question.as_ref().id,
            question.as_ref().id
        )),
        // Split for the reason the line UI splits it (`ego-cli`'s
        // `termination_note`): "nobody could grant it" describes a question
        // the evaluation order exhausted, and said of a refusal somebody made
        // it denies that anyone decided — the one thing that did happen. The
        // authority is not named here and is not named there either, because
        // `action`'s own rendering already carries the rule, the mode or the
        // boundary that produced it.
        RunTermination::PermissionRequired {
            action,
            by: DeniedBy::Decided(_),
        } => Err(format!("the turn stopped because {action}")),
        RunTermination::PermissionRequired {
            action,
            by: DeniedBy::Nobody,
        } => Err(format!(
            "the turn stopped because {action} needed a permission nobody could grant"
        )),
        RunTermination::TaskFailed => Err("the turn ran and the task did not succeed".to_string()),
        RunTermination::UsageError { message }
        | RunTermination::Guard { message }
        | RunTermination::Provider { message }
        | RunTermination::ProviderUncertain { message }
        | RunTermination::ContextOverflow { message }
        | RunTermination::Failed { message } => Err(message.clone()),
    }
}

/// Project one `PublicEvent` onto ACP v1, using the state it produced.
///
/// The complete v1 entry point: everything [`project_v1`] maps, plus the
/// `UsageUpdate` that only reduced state and resolved capabilities can
/// produce. `state_after` must be the reduction *including* this event — a
/// caller that passes the state from before it will report the previous
/// generation's numbers under this one.
pub fn project_acp_v1(
    event: &PublicEvent,
    state_after: &SessionState,
    caps: &ModelCapabilities,
) -> Option<v1::SessionUpdate> {
    if !needs_state(event) {
        return project_v1(event);
    }
    let (used, size) = usage_figures(state_after, caps)?;
    let mut update = v1::UsageUpdate::new(used, size);
    if let Some(total) = acp_visible_cost(state_after) {
        let (amount, currency) = acp_cost(total);
        update = update.cost(Some(v1::Cost::new(amount, currency)));
    }
    Some(v1::SessionUpdate::UsageUpdate(update))
}

/// Project ordered durable history for `session/load`.
///
/// Stateless updates retain their event order. Usage-shaped history is reduced
/// to at most one final update because only the final durable state and the
/// latest admitted model's durable context window describe the session being
/// attached now.
///
/// `session/load` opens an empty client view, so replay knows what that view
/// received. Story 842 stopped persisting message chunks, so a message with no
/// replayed chunk is sent as one chunk at its last completion.
pub fn project_replay_v1(
    frames: &[ReplayFrame],
    context_window: Option<u64>,
    root: &std::path::Path,
    session: &str,
) -> Vec<v1::SessionUpdate> {
    let frames: Vec<&ReplayFrame> = frames
        .iter()
        // Child-only frames were not part of standard replay before the extension.
        // Keep the existing error-card positions stable for ordinary clients.
        .filter(|frame| !matches!(frame.event, PublicEvent::ChildLifecycle { .. }))
        .collect();
    // TODO(2027-03-01): remove legacy AssistantDelta replay support (story 842).
    // A log written before story 842 replays its chunks; its final message
    // must not repeat them.
    let streamed: std::collections::HashSet<ItemId> = frames
        .iter()
        .filter_map(|frame| match frame.event {
            PublicEvent::ItemDelta {
                item,
                kind: ItemKind::AgentMessage,
                ..
            } => Some(item),
            _ => None,
        })
        .collect();
    let last_completion: std::collections::HashMap<ItemId, usize> = frames
        .iter()
        .enumerate()
        .filter_map(|(position, frame)| match frame.event {
            PublicEvent::ItemCompleted {
                item,
                kind: ItemKind::AgentMessage,
                ..
            } => Some((item, position)),
            _ => None,
        })
        .collect();
    let mut updates = frames
        .iter()
        .enumerate()
        .flat_map(|(position, frame)| {
            // The original prompt RPC carried this failure live. On load
            // there is no historical RPC response, so retain it as a card,
            // not an invented assistant answer.
            let mut updates = if let PublicEvent::Error {
                turn,
                item,
                message,
                ..
            } = &frame.event
            {
                vec![notice_v1(
                    Some(&format!("replay-error-{turn:?}-{item:?}-{position}")),
                    message,
                    None,
                )]
            } else if matches!(frame.event, PublicEvent::PlanUpdated { .. }) {
                vec![project_plan_v1(&frame.state.plan)]
            } else if let PublicEvent::ItemCompleted {
                item,
                kind: ItemKind::AgentMessage,
                text: Some(text),
                ..
            } = &frame.event
                && !streamed.contains(item)
                && last_completion.get(item) == Some(&position)
            {
                vec![v1::SessionUpdate::AgentMessageChunk(
                    v1::ContentChunk::new(text.clone().into())
                        .message_id(Some(v1::MessageId::new(item_id_string(*item)))),
                )]
            } else {
                project_updates_v1(&frame.event, root)
            };
            correlate_tool_updates(&mut updates, session, &frame.state);
            if frame.inherited {
                for update in &mut updates {
                    if let v1::SessionUpdate::SessionInfoUpdate(info) = update
                        && let Some(notice) = info
                            .meta
                            .as_mut()
                            .and_then(|meta| meta.get_mut(&ego_acp::ns::key("notice")))
                    {
                        notice["inherited"] = serde_json::Value::Bool(true);
                        continue;
                    }
                    let meta = match update {
                        v1::SessionUpdate::UserMessageChunk(chunk)
                        | v1::SessionUpdate::AgentMessageChunk(chunk)
                        | v1::SessionUpdate::AgentThoughtChunk(chunk) => &mut chunk.meta,
                        v1::SessionUpdate::ToolCall(call) => &mut call.meta,
                        v1::SessionUpdate::ToolCallUpdate(call) => &mut call.meta,
                        _ => continue,
                    };
                    ego_acp::ns::set(
                        meta.get_or_insert_default(),
                        "inherited",
                        serde_json::Value::Bool(true),
                    );
                }
            }
            updates
        })
        .collect::<Vec<_>>();
    let Some(state) = frames
        .iter()
        .rfind(|frame| !frame.inherited)
        .map(|frame| &frame.state)
    else {
        return updates;
    };
    if let (Some(used), Some(size)) = (state.context.used_tokens, context_window) {
        let mut usage = v1::UsageUpdate::new(used, size);
        if let Some(total) = acp_visible_cost(state) {
            let (amount, currency) = acp_cost(total);
            usage = usage.cost(Some(v1::Cost::new(amount, currency)));
        }
        updates.push(v1::SessionUpdate::UsageUpdate(usage));
    }
    updates
}

/// Project one `PublicEvent` onto ACP protocol v1's `SessionUpdate`.
///
/// See the module doc comment for the events with no v1 counterpart and why.
pub fn project_v1(event: &PublicEvent) -> Option<v1::SessionUpdate> {
    project_v1_with_root(event, None)
}

/// Project a public event with the workspace root admitted for this ACP session.
pub fn project_v1_at(event: &PublicEvent, root: &std::path::Path) -> Option<v1::SessionUpdate> {
    project_v1_with_root(event, Some(root))
}

pub(crate) fn project_v1_with_root(
    event: &PublicEvent,
    root: Option<&std::path::Path>,
) -> Option<v1::SessionUpdate> {
    match event {
        PublicEvent::CostAnomaly {
            turn,
            model,
            estimated_upper_bound,
            cause,
        } => Some(notice_v1(
            Some(&format!("cost-anomaly-{turn:?}-{model}")),
            &ego_core::public::cost_anomaly_message(model, estimated_upper_bound.as_ref(), *cause),
            None,
        )),

        PublicEvent::ItemStarted {
            item,
            kind,
            name,
            text,
            ..
        } => match kind {
            // A tool call with no name has no `ToolCall` to build: v1's
            // constructor requires one, and inventing a placeholder would put
            // a tool in the client's transcript under a name nothing called.
            ItemKind::Tool => {
                let name = name.as_ref()?;
                let input = tool_raw_input(text.as_deref().unwrap_or(""));
                let (title, kind, locations) = tool_presentation(name, &input, root);
                Some(v1::SessionUpdate::ToolCall(
                    v1::ToolCall::new(item_id_string(*item), title)
                        .kind(kind)
                        .status(v1::ToolCallStatus::Pending)
                        .locations(locations)
                        .raw_input(input)
                        .meta(activity_meta()),
                ))
            }
            // Permissions travel over `session/request_permission`, and
            // subagents have no ACP concept — module doc comment. Messages and
            // reasoning never arrive as `ItemStarted`; that they are listed
            // rather than swept into a wildcard is what makes a new item kind
            // a compile error here instead of a silent `None`.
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
            ItemKind::AgentMessage => Some(v1::SessionUpdate::AgentMessageChunk(
                v1::ContentChunk::new(text.clone().into())
                    .message_id(Some(v1::MessageId::new(item_id_string(*item)))),
            )),
            ItemKind::Reasoning => Some(v1::SessionUpdate::AgentThoughtChunk(
                v1::ContentChunk::new(text.clone().into())
                    .message_id(Some(v1::MessageId::new(item_id_string(*item))))
                    .meta(activity_meta()),
            )),
            // `ToolCallUpdateFields.content` replaces the whole collection, it
            // does not append (see module doc comment) — a single increment
            // cannot be represented without the accumulated content so far,
            // which a stateless per-event projection does not have.
            ItemKind::Tool => None,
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
            // The caller's own words, echoed back to the client that sent
            // them. v1 has no replace primitive for messages, so this is a
            // chunk — and unlike the agent's, that is not a loss: a user
            // message never streams, so nothing was rendered before it.
            ItemKind::UserMessage => Some(v1::SessionUpdate::UserMessageChunk(
                v1::ContentChunk::new(text.clone()?.into())
                    .message_id(Some(v1::MessageId::new(item_id_string(*item)))),
            )),
            // No replace-semantics message primitive in v1. A chunk here
            // duplicates the text for every message that *did* stream; nothing
            // loses the text for every message that did *not*. Neither is
            // right for both, because the answer depends on what the client
            // already rendered — see the module doc comment's "Known
            // limitation", and the test that pins this loss deliberately.
            ItemKind::AgentMessage => None,
            ItemKind::Tool => Some(v1::SessionUpdate::ToolCallUpdate(
                v1::ToolCallUpdate::new(
                    item_id_string(*item),
                    v1::ToolCallUpdateFields::new()
                        .status(tool_status_v1(*ok))
                        .content(vec![v1::ToolCallContent::from(
                            text.clone().unwrap_or_default(),
                        )]),
                )
                .meta(activity_meta()),
            )),
            ItemKind::Reasoning
            | ItemKind::Permission
            | ItemKind::Subagent
            | ItemKind::ContextCheckpoint => None,
            ItemKind::Question => None,
        },

        // See the module doc comment's "no counterpart in either version"
        // list, plus v1's own note for `TurnCompleted`. The two usage-shaped
        // events need reduced state and are handled by `project_acp_v1`.
        PublicEvent::GenerationProfileSelected { .. }
        | PublicEvent::ChildProgress { .. }
        | PublicEvent::ChildLifecycle { .. }
        | PublicEvent::SessionStarted { .. }
        | PublicEvent::SessionCompacted { .. }
        | PublicEvent::TurnStarted { .. }
        | PublicEvent::MeteringSelected { .. }
        | PublicEvent::FallbackDecision { .. }
        | PublicEvent::ProviderRetry { .. }
        | PublicEvent::ProviderRetrying { .. }
        | PublicEvent::TurnCompleted { .. }
        | PublicEvent::UsageUpdated { .. }
        | PublicEvent::ContextWindowUpdated { .. }
        | PublicEvent::Error { .. }
        | PublicEvent::PlanUpdated { .. }
        | PublicEvent::FilterNotice { .. }
        | PublicEvent::SkillSafety { .. } => None,
    }
}

/// Live and replay ordering for one public event. A tool starts pending, then
/// immediately advances to in-progress under the same ACP id.
pub fn project_updates_v1(event: &PublicEvent, root: &std::path::Path) -> Vec<v1::SessionUpdate> {
    let Some(update) = project_v1_at(event, root) else {
        return Vec::new();
    };
    let progress = if let v1::SessionUpdate::ToolCall(call) = &update {
        Some(v1::SessionUpdate::ToolCallUpdate(
            v1::ToolCallUpdate::new(
                call.tool_call_id.clone(),
                v1::ToolCallUpdateFields::new().status(v1::ToolCallStatus::InProgress),
            )
            .meta(activity_meta()),
        ))
    } else {
        None
    };
    let mut updates = vec![update];
    if let Some(progress) = progress {
        updates.push(progress);
    }
    updates
}

/// Complete live v1 projection including state-dependent usage and tool progress.
pub fn project_acp_updates_v1(
    event: &PublicEvent,
    state_after: &SessionState,
    caps: &ModelCapabilities,
    root: &std::path::Path,
) -> Vec<v1::SessionUpdate> {
    let mut updates = if matches!(event, PublicEvent::PlanUpdated { .. }) {
        vec![project_plan_v1(&state_after.plan)]
    } else if let Some(notice) = hook_notice_v1(event, state_after) {
        vec![notice]
    } else if needs_state(event) {
        project_acp_v1(event, state_after, caps)
            .into_iter()
            .collect()
    } else {
        project_updates_v1(event, root)
    };
    if matches!(
        event,
        PublicEvent::TurnStarted { .. } | PublicEvent::TurnCompleted { .. }
    ) && let Some(plan) = project_objective_v1(state_after.goal.as_ref())
    {
        updates.push(plan);
    }
    updates
}

/// A hook-produced error does not end the turn, so no prompt RPC carries it.
/// The reducer records it in `errors` only, never in `non_hook_errors`; a
/// turn failure is the latest non-hook error and stays with the RPC.
pub(crate) fn hook_notice_v1(
    event: &PublicEvent,
    state_after: &SessionState,
) -> Option<v1::SessionUpdate> {
    let PublicEvent::Error {
        turn,
        item,
        message,
        ..
    } = event
    else {
        return None;
    };
    if state_after.non_hook_errors.last() == Some(message) {
        return None;
    }
    Some(notice_v1(
        Some(&format!(
            "hook-notice-{turn:?}-{item:?}-{}",
            state_after.errors.len()
        )),
        message,
        None,
    ))
}

/// Goals are objectives, never fabricated plan steps.
pub fn project_objective_v1(
    goal: Option<&ego_core::goal::GoalRecord>,
) -> Option<v1::SessionUpdate> {
    Some(v1::SessionUpdate::SessionInfoUpdate(
        v1::SessionInfoUpdate::new().meta(objective_meta(goal?)),
    ))
}

/// The goal metadata keys, the same on both protocol versions.
pub(crate) fn objective_meta(goal: &ego_core::goal::GoalRecord) -> ego_acp::ns::Meta {
    ego_acp::ns::spread(serde_json::json!({
        "objective": goal.objective, "goalId": goal.id, "goalState": goal.state,
        "goalStop": goal.waiting_on.as_ref().or(goal.check_stop.as_ref()).or(goal.blocker_reason.as_ref()),
        "goalContinuationTurns": goal.continuation_turns,
        "goalStatus": if goal.waiting_on.is_some() { "waiting" } else if goal.check_stop.is_some() || goal.state == ego_core::goal::GoalState::Blocked { "stopped" } else { "running" },
    }))
}

/// Full replacement projection of the authoritative ordered plan.
pub fn project_plan_v1(plan: &ego_core::plan::Plan) -> v1::SessionUpdate {
    use ego_core::plan::StepStatus;
    v1::SessionUpdate::Plan(v1::Plan::new(
        plan.steps
            .iter()
            .map(|step| {
                let status = match step.status {
                    StepStatus::Pending
                    | StepStatus::Blocked
                    | StepStatus::Waiting
                    | StepStatus::Cancelled => v1::PlanEntryStatus::Pending,
                    StepStatus::InProgress => v1::PlanEntryStatus::InProgress,
                    StepStatus::Completed => v1::PlanEntryStatus::Completed,
                };
                v1::PlanEntry::new(&step.text, v1::PlanEntryPriority::Medium, status).meta(
                    ego_acp::ns::spread(serde_json::json!({
                        "stepId": step.id, "status": step.status,
                    })),
                )
            })
            .collect(),
    ))
}

/// One outcome flag, two protocol spellings — written once so the two
/// projections cannot disagree about which boolean means failed.
pub(crate) fn tool_status_v1(ok: bool) -> v1::ToolCallStatus {
    match ok {
        true => v1::ToolCallStatus::Completed,
        false => v1::ToolCallStatus::Failed,
    }
}
