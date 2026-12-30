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

/// One live foreground command's ledger rows, shared across its sink instances.
/// Replay never creates this owner or feeds it historical events.
#[derive(Default)]
pub(crate) struct ForegroundUsage {
    previous: Option<std::collections::HashSet<ego_core::event::id::AttemptId>>,
    rows: std::collections::HashMap<ego_core::event::id::AttemptId, Option<ego_core::state::Usage>>,
}

impl ForegroundUsage {
    pub(crate) fn observe(&mut self, event: &PublicEvent, state: &SessionState) {
        use ego_core::cost::{CostAttribution, CostDelta};
        use ego_core::state::{ChargeAttribution, Usage};

        if !matches!(
            event,
            PublicEvent::TurnStarted { .. }
                | PublicEvent::UsageUpdated { .. }
                | PublicEvent::TurnCompleted { .. }
        ) {
            return;
        }
        if self.previous.is_none() {
            if !matches!(event, PublicEvent::TurnStarted { .. }) {
                return;
            }
            self.previous = Some(
                state
                    .settled_attempts
                    .keys()
                    .chain(state.live_attempts.keys())
                    .copied()
                    .collect(),
            );
        }
        let previous = self
            .previous
            .as_ref()
            .expect("foreground boundary observed");
        for attempt in state
            .settled_attempts
            .keys()
            .chain(state.live_attempts.keys())
        {
            if !previous.contains(attempt) {
                self.rows.entry(*attempt).or_insert(None);
            }
        }
        let mut current = std::collections::HashMap::new();
        for charge in &state.charges {
            let ChargeAttribution::Generation { attempt, .. } = charge.attribution;
            if previous.contains(&attempt.attempt()) {
                continue;
            }
            let row = current
                .entry(attempt.attempt())
                .or_insert(Some(Usage::IDENTITY));
            // Missing reports can have a zero bookkeeping row, even on free
            // models. That row cannot prove a measured zero. Definitely-unsent
            // delivery is the one explicit zero-token exception.
            let known = charge.usage != Usage::IDENTITY
                || matches!(
                    charge.cost,
                    CostDelta::Known {
                        attribution: CostAttribution::DefinitelyUnsent,
                        ..
                    }
                );
            if !known {
                *row = None;
            } else if let Some(usage) = row {
                *row = Self::checked_add(*usage, charge.usage);
            }
        }
        // Replace, do not add: multiple reports/corrections for one attempt
        // must agree with the reduced ledger, not count callbacks. Keep rows
        // from the source when compaction starts a new session's ledger.
        self.rows.extend(current);
    }

    fn checked_add(
        left: ego_core::state::Usage,
        right: ego_core::state::Usage,
    ) -> Option<ego_core::state::Usage> {
        use ego_core::state::Usage;
        Some(Usage {
            uncached_input_tokens: left
                .uncached_input_tokens
                .checked_add(right.uncached_input_tokens)?,
            cache_read_tokens: left
                .cache_read_tokens
                .checked_add(right.cache_read_tokens)?,
            cache_write_tokens: left
                .cache_write_tokens
                .checked_add(right.cache_write_tokens)?,
            cache_write_extended_tokens: left
                .cache_write_extended_tokens
                .checked_add(right.cache_write_extended_tokens)?,
            output_tokens: left.output_tokens.checked_add(right.output_tokens)?,
            reasoning_tokens: left
                .reasoning_tokens
                .zip(right.reasoning_tokens)
                .and_then(|(left, right)| left.checked_add(right)),
            web_search_requests: left
                .web_search_requests
                .saturating_add(right.web_search_requests),
        })
    }

    pub(crate) fn completed(&self) -> Option<v2::Usage> {
        use ego_core::state::Usage;
        if self.rows.is_empty() {
            return None;
        }
        let mut total = Usage::IDENTITY;
        for row in self.rows.values() {
            total = Self::checked_add(total, (*row)?)?;
        }
        let input = total
            .uncached_input_tokens
            .checked_add(total.cache_read_tokens)?
            .checked_add(total.cache_write_tokens)?
            .checked_add(total.cache_write_extended_tokens)?;
        Some(
            v2::Usage::new(
                input.checked_add(total.output_tokens)?,
                input,
                total.output_tokens,
            )
            .thought_tokens(total.reasoning_tokens)
            .cached_read_tokens(total.cache_read_tokens)
            .cached_write_tokens(
                total
                    .cache_write_tokens
                    .checked_add(total.cache_write_extended_tokens)?,
            ),
        )
    }
}
