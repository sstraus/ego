//! The interactive terminal surface.
//!
//! One dedicated thread owns Reedline for the lifetime of a terminal session.
//! Rendered rows enter through Reedline's bounded external printer, so editing
//! and transcript output stay live without creating a second terminal writer.

mod clipboard;
mod images;
mod keyboard;
pub(crate) use images::{DraftImage, DraftImageSource, ImageOperation};
pub use images::{ImageDraft, ImageRequest};
mod keys;
mod seat;

pub mod actions;
pub mod policy_controls;
pub mod selector;
pub mod status;
pub mod surface;

/// What Esc leaves in the transcript, whether it stopped a turn or answered a
/// permission modal.
pub(crate) const INTERRUPTED_RECEIPT: &str = "Interrupted by user";
/// A busy-turn steer stopped the turn; its queued message continues the work.
pub(crate) const QUEUED_CONTINUATION_RECEIPT: &str = "Queued message continues the work";

pub(crate) use policy_controls::PermissionRuleApplication;
pub(crate) use seat::effective_statusline_template;
pub(crate) use seat::{BackgroundActivity, BackgroundTaskSurface, Confirmation};
pub use seat::{
    DraftStash, EditPhase, Seat, StatusSetup, SurfaceEditMode, SurfaceOutput, SurfacePhase,
};
pub(crate) use seat::{
    render_action_help, render_action_help_details, render_key_hints, render_startup_key_hints,
};

use actions::{ActionId, ExportSelection, SkillSurfaceAction};
use ego_core::skill::AdmittedSkillOperation;
use policy_controls::PolicyControlRequest;

use reedline::Signal;

pub(super) const DRAFT_COMMAND: &str = "ego:draft";
pub(super) const BUSY_SUBMIT_COMMAND: &str = "ego:busy-submit";
pub(super) const BUSY_RECALL_COMMAND: &str = "ego:busy-recall";
pub(super) const BUSY_STEER_COMMAND: &str = "ego:busy-steer";
pub(super) const BACKGROUND_COMMAND: &str = "ego:background";
const INTERRUPT_COMMAND: &str = "ego:interrupt";
/// Busy `Ctrl+C` as a host command: the read stays suspended, so the tty stays
/// raw while the owner waits for the turn to accept the cancel. Reedline's own
/// `Ctrl+C` ends the read and restores cooked mode, which echoed keys typed in
/// that wait and turned their Enter into a newline.
pub(super) const BUSY_CANCEL_COMMAND: &str = "ego:busy-cancel";
pub(super) const PASTE_PATH_COMMAND: &str = "ego:paste-path:";
pub(super) const REMOVE_PASTE_IMAGE_COMMAND: &str = "ego:remove-paste-image";
pub(super) const CLIPBOARD_PASTE_COMMAND: &str = "ego:clipboard-paste";

/// A non-prompt editor event addressed to the interactive host.
///
/// Reedline's extension point carries strings, so the terminal adapter parses
/// that foreign representation exactly once. Everything beyond this boundary
/// receives this owned vocabulary and cannot mistake a control for user text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCommand {
    Action(ActionId),
    Details(ActionId),
    History(String),
    Resume(Option<String>),
    Fork(ego_core::event::id::ItemId),
    SessionMetadata(crate::cli::SessionMetadataOperation),
    Policy(PolicyControlRequest),
    Skill(AdmittedSkillOperation),
    Skills(SkillSurfaceAction),
    /// `/export`, carrying what it was asked for. Not an
    /// [`ActionId::Export`](actions::ActionId::Export) any more: an action id
    /// alone cannot say `json`, and the shortcut and the menu reach the same
    /// handler by sending [`ExportSelection::default`].
    Export(ExportSelection),
    Hooks,
    Init(String),
    Config(String),
    /// A shell command submitted by the native editor, never by model text.
    Shell(String),
    Setup(String),
    Tasks(String),
    /// A question answered beside the running turn; never part of the history.
    SideQuestion(String),
    Pins(ego_core::compact::PinCommand),
    Mcp(String),
    Login(Option<String>),
    /// `/logout` arguments; removing a credential is an idle-session effect.
    Logout(String),
    McpContext(actions::McpContextCommand),
    Background,
    Sleep(std::time::Duration),
    /// A background process or task outcome is ready; not human-authored input.
    BackgroundExecSettled,
    ModelSwitch(crate::model_picker::ModelSwitchRequest),
    Draft,
    BusySubmit,
    BusySteer,
    BusyRecall,
    Interrupt,
    ModalEscape,
    ModelPicker(String),
    QuestionSelector(String),
    PermissionDecision(String),
    PastePath(String),
    RemovePasteImage,
    ClipboardPaste,
    /// An image effect addressed to the driver's existing inbox.
    Images(ImageRequest),
    /// The owner retains the complete composer until admission succeeds.
    AdmitPrompt {
        text: String,
        steer: bool,
    },
    /// Native prompt envelope, admitted before clearing the source draft.
    SubmittedDraft {
        text: String,
        images: Vec<ego_core::generator::types::ImageRef>,
    },
}

impl HostCommand {
    pub(crate) fn is_root_revocation(&self) -> bool {
        matches!(self, Self::Config(arguments) if arguments.starts_with("roots revoke "))
    }

    pub(crate) fn is_read_only_inspection(&self) -> bool {
        match self {
            Self::Tasks(arguments) => {
                let words = arguments.split_whitespace().collect::<Vec<_>>();
                words.is_empty() || (words.len() == 1 && words[0] != "cancel")
            }
            Self::SideQuestion(_)
            | Self::Action(
                ActionId::Config
                | ActionId::Usage
                | ActionId::Context
                | ActionId::Doctor
                | ActionId::Tools,
            )
            | Self::Details(
                ActionId::Hooks | ActionId::Doctor | ActionId::Tools | ActionId::Help,
            )
            | Self::Hooks
            | Self::Skills(
                SkillSurfaceAction::List
                | SkillSurfaceAction::Details
                | SkillSurfaceAction::Diagnose,
            )
            | Self::Pins(ego_core::compact::PinCommand::List)
            | Self::Policy(PolicyControlRequest::Permission(
                policy_controls::PermissionInput::List
                | policy_controls::PermissionInput::Explain { .. },
            )) => true,
            Self::Mcp(arguments) => arguments.trim().is_empty(),
            // Bare provider inventory only; a provider flow is an effecting login.
            Self::Login(provider) => provider.is_none(),
            // Bare `/logout` lists saved accounts; with a provider it removes one.
            Self::Logout(arguments) => arguments.trim().is_empty(),
            Self::Config(arguments) => {
                arguments == "perimeter" || arguments == "roots" || arguments == "details"
            }
            _ => false,
        }
    }

    /// Commands with explicit concurrent handlers; not all are read-only.
    pub(crate) fn is_concurrent_native(&self) -> bool {
        self.is_read_only_inspection()
            || self.is_root_revocation()
            || matches!(
                self,
                Self::ModelSwitch(_)
                    | Self::Export(_)
                    | Self::Policy(
                        PolicyControlRequest::SetMode(_)
                            | PolicyControlRequest::CycleMode
                            | PolicyControlRequest::Rule(_)
                            | PolicyControlRequest::Permission(
                                policy_controls::PermissionInput::Revoke(_)
                            )
                    )
            )
            || matches!(self, Self::Config(arguments) if arguments.starts_with("set "))
            || matches!(self, Self::Tasks(arguments) if matches!(arguments.split_whitespace().collect::<Vec<_>>().as_slice(), ["cancel", _]))
            || matches!(
                self,
                Self::SessionMetadata(
                    crate::cli::SessionMetadataOperation::Name(_)
                        | crate::cli::SessionMetadataOperation::Goal(
                            crate::cli::GoalOperation::Show | crate::cli::GoalOperation::Stop
                        )
                )
            )
    }

    fn from_editor(command: String) -> Option<Self> {
        if command == DRAFT_COMMAND {
            return Some(Self::Draft);
        }
        if command == BUSY_SUBMIT_COMMAND {
            return Some(Self::BusySubmit);
        }
        if command == BUSY_RECALL_COMMAND {
            return Some(Self::BusyRecall);
        }
        if command == BUSY_STEER_COMMAND {
            return Some(Self::BusySteer);
        }
        if command == BACKGROUND_COMMAND {
            return Some(Self::Background);
        }
        if command == INTERRUPT_COMMAND {
            return Some(Self::Interrupt);
        }
        if command == "permission" {
            return Some(Self::Action(ActionId::Permissions));
        }
        if command == seat::MODAL_ESCAPE_COMMAND {
            return Some(Self::ModalEscape);
        }
        if let Some(path) = command.strip_prefix(PASTE_PATH_COMMAND) {
            return Some(Self::PastePath(path.to_owned()));
        }
        if command == REMOVE_PASTE_IMAGE_COMMAND {
            return Some(Self::RemovePasteImage);
        }
        if command == CLIPBOARD_PASTE_COMMAND {
            return Some(Self::ClipboardPaste);
        }
        if let Some(name) = command.strip_prefix(seat::ACTION_COMMAND) {
            return actions::ActionRegistry::final_surface()
                .resolve_slash(name)
                .map(Self::Action);
        }
        if let Some(input) = command.strip_prefix(seat::MODEL_PICKER_COMMAND) {
            return Some(Self::ModelPicker(input.to_string()));
        }
        if let Some(input) = command.strip_prefix(seat::PERMISSION_DECISION_COMMAND) {
            return Some(Self::PermissionDecision(input.to_string()));
        }
        command
            .strip_prefix(seat::QUESTION_SELECTOR_COMMAND)
            .map(|input| Self::QuestionSelector(input.to_string()))
    }
}

/// What one read of the input line produced.
///
/// The editor's own vocabulary is turned into this before anything else looks
/// at it, so the loop's decisions are made over a type this crate owns and can
/// test without a terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    /// A prompt to run. Bracketed paste is on, so this may hold newlines and
    /// still be one prompt.
    Submitted(String),
    /// Enter on a line with nothing on it. Not a turn: a turn costs money, and
    /// this says nothing to spend it on.
    Blank,
    /// `Ctrl+C`. Abandon the line, keep the session.
    Interrupted,
    /// `Ctrl+D` on an empty line, or the terminal went away.
    Ended,
    /// A key bound to something this build does not have, named.
    Refused(&'static str),
    /// An editor event addressed to the host, never submitted as prompt text.
    HostCommand(HostCommand),
    /// A host lifecycle wake carrying the exact composer buffer.
    ExternalBreak(String),
}

impl Line {
    /// Read the editor's answer as one of ours.
    ///
    /// [`Line::Refused`] is produced by the key interception path before this
    /// conversion. Host and lifecycle signals retain distinct owned variants,
    /// so neither can be mistaken for submitted input.
    pub(crate) fn bang_from_editor(text: &str) -> Option<Self> {
        if let Some(prompt) = text.strip_prefix("!!") {
            return Some(Self::Submitted(format!("!{prompt}")));
        }
        let command = text.strip_prefix('!')?.trim();
        if command.contains('\n') {
            return None;
        }
        Some(if command.is_empty() {
            Self::Blank
        } else {
            Self::HostCommand(HostCommand::Shell(command.to_owned()))
        })
    }

    pub fn of(signal: Signal) -> Self {
        match signal {
            Signal::Success(text) if text.trim().is_empty() => Self::Blank,
            Signal::Success(text) => Self::bang_from_editor(&text).unwrap_or(Self::Submitted(text)),
            Signal::CtrlC => Self::Interrupted,
            Signal::HostCommand(command) if command == BUSY_CANCEL_COMMAND => Self::Interrupted,
            Signal::CtrlD => Self::Ended,
            Signal::HostCommand(command) => HostCommand::from_editor(command)
                .map(Self::HostCommand)
                .unwrap_or(Self::Ended),
            Signal::ExternalBreak(buffer) => Self::ExternalBreak(buffer),
            _ => Self::Ended,
        }
    }
}

/// Turn one read into a [`Line`], key first and buffer second.
///
/// The ordering is the refusal: `Ctrl+V` exits the read carrying whatever had
/// already been typed, so consulting the buffer first would submit a
/// half-written prompt as though Enter had been pressed.
fn answer(asked_for_image: bool, signal: std::io::Result<Signal>) -> Line {
    answer_reporting(asked_for_image, signal, &mut crate::output::note)
}

/// [`answer`], naming through `report` the cause of a read that failed.
fn answer_reporting(
    asked_for_image: bool,
    signal: std::io::Result<Signal>,
    report: &mut dyn FnMut(&str),
) -> Line {
    if asked_for_image {
        return Line::HostCommand(HostCommand::ClipboardPaste);
    }
    match signal {
        Ok(signal) => Line::of(signal),
        // A read that fails is a terminal that went away: there is no line to
        // retype and nobody left to retype it. The cause is named, because
        // the session ends with it otherwise unrecorded.
        Err(error) => {
            report_input_failure(&error, report);
            Line::Ended
        }
    }
}

/// Name the cause of a terminal read that failed. Every reader reports it
/// with these words, because the session ends with it otherwise unrecorded.
fn report_input_failure(error: &std::io::Error, report: &mut dyn FnMut(&str)) {
    report(&format!("terminal input failed: {error}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repl::policy_controls::{PolicyControlController, PolicyControlRequest};
    use ego_core::config::Mode;
    use ego_core::event::skill::{
        SkillContentDigest, SkillDescriptorEvidence, SkillId, SkillSourceAuthority,
        SkillSourceLocation,
    };

    // Catches: a model/thinking selection is queued until the turn ends (not in
    // the concurrent inbox) or is mistaken for a read-only inspection and so
    // bypasses the lifecycle owner's account, hook and publication ordering.
    #[test]
    fn model_selection_is_a_concurrent_control_not_a_read_only_inspection() {
        let request = crate::model_picker::ModelSwitchRequest::persistent(
            ego_core::config::ModelRef("ollama/terra".into()),
            ego_core::generator::types::ThinkingLevel::Off,
        );
        let command = HostCommand::ModelSwitch(request);
        assert!(command.is_concurrent_native());
        assert!(!command.is_read_only_inspection());
    }

    // Catches: staged rule controls are mistaken for read-only inspection or
    // confirmation-owned Remember requests enter the concurrent inbox.
    #[test]
    fn permission_admission_separates_staged_edits_from_confirmation() {
        use policy_controls::PermissionInput;
        let list = HostCommand::Policy(PolicyControlRequest::Permission(PermissionInput::List));
        assert!(list.is_read_only_inspection() && list.is_concurrent_native());
        let rule = crate::cli::managed_rule("exec(git *)").unwrap();
        for request in [
            PolicyControlRequest::Rule(ego_core::config::RuleMutation {
                effect: ego_core::config::ManagedRuleEffect::Allow,
                rule,
            }),
            PolicyControlRequest::Permission(PermissionInput::Revoke(
                "r1:yhntjjh06f3x".parse().unwrap(),
            )),
        ] {
            let command = HostCommand::Policy(request);
            assert!(!command.is_read_only_inspection());
            assert!(command.is_concurrent_native());
        }
        use ego_core::permit::{CanonPath, Op, PreparedCall, SandboxAccess, SandboxGrant};
        let workspace = CanonPath::new("/workspace");
        let remember = policy_controls::RememberRequest::new(
            PreparedCall::new(
                "read",
                Op::Read {
                    path: workspace.clone(),
                },
            ),
            ego_core::config::ManagedRuleEffect::Allow,
            workspace.clone(),
        );
        let preview = policy_controls::RememberPreview::presented(
            ego_core::config::ManagedRuleEffect::Allow,
            ego_core::config::rule_management::RememberPlan::for_sandbox_path(&SandboxGrant::new(
                workspace,
                SandboxAccess::Read,
            ))
            .unwrap(),
        );
        for input in [
            PermissionInput::Remember(remember),
            PermissionInput::ConfirmRemember(preview),
        ] {
            let command = HostCommand::Policy(PolicyControlRequest::Permission(input));
            assert!(!command.is_read_only_inspection());
            assert!(!command.is_concurrent_native());
        }
    }

    // Catches: the provider flow (`/login PROVIDER`) enters the concurrent
    // inbox with the bare inventory, or the inventory stays queued behind a turn.
    #[test]
    fn only_bare_login_inventory_is_a_concurrent_inspection() {
        let bare = HostCommand::Login(None);
        assert!(bare.is_read_only_inspection() && bare.is_concurrent_native());
        let flow = HostCommand::Login(Some("openai-codex".into()));
        assert!(!flow.is_read_only_inspection() && !flow.is_concurrent_native());
    }

    // Catches: a side question typed during a turn waits for the turn to end
    // (not an inspection) or reaches the model as a queued prompt.
    #[test]
    fn side_question_is_a_read_only_inspection_during_a_turn() {
        assert!(HostCommand::SideQuestion("why?".into()).is_read_only_inspection());
    }

    // Catches: a terminal-authored `!` line is sent to the model as prompt text
    // instead of staying on the host-only command path.
    #[test]
    fn terminal_bang_is_a_host_command_not_a_model_prompt() {
        assert_eq!(
            Line::of(Signal::Success("! echo ready".to_owned())),
            Line::HostCommand(HostCommand::Shell("echo ready".to_owned()))
        );
        assert_eq!(
            Line::of(Signal::Success("!! explain this".to_owned())),
            Line::Submitted("! explain this".to_owned())
        );
    }

    #[test]
    fn a_pasted_stack_trace_is_one_prompt_and_not_its_first_line() {
        let pasted = "thread 'main' panicked at src/main.rs:4:5:\nindex out of bounds\nnote: run with RUST_BACKTRACE=1";

        let line = Line::of(Signal::Success(pasted.to_string()));

        assert_eq!(line, Line::Submitted(pasted.to_string()));
    }

    #[test]
    fn policy_controls_cross_the_host_boundary_as_one_typed_command() {
        let mut controller = PolicyControlController::new();
        let request = controller
            .select_mode(Mode::Plan)
            .expect("plan emits a typed policy request");
        assert_eq!(
            Line::HostCommand(HostCommand::Policy(request.clone())),
            Line::HostCommand(HostCommand::Policy(PolicyControlRequest::SetMode(
                Mode::Plan
            )))
        );
    }

    #[test]
    fn ctrl_c_abandons_the_line_and_keeps_the_session() {
        assert_eq!(Line::of(Signal::CtrlC), Line::Interrupted);
    }

    #[test]
    fn ctrl_d_ends_the_session() {
        assert_eq!(Line::of(Signal::CtrlD), Line::Ended);
    }

    /// Nothing is spent on a prompt that says nothing. A blank submission is a
    /// real event — the person pressed Enter — but it is not a turn, and a
    /// turn is what costs money.
    #[test]
    fn a_line_with_nothing_on_it_is_not_a_turn() {
        for blank in ["", "   ", "\t", "\n", "  \n\t "] {
            assert_eq!(
                Line::of(Signal::Success(blank.to_string())),
                Line::Blank,
                "{blank:?}"
            );
        }
    }

    /// The key is answered before the buffer is, and that ordering is the
    /// whole refusal. `Ctrl+V` exits the read with whatever had already been
    /// typed, so reading the buffer first would submit a half-written prompt
    /// as if the person had pressed Enter — spending money on a turn they
    /// never asked for.
    #[test]
    fn the_key_is_answered_before_whatever_was_already_typed() {
        let half_written = Ok(Signal::Success("explain this err".to_string()));

        match answer(true, half_written) {
            Line::HostCommand(HostCommand::ClipboardPaste) => {}
            other => panic!("Ctrl+V must request paste without submitting, not {other:?}"),
        }
    }

    #[test]
    fn without_the_key_the_buffer_is_just_a_prompt() {
        assert_eq!(
            answer(false, Ok(Signal::Success("hello".to_string()))),
            Line::Submitted("hello".to_string())
        );
    }

    /// A read that fails is a terminal that went away. There is no line to
    /// retype and no one to retype it, so it ends the session rather than
    /// looping on an error forever.
    #[test]
    fn a_terminal_that_went_away_ends_the_session() {
        let broken = Err(std::io::Error::other("the terminal went away"));

        assert_eq!(answer(false, broken), Line::Ended);
    }

    /// Catches: a failed terminal read ends the session with its cause
    /// discarded, so the exit looks like a silent crash (story 774-6ca5).
    #[test]
    fn a_failed_read_names_its_cause_before_ending_the_session() {
        let broken = Err(std::io::Error::other("the terminal went away"));
        let mut reported = Vec::new();

        let line = answer_reporting(false, broken, &mut |message| {
            reported.push(message.to_owned());
        });

        assert_eq!(line, Line::Ended);
        assert_eq!(
            reported,
            ["terminal input failed: the terminal went away".to_owned()]
        );
    }

    /// Catches: a report on every read, not only on a failed one.
    #[test]
    fn a_read_that_succeeds_reports_nothing() {
        let mut reported = Vec::new();

        answer_reporting(false, Ok(Signal::CtrlD), &mut |message| {
            reported.push(message.to_owned());
        });

        assert!(reported.is_empty(), "{reported:?}");
    }

    /// The one thing that must never be confusable with a refusal: a person
    /// typing text that *looks* like an internal signal is still just a
    /// prompt. reedline 0.44 returns a host command as `Signal::Success`, so
    /// if the refusal ever moved onto a sentinel string this test is where it
    /// would be caught.
    #[test]
    fn a_prompt_cannot_impersonate_a_key() {
        for typed in ["ego:paste-image", "Ctrl+V", "\\x16"] {
            assert_eq!(
                Line::of(Signal::Success(typed.to_string())),
                Line::Submitted(typed.to_string()),
                "{typed:?}"
            );
        }
    }

    #[test]
    fn host_command_carries_the_admitted_skill_operation_without_prompt_coercion() {
        let location = SkillSourceLocation::parse("skills/explain/SKILL.md").unwrap();
        let digest = SkillContentDigest::parse(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        let descriptor = SkillDescriptorEvidence {
            id: SkillId::derive(SkillSourceAuthority::User, &location, "explain", &digest),
            name: "explain".to_owned(),
            description: "Explain evidence".to_owned(),
            trigger: None,
            argument_hint: None,
            source: SkillSourceAuthority::User,
            location,
            source_digest: digest,
            user_invocable: true,
            model_invocable: true,
        };
        let operation = AdmittedSkillOperation::invoke(&descriptor, "the exact raw tail");
        let line = Line::HostCommand(HostCommand::Skill(operation.clone()));

        assert_eq!(
            line,
            Line::HostCommand(HostCommand::Skill(operation.clone()))
        );
        assert_eq!(operation.name(), "explain");
        assert_eq!(operation.raw_arguments(), "the exact raw tail");
        assert_ne!(line, Line::Submitted("the exact raw tail".to_owned()));
    }
}

#[cfg(test)]
mod live_surface_red {
    use super::*;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use reedline::{EditMode, Emacs, ReedlineEvent, ReedlineRawEvent};
    use std::sync::{Arc, atomic::AtomicBool, mpsc};
    use std::time::Duration;

    #[test]
    fn host_lifecycle_signals_have_owned_line_variants() {
        assert!(matches!(
            Line::of(Signal::HostCommand("permission".into())),
            Line::HostCommand(_)
        ));
        assert!(matches!(
            Line::of(Signal::ExternalBreak("draft".into())),
            Line::ExternalBreak(_)
        ));
    }

    #[test]
    fn permissions_action_enters_the_local_surface_without_a_prompt() {
        assert_eq!(
            HostCommand::from_editor("ego:action:permissions".to_owned()),
            Some(HostCommand::Action(ActionId::Permissions))
        );
    }

    #[test]
    fn immediate_permission_key_is_never_interpreted_as_prompt_text() {
        assert_eq!(
            HostCommand::from_editor(format!("{}allow", seat::PERMISSION_DECISION_COMMAND)),
            Some(HostCommand::PermissionDecision("allow".to_owned()))
        );
    }

    #[test]
    fn edit_mode_submits_idle_and_busy_input_to_the_host_and_delegates_characters() {
        let phase = SurfacePhase::new(EditPhase::Busy);
        let mut mode = SurfaceEditMode::new(Emacs::default(), phase.clone());
        let escape =
            ReedlineRawEvent::try_from(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)))
                .unwrap();
        assert_eq!(
            mode.parse_event(escape),
            ReedlineEvent::ExecuteHostCommand(INTERRUPT_COMMAND.to_string())
        );
        let enter = ReedlineRawEvent::try_from(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .unwrap();
        assert_eq!(
            mode.parse_event(enter),
            ReedlineEvent::ExecuteHostCommand(BUSY_SUBMIT_COMMAND.to_string())
        );
        phase.set(EditPhase::Idle);
        let enter = ReedlineRawEvent::try_from(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .unwrap();
        assert_eq!(
            mode.parse_event(enter),
            ReedlineEvent::ExecuteHostCommand(BUSY_SUBMIT_COMMAND.to_string())
        );
        let character = ReedlineRawEvent::try_from(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )))
        .unwrap();
        assert!(!matches!(mode.parse_event(character), ReedlineEvent::None));
    }

    #[test]
    fn surface_output_frames_rows_and_blocks_on_capacity_until_drained() {
        let (sender, receiver) = crossbeam::channel::bounded(1);
        let cancel = ego_core::turn::CancelToken::new();
        let output = SurfaceOutput::new(sender, cancel.clone());
        let (done_tx, done_rx) = mpsc::sync_channel(0);
        std::thread::scope(|scope| {
            let (started_tx, started_rx) = mpsc::sync_channel(0);
            scope.spawn(move || {
                let mut producer = output;
                started_tx.send(()).unwrap();
                producer.write("first\nsecond").unwrap();
                producer.write("\nthird").unwrap();
                producer.finish().unwrap();
                done_tx.send(()).unwrap();
            });
            started_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("producer did not start");
            assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
            assert_eq!(receiver.recv().unwrap(), "first\n");
            assert_eq!(receiver.recv().unwrap(), "second\n");
            assert_eq!(receiver.recv().unwrap(), "third");
            assert!(done_rx.recv_timeout(Duration::from_secs(1)).is_ok());
        });
        drop(receiver);
        let (sender, receiver) = crossbeam::channel::bounded(1);
        let mut disconnected = SurfaceOutput::new(sender, cancel.clone());
        drop(receiver);
        assert!(disconnected.write("after disconnect\n").is_err());
        assert_eq!(
            cancel.cause(),
            Some(ego_core::event::domain::CancelCause::Host)
        );
    }

    // Catches: a queued inspection backlog requiring one terminal round-trip per
    // row, delaying quit; batching must retain rows and the finish barrier.
    #[test]
    fn live_output_pump_batches_backlog_and_finish_is_a_barrier() {
        let (external, rendered) = crossbeam::channel::bounded(1);
        external.send("held".to_owned()).unwrap();
        let cancel = ego_core::turn::CancelToken::new();
        let (mut output, pump) =
            SurfaceOutput::pumped(external, cancel, Arc::new(AtomicBool::new(false)));
        let expected = format!("{}tail", "first\n\nsecond\n".repeat(100));
        output.write(&expected).unwrap();

        let (done_tx, done_rx) = mpsc::sync_channel(0);
        std::thread::scope(|scope| {
            scope.spawn(move || {
                output.finish().unwrap();
                done_tx.send(()).unwrap();
            });
            assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
            assert_eq!(rendered.recv().unwrap(), "held");
            let mut rows = Vec::new();
            let mut batches = 0;
            loop {
                let batch = rendered.recv_timeout(Duration::from_secs(1)).unwrap();
                if batch.is_empty() {
                    break;
                }
                batches += 1;
                rows.extend(batch.lines().map(str::to_owned));
            }
            assert_eq!(rows, expected.lines().collect::<Vec<_>>());
            // At most one in-flight batch, one queued backlog, and the tail
            // flushed by finish after the producer handed off its rows.
            assert!(batches <= 3, "backlog took {batches} printer handoffs");
            done_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        });
        drop(rendered);
        pump.join().expect("output pump thread panicked");
    }

    #[test]
    fn live_output_pump_failure_cancels_the_host() {
        let (external, rendered) = crossbeam::channel::bounded(1);
        drop(rendered);
        let cancel = ego_core::turn::CancelToken::new();
        let (mut output, pump) =
            SurfaceOutput::pumped(external, cancel.clone(), Arc::new(AtomicBool::new(false)));

        output.write("undeliverable").unwrap();
        assert!(output.finish().is_err());
        assert_eq!(
            cancel.cause(),
            Some(ego_core::event::domain::CancelCause::Host)
        );
        pump.join().expect("output pump thread panicked");
    }
}

#[cfg(test)]
pub(crate) use seat::test_resumed_round_terminal;
