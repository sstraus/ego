//! Edit tool parameters in the terminal permission modal.

use super::question::transient_modal_line;
use super::*;

#[path = "permission_form/schema.rs"]
mod schema;

use schema::PermissionEditForm;

pub(super) fn amendment(
    editor: &mut Reedline,
    surface: &mut ModalSurface<'_>,
    request: &PermissionRequest,
    notice: &mut Option<String>,
) -> PermissionDecision {
    let Some(presentation) = request.presentation() else {
        surface.status.lock().expect("surface status lock").notice =
            Some("this permission request has no editable parameters".into());
        repaint_status(surface.status);
        return PermissionDecision::Deny;
    };
    let mut form = match PermissionEditForm::new(
        presentation.schema().clone(),
        presentation.parameters().clone(),
    ) {
        Ok(form) => form,
        Err(error) => {
            surface.status.lock().expect("surface status lock").notice = Some(error);
            repaint_status(surface.status);
            return PermissionDecision::Deny;
        }
    };
    loop {
        for index in 0..form.fields.len() {
            loop {
                let field = &form.fields[index];
                let prompt = format!("{}: ", field.name);
                match prefilled_modal_line(editor, surface, &prompt, &field.raw) {
                    Line::Submitted(raw) => match form.set_field(index, raw) {
                        Ok(()) => break,
                        Err(error) => inline_permission_error(surface.status, error),
                    },
                    Line::Blank => match form.set_field(index, String::new()) {
                        Ok(()) => break,
                        Err(error) => inline_permission_error(surface.status, error),
                    },
                    Line::Ended | Line::ExternalBreak(_) => {
                        return PermissionDecision::Deny;
                    }
                    Line::Interrupted
                    | Line::HostCommand(HostCommand::Interrupt | HostCommand::ModalEscape) => {
                        *notice = Some(crate::repl::INTERRUPTED_RECEIPT.to_owned());
                        return PermissionDecision::Deny;
                    }
                    Line::Refused(_) | Line::HostCommand(_) => continue,
                }
            }
        }
        if form.has_fallback() {
            loop {
                let raw = form.fallback_json();
                match prefilled_modal_line(
                    editor,
                    surface,
                    "Nested or additional parameters (JSON): ",
                    &raw,
                ) {
                    Line::Submitted(raw) => match form.set_fallback(&raw) {
                        Ok(()) => break,
                        Err(error) => inline_permission_error(surface.status, error),
                    },
                    Line::Blank => match form.set_fallback("{}") {
                        Ok(()) => break,
                        Err(error) => inline_permission_error(surface.status, error),
                    },
                    Line::Ended | Line::ExternalBreak(_) => {
                        return PermissionDecision::Deny;
                    }
                    Line::Interrupted
                    | Line::HostCommand(HostCommand::Interrupt | HostCommand::ModalEscape) => {
                        *notice = Some(crate::repl::INTERRUPTED_RECEIPT.to_owned());
                        return PermissionDecision::Deny;
                    }
                    Line::Refused(_) | Line::HostCommand(_) => continue,
                }
            }
        }
        match form.validate() {
            Ok(params) => return PermissionDecision::Amend { params },
            Err(error) => inline_permission_error(surface.status, error),
        }
    }
}

pub(super) enum PermissionEditOutcome {
    Value(serde_json::Map<String, serde_json::Value>),
    Cancelled,
    Propagate(Line),
}

fn read_permission_parameter(
    editor: &mut Reedline,
    status: &SharedStatus,
    prompt: String,
    value: String,
    blank: &str,
    mut set: impl FnMut(String) -> Result<(), String>,
) -> Result<(), Box<PermissionEditOutcome>> {
    loop {
        editor.run_edit_commands(&[EditCommand::Clear, EditCommand::InsertString(value.clone())]);
        let prompt = Question::new(prompt.clone(), Arc::clone(status));
        let result = match answer(false, suspend::read_line(editor, &prompt, status)) {
            Line::Submitted(raw) => set(raw),
            Line::Blank => set(blank.to_owned()),
            line @ (Line::Ended | Line::ExternalBreak(_)) => {
                return Err(Box::new(PermissionEditOutcome::Propagate(line)));
            }
            Line::Interrupted
            | Line::HostCommand(HostCommand::Interrupt | HostCommand::ModalEscape) => {
                return Err(Box::new(PermissionEditOutcome::Cancelled));
            }
            Line::Refused(_) | Line::HostCommand(_) => continue,
        };
        match result {
            Ok(()) => return Ok(()),
            Err(error) => inline_permission_error(status, error),
        }
    }
}

fn read_permission_form(
    editor: &mut Reedline,
    status: &SharedStatus,
    form: &mut PermissionEditForm,
) -> Result<serde_json::Map<String, serde_json::Value>, Box<PermissionEditOutcome>> {
    loop {
        for index in 0..form.fields.len() {
            let field = &form.fields[index];
            let prompt = format!("{}: ", field.name);
            let value = field.raw.clone();
            read_permission_parameter(editor, status, prompt, value, "", |raw| {
                form.set_field(index, raw)
            })?;
        }
        if form.has_fallback() {
            let value = form.fallback_json();
            read_permission_parameter(
                editor,
                status,
                "Nested or additional parameters (JSON): ".into(),
                value,
                "{}",
                |raw| form.set_fallback(&raw),
            )?;
        }
        match form.validate() {
            Ok(serde_json::Value::Object(parameters)) => {
                return Ok(parameters);
            }
            Ok(_) => unreachable!("permission forms validate only objects"),
            Err(error) => inline_permission_error(status, error),
        }
    }
}

pub(super) fn edit_permission_parameters(
    editor: &mut Reedline,
    phase: &SurfacePhase,
    status: &SharedStatus,
    busy: bool,
    schema: serde_json::Value,
    parameters: serde_json::Value,
) -> PermissionEditOutcome {
    let mut form = match PermissionEditForm::new(schema, parameters) {
        Ok(form) => form,
        Err(error) => {
            inline_permission_error(status, error);
            return PermissionEditOutcome::Cancelled;
        }
    };
    let saved = enter_modal(editor, phase, status);
    let outcome = read_permission_form(editor, status, &mut form);
    leave_modal(
        editor,
        phase,
        status,
        saved,
        if busy {
            EditPhase::Busy
        } else {
            EditPhase::Idle
        },
    );
    match outcome {
        Ok(parameters) => PermissionEditOutcome::Value(parameters),
        Err(outcome) => *outcome,
    }
}

fn prefilled_modal_line(
    editor: &mut Reedline,
    surface: &mut ModalSurface<'_>,
    prompt: &str,
    value: &str,
) -> Line {
    editor.run_edit_commands(&[
        EditCommand::Clear,
        EditCommand::InsertString(value.to_owned()),
    ]);
    transient_modal_line(
        editor,
        surface,
        &Question::new(prompt.to_owned(), Arc::clone(surface.status)),
    )
}

fn inline_permission_error(status: &SharedStatus, error: impl std::fmt::Display) {
    status.lock().expect("surface status lock").notice =
        Some(format!("invalid tool parameters: {error}"));
    repaint_status(status);
}
