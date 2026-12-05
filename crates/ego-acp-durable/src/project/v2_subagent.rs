//! Child tasks as v2 `subagent_update`.
//!
//! Every v2 client understands `subagent_update`. A child is named by the
//! session it runs in: a durable child's own session, or for a foreground
//! child (which owns no durable run) its turn. Children never appear in
//! `session/list` and cannot be resumed directly; their parent drives them.

use super::*;
use ego_acp::errors::TURN_FAILED;
use ego_acp::ns::key;
use ego_core::public::{ChildIdentity, ChildOutcome, ChildPhase};

/// The `sessionId` a child is reported under.
pub fn child_session_id(child: &ChildIdentity) -> String {
    match child {
        ChildIdentity::Durable { run, .. } => run.session_id().to_string(),
        ChildIdentity::Foreground { turn } => match serde_json::to_value(turn) {
            Ok(serde_json::Value::String(turn)) => turn,
            _ => format!("{turn:?}"),
        },
    }
}

/// The state a child reports: `running` once started, `idle` with its
/// outcome once settled.
fn child_state(phase: &ChildPhase) -> v2::StateUpdate {
    let outcome = match phase {
        ChildPhase::Started => return running_v2(),
        ChildPhase::Settled { outcome } => outcome,
    };
    let stop_reason = match outcome {
        ChildOutcome::Completed => v2::StopReason::EndTurn,
        ChildOutcome::Interrupted | ChildOutcome::Cancelled => v2::StopReason::Cancelled,
        ChildOutcome::Failed => v2::StopReason::Error(
            v2::ErrorStopReason::new().error(
                v2::Error::new(TURN_FAILED, "the child task failed")
                    .data(serde_json::json!({ "kind": "child_failed" })),
            ),
        ),
    };
    v2::StateUpdate::Idle(v2::IdleStateUpdate::new().stop_reason(stop_reason))
}

/// One child lifecycle fact as a `subagent_update`; `None` for any other event.
pub fn project_child_v2(event: &PublicEvent) -> Option<v2::SessionUpdate> {
    let PublicEvent::ChildLifecycle {
        item, child, phase, ..
    } = event
    else {
        return None;
    };
    let mut meta = v2::Meta::new();
    meta.insert(
        key("parentToolCallId"),
        serde_json::json!(item_id_string(*item)),
    );
    meta.insert(
        key("durable"),
        serde_json::json!(matches!(child, ChildIdentity::Durable { .. })),
    );
    Some(v2::SessionUpdate::SubagentUpdate(
        v2::SubagentUpdate::new(child_session_id(child))
            .state(child_state(phase))
            .meta(meta),
    ))
}
