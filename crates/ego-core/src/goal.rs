//! Persistent session-goal state and transitions.

pub(crate) mod continuation;

use serde::{Deserialize, Serialize};

use crate::ceiling::Ceilings;
use crate::event::id::{GoalId, Seq, TurnId};
use crate::store::evidence::EvidenceRef;

/// Exact host text can withhold an automatic follow-up, never grant authority.
pub(crate) fn wake_notice(text: &str) -> bool {
    let Some(body) = text.strip_prefix("[TUIC] ") else {
        return false;
    };
    body == "message available — read it with: agent action=inbox"
        || body.split("; ").all(|clause| {
            let Some((id, status)) = clause
                .strip_prefix("child agent ")
                .and_then(|s| s.split_once(" is now "))
            else {
                return false;
            };
            id.len() == 8
                && id.bytes().all(|b| b.is_ascii_hexdigit())
                && matches!(status, "idle" | "recovery-ended")
        })
}

/// Automatic work pauses at this allowance until the operator resumes it.
pub const AUTOMATIC_CONTINUATION_LIMIT: u32 = 20;

/// Consecutive distinct-turn observations needed to block an active goal.
pub const BLOCKER_OBSERVATION_LIMIT: u64 = 5;

/// Authority responsible for a goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalOwner {
    Operator,
    Automated,
    /// Independent session goal evaluator.
    Check,
}

/// Current state of a persistent goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalState {
    Active,
    Achieved,
    Blocked,
    Cancelled,
}

/// An observation that may change a goal's reduced state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum GoalTransition {
    /// End continuation without attesting achievement or changing ownership.
    Cancelled {
        cancelled_by: GoalOwner,
    },
    /// Operator grants more automatic work without replacing the goal.
    AllowanceExtended {
        turns: u32,
    },
    /// A known dependency defers automatic continuation until an inbound event.
    Waiting {
        reason: String,
    },
    /// This condition requires operator action, not another work turn.
    Blocked {
        reason: String,
    },
    BlockerObserved {
        reason: String,
    },
    Achieved {
        attested_by: GoalOwner,
        evidence: Option<EvidenceRef>,
    },
}

/// A goal transition that would contradict its durable authority or state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalRefusal {
    NoActiveGoal,
    StaleGoal,
    InvalidExtension,
    AutomaticNotPaused,
    AlreadyTerminal(GoalState),
    ActiveGoalExists,
    IndependentWorkRemains,
    AutomaticWorkPaused,
    AutomaticContinuationExhausted { used: u32, allowed: u32 },
    AutomaticContinuationStopped { used: u32, allowed: u32 },
    EvidenceRequired,
    CancellationWouldWiden,
}

impl std::fmt::Display for GoalRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidExtension => formatter.write_str(
                "goal extension requires a positive turn count and must not overflow the allowance",
            ),
            Self::AutomaticNotPaused => {
                formatter.write_str("only an exhausted active automatic goal can be resumed")
            }
            Self::NoActiveGoal => formatter.write_str("session has no active goal"),
            Self::StaleGoal => formatter.write_str("goal_id does not name the current goal"),
            Self::AlreadyTerminal(state) => write!(formatter, "goal is already {state:?}"),
            Self::ActiveGoalExists => formatter.write_str("session already has an active goal"),
            Self::IndependentWorkRemains => formatter.write_str(
                "independent worklist actions remain; mark only the dependent action blocked and continue authorized work",
            ),
            Self::AutomaticWorkPaused => formatter.write_str(
                "the operator stopped automatic work for this request, so a goal cannot be created now; finish or answer the request without a goal, and retrying unchanged cannot help until a new user request or an explicit operator goal arrives",
            ),
            Self::AutomaticContinuationExhausted { used, allowed } => write!(formatter,
                "cannot wait: the automatic continuation allowance is exhausted ({used}/{allowed} used), so dependency evidence cannot resume this goal automatically; background results are retained for inspection on a user-requested turn; report that an operator must explicitly resume the goal with additional allowance for automatic work; retrying wait unchanged cannot help",
            ),
            Self::AutomaticContinuationStopped { used, allowed } => write!(formatter,
                "cannot wait: an automatic continuation stop is recorded ({used}/{allowed} used), so dependency evidence cannot resume this goal automatically; background results are retained for inspection on a user-requested turn; report the stop and request operator action or a user prompt; retrying wait unchanged cannot help",
            ),
            Self::EvidenceRequired => {
                formatter.write_str("automated goal achievement requires evidence")
            }
            Self::CancellationWouldWiden => formatter
                .write_str("the model may cancel only an automatic (model-owned) goal; operator goals require the operator"),
        }
    }
}

impl std::error::Error for GoalRefusal {}

/// A model request has one explicit operation and never replaces an active goal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GoalRequest {
    Create { objective: String },
    Cancel { goal_id: GoalId },
    Complete { goal_id: GoalId, evidence: String },
    Wait { goal_id: GoalId, reason: String },
    NeedsOperator { goal_id: GoalId, reason: String },
}

impl GoalRequest {
    pub(crate) fn parse(value: serde_json::Value) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Arguments {
            operation: Operation,
            objective: Option<String>,
            goal_id: Option<GoalId>,
            reason: Option<String>,
            evidence: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Operation {
            Create,
            Cancel,
            Complete,
            Wait,
            NeedsOperator,
        }
        let args: Arguments = serde_json::from_value(value).map_err(|error| error.to_string())?;
        let valid_note = |text: &str| {
            !text.trim().is_empty() && text.len() <= 4096 && !text.chars().any(char::is_control)
        };
        match (args.operation, args.objective, args.goal_id, args.reason, args.evidence) {
            (Operation::Create, Some(objective), None, None, None) if !objective.trim().is_empty() => {
                Ok(Self::Create { objective })
            }
            (Operation::Cancel, None, Some(goal_id), None, None) => Ok(Self::Cancel { goal_id }),
            (Operation::Complete, None, Some(goal_id), None, Some(evidence)) if valid_note(&evidence) => {
                Ok(Self::Complete { goal_id, evidence })
            }
            (Operation::Wait, None, Some(goal_id), Some(reason), None) if valid_note(&reason) => {
                Ok(Self::Wait { goal_id, reason })
            }
            (Operation::NeedsOperator, None, Some(goal_id), Some(reason), None) if valid_note(&reason) => {
                Ok(Self::NeedsOperator { goal_id, reason })
            }
            _ => Err("create requires only a nonempty objective; cancel requires only goal_id; complete requires goal_id and evidence; wait and needs_operator require goal_id and reason. Evidence and reasons must be nonempty, at most 4096 bytes, and contain no control characters.".into()),
        }
    }
}

pub(crate) fn descriptor() -> crate::generator::types::ToolDescriptor {
    crate::generator::types::ToolDescriptor {
        name: "goal".into(),
        description: "Create an automatic goal only for a requested work-and-verification cycle, not for simple answers. Use create with objective (the outcome and verification, not a worklist). For an active goal use its exact goal_id. After auditing its acceptance evidence, report success with complete and a short evidence summary. Use wait with a concrete in-flight dependency or external event when no independent authorized work remains; do not poll or spend turns confirming a known wait. After checking a wake notice, if the dependency is still pending and no work is actionable, call wait again in that turn with the pending reason. Use needs_operator with the action the operator must take when no independent authorized work remains. Do not use these operations for intermediate updates. Use cancel only on a model-owned goal; do not replace an active goal or change its text or ownership. Cancellation preserves the journal and worklist and does not kill tools or children. Automatic continuations are bounded.".into(),
        parameters: serde_json::json!({
            "type": "object",
            "required": ["operation"],
            "additionalProperties": false,
            "properties": {
                "operation": {"type": "string", "enum": ["create", "cancel", "complete", "wait", "needs_operator"]},
                "objective": {"type": ["string", "null"], "minLength": 1},
                "goal_id": {"type": ["string", "null"], "description": "Exact current goal identity from the active-goal block or creation result."},
                "evidence": {"type": ["string", "null"], "description": "For complete: evidence that the objective was met."},
                "reason": {"type": ["string", "null"], "description": "For wait: what event is pending. For needs_operator: what action is required."}
            }
        }),
    }
}

/// Immutable goal facts plus the current blocker audit projected by replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalRecord {
    pub id: GoalId,
    pub objective: String,
    pub owner: GoalOwner,
    pub ceilings: Ceilings,
    pub derived_from: Option<GoalId>,
    pub created_seq: Seq,
    pub state: GoalState,
    #[serde(default)]
    pub continuation_turns: u32,
    #[serde(default)]
    pub continuation_budget: Option<u32>,
    #[serde(default)]
    pub check_stop: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<String>,
    /// A wait released by input or independent work, pending dependency evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_wait: Option<String>,
    pub blocker_reason: Option<String>,
    pub blocker_observations: u64,
    pub achieved_by: Option<GoalOwner>,
    pub achievement_evidence: Option<EvidenceRef>,
    /// An operator stop pauses automatic work until a new user request or an
    /// explicit operator goal. Replay derives it, so resume and compaction keep it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub automatic_work_paused: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) blocker_turns: Vec<TurnId>,
}

impl GoalRecord {
    pub(crate) fn admits_cancellation_by(&self, actor: GoalOwner) -> Result<(), GoalRefusal> {
        if actor == GoalOwner::Operator
            || (actor == GoalOwner::Automated && self.owner == GoalOwner::Automated)
        {
            Ok(())
        } else {
            Err(GoalRefusal::CancellationWouldWiden)
        }
    }

    /// The first admission may honor a smaller operator limit, never widen an automatic one.
    pub(crate) fn may_configure_allowance(&self, turns: u32) -> bool {
        self.continuation_budget.is_none()
            || (self.owner == GoalOwner::Automated
                && self.continuation_turns == 0
                && self
                    .continuation_budget
                    .is_some_and(|current| turns < current))
    }

    /// Check whether this record may accept a transition without widening its authority.
    pub fn admits(&self, transition: &GoalTransition) -> Result<(), GoalRefusal> {
        if self.state != GoalState::Active {
            return Err(GoalRefusal::AlreadyTerminal(self.state));
        }
        if let GoalTransition::Cancelled { cancelled_by } = transition {
            self.admits_cancellation_by(*cancelled_by)?;
        }
        if let GoalTransition::AllowanceExtended { turns } = transition
            && (*turns == 0
                || self
                    .continuation_budget
                    .unwrap_or(20) // Legacy extension events replay against the historical allowance.
                    .checked_add(*turns)
                    .is_none())
        {
            return Err(GoalRefusal::InvalidExtension);
        }
        if let GoalTransition::Achieved {
            attested_by,
            evidence,
        } = transition
            && *attested_by != GoalOwner::Operator
            && evidence.is_none()
        {
            return Err(GoalRefusal::EvidenceRequired);
        }
        Ok(())
    }

    /// Dependency evidence, a new wait or a terminal state ends the wait.
    pub(crate) fn release_wait(&mut self) {
        self.waiting_on = None;
        self.released_wait = None;
    }

    /// Operator input may carry the awaited evidence, so it admits work, but
    /// the wait is remembered until a continuation shows progress or evidence.
    pub(crate) fn release_wait_for_input(&mut self) {
        if let Some(reason) = self.waiting_on.take() {
            self.released_wait = Some(reason);
        }
    }

    pub(crate) fn observe_blocker(&mut self, turn: TurnId, reason: &str) {
        if self.state != GoalState::Active {
            return;
        }

        let normalized = normalize_reason(reason);
        let same_condition = self
            .blocker_reason
            .as_deref()
            .is_some_and(|current| normalize_reason(current) == normalized);
        if !same_condition {
            self.blocker_reason = Some(reason.to_owned());
            self.blocker_turns.clear();
        }
        if self.blocker_turns.contains(&turn) {
            return;
        }

        self.blocker_turns.push(turn);
        self.blocker_observations = self.blocker_turns.len() as u64;
        if self.blocker_observations >= BLOCKER_OBSERVATION_LIMIT {
            self.state = GoalState::Blocked;
        }
    }

    pub(crate) fn clear_blocker_after_completed_turn(&mut self, turn: TurnId) {
        if self.state == GoalState::Active
            && self
                .blocker_turns
                .last()
                .is_some_and(|observed| *observed != turn)
        {
            self.blocker_reason = None;
            self.blocker_observations = 0;
            self.blocker_turns.clear();
        }
    }
}

fn normalize_reason(reason: &str) -> String {
    let mut normalized = String::new();
    for word in reason.split_whitespace() {
        if !normalized.is_empty() {
            normalized.push(' ');
        }
        normalized.extend(word.chars().flat_map(char::to_lowercase));
    }
    normalized
}
