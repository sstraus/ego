use super::edit_mode::PICKER_KEYS;
use super::permission_request::answer_permission;
use super::picker_surface::{PickerRole, picker_capabilities, picker_row};
use super::*;

use super::waiting::status_right;

#[cfg(test)]
#[path = "native_wait_tests.rs"]
mod native_wait_tests;

pub(super) fn enter_modal(
    editor: &mut Reedline,
    phase: &SurfacePhase,
    status: &SharedStatus,
) -> SavedComposer {
    let saved = SavedComposer {
        text: editor.current_buffer_contents().to_string(),
        cursor: editor.current_insertion_point(),
        origin: status.lock().expect("surface status lock").origin,
    };
    editor.run_edit_commands(&[EditCommand::Clear]);
    phase.set(EditPhase::Modal);
    {
        let mut status = status.lock().expect("surface status lock");
        status.notice = None;
        status.modal_since = Some(Instant::now());
        if let Some(snapshot) = status.snapshot.as_mut() {
            snapshot.set_modal(true);
        }
    }
    repaint_status(status);
    saved
}

pub(super) fn leave_modal(
    editor: &mut Reedline,
    phase: &SurfacePhase,
    status: &SharedStatus,
    saved: SavedComposer,
    after: EditPhase,
) {
    editor.run_edit_commands(&[
        EditCommand::Clear,
        EditCommand::InsertString(saved.text),
        EditCommand::MoveToPosition {
            position: saved.cursor,
            select: false,
        },
    ]);
    {
        let mut status = status.lock().expect("surface status lock");
        let status = &mut *status;
        status.origin = saved.origin;
        status.notice = None;
        // Keys of an unfinished burst belong to the modal that is closing.
        status.picker_keys.clear();
        // The turn's elapsed time leaves out the wait for the person, and
        // only the part of the wait that fell inside the running turn: a modal
        // that outlived its turn must not push the next one into the future.
        if let Some(since) = status.modal_since.take()
            && let Some(started) = status.activity_since.as_mut()
        {
            let waited = since.max(*started).elapsed();
            *started += waited;
            status.modal_waited += waited;
        }
        if let Some(snapshot) = status.snapshot.as_mut() {
            snapshot.set_modal(false);
        }
        // The driver can finish while this modal owns input. Resolve the
        // successor from its current activity, not the phase saved on entry.
        // Share the status lock with busy/idle publication so neither ordering
        // can restore Busy after the driver's idle transition.
        phase.set(if after == EditPhase::Modal {
            after
        } else if status.activity {
            EditPhase::Busy
        } else {
            EditPhase::Idle
        });
    }
    repaint_status(status);
}

fn confirm_compaction_drafts(
    editor: &mut Reedline,
    surface: &mut ModalSurface<'_>,
    source: SessionId,
) -> bool {
    if surface.drafts.active() != source {
        false
    } else {
        let drafts = surface.drafts.active_count();
        if drafts == 0 {
            true
        } else {
            let prompt = Question::new(
                format!(
                    "Compact session {source} into a new clean durable session while retaining {drafts} source-owned drafts? [y/N] "
                ),
                Arc::clone(surface.status),
            );
            loop {
                match modal_line(editor, surface, &prompt) {
                    Line::Submitted(answer) => match parse_trust(&answer) {
                        Some(Trust::Trusted) => break true,
                        Some(Trust::Untrusted) => break false,
                        None => continue,
                    },
                    Line::Interrupted
                    | Line::Blank
                    | Line::Ended
                    | Line::ExternalBreak(_)
                    | Line::HostCommand(HostCommand::Interrupt | HostCommand::ModalEscape) => {
                        break false;
                    }
                    Line::Refused(_) | Line::HostCommand(_) => continue,
                }
            }
        }
    }
}

pub(super) fn answer_control(
    editor: &mut Reedline,
    phase: &SurfacePhase,
    surface: &mut ModalSurface<'_>,
    controls: &Receiver<Control>,
    pending_control: &mut Option<Control>,
    control: Control,
) -> bool {
    let control = match control {
        Control::InsertPasteText { text } => {
            editor.run_edit_commands(&[EditCommand::InsertString(text)]);
            surface.status.lock().expect("surface status lock").origin =
                InputOrigin::BracketedPaste;
            repaint_status(surface.status);
            return true;
        }
        Control::ActivateSession { target, reply } => {
            if surface.drafts.active() != target {
                let text = editor.current_buffer_contents().to_owned();
                let mut current = surface.status.lock().expect("surface status lock");
                if !text.is_empty() || !current.images.is_empty() {
                    surface.drafts.push_active(ComposerDraft {
                        text,
                        cursor: editor.current_insertion_point(),
                        origin: current.origin,
                        images: std::mem::take(&mut current.images),
                    });
                }
                current.image_chips.clear();
                drop(current);
                editor.run_edit_commands(&[EditCommand::Clear]);
                surface.drafts.activate(target);
                restore_latest_draft(editor, surface.status, surface.drafts);
            }
            {
                let mut current = surface.status.lock().expect("surface status lock");
                if let Some(base) = current.status_base.as_mut() {
                    base.session = target;
                }
                current.drafts = surface.drafts.active_count();
                let draft_count = current.drafts;
                if let Some(snapshot) = current.snapshot.as_mut() {
                    snapshot.set_drafts(draft_count);
                }
                current.notice = None;
            }
            repaint_status(surface.status);
            let _ = reply.send(true);
            return true;
        }
        control => control,
    };
    let control = match control {
        Control::SessionPicker { source, reply } => {
            let selected = super::session_picker::run_session_picker(editor, surface, source);
            let _ = reply.send(selected);
            return true;
        }
        control => control,
    };
    let control = match control {
        Control::StartupModel {
            picker,
            notice,
            reply,
        } => {
            let result = run_model_picker(editor, phase, surface.status, picker, false, notice);
            let outcome = match result {
                Some(Line::HostCommand(HostCommand::ModelSwitch(request))) => {
                    PickerOutcome::ModelSwitch(request)
                }
                _ => PickerOutcome::Cancelled,
            };
            let _ = reply.send(outcome);
            return true;
        }
        control => control,
    };
    let control = match control {
        Control::SelectSetup { request, reply } => {
            let outcome = if reply.is_canceled() || phase.get() == EditPhase::Busy {
                QuestionOutcome::Unavailable
            } else {
                let after = phase.get();
                let saved = enter_modal(editor, phase, surface.status);
                let outcome = answer_question(editor, surface, &request);
                leave_modal(editor, phase, surface.status, saved, after);
                outcome
            };
            let _ = reply.send(outcome);
            return true;
        }
        Control::ConfirmSetup { text, reply } => {
            let confirmation = if phase.get() == EditPhase::Busy {
                Confirmation::Declined
            } else {
                confirm_surface_action(editor, phase, surface.status, &text, false)
            };
            let _ = reply.send(confirmation);
            return true;
        }
        Control::ConfirmRemember { reply } => {
            let busy = phase.get() == EditPhase::Busy;
            let confirmation = confirm_surface_action(
                editor,
                phase,
                surface.status,
                "Apply these remembered permission rules? [y/N] ",
                busy,
            );
            let _ = reply.send(confirmation);
            return true;
        }
        control => control,
    };
    if matches!(&control, Control::Shutdown) {
        return false;
    }
    if matches!(&control, Control::Permission { reply, .. } if reply.is_canceled())
        || matches!(&control, Control::Question { reply, .. } if reply.is_canceled())
    {
        return true;
    }
    if matches!(&control, Control::Activate { .. }) {
        return true;
    }
    let saved = enter_modal(editor, phase, surface.status);

    enum Reply {
        Compaction(Sender<bool>, bool),
        Trust(Sender<Trust>, Trust),
        WindowsUnconfined(Sender<bool>, bool),
        Permission(
            oneshot::Sender<PermissionDecision>,
            PermissionDecision,
            String,
        ),
        Question(oneshot::Sender<QuestionOutcome>, QuestionOutcome),
    }

    let (reply, after, mut keep_running) = match control {
        Control::ConfirmCompaction { source, reply } => {
            let confirmed = confirm_compaction_drafts(editor, surface, source);
            (Reply::Compaction(reply, confirmed), EditPhase::Idle, true)
        }
        Control::Trust {
            workspace,
            context,
            reply,
        } => {
            let width = picker_capabilities(surface.status).width;
            let context = crate::output::wrap_notice(&context, Some(width.saturating_sub(1)));
            // Leave room for the separator, the longest answer, and the cursor.
            let question = crate::output::wrap_notice(
                &format!("Trust project files in {workspace}? [y/N]"),
                Some(width.saturating_sub(" yes".len() + 1).max(1)),
            );
            let prompt = Question::new(
                format!("{context}\n{question} "),
                Arc::clone(surface.status),
            );
            let trust = loop {
                match modal_line(editor, surface, &prompt) {
                    Line::Submitted(answer) => match parse_trust(&answer) {
                        Some(trust) => break trust,
                        None => continue,
                    },
                    Line::Blank | Line::Interrupted | Line::Ended | Line::ExternalBreak(_) => {
                        break Trust::Untrusted;
                    }
                    Line::HostCommand(HostCommand::Interrupt | HostCommand::ModalEscape) => {
                        break Trust::Untrusted;
                    }
                    Line::Refused(_) | Line::HostCommand(_) => continue,
                }
            };
            (Reply::Trust(reply, trust), EditPhase::Idle, true)
        }
        Control::WindowsUnconfined { workspace, reply } => {
            let prompt = Question::new(
                crate::output::wrap_notice(
                    &format!(
                        "Windows execution is unconfined: filesystem and network isolation are \
                         not enforced in {workspace} or in any other workspace. Remember this \
                         answer for this user and continue? [y/N] "
                    ),
                    Some(picker_capabilities(surface.status).width.saturating_sub(1)),
                ),
                Arc::clone(surface.status),
            );
            let accepted = loop {
                match modal_line(editor, surface, &prompt) {
                    Line::Submitted(answer) => match parse_trust(&answer) {
                        Some(Trust::Trusted) => break true,
                        Some(Trust::Untrusted) => break false,
                        None => continue,
                    },
                    Line::Blank | Line::Interrupted | Line::Ended | Line::ExternalBreak(_) => {
                        break false;
                    }
                    Line::HostCommand(HostCommand::Interrupt | HostCommand::ModalEscape) => {
                        break false;
                    }
                    Line::Refused(_) | Line::HostCommand(_) => continue,
                }
            };
            (
                Reply::WindowsUnconfined(reply, accepted),
                EditPhase::Idle,
                true,
            )
        }
        Control::Permission { request, reply } => {
            let (decision, receipt) = answer_permission(editor, surface, &request);
            (
                Reply::Permission(reply, decision, receipt),
                EditPhase::Busy,
                true,
            )
        }
        Control::Question { id, request, reply } => {
            let wait = native_wait::Wait::question(surface, id, &request);
            let outcome = answer_question(editor, surface, &request);
            wait.settle(
                surface.status,
                match &outcome {
                    QuestionOutcome::Answered(_) | QuestionOutcome::MemberCompleted { .. } => {
                        "answered"
                    }
                    QuestionOutcome::Declined => "rejected",
                    _ => "cancelled",
                },
            );
            (Reply::Question(reply, outcome), EditPhase::Busy, true)
        }
        Control::Shutdown => return false,
        Control::InsertPasteText { .. } => {
            unreachable!("paste text is inserted before modal entry")
        }
        Control::ActivateSession { .. } => unreachable!("activation is handled before modal entry"),
        Control::Activate { .. } => unreachable!("activation is handled before modal entry"),
        Control::SelectSetup { .. } | Control::ConfirmSetup { .. } => {
            unreachable!("setup confirmation is handled before modal entry")
        }
        Control::ConfirmRemember { .. } => {
            unreachable!("remember confirmation is handled before modal entry")
        }
        Control::SessionPicker { .. } => {
            unreachable!("session selection is handled before modal entry")
        }
        Control::StartupModel { .. } => {
            unreachable!("startup model selection is handled before modal entry")
        }
    };
    match controls.try_recv() {
        Ok(Control::Shutdown) => keep_running = false,
        Ok(next) => *pending_control = Some(next),
        Err(crossbeam::channel::TryRecvError::Empty) => {}
        Err(crossbeam::channel::TryRecvError::Disconnected) => keep_running = false,
    }

    leave_modal(editor, phase, surface.status, saved, after);
    surface
        .status
        .lock()
        .expect("surface status lock")
        .permission_modal = false;
    match reply {
        Reply::Compaction(sender, confirmed) => {
            let _ = sender.send(confirmed);
        }
        Reply::Trust(sender, trust) => {
            let _ = sender.send(trust);
        }
        Reply::WindowsUnconfined(sender, accepted) => {
            let _ = sender.send(accepted);
        }
        Reply::Permission(sender, decision, receipt) => {
            #[cfg(test)]
            let fixture = {
                let state = surface.status.lock().expect("surface status lock");
                state
                    .fixture
                    .permission_receipt
                    .zip(state.fixture_printer.clone())
            };
            #[cfg(test)]
            if let Some((hook, printer)) = &fixture {
                hook(Some(printer));
            }
            commit_to_transcript(surface.status, &receipt);
            let _ = sender.send(decision);
            #[cfg(test)]
            if let Some((hook, _)) = fixture {
                hook(None);
            }
        }
        Reply::Question(sender, outcome) => {
            let _ = sender.send(outcome);
        }
    }
    keep_running
}

pub(super) fn answer_question(
    editor: &mut Reedline,
    surface: &mut ModalSurface<'_>,
    request: &QuestionRequest,
) -> QuestionOutcome {
    if let QuestionMode::Round(round) = &request.mode {
        if round.expired_at(host_now_ms()) {
            return QuestionOutcome::Unavailable;
        }
        if request.validate().is_err() {
            return QuestionOutcome::Unavailable;
        }
        if let Some((key, member)) = round.next_member() {
            let answer = match &member.kind {
                ego_core::question::ElicitationKind::Form { schema } => {
                    match answer_question(editor, surface, &member.form_request(schema)) {
                        QuestionOutcome::Answered(QuestionAnswer::Form(answer)) => {
                            serde_json::Value::Object(answer)
                        }
                        outcome => return outcome,
                    }
                }
                ego_core::question::ElicitationKind::Url { url, .. } => {
                    let prompt = Question::new(
                        format!(
                            "{}\n{}\nDestination: {}\nOpen this page? Credentials stay on the page, never in chat. [y/N] ",
                            request.prompt, member.prompt, url
                        ),
                        Arc::clone(surface.status),
                    );
                    let consent = match modal_line(editor, surface, &prompt) {
                        Line::Submitted(value) => parse_trust(&value) == Some(Trust::Trusted),
                        Line::HostCommand(HostCommand::ModalEscape) => {
                            return QuestionOutcome::Cancelled;
                        }
                        Line::Ended | Line::ExternalBreak(_) => {
                            return QuestionOutcome::Unavailable;
                        }
                        _ => false,
                    };
                    if !consent {
                        return QuestionOutcome::Declined;
                    }
                    if round.expired_at(host_now_ms()) || !launch_elicitation_url(url) {
                        surface.status.lock().expect("surface status lock").notice = Some(
                            "The browser could not be opened; the request remains pending"
                                .to_owned(),
                        );
                        return QuestionOutcome::Unavailable;
                    }
                    let prompt = Question::new(
                        "Complete the action on the page. Never paste a password or code. Type completed, decline, or cancel.\n> ".to_owned(),
                        Arc::clone(surface.status),
                    );
                    loop {
                        match modal_line(editor, surface, &prompt) {
                            Line::Submitted(value) => match value.trim() {
                                "completed" => break serde_json::json!({"completed":true}),
                                "decline" => return QuestionOutcome::Declined,
                                "cancel" => return QuestionOutcome::Cancelled,
                                _ => surface.status.lock().expect("surface status lock").notice = Some("Use completed, decline, or cancel; never provide credentials".to_owned()),
                            },
                            Line::HostCommand(HostCommand::ModalEscape) => return QuestionOutcome::Cancelled,
                            Line::Interrupted | Line::Blank => return QuestionOutcome::Declined,
                            Line::Ended | Line::ExternalBreak(_) => return QuestionOutcome::Unavailable,
                            _ => {},
                        }
                    }
                }
            };
            return QuestionOutcome::MemberCompleted {
                key: key.to_owned(),
                answer,
            };
        }
        let confirm = QuestionRequest::new(
            "Retry the original MCP operation with these completed inputs?",
            QuestionMode::Single,
            vec![QuestionOption::new("retry", "Retry the original operation")],
            false,
        );
        return match answer_question(editor, surface, &confirm) {
            QuestionOutcome::Answered(QuestionAnswer::Single(value)) if value == "retry" => {
                QuestionOutcome::Answered(QuestionAnswer::Round(
                    ego_core::question::ElicitationAnswers {
                        confirmed: true,
                        responses: round.completed.clone(),
                    },
                ))
            }
            outcome => outcome,
        };
    }
    let cursor_selectors = surface
        .status
        .lock()
        .expect("surface status lock")
        .cursor_selectors;
    if cursor_selectors && matches!(request.mode, QuestionMode::Single | QuestionMode::Multiple) {
        return answer_question_selector(editor, surface, request);
    }
    let prompt = Question::new(question_prompt(request), Arc::clone(surface.status));
    loop {
        match modal_line(editor, surface, &prompt) {
            Line::Submitted(answer) => match parse_question_answer(request, &answer) {
                Ok(answer) => return QuestionOutcome::Answered(answer),
                Err(error) => {
                    surface.status.lock().expect("surface status lock").notice =
                        Some(error.to_string());
                }
            },
            Line::HostCommand(HostCommand::ModalEscape) => {
                return QuestionOutcome::Cancelled;
            }
            Line::Interrupted | Line::Blank => return QuestionOutcome::Declined,
            Line::Ended | Line::ExternalBreak(_) => return QuestionOutcome::Unavailable,
            Line::Refused(_) | Line::HostCommand(_) => {}
        }
    }
}

fn answer_question_selector(
    editor: &mut Reedline,
    surface: &mut ModalSurface<'_>,
    request: &QuestionRequest,
) -> QuestionOutcome {
    let kind = match request.mode {
        QuestionMode::Single => SelectorKind::Single,
        QuestionMode::Multiple => SelectorKind::Multiple,
        QuestionMode::Round(_) => unreachable!("rounds present their members separately"),
        QuestionMode::FreeText => unreachable!("free text retains the editor grammar"),
        QuestionMode::Form { .. } => {
            unreachable!("form answers retain the raw JSON editor grammar")
        }
    };
    let selector = Arc::new(Mutex::new(Selector::with_options(
        kind,
        request
            .options
            .iter()
            .map(|option| SelectorOption::new(option.id.clone(), option.label.clone()))
            .chain(offers_other(request).then(|| SelectorOption::new(OTHER_ID, OTHER_LABEL))),
    )));
    surface
        .status
        .lock()
        .expect("surface status lock")
        .question_selector = Some(Arc::clone(&selector));
    repaint_status(surface.status);

    let outcome = loop {
        let prompt = Question::new(
            question_selector_prompt(request, &selector, surface.status),
            Arc::clone(surface.status),
        );
        let queued = queued_selector_line(surface.status);
        match queued.unwrap_or_else(|| transient_modal_line(editor, surface, &prompt)) {
            Line::HostCommand(HostCommand::QuestionSelector(command)) => {
                let command = if command == PICKER_KEYS {
                    let mut status = surface.status.lock().expect("surface status lock");
                    if status.picker_keys.is_empty() {
                        continue;
                    }
                    status.picker_keys.remove(0)
                } else {
                    command
                };
                let setup = request
                    .options
                    .iter()
                    .all(|option| option.id.starts_with("setup:"));
                if setup
                    && command == "save"
                    && request
                        .options
                        .iter()
                        .any(|option| option.id == "setup:save")
                {
                    break QuestionOutcome::Answered(QuestionAnswer::single("setup:save"));
                }
                let key = match command.as_str() {
                    "page-up" if setup => Some(SelectorKey::PageUp(10)),
                    "page-down" if setup => Some(SelectorKey::PageDown(10)),
                    other => question_selector_key(other),
                };
                let Some(key) = key else {
                    continue;
                };
                let mut guard = selector.lock().expect("question selector lock");
                let applied = guard.key(key);
                let number_answers = !setup
                    && kind == SelectorKind::Single
                    && matches!(key, SelectorKey::Number(_))
                    && applied.consumed()
                    // Other is a text-entry transition, not an answer option.
                    && guard.current_id() != Some(OTHER_ID);
                if number_answers {
                    guard.key(SelectorKey::Enter);
                }
                if key == SelectorKey::Escape {
                    break QuestionOutcome::Cancelled;
                }
                if key != SelectorKey::Enter && !number_answers {
                    drop(guard);
                    surface.status.lock().expect("surface status lock").notice = None;
                    repaint_status(surface.status);
                    continue;
                }
                let result = guard.result().cloned();
                drop(guard);
                let wants_other = match &result {
                    Some(SelectorValue::Single(id)) => id == OTHER_ID,
                    Some(SelectorValue::Multiple(ids)) => ids.iter().any(|id| id == OTHER_ID),
                    Some(SelectorValue::FreeText(_)) | None => false,
                };
                let typed = if wants_other {
                    match other_text(editor, surface, &selector) {
                        OtherEntry::Text(text) => Some(text),
                        OtherEntry::Back => continue,
                        OtherEntry::Settled(outcome) => break outcome,
                    }
                } else {
                    None
                };
                let answer = match (result, typed) {
                    (Some(SelectorValue::Single(_)), Some(text)) => QuestionAnswer::single(text),
                    (Some(SelectorValue::Single(id)), None) => QuestionAnswer::single(id),
                    (Some(SelectorValue::Multiple(ids)), typed) => {
                        QuestionAnswer::multiple(ids.into_iter().map(|id| {
                            match (&typed, id == OTHER_ID) {
                                (Some(text), true) => text.clone(),
                                _ => id,
                            }
                        }))
                    }
                    _ => continue,
                };
                match answer.validate_for(request) {
                    Ok(()) => break QuestionOutcome::Answered(answer),
                    Err(error) => {
                        surface.status.lock().expect("surface status lock").notice =
                            Some(error.to_string());
                        repaint_status(surface.status);
                    }
                }
            }
            Line::Interrupted | Line::Blank => break QuestionOutcome::Declined,
            Line::Ended | Line::ExternalBreak(_) => break QuestionOutcome::Unavailable,
            Line::Submitted(_) | Line::Refused(_) | Line::HostCommand(_) => {}
        }
    };
    surface
        .status
        .lock()
        .expect("surface status lock")
        .question_selector = None;
    repaint_status(surface.status);
    outcome
}

/// An option id is never empty (`QuestionRequest::validate` refuses one), so
/// the empty id names the `Other` row without colliding with a real option.
const OTHER_ID: &str = "";
const OTHER_LABEL: &str = "Other";
const OTHER_DESCRIPTION: &str = "Press Enter to type your own answer";

/// The `Other` row exists only where the schema lets the model accept free
/// text alongside the options.
fn offers_other(request: &QuestionRequest) -> bool {
    request.free_text && matches!(request.mode, QuestionMode::Single | QuestionMode::Multiple)
}

enum OtherEntry {
    Text(String),
    /// A blank line or Esc: the selector is still open.
    Back,
    Settled(QuestionOutcome),
}

/// Reads the free-text answer behind the `Other` row. The selector keys are
/// released while the human types and taken back before returning to it.
fn other_text(
    editor: &mut Reedline,
    surface: &mut ModalSurface<'_>,
    selector: &Arc<Mutex<Selector>>,
) -> OtherEntry {
    {
        let mut status = surface.status.lock().expect("surface status lock");
        status.question_selector = None;
        // Queued keys belong to the selector this entry replaces; replayed
        // after backing out they would act on a stale choice. Keys the editor
        // has not read yet are typed-ahead input for the entry and stay.
        status.picker_keys.clear();
    }
    let prompt = Question::new(format!("{OTHER_LABEL}: "), Arc::clone(surface.status));
    let entry = loop {
        match modal_line(editor, surface, &prompt) {
            Line::Submitted(text) if !text.trim().is_empty() => {
                break OtherEntry::Text(text.trim().to_string());
            }
            Line::Submitted(_) | Line::Blank | Line::HostCommand(HostCommand::ModalEscape) => {
                break OtherEntry::Back;
            }
            Line::Interrupted => break OtherEntry::Settled(QuestionOutcome::Declined),
            Line::Ended | Line::ExternalBreak(_) => {
                break OtherEntry::Settled(QuestionOutcome::Unavailable);
            }
            Line::Refused(_) | Line::HostCommand(_) => {}
        }
    };
    surface
        .status
        .lock()
        .expect("surface status lock")
        .question_selector = Some(Arc::clone(selector));
    repaint_status(surface.status);
    entry
}

fn question_selector_key(command: &str) -> Option<SelectorKey> {
    match command {
        "up" => Some(SelectorKey::Up),
        "down" => Some(SelectorKey::Down),
        "home" => Some(SelectorKey::Home),
        "end" => Some(SelectorKey::End),
        "space" => Some(SelectorKey::Space),
        "enter" => Some(SelectorKey::Enter),
        "escape" => Some(SelectorKey::Escape),
        number => number
            .strip_prefix("number:")?
            .parse()
            .ok()
            .map(SelectorKey::Number),
    }
}

/// The selector line a burst of keys already supplied, if one is waiting.
///
/// The editor parses a whole burst before running its first command and drops
/// the rest, so the edit mode queues every selector key in
/// `SurfaceStatus::picker_keys` — the queue the model picker uses — and the
/// loop applies them one at a time through this and [`next_selector_key`].
pub(super) fn queued_selector_line(status: &SharedStatus) -> Option<Line> {
    let waiting = !status
        .lock()
        .expect("surface status lock")
        .picker_keys
        .is_empty();
    waiting.then(|| Line::HostCommand(HostCommand::QuestionSelector(PICKER_KEYS.to_owned())))
}

/// The oldest queued selector key; `command` is only the wake-up that carried it.
pub(super) fn next_selector_key(status: &SharedStatus, _command: &str) -> Option<SelectorKey> {
    let mut status = status.lock().expect("surface status lock");
    if status.picker_keys.is_empty() {
        return None;
    }
    question_selector_key(&status.picker_keys.remove(0))
}

pub(super) fn question_selector_prompt(
    request: &QuestionRequest,
    selector: &Arc<Mutex<Selector>>,
    status: &SharedStatus,
) -> String {
    let caps = picker_capabilities(status);
    let width = caps.width.saturating_sub(1).max(1);
    let wrapped = |text: &str, role| {
        text.lines()
            .flat_map(|line| crate::render::Line::plain(line).wrap(width))
            .map(|row| picker_row(row.text(), role, caps.depth))
            .collect::<Vec<_>>()
    };
    let selector = selector.lock().expect("question selector lock");
    let current = selector.current_id();
    let selected = selector.selected_ids();
    let multiple = request.mode == QuestionMode::Multiple;
    let other = offers_other(request)
        .then(|| QuestionOption::new(OTHER_ID, OTHER_LABEL).with_description(OTHER_DESCRIPTION));
    let setup = request
        .options
        .iter()
        .all(|option| option.id.starts_with("setup:"));
    let page_start = if setup {
        request
            .options
            .iter()
            .position(|option| Some(option.id.as_str()) == current)
            .unwrap_or(0)
            / 10
            * 10
    } else {
        0
    };
    let heading = if setup && request.options.len() > 10 {
        format!(
            "{} · {}–{} of {}",
            request.prompt,
            page_start + 1,
            (page_start + 10).min(request.options.len()),
            request.options.len()
        )
    } else {
        request.prompt.clone()
    };
    let mut rows = wrapped(&heading, PickerRole::Question);
    for (index, option) in request
        .options
        .iter()
        .chain(other.as_ref())
        .enumerate()
        .filter(|(index, option)| {
            !setup || (page_start..page_start + 10).contains(index) || option.id == "setup:save"
        })
    {
        let marker = if current == Some(option.id.as_str()) {
            ">"
        } else {
            " "
        };
        let checked = if selected.contains(&option.id.as_str()) {
            "x"
        } else {
            " "
        };
        let lead = if multiple {
            format!("{marker} [{checked}] {}. ", index + 1)
        } else {
            format!("{marker} {}. ", index + 1)
        };
        let indent = " ".repeat(lead.chars().count());
        let role = if current == Some(option.id.as_str()) {
            PickerRole::Selected
        } else {
            PickerRole::Label
        };
        let label_width = width.saturating_sub(indent.len()).max(1);
        let label = crate::render::Line::plain(&option.label);
        let label_rows = if setup {
            vec![label.truncate_with_ellipsis(label_width)]
        } else {
            label.wrap(label_width)
        };
        rows.extend(label_rows.into_iter().enumerate().map(|(index, row)| {
            picker_row(
                format!("{}{}", if index == 0 { &lead } else { &indent }, row.text()),
                role,
                caps.depth,
            )
        }));
        if let Some(description) = option
            .description
            .as_deref()
            .filter(|text| !text.trim().is_empty())
        {
            rows.extend(
                crate::render::Line::plain(description)
                    .wrap(width.saturating_sub(indent.len()).max(1))
                    .into_iter()
                    .map(|row| {
                        picker_row(
                            format!("{indent}{}", row.text()),
                            PickerRole::Description,
                            caps.depth,
                        )
                    }),
            );
        }
    }
    rows.extend(wrapped(
        if setup && request.options.iter().any(|option| option.id == "setup:save") {
            "PgUp/PgDn page    Home/End first/last\n↑↓ move  Enter choose  S review/save  Esc cancel"
        } else if setup {
            "PgUp/PgDn page    Home/End first/last\n↑↓ move  Enter choose  Esc cancel"
        } else if request.mode == QuestionMode::Multiple {
            "Up/Down moves; Space or number toggles; Enter answers; Esc cancels."
        } else {
            "Number answers immediately; Up/Down selects; Enter answers; Esc cancels."
        },
        PickerRole::Hint,
    ));
    rows.join("\n")
}

fn question_prompt(request: &QuestionRequest) -> String {
    let options = request
        .options
        .iter()
        .enumerate()
        .map(|(index, option)| format!("{}. {}", index + 1, option.label))
        .collect::<Vec<_>>()
        .join("; ");
    if options.is_empty() {
        format!("{}\n> ", request.prompt)
    } else {
        format!("{} [{}]\n> ", request.prompt, options)
    }
}

fn parse_question_answer(
    request: &QuestionRequest,
    raw: &str,
) -> Result<QuestionAnswer, ego_core::question::QuestionError> {
    let options = || {
        request
            .options
            .iter()
            .map(|option| SelectorOption::new(option.id.clone(), option.label.clone()))
    };
    let option_number = |value: &str| {
        value
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|number| *number > 0 && *number <= request.options.len())
            .or_else(|| {
                request
                    .options
                    .iter()
                    .position(|option| option.id == value.trim())
                    .map(|index| index + 1)
            })
    };
    let answer = match request.mode {
        QuestionMode::Single => {
            let mut selector = Selector::with_options(SelectorKind::Single, options());
            if let Some(number) = option_number(raw) {
                selector.key(SelectorKey::Number(number));
                selector.key(SelectorKey::Enter);
                match selector.result() {
                    Some(SelectorValue::Single(id)) => QuestionAnswer::single(id.clone()),
                    _ => QuestionAnswer::single(raw),
                }
            } else {
                QuestionAnswer::single(raw)
            }
        }
        QuestionMode::Multiple => {
            let mut selector = Selector::with_options(SelectorKind::Multiple, options());
            let mut free_text = Vec::new();
            for value in raw
                .split([',', ' '])
                .filter(|value| !value.trim().is_empty())
            {
                if let Some(number) = option_number(value) {
                    selector.key(SelectorKey::Number(number));
                } else {
                    free_text.push(value.trim().to_string());
                }
            }
            selector.key(SelectorKey::Enter);
            let mut selected = match selector.result() {
                Some(SelectorValue::Multiple(ids)) => ids.clone(),
                _ => Vec::new(),
            };
            selected.extend(free_text);
            QuestionAnswer::multiple(selected)
        }
        QuestionMode::Round(_) => return QuestionAnswer::from_json(request, raw),
        QuestionMode::FreeText => {
            let mut selector = Selector::free_text();
            selector.insert(raw);
            selector.key(SelectorKey::Enter);
            match selector.result() {
                Some(SelectorValue::FreeText(value)) => QuestionAnswer::free_text(value.clone()),
                _ => QuestionAnswer::free_text(raw),
            }
        }
        QuestionMode::Form { .. } => return QuestionAnswer::from_json(request, raw),
    };
    answer.validate_for(request)?;
    Ok(answer)
}

/// One read of a transient modal, whose prompt is retired as soon as it
/// returns: navigation must replace a picker even at the bottom row, and the
/// next prompt (a follow-up question, the next approval or the composer)
/// starts on the same row. Its outcome is committed as one receipt row.
///
/// Nothing writes between the return and the erase, which is what lets
/// Reedline find the rows it painted. When it cannot (a resize while no read
/// was active), the prompt stays on screen above the receipt: a stale block is
/// preferable to erasing rows that may hold the transcript.
pub(super) fn transient_modal_line(
    editor: &mut Reedline,
    surface: &mut ModalSurface<'_>,
    prompt: &dyn Prompt,
) -> Line {
    let line = modal_line(editor, surface, prompt);
    let _ = editor.erase_last_prompt();
    line
}

pub(super) fn modal_line(
    editor: &mut Reedline,
    surface: &mut ModalSurface<'_>,
    prompt: &dyn Prompt,
) -> Line {
    #[cfg(test)]
    if let Some(line) = TERMINAL_SCRIPT.with_borrow_mut(|script| {
        script.as_mut().map(|script| {
            script.prompts.push(
                prompt
                    .render_prompt_indicator(PromptEditMode::Emacs)
                    .to_string(),
            );
            script.lines.pop_front().expect("scripted terminal input")
        })
    }) {
        return line;
    }
    surface_line(
        editor,
        prompt,
        surface.phase,
        surface.status,
        surface.asked_for_image,
        surface.ingress,
        surface.drafts,
    )
    .0
}

pub(super) fn parse_trust(answer: &str) -> Option<Trust> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(Trust::Trusted),
        "n" | "no" => Some(Trust::Untrusted),
        _ => None,
    }
}

/// Write one out-of-band signal straight to the terminal.
///
/// Called only from the terminal owner, between reads, so nothing else is
/// painting. It does not go through the row output: that holds text until a
/// newline, and a wait has no more rows coming.
pub(super) fn tell_host_current(
    status: &SharedStatus,
    signal: impl FnOnce(Osc, bool, &SurfaceStatus) -> String,
) {
    // Serialize the write with driver activity updates. A modal cannot restore
    // a state sampled before a concurrent turn completion.
    let current = status.lock().expect("surface status lock");
    let signals = current.signals;
    let Some((osc, quiet)) = signals else {
        return;
    };
    let bytes = signal(osc, quiet, &current);
    if bytes.is_empty() {
        return;
    }
    #[cfg(test)]
    if TERMINAL_SCRIPT.with_borrow_mut(|script| {
        script.as_mut().is_some_and(|script| {
            script.signals.push(bytes.clone());
            true
        })
    }) {
        return;
    }
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(bytes.as_bytes());
    let _ = stdout.flush();
}

/// One row into the existing output pump; only the pump waits on Reedline.
pub(super) fn commit_to_transcript(status: &SharedStatus, row: &str) {
    let row = crate::output::wrap_notice(row, Some(picker_capabilities(status).width));
    commit_transcript_block(status, &row);
}

/// Preformatted rows must not be laid out again (tool details can contain ANSI).
pub(super) fn commit_transcript_block(status: &SharedStatus, row: &str) {
    let transcript = status
        .lock()
        .expect("surface status lock")
        .transcript
        .clone();
    if let Some(transcript) = transcript
        && transcript
            .send(SurfaceMessage::Row(format!("{row}\n")))
            .is_err()
    {
        status.lock().expect("surface status lock").notice =
            Some("Permission receipt could not reach the output pump".to_owned());
    }
}

/// Kept wholly in the indicator because Reedline's large-buffer path measures
/// wrapped prompt rows but skips `prompt_str_left` by logical newlines. A long
/// one-line question can therefore be measured off-screen and then sliced to
/// empty. Modal content deliberately does not borrow the live-status prefix:
/// the status row and the question have independent ownership and a changing
/// notice must never become part of an approval prompt.
pub(super) struct Question {
    text: String,
    status: SharedStatus,
}

impl Question {
    pub(super) fn new(text: String, status: SharedStatus) -> Self {
        Self { text, status }
    }
}

impl Prompt for Question {
    fn get_indicator_color(&self) -> reedline::Color {
        reedline::Color::Default
    }

    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        if self
            .status
            .lock()
            .expect("surface status lock")
            .native_status
        {
            Cow::Borrowed("")
        } else {
            Cow::Owned(status_right(&self.status))
        }
    }

    fn render_prompt_indicator(&self, _mode: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed(&self.text)
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed("… ")
    }

    fn render_prompt_history_search_indicator(&self, search: PromptHistorySearch) -> Cow<'_, str> {
        Cow::Owned(format!("(search: {}) ", search.term))
    }
}

#[cfg(test)]
mod ask_user_render_tests {
    use super::*;

    #[test]
    fn ask_user_answer_does_not_share_the_last_question_row() {
        let long_question = format!(
            "Provide Verification connection: {}Do not send passwords or tokens.",
            "Describe the verification connection and its public configuration. ".repeat(4)
        );
        let cases = [
            QuestionRequest::new("Which connection?", QuestionMode::FreeText, vec![], true),
            QuestionRequest::new(long_question, QuestionMode::FreeText, vec![], true),
            QuestionRequest::new(
                "Provide connection details.\nDo not send passwords or tokens.",
                QuestionMode::FreeText,
                vec![],
                true,
            ),
            QuestionRequest::new(
                "Which connection?",
                QuestionMode::Single,
                vec![QuestionOption::new("public", "Public connection")],
                false,
            ),
            QuestionRequest::new(
                "Provide connection JSON.",
                QuestionMode::Form {
                    schema: serde_json::json!({"type": "object"}),
                },
                vec![],
                false,
            ),
        ];
        for request in cases {
            let status = Arc::new(Mutex::new(SurfaceStatus::default()));
            let prompt = Question::new(question_prompt(&request), status);
            let rendered = format!(
                "{}{}typed-answer",
                prompt.render_prompt_left(),
                prompt.render_prompt_indicator(PromptEditMode::Emacs),
            );
            let mut terminal = vt100::Parser::new(24, 120, 0);
            terminal.process(rendered.replace('\n', "\r\n").as_bytes());
            let rows = terminal.screen().rows(0, 120).collect::<Vec<_>>();
            let answer_row = rows
                .iter()
                .position(|row| row.contains("typed-answer"))
                .expect("the typed answer is visible");
            assert_eq!(
                rows[answer_row], "> typed-answer",
                "answer must occupy its own marked row: {rendered:?}"
            );
            let mut question_screen = vt100::Parser::new(24, 120, 0);
            let question = if request.options.is_empty() {
                request.prompt.clone()
            } else {
                format!("{} [1. Public connection]", request.prompt)
            };
            question_screen.process(question.replace('\n', "\r\n").as_bytes());
            let last_question_row = question_screen.screen().cursor_position().0 as usize;
            assert_eq!(answer_row, last_question_row + 1);
            assert_eq!(
                &rows[..answer_row],
                &question_screen
                    .screen()
                    .rows(0, 120)
                    .take(answer_row)
                    .collect::<Vec<_>>(),
                "the complete question and options must remain above the answer"
            );
        }
    }
}

/// The terminal owner invokes this only after fresh explicit human consent.
fn launch_elicitation_url(url: &str) -> bool {
    #[cfg(test)]
    if let Some(opened) = TERMINAL_SCRIPT.with_borrow_mut(|script| {
        script.as_mut().map(|script| {
            script.launches.push(url.to_owned());
            true
        })
    }) {
        return opened;
    }
    authorization_browser_command(url)
        .is_some_and(|mut command| command.status().is_ok_and(|status| status.success()))
}

pub(super) fn authorization_browser_command(url: &str) -> Option<std::process::Command> {
    if ego_core::question::validate_url(url).is_err() {
        return None;
    }
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler");
        command
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut command = std::process::Command::new("xdg-open");
    command
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    Some(command)
}

fn host_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(u64::MAX, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
#[derive(Default)]
struct TerminalScript {
    lines: std::collections::VecDeque<Line>,
    prompts: Vec<String>,
    launches: Vec<String>,
    signals: Vec<String>,
}

#[cfg(test)]
thread_local! {
    static TERMINAL_SCRIPT: std::cell::RefCell<Option<TerminalScript>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn test_resumed_round_terminal(mut request: QuestionRequest) {
    let mut editor = Reedline::create();
    let phase = SurfacePhase::new(EditPhase::Modal);
    let status = Arc::new(Mutex::new(SurfaceStatus::default()));
    let asked_for_image = AtomicBool::new(false);
    let (ingress, _control) = interactive_control();
    let mut drafts = DraftStash::new(SessionId::new());
    let mut surface = ModalSurface {
        phase: &phase,
        status: &status,
        asked_for_image: &asked_for_image,
        ingress: &ingress,
        drafts: &mut drafts,
    };
    let script = |lines: &[&str]| {
        TERMINAL_SCRIPT.set(Some(TerminalScript {
            lines: lines
                .iter()
                .map(|line| {
                    if line.is_empty() {
                        Line::Blank
                    } else {
                        Line::Submitted((*line).into())
                    }
                })
                .collect(),
            ..Default::default()
        }))
    };
    // Reopening the same destination never inherits consent from a previous presentation.
    script(&["n"]);
    assert_eq!(
        answer_question(&mut editor, &mut surface, &request),
        QuestionOutcome::Declined
    );
    assert!(TERMINAL_SCRIPT.with_borrow(|script| script.as_ref().unwrap().launches.is_empty()));
    script(&["y", "completed"]);
    assert!(matches!(
        answer_question(&mut editor, &mut surface, &request),
        QuestionOutcome::MemberCompleted { .. }
    ));
    assert_eq!(
        TERMINAL_SCRIPT.take().unwrap().launches,
        ["https://example.test/remaining"]
    );
    // No member settlement was published: a resumed presentation must ask again.
    script(&["n"]);
    assert_eq!(
        answer_question(&mut editor, &mut surface, &request),
        QuestionOutcome::Declined
    );
    assert!(TERMINAL_SCRIPT.take().unwrap().launches.is_empty());
    script(&["y", "completed"]);
    let QuestionOutcome::MemberCompleted { key, answer } =
        answer_question(&mut editor, &mut surface, &request)
    else {
        panic!("remaining member must be presented")
    };
    assert_eq!(key, "b");
    let script_result = TERMINAL_SCRIPT.take().unwrap();
    assert_eq!(script_result.launches, ["https://example.test/remaining"]);
    assert!(script_result.prompts[0].contains("Destination: https://example.test/remaining"));
    assert!(
        script_result
            .prompts
            .iter()
            .all(|prompt| !prompt.contains("https://example.test/done"))
    );
    let QuestionMode::Round(round) = &mut request.mode else {
        panic!("round")
    };
    round.complete_member(&key, answer).unwrap();
    script(&[""]);
    assert_eq!(
        answer_question(&mut editor, &mut surface, &request),
        QuestionOutcome::Declined
    );
    assert!(TERMINAL_SCRIPT.with_borrow(|script| script.as_ref().unwrap().launches.is_empty()));
    script(&["retry"]);
    assert!(
        matches!(answer_question(&mut editor, &mut surface, &request), QuestionOutcome::Answered(QuestionAnswer::Round(answer)) if answer.confirmed && answer.responses.len() == 2)
    );
    assert!(TERMINAL_SCRIPT.take().unwrap().launches.is_empty());
}

#[cfg(test)]
mod image_admission_tests {
    use super::*;

    fn retained_draft() -> super::super::super::ImageDraft {
        use ego_core::store::blob::{BlobId, BlobRef};
        let bytes = b"already published image";
        let reference = ego_core::generator::types::ImageRef::new(
            BlobRef::new(
                BlobId::parse(ego_core::digest::sha256_hex(bytes)).unwrap(),
                bytes.len() as u64,
            ),
            ego_core::generator::types::ImageMediaType::Png,
            1,
            1,
        )
        .unwrap();
        super::super::super::ImageDraft::recalled(&[reference])
    }

    // Catches: waiting only for the image reply deadlocks a question that
    // must be answered before the driver can finish the admission.
    #[test]
    fn pending_image_admission_services_question_before_admission_reply() {
        rendezvous(false);
    }

    // Catches: an admission failure or a cancelled reply consumes the text
    // or attachment while the active turn's modal is being serviced.
    #[test]
    fn failed_or_cancelled_image_admission_keeps_the_complete_draft() {
        rendezvous(true);
        let mut editor = Reedline::create();
        editor.run_edit_commands(&[EditCommand::InsertString("unsent text".into())]);
        let status = Arc::new(Mutex::new(SurfaceStatus {
            images: retained_draft(),
            ..SurfaceStatus::default()
        }));
        let before = status.lock().unwrap().images.labels();
        let phase = SurfacePhase::new(EditPhase::Busy);
        let asked = AtomicBool::new(false);
        let (ingress, _control) = interactive_control();
        let mut drafts = DraftStash::new(SessionId::new());
        let mut surface = ModalSurface {
            phase: &phase,
            status: &status,
            asked_for_image: &asked,
            ingress: &ingress,
            drafts: &mut drafts,
        };
        let (_controls, controls) = crossbeam::channel::unbounded();
        let (_output, output) = crossbeam::channel::unbounded();
        let (_signals, signals) = crossbeam::channel::unbounded();
        let (reply, answer) = crossbeam::channel::bounded(1);
        drop(reply);
        let result = wait_image_reply(
            &mut editor,
            &phase,
            &mut surface,
            &controls,
            &mut None,
            &output,
            &signals,
            &answer,
        )
        .unwrap();
        assert!(result.unwrap_err().contains("cancelled"));
        assert_eq!(editor.current_buffer_contents(), "unsent text");
        assert_eq!(status.lock().unwrap().images.labels(), before);
    }

    // Catches: a ready admission reply is starved by continuously ready output.
    #[test]
    fn ready_image_admission_is_not_starved_by_sustained_output() {
        let mut editor = Reedline::create();
        let status = Arc::new(Mutex::new(SurfaceStatus::default()));
        let phase = SurfacePhase::new(EditPhase::Busy);
        let asked = AtomicBool::new(false);
        let (ingress, _control) = interactive_control();
        let mut drafts = DraftStash::new(SessionId::new());
        let mut surface = ModalSurface {
            phase: &phase,
            status: &status,
            asked_for_image: &asked,
            ingress: &ingress,
            drafts: &mut drafts,
        };
        let (_control, controls) = crossbeam::channel::unbounded();
        let (printer, output) = crossbeam::channel::bounded(128);
        // Empty messages keep the printer ready without emitting test noise.
        // Disconnect after this finite backlog so a broken priority fails rather
        // than hanging forever on an actual unbounded producer.
        for _ in 0..128 {
            printer.send(String::new()).unwrap();
        }
        drop(printer);
        let (_signal, signals) = crossbeam::channel::unbounded();
        let (reply, answer) = crossbeam::channel::bounded(1);
        reply.send(Ok(Vec::new())).unwrap();
        let result = wait_image_reply(
            &mut editor,
            &phase,
            &mut surface,
            &controls,
            &mut None,
            &output,
            &signals,
            &answer,
        );
        assert!(matches!(result, Some(Ok(_))), "ready admission must finish");
        assert_eq!(output.len(), 128, "output must not precede a ready reply");
    }

    fn rendezvous(fail: bool) {
        let mut editor = Reedline::create();
        editor.run_edit_commands(&[EditCommand::InsertString("unsent text".into())]);
        let status = Arc::new(Mutex::new(SurfaceStatus {
            images: retained_draft(),
            ..SurfaceStatus::default()
        }));
        status.lock().unwrap().begin_activity();
        let before = status.lock().unwrap().images.labels();
        let phase = SurfacePhase::new(EditPhase::Busy);
        let asked = AtomicBool::new(false);
        let (ingress, _control) = interactive_control();
        let mut drafts = DraftStash::new(SessionId::new());
        let mut surface = ModalSurface {
            phase: &phase,
            status: &status,
            asked_for_image: &asked,
            ingress: &ingress,
            drafts: &mut drafts,
        };
        let (control, controls) = crossbeam::channel::unbounded();
        let (_output, output) = crossbeam::channel::unbounded();
        let (_signals, signals) = crossbeam::channel::unbounded();
        let (reply, answer) = crossbeam::channel::bounded(1);
        let (question_reply, mut question_answer) = oneshot::channel();
        control
            .send(Control::Question {
                id: ItemId::new(),
                request: QuestionRequest::new(
                    "Question during image admission",
                    QuestionMode::FreeText,
                    Vec::new(),
                    true,
                ),
                reply: question_reply,
            })
            .unwrap();
        TERMINAL_SCRIPT.set(Some(TerminalScript {
            lines: [Line::Submitted("continue".into())].into(),
            ..TerminalScript::default()
        }));
        let driver = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let answered = loop {
                match question_answer.try_recv() {
                    Ok(Some(outcome)) => break matches!(outcome, QuestionOutcome::Answered(_)),
                    Err(_) => break false,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Ok(None) => break false,
                }
            };
            let result = if fail || !answered {
                Err("image admission refused; draft retained".into())
            } else {
                Ok(Vec::new())
            };
            reply.send(result).unwrap();
            // Keep the control sender alive until the terminal has received
            // the question and the admission result.
            (answered, control)
        });
        let result = wait_image_reply(
            &mut editor,
            &phase,
            &mut surface,
            &controls,
            &mut None,
            &output,
            &signals,
            &answer,
        )
        .unwrap();
        let (answered, _control) = driver.join().unwrap();
        assert!(answered, "question must finish before admission can reply");
        assert_eq!(result.is_err(), fail);
        assert_eq!(editor.current_buffer_contents(), "unsent text");
        assert_eq!(status.lock().unwrap().images.labels(), before);
        assert_eq!(phase.get(), EditPhase::Busy);
        assert_eq!(TERMINAL_SCRIPT.take().unwrap().prompts.len(), 1);
    }
}
