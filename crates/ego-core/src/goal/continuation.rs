use super::{AUTOMATIC_CONTINUATION_LIMIT, GoalRecord, GoalState};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GoalCheck {
    Wait,
    StopRunLimit,
    CheckTokens { exhausted_turns: Option<u32> },
}

impl GoalCheck {
    pub(crate) fn stop_reason(&self, tokens_reached: bool) -> Option<String> {
        match self {
            Self::Wait => None,
            Self::StopRunLimit => Some("run max-turns reached".into()),
            Self::CheckTokens { .. } if tokens_reached => {
                Some("goal check token budget reached".into())
            }
            Self::CheckTokens { exhausted_turns } => {
                exhausted_turns.map(|turns| format!("goal continuation budget exhausted ({turns})"))
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ContinuationDecision<'a> {
    Stop,
    Fallback,
    Goal {
        goal: &'a GoalRecord,
        allowance: u32,
        check: GoalCheck,
    },
}

fn configured_allowance(goal: &GoalRecord, configured: Option<u32>) -> u32 {
    let configured = configured.unwrap_or(AUTOMATIC_CONTINUATION_LIMIT);
    if goal.may_configure_allowance(configured) {
        configured
    } else {
        goal.continuation_budget
            .unwrap_or(AUTOMATIC_CONTINUATION_LIMIT)
    }
}

/// A parked goal promises that dependency evidence can resume automatic work.
/// Check the same effective allowance used by continuation admission, before idle
/// has necessarily persisted the configured limit.
pub(crate) fn wait_refusal(
    goal: &GoalRecord,
    configured: Option<u32>,
) -> Option<super::GoalRefusal> {
    let used = goal.continuation_turns;
    let allowed = configured_allowance(goal, configured);
    if goal.check_stop.is_some() {
        Some(super::GoalRefusal::AutomaticContinuationStopped { used, allowed })
    } else if used >= allowed {
        Some(super::GoalRefusal::AutomaticContinuationExhausted { used, allowed })
    } else {
        None
    }
}

pub(crate) fn automatic_work_stopped(
    paused: bool,
    goal: Option<&GoalRecord>,
    configured: Option<u32>,
) -> bool {
    paused
        || goal.is_some_and(|goal| {
            goal.state == GoalState::Blocked
                || (goal.state == GoalState::Active
                    && goal.continuation_turns >= configured_allowance(goal, configured))
        })
}

/// Decide what can follow the last work turn. Its turn still counts against
/// the run limit; the scheduler decrements the allowance when admitting the next.
pub(crate) fn continuation_decision(
    goal: Option<&GoalRecord>,
    configured: Option<u32>,
    run_turns_left: Option<u32>,
) -> ContinuationDecision<'_> {
    let run_limit = run_turns_left.is_some_and(|left| left <= 1);
    match goal {
        Some(goal) if goal.state == GoalState::Active => {
            let allowance = configured_allowance(goal, configured);
            let check = if goal.waiting_on.is_some() {
                GoalCheck::Wait
            } else if run_limit {
                GoalCheck::StopRunLimit
            } else {
                GoalCheck::CheckTokens {
                    exhausted_turns: (goal.continuation_turns >= allowance)
                        .then_some(goal.continuation_turns),
                }
            };
            ContinuationDecision::Goal {
                goal,
                allowance,
                check,
            }
        }
        Some(goal) if goal.state == GoalState::Blocked => ContinuationDecision::Stop,
        _ if run_limit => ContinuationDecision::Stop,
        _ => ContinuationDecision::Fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goal::GoalOwner;

    fn goal(state: GoalState, waiting: bool, turns: u32) -> GoalRecord {
        GoalRecord {
            id: crate::event::id::GoalId::new(),
            objective: "Verify the result".into(),
            owner: GoalOwner::Operator,
            ceilings: Default::default(),
            derived_from: None,
            created_seq: crate::event::id::Seq::ZERO,
            state,
            continuation_turns: turns,
            continuation_budget: Some(3),
            check_stop: None,
            waiting_on: waiting.then(|| "child result".into()),
            released_wait: None,
            blocker_reason: None,
            blocker_observations: 0,
            achieved_by: None,
            achievement_evidence: None,
            automatic_work_paused: false,
            blocker_turns: Vec::new(),
        }
    }

    #[test]
    fn policy_decision_goal_continuation() {
        use GoalState::*;
        // Catches polling a known wait, using fallback with a blocked goal,
        // and changes to stop priority when multiple allowances are exhausted.
        let cases = [
            (None, false, 0, None, false, false, "fallback"),
            (None, false, 0, Some(1), false, false, "stop"),
            (Some(Blocked), false, 0, None, false, true, "stop"),
            (Some(Achieved), false, 3, None, false, false, "fallback"),
            (Some(Cancelled), false, 3, None, false, false, "fallback"),
            (Some(Active), true, 3, Some(1), true, true, "wait"),
            (Some(Active), true, 1, None, false, false, "wait"),
            (Some(Active), false, 1, Some(2), false, false, "continue"),
            (
                Some(Active),
                false,
                3,
                Some(1),
                true,
                true,
                "run max-turns reached",
            ),
            (
                Some(Active),
                false,
                3,
                None,
                true,
                true,
                "goal check token budget reached",
            ),
            (
                Some(Active),
                false,
                3,
                None,
                false,
                true,
                "goal continuation budget exhausted (3)",
            ),
        ];
        for (state, waiting, turns, left, tokens, stopped, expected) in cases {
            let goal = state.map(|state| goal(state, waiting, turns));
            assert_eq!(
                automatic_work_stopped(false, goal.as_ref(), Some(1)),
                stopped
            );
            assert!(automatic_work_stopped(true, goal.as_ref(), Some(1)));
            let actual = match continuation_decision(goal.as_ref(), Some(1), left) {
                ContinuationDecision::Stop => "stop".into(),
                ContinuationDecision::Fallback => "fallback".into(),
                ContinuationDecision::Goal {
                    allowance, check, ..
                } => {
                    assert_eq!(allowance, 3, "the current operator grant persists");
                    if check == GoalCheck::Wait {
                        "wait".into()
                    } else {
                        check
                            .stop_reason(tokens)
                            .unwrap_or_else(|| "continue".into())
                    }
                }
            };
            assert_eq!(actual, expected, "{state:?} {waiting} {turns} {left:?}");
        }
    }
}
