//! Usage, cost and rate-limit figures.

use super::*;

/// The `used` and `size` an ACP `UsageUpdate` needs, when both are known.
///
/// `None` whenever either is missing. The ACP RFD says an agent must not send
/// `UsageUpdate` without a context size, and there is no defensible substitute
/// for the other half either: a `used` of zero would claim an empty context,
/// and a `size` guessed from anything but the model's own record would put a
/// real numerator over an invented denominator, which is worse than silence
/// because it looks like information.
///
/// The window the reduction carries wins over `caps` when it has one, because
/// it is the window the generation that reported this occupancy actually ran
/// under. `caps` is what the caller resolved before the turn began, and a turn
/// that fell back to another model no longer runs under it. `caps` is still the
/// answer while no generation has stated a window — a fresh session that has
/// somehow reported occupancy first, and every record written before the
/// occupancy event carried a denominator at all.
pub(crate) fn usage_figures(
    state_after: &SessionState,
    caps: &ModelCapabilities,
) -> Option<(u64, u64)> {
    let size = state_after.context.window.or(caps.max_context_tokens)?;
    Some((state_after.context.used_tokens?, size))
}

/// The cumulative session cost as ACP wants it, when it is known.
///
/// This is the single place where exact money becomes `f64`
/// (`ego_core::cost` keeps everything else exact): ACP's `Cost.amount` is a
/// float, so the conversion has to happen, and confining it to the wire edge
/// means no rounding error can ever be added back into a running total.
pub(crate) fn acp_cost(total: &Money) -> (f64, String) {
    (
        total.amount.to_f64_lossy(),
        total.currency.as_str().to_string(),
    )
}

/// A currency total is incomplete when any generation had no currency price.
pub(crate) fn acp_visible_cost(state: &SessionState) -> Option<&Money> {
    state.cost.known().filter(|_| {
        !state.charges.iter().any(|charge| {
            matches!(
                &charge.cost,
                CostDelta::Known {
                    attribution: CostAttribution::MeteringPolicy { .. },
                    ..
                }
            )
        })
    })
}

/// Whether this event is one only reduced state can answer.
///
/// Both usage-shaped public events land here, and they are the only two: see
/// the module doc comment's "third entry point" section.
pub(crate) fn needs_state(event: &PublicEvent) -> bool {
    matches!(
        event,
        PublicEvent::UsageUpdated { .. } | PublicEvent::ContextWindowUpdated { .. }
    )
}

/// Shared subscription quota, not context-window occupancy.
pub fn rate_limits_v1(limits: &[ego_core::quota::RateLimits]) -> v1::SessionUpdate {
    v1::SessionUpdate::SessionInfoUpdate(
        v1::SessionInfoUpdate::new()
            .meta(ego_acp::ns::one("rateLimits", serde_json::json!(limits))),
    )
}
