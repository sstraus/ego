use super::TurnState;
use crate::event::domain::{CancelCause, ExitReason};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum WakeScope<'a> {
    None,
    Turn(&'a TurnState),
    AllOwned,
}

pub(super) fn wake_scope(turn: Option<&TurnState>, exit: ExitReason) -> WakeScope<'_> {
    match (turn, exit) {
        // A stopped checkpoint turn revokes the earlier work that woke it.
        (Some(turn), ExitReason::Cancelled(CancelCause::User)) if turn.checkpoint_continued => {
            WakeScope::AllOwned
        }
        (Some(turn), ExitReason::Cancelled(CancelCause::User)) => WakeScope::Turn(turn),
        _ => WakeScope::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_decision_wake_scope() {
        let turn = TurnState::default();
        let checkpoint = TurnState {
            checkpoint_continued: true,
            ..TurnState::default()
        };
        // Catches revoking another turn's wakes on a direct stop, or treating
        // a host or deadline cancellation as a stop from the operator.
        for (exit, expected) in [
            (
                ExitReason::Completed,
                [WakeScope::None, WakeScope::None, WakeScope::None],
            ),
            (
                ExitReason::Cancelled(CancelCause::User),
                [WakeScope::None, WakeScope::Turn(&turn), WakeScope::AllOwned],
            ),
            (
                ExitReason::Cancelled(CancelCause::Host),
                [WakeScope::None, WakeScope::None, WakeScope::None],
            ),
            (
                ExitReason::Cancelled(CancelCause::Timeout),
                [WakeScope::None, WakeScope::None, WakeScope::None],
            ),
        ] {
            for (turn, expected) in [None, Some(&turn), Some(&checkpoint)]
                .into_iter()
                .zip(expected)
            {
                assert_eq!(wake_scope(turn, exit), expected, "{exit:?} {turn:?}");
            }
        }
    }
}
