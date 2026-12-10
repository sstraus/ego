//! The per-turn count of provider-hosted searches (story 1346-e43c).
//!
//! Anthropic counts `max_uses` across every request of a turn, while other
//! routes count one response; ego keeps its own count from the reported
//! `Usage::web_search_requests` so every route stops at the same turn
//! budget, and stops offering hosted search once the budget is spent.
//! Owned by one [`super::TurnLoop`]: a child agent runs its own loop and so
//! keeps its own count. Recreated loops restore it by joining accepted generation
//! starts in the durable log to the corrected usage ledger, never child spend.

use crate::event::id::TurnId;
use crate::generator::types::HostedSearch;

/// Searches reported in the current turn. A new turn starts from zero.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WebSearchTally {
    turn: Option<TurnId>,
    used: u64,
}

impl WebSearchTally {
    /// Add one generation's reported searches to `turn`'s count.
    pub(crate) fn record(&mut self, turn: TurnId, searches: u64) {
        if self.turn != Some(turn) {
            *self = Self {
                turn: Some(turn),
                used: 0,
            };
        }
        self.used = self.used.saturating_add(searches);
    }

    /// Searches already reported in `turn`.
    pub(crate) fn used(&self, turn: TurnId) -> u64 {
        if self.turn == Some(turn) {
            self.used
        } else {
            0
        }
    }

    /// The hosted search the next generation of `turn` may offer.
    pub(crate) fn hosted_search(
        &self,
        turn: TurnId,
        allow_live_access: bool,
    ) -> Option<HostedSearch> {
        HostedSearch::for_turn(self.used(turn), allow_live_access)
    }
}

impl super::TurnLoop<'_, '_> {
    /// A loop can be recreated while a question or permission keeps the same turn open.
    /// Join the durable start envelope to the accepted ledger rather than assigning
    /// all session usage (including mirrored children) to the resumed turn.
    pub(super) async fn restore_web_search_budget(
        &mut self,
        turn: TurnId,
    ) -> Result<(), crate::store::session_store::StoreError> {
        use std::collections::HashSet;

        use futures::StreamExt;

        use crate::event::domain::EventKind;
        use crate::state::ChargeAttribution;
        use crate::store::session_store::SessionEntry;

        if self.web_searches.turn == Some(turn) {
            return Ok(());
        }
        let state = self.state();
        if !state.charges.iter().any(|charge| {
            let ChargeAttribution::Generation { role, .. } = charge.attribution;
            role == self.generation_role && charge.usage.web_search_requests > 0
        }) {
            self.web_searches.record(turn, 0);
            return Ok(());
        }
        let mut entries = self.journal.entries()?;
        let mut attempts = HashSet::new();
        while let Some(entry) = entries.next().await {
            let SessionEntry::Event(event) = entry? else {
                continue;
            };
            if event.env.turn == turn
                && let EventKind::GenerationStarted { attempt, role, .. } = event.kind
                && role == self.generation_role
                && state.generations.get(&event.env.id) == Some(&attempt)
            {
                attempts.insert(attempt);
            }
        }
        let used = state
            .charges
            .iter()
            .filter(|charge| {
                let ChargeAttribution::Generation { attempt, role, .. } = charge.attribution;
                role == self.generation_role && attempts.contains(&attempt)
            })
            .fold(0_u64, |used, charge| {
                used.saturating_add(charge.usage.web_search_requests)
            });
        self.web_searches = WebSearchTally {
            turn: Some(turn),
            used,
        };
        Ok(())
    }
}
