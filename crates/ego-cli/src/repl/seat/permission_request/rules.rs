use super::super::question::answer_question;
use super::*;

pub(super) fn remember_permission(
    editor: &mut Reedline,
    surface: &mut ModalSurface<'_>,
    request: &PermissionRequest,
) -> Result<String, String> {
    let presentation = request
        .presentation()
        .ok_or_else(|| "this permission request has no presentation facts".to_owned())?;
    let mut plan = presentation
        .suggested_remember_plan()
        .map_err(str::to_owned)?
        .clone();
    if let Some(server_plan) = plan.server_scope() {
        let rules = |plan: &ego_core::config::rule_management::RememberPlan| {
            plan.candidates
                .iter()
                .map(|rule| ego_core::permit::terminal_safe(&rule.to_string()))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let question = QuestionRequest::new(
            "Remember which scope?",
            QuestionMode::Single,
            vec![
                QuestionOption::new("tool", format!("Only these tools: {}", rules(&plan))),
                QuestionOption::new(
                    "server",
                    format!(
                        "All current and future tools of this server: {}",
                        rules(&server_plan)
                    ),
                ),
            ],
            false,
        );
        // This follow-up uses ordinary question input, not the approval hotkeys.
        surface
            .status
            .lock()
            .expect("surface status lock")
            .permission_modal = false;
        let answer = answer_question(editor, surface, &question);
        surface
            .status
            .lock()
            .expect("surface status lock")
            .permission_modal = true;
        match answer {
            QuestionOutcome::Answered(QuestionAnswer::Single(choice)) if choice == "tool" => {}
            QuestionOutcome::Answered(QuestionAnswer::Single(choice)) if choice == "server" => {
                plan = server_plan
            }
            _ => return Err("scope selection cancelled".into()),
        }
    }
    let application = surface
        .status
        .lock()
        .map_err(|_| "the permission surface is unavailable".to_owned())?
        .permission_rules
        .clone()
        .ok_or_else(|| "the atomic permission-rule application is unavailable".to_owned())?;
    application
        .remember_allow(plan)
        .map_err(|error| error.to_string())
}

/// `g`: store the rule for the whole program family the owner already approved repeatedly.
pub(super) fn generalize(
    surface: &mut ModalSurface<'_>,
    request: &PermissionRequest,
) -> Result<String, String> {
    let plan = request
        .generalized_plan()
        .ok_or_else(|| "no program family is offered for this request".to_owned())?;
    let application = surface
        .status
        .lock()
        .map_err(|_| "the permission surface is unavailable".to_owned())?
        .permission_rules
        .clone()
        .ok_or_else(|| "the atomic permission-rule application is unavailable".to_owned())?;
    application
        .remember_allow(plan)
        .map_err(|error| error.to_string())
}

/// `k`: persist a deny for what the request names, so it is not asked again.
pub(super) fn keep_blocked(
    surface: &mut ModalSurface<'_>,
    request: &PermissionRequest,
) -> Result<String, String> {
    let plan = request
        .keep_blocked_plan()
        .ok_or_else(|| "no rule can name this request".to_owned())?;
    let application = surface
        .status
        .lock()
        .map_err(|_| "the permission surface is unavailable".to_owned())?
        .permission_rules
        .clone()
        .ok_or_else(|| "the atomic permission-rule application is unavailable".to_owned())?;
    application
        .remember_deny(plan)
        .map_err(|error| error.to_string())
}
