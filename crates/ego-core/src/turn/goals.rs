use super::*;
use crate::goal::continuation::{ContinuationDecision, GoalCheck, continuation_decision};

impl<'session: 'turn, 'turn> TurnLoop<'session, 'turn> {
    /// Configure goal admission and an optional automatic work-turn limit.
    pub fn with_goal(
        mut self,
        objective: Option<String>,
        continuation_budget: impl Into<Option<u32>>,
    ) -> Self {
        self.initial_goal = objective;
        self.goal_continuation_budget = continuation_budget.into();
        self
    }

    pub fn with_goal_policy(mut self, ceilings: crate::ceiling::Ceilings) -> Self {
        self.goal_ceilings = ceilings;
        self
    }

    pub fn set_turn_allowance(&mut self, remaining: Option<u32>) {
        self.run_turns_left = remaining;
    }

    pub(super) fn idle_continuation(
        &self,
        turn: TurnId,
        owned_evidence: bool,
    ) -> Result<Option<TurnContinuation>, StoreError> {
        let state = self.state();
        match continuation_decision(
            state.goal.as_ref(),
            self.goal_continuation_budget,
            self.run_turns_left,
        ) {
            ContinuationDecision::Stop => return Ok(None),
            ContinuationDecision::Fallback => {}
            ContinuationDecision::Goal {
                goal,
                allowance,
                check,
            } => {
                if goal.may_configure_allowance(allowance) {
                    self.journal.append_goal_event(
                        turn,
                        None,
                        goal.id,
                        EventKind::GoalCheckConfigured {
                            id: goal.id,
                            continuation_budget: allowance,
                        },
                    )?;
                }
                if check == GoalCheck::Wait {
                    return Ok(None);
                }
                if let Some(reason) = goal.released_wait.clone()
                    && should_restore_wait(&state, turn)
                    && self.journal.append_goal_event(
                        turn,
                        None,
                        goal.id,
                        EventKind::GoalTransitioned {
                            id: goal.id,
                            transition: crate::goal::GoalTransition::Waiting { reason },
                        },
                    )?
                {
                    return Ok(None);
                }
                if self.record_goal_stop(turn, goal, check)? {
                    return Ok(None);
                }
                return Ok(Some(TurnContinuation::Goal {
                    id: goal.id,
                    text: "Continue the active goal with the next useful authorized work. If the outcome is met, report the evidence. If only a known wait or operator action remains, report it without polling.".into(),
                }));
            }
        }
        Ok(state
            .plan
            .continuation_text()
            .map(TurnContinuation::Worklist)
            .or_else(|| {
                (!self.external_reprompt)
                    .then(|| managed_report::missing_report(&state))
                    .flatten()
                    .map(TurnContinuation::Report)
            })
            .or_else(|| owned_evidence.then_some(TurnContinuation::OwnedEvidence)))
    }

    pub(super) fn record_goal_stop(
        &self,
        turn: TurnId,
        goal: &crate::goal::GoalRecord,
        check: GoalCheck,
    ) -> Result<bool, StoreError> {
        let tokens_reached = matches!(check, GoalCheck::CheckTokens { .. })
            && tokens_reached(self.config.token_ceiling, &self.budget_usage()?);
        let Some(reason) = check.stop_reason(tokens_reached) else {
            return Ok(false);
        };
        if goal.check_stop.as_ref() != Some(&reason) {
            self.journal.append_goal_event(
                turn,
                None,
                goal.id,
                EventKind::GoalCheckStopped {
                    id: goal.id,
                    reason,
                },
            )?;
        }
        Ok(true)
    }

    pub(super) fn run_model_goal(
        &mut self,
        turn: TurnId,
        request: crate::goal::GoalRequest,
    ) -> Result<ToolOutcome, StoreError> {
        let result = self.journal.model_goal(
            turn,
            request,
            self.goal_continuation_budget,
            &self.goal_ceilings,
            self.tools.evidence_store(),
        )?;
        Ok(ToolOutcome::Answered {
            ok: result.is_ok(),
            result: ToolResult::builtin(match result {
                Ok(goal) => serde_json::json!({
                    "goal_id": goal.id, "state": goal.state,
                    "objective": goal.objective, "owner": goal.owner,
                })
                .to_string(),
                Err(crate::goal::GoalRefusal::ActiveGoalExists) => {
                    "active goal text and ownership cannot be replaced by the model".into()
                }
                Err(error) => error.to_string(),
            }),
        })
    }
}

/// Input admits its own turn, not an idle continuation of a dependency wait.
/// Actual evidence clears the remembered wait; independent work is checked by
/// append_goal_event before the wait can be restored.
fn should_restore_wait(state: &crate::state::SessionState, turn: TurnId) -> bool {
    use crate::state::ItemKind;
    let mut continuation = false;
    let mut tool_call = false;
    for item in state.items.values().filter(|item| item.turn == turn) {
        match item.kind {
            ItemKind::ToolCall => tool_call = true,
            ItemKind::GoalContinuation => continuation = true,
            ItemKind::UserPrompt => return true,
            _ => {}
        }
    }
    continuation && !tool_call
}
