//! ACP v2 transcript replay from durable conversation frames.

use std::path::Path;

use super::*;

fn card_v2(id: String, text: &str, severity: &str) -> v2::SessionUpdate {
    v2::SessionUpdate::Other(v2::OtherSessionUpdate::new(
        ego_acp::ns::CARD,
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
/// anomaly) are replayed as [`ego_acp::ns::CARD`] when `cards` is set, and dropped
/// otherwise. Child lifecycle facts are not transcript.
pub fn project_replay_v2(
    frames: &[ReplayFrame],
    root: &Path,
    cards: bool,
) -> Vec<v2::SessionUpdate> {
    prime_replayed_chunks(project_replay_frames_v2(frames, root, cards))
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

fn project_replay_frames_v2(
    frames: &[ReplayFrame],
    root: &Path,
    cards: bool,
) -> Vec<v2::SessionUpdate> {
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
                event => super::v2_projection::project_v2_with_history(
                    event,
                    Some(root),
                    Some(&frame.state),
                ),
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
