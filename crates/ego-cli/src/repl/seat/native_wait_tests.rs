use super::*;

fn capabilities() -> crate::render::Capabilities {
    crate::render::Capabilities {
        osc: crate::render::OscProfile::Tuic,
        ..crate::render::Capabilities::plain()
    }
}

// Catches: a modal returning after turn end emits a second clear or revives busy.
#[test]
fn native_turn_end_owns_the_last_modal_retraction() {
    use ego_core::event::id::TurnId;
    use ego_core::public::PublicEvent;
    let status = Arc::new(Mutex::new(SurfaceStatus {
        signals: Some((Osc::new(capabilities()), true)),
        ..SurfaceStatus::default()
    }));
    let turn = TurnId::new();
    status
        .lock()
        .unwrap()
        .observe_native_turn(&PublicEvent::TurnStarted { turn }, &SessionState::default());
    status.lock().unwrap().begin_activity();
    let phase = SurfacePhase::new(EditPhase::Busy);
    let asked = AtomicBool::new(false);
    let (ingress, _control) = interactive_control();
    let mut drafts = DraftStash::new(SessionId::new());
    let surface = ModalSurface {
        phase: &phase,
        status: &status,
        asked_for_image: &asked,
        ingress: &ingress,
        drafts: &mut drafts,
    };
    TERMINAL_SCRIPT.set(Some(TerminalScript::default()));
    let wait = native_wait::Wait::question(
        &surface,
        ItemId::new(),
        &QuestionRequest::new("Continue?", QuestionMode::FreeText, vec![], true),
    );
    let before = TERMINAL_SCRIPT.with_borrow(|script| script.as_ref().unwrap().signals.clone());
    status.lock().unwrap().observe_native_turn(
        &PublicEvent::TurnCompleted {
            turn,
            ok: false,
            exit_reason: ego_core::event::domain::ExitReason::Cancelled(CancelCause::Host),
        },
        &SessionState::default(),
    );
    wait.settle(&status, "cancelled");
    assert_eq!(TERMINAL_SCRIPT.take().unwrap().signals, before);
}
