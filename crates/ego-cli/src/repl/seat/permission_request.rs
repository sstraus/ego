//! Handle a tool permission request while the terminal owns the modal.

use super::permission_form::amendment;
use super::permission_modal::{compact_prompt, details_prompt, settled_receipt};
use super::question::transient_modal_line;
use super::*;

#[path = "permission_request/rules.rs"]
mod rules;

use rules::{generalize, keep_blocked, remember_permission};

pub(super) fn answer_permission(
    editor: &mut Reedline,
    surface: &mut ModalSurface<'_>,
    request: &PermissionRequest,
) -> (PermissionDecision, String) {
    surface
        .status
        .lock()
        .expect("surface status lock")
        .permission_modal = true;
    let capabilities = {
        let status = surface.status.lock().expect("surface status lock");
        crate::render::Capabilities {
            width: status.width.max(1),
            ..status.permission_capabilities
        }
    };
    let mut prompt = Question::new(
        compact_prompt(request, capabilities.width),
        Arc::clone(surface.status),
    );
    let wait = native_wait::Wait::permission(surface, request);
    let mut notice = None;
    let decision = loop {
        match transient_modal_line(editor, surface, &prompt) {
            // The keys: `n` asks what to do instead; typed words below
            // are the plain prompt and stay a bare refusal.
            Line::HostCommand(HostCommand::PermissionDecision(decision)) => {
                match decision.as_str() {
                    "details" => {
                        prompt = Question::new(
                            details_prompt(request, capabilities),
                            Arc::clone(surface.status),
                        );
                    }
                    "deny" => break decline(editor, surface),
                    _ => match parse_permission(&decision) {
                        Some(word) => {
                            break settle_permission(editor, surface, request, word, &mut notice);
                        }
                        None => continue,
                    },
                }
            }
            Line::HostCommand(HostCommand::Background) => {
                match futures::executor::block_on(surface.ingress.background()) {
                    Ok(id) => {
                        commit_to_transcript(surface.status, &format!("background exec id: {id}"));
                        break PermissionDecision::Deny;
                    }
                    Err(error) => {
                        surface.status.lock().expect("surface status lock").notice =
                            Some(error.to_string());
                        repaint_status(surface.status);
                        continue;
                    }
                }
            }
            Line::Submitted(answer) => match parse_permission(&answer) {
                Some(word) => {
                    break settle_permission(editor, surface, request, word, &mut notice);
                }
                None => continue,
            },
            Line::Ended | Line::ExternalBreak(_) => {
                break PermissionDecision::Deny;
            }
            Line::Interrupted
            | Line::HostCommand(HostCommand::Interrupt | HostCommand::ModalEscape) => {
                notice = Some(crate::repl::INTERRUPTED_RECEIPT.to_owned());
                break PermissionDecision::Deny;
            }
            Line::Blank | Line::Refused(_) | Line::HostCommand(_) => continue,
        }
    };
    wait.settle(
        surface.status,
        if matches!(decision, PermissionDecision::Deny) {
            "rejected"
        } else {
            "answered"
        },
    );
    let receipt = settled_receipt(request, &decision, notice.as_deref());
    (decision, receipt)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PermissionWord {
    Allow,
    Deny,
    Amend,
    Remember,
    KeepBlocked,
    Generalize,
}

pub(super) fn parse_permission(answer: &str) -> Option<PermissionWord> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "a" | "allow" | "y" | "yes" => Some(PermissionWord::Allow),
        "d" | "deny" | "n" | "no" => Some(PermissionWord::Deny),
        "m" | "amend" | "e" | "edit" => Some(PermissionWord::Amend),
        "r" | "remember" => Some(PermissionWord::Remember),
        "k" | "block" => Some(PermissionWord::KeepBlocked),
        "g" | "general" => Some(PermissionWord::Generalize),
        _ => None,
    }
}

/// Resolve one answered key or word. `notice` receives the receipt that goes
/// to the transcript.
fn settle_permission(
    editor: &mut Reedline,
    surface: &mut ModalSurface<'_>,
    request: &PermissionRequest,
    word: PermissionWord,
    notice: &mut Option<String>,
) -> PermissionDecision {
    match word {
        PermissionWord::Allow => PermissionDecision::Allow,
        PermissionWord::Deny => PermissionDecision::Deny,
        PermissionWord::Amend => {
            surface
                .status
                .lock()
                .expect("surface status lock")
                .permission_modal = false;
            amendment(editor, surface, request, notice)
        }
        PermissionWord::Generalize => match generalize(surface, request) {
            Ok(receipt) => {
                *notice = Some(receipt);
                PermissionDecision::Allow
            }
            Err(error) => {
                *notice = Some(format!("Not remembered, and the call was refused: {error}"));
                PermissionDecision::Deny
            }
        },
        PermissionWord::KeepBlocked => match keep_blocked(surface, request) {
            Ok(receipt) => {
                *notice = Some(receipt);
                PermissionDecision::DenyAlways
            }
            Err(error) => {
                *notice = Some(format!(
                    "Not kept blocked, but this call is refused: {error}"
                ));
                PermissionDecision::Deny
            }
        },
        // A sandbox widening has no rule to save: `a` keeps the path grant for the workspace.
        PermissionWord::Remember if request.persistable_sandbox_grant().is_some() => {
            PermissionDecision::AllowAlways
        }
        PermissionWord::Remember => match remember_permission(editor, surface, request) {
            Ok(receipt) => {
                *notice = Some(receipt);
                PermissionDecision::Allow
            }
            Err(error) => {
                *notice = Some(format!("Not remembered, and the call was refused: {error}"));
                PermissionDecision::Deny
            }
        },
    }
}

/// `n`: ask what to do instead. An empty answer is a plain refusal; words go
/// back to the model as the tool result.
fn decline(editor: &mut Reedline, surface: &mut ModalSurface<'_>) -> PermissionDecision {
    surface
        .status
        .lock()
        .expect("surface status lock")
        .permission_modal = false;
    let prompt = Question::new(
        "What should it do instead? (Enter alone just says no) ".to_owned(),
        Arc::clone(surface.status),
    );
    match transient_modal_line(editor, surface, &prompt) {
        Line::Submitted(text) if !text.trim().is_empty() => {
            PermissionDecision::DenyWithInstruction {
                instruction: text.trim().to_owned(),
            }
        }
        _ => PermissionDecision::Deny,
    }
}
