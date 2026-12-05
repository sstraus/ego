//! The worklist as a v2 `plan_update`.
//!
//! v2 identifies a plan by `planId` and replaces its entries on every update.
//! ego has one worklist per session, so it is always the plan [`PLAN_ID`].
//! The standard statuses are pending, in progress, completed and cancelled;
//! ego's blocked and waiting steps are reported as `pending` with the real
//! status in the entry's `it.straus.ego/status`.

use super::*;
use ego_acp::ns::key;
use ego_core::plan::{Plan, PlanUpdate, StepStatus};

/// The `planId` of the session's worklist.
pub const PLAN_ID: &str = "worklist";

/// The whole worklist as one `plan_update`, or `plan_removed` once it is empty.
pub fn project_plan_v2(plan: &Plan) -> v2::SessionUpdate {
    if plan.steps.is_empty() {
        return v2::SessionUpdate::PlanRemoved(v2::PlanRemoved::new(PLAN_ID));
    }
    let entries = plan
        .steps
        .iter()
        .map(|step| {
            let status = match step.status {
                StepStatus::Pending | StepStatus::Blocked | StepStatus::Waiting => {
                    v2::PlanEntryStatus::Pending
                }
                StepStatus::InProgress => v2::PlanEntryStatus::InProgress,
                StepStatus::Completed => v2::PlanEntryStatus::Completed,
                StepStatus::Cancelled => v2::PlanEntryStatus::Cancelled,
            };
            let mut meta = v2::Meta::new();
            meta.insert(key("stepId"), serde_json::json!(step.id));
            meta.insert(key("status"), serde_json::json!(step.status));
            if let Some(reason) = &step.reason {
                meta.insert(key("reason"), serde_json::json!(reason));
            }
            v2::PlanEntry::new(&step.text, v2::PlanEntryPriority::Medium, status).meta(meta)
        })
        .collect();
    v2::SessionUpdate::PlanUpdate(v2::PlanUpdate::new(v2::PlanUpdateContent::Items(
        v2::PlanItems::new(PLAN_ID, entries),
    )))
}

/// The worklist after `update`.
///
/// The reduction after the event already holds it. Every plan operation is
/// idempotent, so folding `update` onto that reduction changes nothing; it
/// only matters to a publisher that hands over a reduction without it. An
/// operation the reduction cannot take leaves the reduction as it is.
pub(crate) fn plan_after(update: &PlanUpdate, state_after: &SessionState) -> Plan {
    let mut plan = state_after.plan.clone();
    if plan.apply(update).is_err() {
        return state_after.plan.clone();
    }
    plan
}
