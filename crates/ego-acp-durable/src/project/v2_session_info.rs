//! ego metadata that v2 carries on the standard `session_info_update`.
//!
//! v2 has no standard field for a provider wait, a goal, a hold, quota or
//! session lineage. Its `session_info_update._meta` is a patch by top-level
//! key (a key set to `null` is removed), which is the v1 rule these keys were
//! designed for, so each travels under the same `it.straus.ego/<name>` key
//! and value as on v1.

use super::*;
use agent_client_protocol_schema::MaybeUndefined;

/// A `session_info_update` that patches only `meta`.
pub fn session_info_v2(meta: v2::Meta) -> v2::SessionUpdate {
    v2::SessionUpdate::SessionInfoUpdate(v2::SessionInfoUpdate::new().meta(meta))
}

/// The provider wait of a retry event, as `_meta["it.straus.ego/providerRetry"]`.
pub fn provider_retry_v2(event: &PublicEvent) -> Option<v2::SessionUpdate> {
    provider_retry_status(event)
        .map(|status| session_info_v2(ego_acp::ns::one("providerRetry", status)))
}

/// The patch that clears a provider wait.
pub fn provider_retry_cleared_v2() -> v2::SessionUpdate {
    session_info_v2(ego_acp::ns::one("providerRetry", serde_json::Value::Null))
}

/// The current goal, as the flat objective keys v1 uses.
pub fn project_objective_v2(
    goal: Option<&ego_core::goal::GoalRecord>,
) -> Option<v2::SessionUpdate> {
    Some(session_info_v2(objective_meta(goal?)))
}

/// Shared subscription quota, as `_meta["it.straus.ego/rateLimits"]`.
pub fn rate_limits_v2(limits: &[ego_core::quota::RateLimits]) -> v2::SessionUpdate {
    session_info_v2(ego_acp::ns::one("rateLimits", serde_json::json!(limits)))
}

/// Mark one replayed update as history inherited from an ancestor session
/// with `_meta["it.straus.ego/inherited"]: true`. A replayed durable card
/// carries the mark in its own `_meta` field.
pub(crate) fn mark_inherited_v2(update: &mut v2::SessionUpdate) {
    let mark =
        |meta: &mut v2::Meta| ego_acp::ns::set(meta, "inherited", serde_json::Value::Bool(true));
    match update {
        v2::SessionUpdate::UserMessageChunk(chunk)
        | v2::SessionUpdate::AgentMessageChunk(chunk)
        | v2::SessionUpdate::AgentThoughtChunk(chunk) => mark(chunk.meta.get_or_insert_default()),
        v2::SessionUpdate::UserMessage(message) => mark_patch(&mut message.meta, mark),
        v2::SessionUpdate::AgentMessage(message) => mark_patch(&mut message.meta, mark),
        v2::SessionUpdate::ToolCallUpdate(call) => mark_patch(&mut call.meta, mark),
        v2::SessionUpdate::ToolCallContentChunk(chunk) => mark(chunk.meta.get_or_insert_default()),
        v2::SessionUpdate::PlanUpdate(plan) => mark(plan.meta.get_or_insert_default()),
        v2::SessionUpdate::Other(other) => {
            let meta = other
                .fields
                .entry("_meta".to_owned())
                .or_insert_with(|| serde_json::Value::Object(v2::Meta::new()));
            if let serde_json::Value::Object(meta) = meta {
                mark(meta);
            }
        }
        _ => {}
    }
}

fn mark_patch(meta: &mut MaybeUndefined<v2::Meta>, mark: impl Fn(&mut v2::Meta)) {
    let mut current = match std::mem::take(meta) {
        MaybeUndefined::Value(current) => current,
        _ => v2::Meta::new(),
    };
    mark(&mut current);
    *meta = MaybeUndefined::Value(current);
}
