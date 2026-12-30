//! Continuation re-admission shares the run transaction and human permission seat.

use super::*;
use crate::permit::{CanonPath, PermissionRequest};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PolicyReadmission {
    previous: ExecObservation,
    approved_by_human: bool,
}

pub(super) fn valid_transition(
    old: &RunSelections,
    current: &RunSelections,
    command: &RunCommand,
) -> bool {
    if old == current {
        return true;
    }
    if !matches!(command, RunCommand::CommandAdmitted { start: false, .. }) {
        return false;
    }
    let Some(readmission) = current.sandbox_readmission.as_ref() else {
        return false;
    };
    if current.sandbox_observation.is_none() {
        return false;
    }
    let mut unchanged = current.clone();
    unchanged.sandbox_observation = old.sandbox_observation.clone();
    unchanged.sandbox_readmission = old.sandbox_readmission.clone();
    unchanged == *old && old.sandbox_observation.as_ref() == Some(&readmission.previous)
}

impl<S: SessionStore, E: RunExecutor, C: Clock, I: IdSource> RunController<S, E, C, I> {
    pub(super) async fn readmit_policy(
        &self,
        snapshot: &RunSnapshot,
        prepared: &mut E::Prepared,
        bindings: &RunExecutionBindings,
        journal: &mut crate::turn::Journal<'_>,
    ) -> Result<RunSelections, RunError> {
        let selections = &snapshot.selections;
        let Some(old) = selections.sandbox_observation.as_ref() else {
            return Ok(selections.clone());
        };
        let Some((observed, probe_evidence)) = self
            .executor
            .execution_observation(prepared, bindings.cancel())
            .await?
        else {
            return Err(RunExecutorError::new("execution authority is not measurable").into());
        };
        if bindings.cancel().is_cancelled() {
            return Err(RunExecutorError::new("execution observation cancelled").into());
        }
        let automatic = if observed.same_measurement(old) {
            None
        } else {
            // This boundary has no active config snapshot with which to validate a
            // permanent receipt. Only session-bound authority can bypass a new answer.
            let approved = journal.state().session_roots.clone();
            Some(
                admit_execution_policy(
                    old,
                    &observed,
                    &approved,
                    CanonPath::new(snapshot.root.as_path()),
                    bindings.human().as_deref(),
                    false,
                    journal,
                    |message| bindings.sink_factory.execution_policy_notice(message),
                )
                .await?,
            )
        };
        // Only an admitted measurement may become the saved authority a later resume compares with.
        journal.append(
            TurnId::new(),
            None,
            None,
            crate::event::domain::EventKind::ExecutionObserved {
                observation: observed.clone(),
                probe_evidence,
            },
        )?;
        let Some(automatic) = automatic else {
            return Ok(selections.clone());
        };
        let mut updated = selections.clone();
        updated.sandbox_readmission = Some(Box::new(PolicyReadmission {
            previous: old.clone(),
            approved_by_human: !automatic,
        }));
        updated.sandbox_observation = Some(observed);
        Ok(updated)
    }
}

/// Decide a measured saved-session authority transition before external effects.
/// Both run-controller continuations and direct terminal sessions use this policy.
///
/// `accept_delta` is the owner's explicit resume option: the delta shown in the
/// notice is allowed without a question. It is journaled as a party decision and
/// covers only this measurement; ceilings were applied before it was measured.
#[allow(clippy::too_many_arguments)]
pub async fn admit_execution_policy(
    previous: &ExecObservation,
    observed: &ExecObservation,
    approved_roots: &[crate::permit::ProfileRoot],
    root: CanonPath,
    human: Option<&dyn crate::permit::HumanApprover>,
    accept_delta: bool,
    journal: &mut crate::turn::Journal<'_>,
    notice: impl Fn(&str) -> Result<(), String>,
) -> Result<bool, RunError> {
    if !observed.retains_write_scope(previous) {
        return Err(RunError::ExecutionPolicyDenied { decided: false });
    }
    let turn = TurnId::new();
    let automatic = observed.not_more_permissive_than_with_roots(previous, approved_roots);
    let message = format!(
        "{} {}",
        observed.changes_from(previous),
        if automatic {
            "Re-admitting under equal or narrower authority."
        } else {
            "Approval is required: current authority may be wider."
        }
    );
    notice(&message).map_err(RunExecutorError::new)?;
    let question =
        (!automatic).then(|| PermissionRequest::execution_policy_readmission(message, root));
    let allowed = if let Some(question) = question {
        let item = ItemId::new();
        let requested = journal.append(
            turn,
            Some(item),
            None,
            crate::event::domain::EventKind::PermissionRequested {
                tool: question.tool().to_owned(),
                escalation: question.why().clone(),
            },
        )?;
        let decision = match human {
            _ if accept_delta => Some(crate::permit::PermissionDecision::Allow),
            Some(human) => Some(human.decide(item, &question).await),
            None => None,
        };
        let allowed = matches!(
            decision,
            Some(
                crate::permit::PermissionDecision::Allow
                    | crate::permit::PermissionDecision::AllowOnce
            )
        );
        journal.append(
            turn,
            Some(item),
            Some(requested),
            crate::event::domain::EventKind::PermissionDecided {
                allowed: Some(allowed),
                by: decision.map(|_| Authority::Party),
                reason: Some(question.to_string()),
            },
        )?;
        allowed
    } else {
        true
    };
    if !allowed {
        return Err(RunError::ExecutionPolicyDenied {
            decided: human.is_some(),
        });
    }
    Ok(automatic)
}
