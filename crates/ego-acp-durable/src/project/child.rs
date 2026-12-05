//! Child-session activity and compaction transitions on v1.

use super::*;

/// A negotiated ego extension on the existing v1 session-info metadata surface.
/// This is not a standard child SessionUpdate variant or a human-input request.
pub fn child_activity_meta(activity: serde_json::Value) -> v1::SessionUpdate {
    v1::SessionUpdate::SessionInfoUpdate(
        v1::SessionInfoUpdate::new().meta(ego_acp::ns::one("childActivity", activity)),
    )
}

/// An in-process compaction: the conversation continues in `targetSessionId`.
/// Sent on the client's session id, before any update of the continuation.
pub fn project_compacted_v1(event: &PublicEvent) -> Option<v1::SessionUpdate> {
    let PublicEvent::SessionCompacted {
        source,
        source_seq,
        target,
    } = event
    else {
        return None;
    };
    Some(v1::SessionUpdate::SessionInfoUpdate(
        v1::SessionInfoUpdate::new().meta(ego_acp::ns::one(
            "compacted",
            serde_json::json!({
                "version": 1,
                "sourceSessionId": source,
                "sourceSeq": source_seq,
                "targetSessionId": target,
            }),
        )),
    ))
}

/// Live identity and outcome. Turn end retracts foreground work, not durable children.
pub fn project_child_activity_v1(event: &PublicEvent) -> Option<v1::SessionUpdate> {
    match event {
        PublicEvent::ChildLifecycle {
            turn,
            item,
            child,
            phase,
        } => Some(child_activity_meta(serde_json::json!({
            "version":1,"kind":"lifecycle","turnId":turn,"itemId":item,"child":child,"phase":phase,
        }))),
        PublicEvent::TurnCompleted { turn, .. } => Some(child_activity_meta(serde_json::json!({
            "version":1,"kind":"clear","turnId":turn,"scope":"foreground",
        }))),
        _ => None,
    }
}

/// Reattach reports only the current roster, never historical starts or human prompts.
pub fn project_child_snapshot_v1(events: &[PublicEvent]) -> v1::SessionUpdate {
    use ego_core::public::ChildPhase;
    let mut children = Vec::new();
    for event in events {
        match event {
            PublicEvent::ChildLifecycle {
                turn,
                item,
                child,
                phase,
            } => {
                children.retain(|(t, i, c)| (t, i, c) != (turn, item, child));
                if matches!(phase, ChildPhase::Started) {
                    children.push((*turn, *item, *child));
                }
            }
            PublicEvent::TurnCompleted { turn, .. } => children.retain(|(t, _, child)| {
                t != turn || matches!(child, ego_core::public::ChildIdentity::Durable { .. })
            }),
            _ => {}
        }
    }
    child_activity_meta(serde_json::json!({
        "version":1,"kind":"snapshot","children":children.into_iter().map(|(turn,item,child)| serde_json::json!({"turnId":turn,"itemId":item,"child":child})).collect::<Vec<_>>()
    }))
}

/// Attach the dispatch identity from reduced durable state, never from display text.
pub(crate) fn correlate_tool_updates(
    updates: &mut [v1::SessionUpdate],
    session: &str,
    state: &SessionState,
) {
    for update in updates {
        let v1::SessionUpdate::ToolCall(call) = update else {
            continue;
        };
        let Ok(item_id) = call.tool_call_id.to_string().parse::<ItemId>() else {
            continue;
        };
        let Some(item) = state
            .items
            .get(&item_id)
            .filter(|item| item.tool_call_started.is_some())
        else {
            continue;
        };
        let id = ego_core::mcp::tool_call_correlation_id(session, item_id, item.call_id.as_deref());
        call.meta
            .get_or_insert_with(Default::default)
            .insert(ego_acp::ns::key("callId"), serde_json::json!(id));
    }
}
