use super::*;

struct RefusedSkillRoute(Arc<dyn ego_core::generation_model_source::GenerationModelSource>);

impl ego_core::generation_model_source::GenerationModelSource for RefusedSkillRoute {
    fn resolve<'a>(
        &'a self,
        request: ego_core::generation_model_source::GenerationModelRequest,
    ) -> BoxFuture<
        'a,
        Result<
            ego_core::generation_model_source::GenerationProfile,
            ego_core::generation_model_source::GenerationModelError,
        >,
    > {
        use ego_core::generation_model_source::{GenerationModelError, GenerationModelErrorClass};
        if request
            .model()
            .is_some_and(|model| model.0 == "skill-model")
        {
            Box::pin(futures::future::ready(Err(GenerationModelError::new(
                GenerationModelErrorClass::Usage,
                "the pinned account cannot use this model",
            ))))
        } else {
            self.0.resolve(request)
        }
    }
}

// N3 authority contract: refusal must not become recoverable authority. Replay
// the real log prefix after tool completion, before the next generation. The
// successful case must retain its captured model and hook across that boundary.
#[test]
fn skill_route_admission_preserves_authority_across_open_turn_recovery() {
    for refused in [true, false] {
        let skill = ego_core::skill::SkillSpec::new(
            forked_descriptor(true),
            b"Use the admitted skill instruction".to_vec(),
        )
        .unwrap()
        .with_model(ModelRef("skill-model".to_owned()), "high")
        .with_hook_entries(vec![HookConfigEntry::new(
            HookLifecycle::Stop,
            None,
            HookHandlerConfig::Prompt {
                prompt: "Check the skill result".to_owned(),
                model: None,
                timeout_seconds: None,
            },
        )]);
        let catalogue = Arc::new(ego_core::skill::SkillCatalogue::new(vec![skill]).unwrap());
        let original = Fixture::new(vec![
            vec![
                AiEvent::ToolCall {
                    call_id: "skill-route".to_owned(),
                    name: "skill".to_owned(),
                    args: r#"{"kind":"invoke","name":"forked","arguments":""}"#.to_owned(),
                },
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![AiEvent::Stop(StopReason::Stop)],
        ]);
        let recovered = Fixture::new(vec![vec![AiEvent::Stop(StopReason::Stop)]]);
        let session_id = SessionId::new();
        let mut prefix = Vec::new();
        let mut open_turn = None;
        // A resumed session retains its evidence blobs as well as its log.
        let evidence = SkillEvidence::new();

        for recovering in [false, true] {
            let fx = if recovering { &recovered } else { &original };
            let state = SessionState::replay(prefix.clone());
            let journal = SharedJournal::new(Journal::new(
                session_id,
                &fx.store,
                &fx.clock,
                &fx.sink,
                Producer::Main,
                state,
            ));
            let hook_invocations = RecordingHookInvoker::default();
            let hook_state = SessionHookState::new(
                HookLifecycleDispatcher::new(
                    HookRunner::new(pending_hook_deadline),
                    HookCatalogue::admit_typed(&[], &[], Trust::Trusted).unwrap(),
                ),
                journal.clone(),
                CancelToken::new(),
                std::time::Instant::now() + std::time::Duration::from_secs(30),
            );
            let binding = Arc::new(RecordingHookBinding {
                invoker: hook_invocations.clone(),
                policies: Mutex::new(Vec::new()),
                mcp_bindings: Mutex::new(0),
                fail_at: None,
                timeline: Arc::new(Mutex::new(Vec::new())),
            });
            let mut gate = fx.gate.borrow_mut();
            let mut runtime = model_for(fx, &fx.generator, &mut gate);
            if refused && !recovering {
                runtime.source = Arc::new(RefusedSkillRoute(runtime.source));
            }
            // Recovery deliberately allows the formerly refused model. Route
            // availability changing must not revive a refused instruction.
            let tools = Tools::from_registry(
                &[RegisteredTool::skill(Arc::clone(&catalogue))],
                ToolEffectPorts::new(
                    &fx.fs,
                    fx.process.as_ref(),
                    &evidence,
                    Arc::new(NoResolver),
                    Arc::new(NoHop),
                    Arc::new(NoDuplex),
                ),
                CanonPath::new("/ws"),
            );
            let mut turn = CoreTurnLoop::from_shared_journal(
                session_id,
                journal,
                &NO_ADMISSION_EVIDENCE,
                CancelToken::new(),
                runtime,
                tools,
            )
            .unwrap()
            .with_skill_review(false)
            .with_skill_invocation_port(Arc::new(RecordingSkillInvocationPort::default()))
            .with_hook_binding(hook_state, binding, None)
            .unwrap();
            let outcome = if recovering {
                block_on(turn.resume_turn(open_turn.unwrap())).unwrap()
            } else {
                block_on(turn.run("invoke the skill")).unwrap()
            };
            assert_eq!(outcome.exit_reason, ExitReason::Completed);
            assert_eq!(
                hook_invocations.lifecycles(),
                if refused {
                    vec![]
                } else {
                    vec![HookLifecycle::Stop]
                },
                "refused={refused}, recovering={recovering}"
            );
            if recovering {
                let requests = fx.generator.calls();
                assert_eq!(requests.len(), 1);
                assert_eq!(
                    requests[0].model,
                    if refused { "test-model" } else { "skill-model" },
                    "only admitted model scope survives recovery"
                );
            } else {
                open_turn = Some(outcome.turn);
                let events = fx.store.events();
                let completed = events
                    .iter()
                    .position(|event| matches!(event.kind, EventKind::ToolCallCompleted { .. }))
                    .unwrap();
                match &events[completed].kind {
                    EventKind::ToolCallCompleted { ok, result } => {
                        assert_eq!(*ok, !refused);
                        if refused {
                            assert_eq!(
                                result.model_text(),
                                "skill model `skill-model` is unavailable: the pinned account cannot use this model; select a compatible account and model explicitly, or use `inherit`"
                            );
                        }
                    }
                    _ => unreachable!(),
                }
                prefix = events[..=completed].to_vec();
                assert_eq!(
                    prefix
                        .iter()
                        .filter(|event| {
                            matches!(event.kind, EventKind::SkillInstructionAdmitted { .. })
                        })
                        .count(),
                    usize::from(!refused),
                    "refused instructions must not have a recoverable admission receipt"
                );
            }
        }
    }
}
