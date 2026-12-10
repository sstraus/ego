// A user skill command accepted into the durable input queue keeps its FIFO
// position, never joins a prompt turn, and runs as its own turn.
use super::*;
use ego_core::event::domain::QueuedSkill;

fn text_reply(text: &str) -> Vec<AiEvent> {
    vec![
        AiEvent::TextDelta {
            text: text.to_owned(),
        },
        AiEvent::Stop(StopReason::Stop),
    ]
}

fn queued(id: QueuedPromptId, text: &str, skill: Option<QueuedSkill>) -> EventKind {
    EventKind::PromptQueued {
        audio: Vec::new(),
        id,
        text: text.to_owned(),
        images: Vec::new(),
        skill,
    }
}

fn seed(fx: &Fixture, kinds: Vec<EventKind>) -> SessionState {
    let turn = TurnId::new();
    let mut seq = Seq::default();
    let durable: Vec<DomainEvent> = kinds
        .into_iter()
        .map(|kind| DomainEvent {
            env: Envelope {
                seq: seq.next(),
                id: EventId::new(),
                turn,
                item: None,
                parent: None,
                ts: Timestamp::from_millis(1_787_000_000_000),
                producer: Producer::Main,
            },
            kind,
        })
        .collect();
    fx.store
        .events
        .lock()
        .unwrap()
        .extend(durable.iter().cloned());
    let mut state = SessionState::default();
    for event in &durable {
        state.apply(event);
    }
    state
}

fn catalogue() -> Arc<ego_core::skill::SkillCatalogue> {
    Arc::new(
        ego_core::skill::SkillCatalogue::new(vec![
            ego_core::skill::SkillSpec::new(
                forked_descriptor(false),
                b"Skill body: $ARGUMENTS".to_vec(),
            )
            .unwrap(),
        ])
        .unwrap(),
    )
}

fn unacknowledged(fx: &Fixture) -> Vec<QueuedPromptId> {
    let mut state = SessionState::default();
    for event in fx.store.events() {
        state.apply(&event);
    }
    state
        .unacknowledged_prompts()
        .into_iter()
        .map(|prompt| prompt.id())
        .collect()
}

fn request_texts(fx: &Fixture, call: usize) -> Vec<String> {
    fx.generator.calls()[call]
        .messages
        .messages()
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

// Catches: a queued skill merged into the prompt turn as literal slash text,
// steered into it, or overtaken by the prompt queued after it.
#[test]
fn queued_skill_is_a_fifo_barrier_that_runs_as_its_own_turn() {
    let (before, skill, after) = (
        QueuedPromptId::new(),
        QueuedPromptId::new(),
        QueuedPromptId::new(),
    );
    let fx = Fixture::new(vec![
        text_reply("first"),
        text_reply("second"),
        text_reply("third"),
    ]);
    let state = seed(
        &fx,
        vec![
            queued(before, "prompt before the skill", None),
            queued(
                skill,
                "/forked skill arguments",
                Some(QueuedSkill {
                    name: "forked".to_owned(),
                    arguments: "skill arguments".to_owned(),
                }),
            ),
            queued(after, "prompt after the skill", None),
        ],
    );
    let evidence = SkillEvidence::new();
    let mut gate = fx.gate.borrow_mut();
    let tools = Tools::from_registry(
        &[RegisteredTool::skill(catalogue())],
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
    let mut turn = TurnLoop::open(
        session(state, &fx.store, &fx.clock, &fx.sink, CancelToken::new()),
        model_for(&fx, &fx.generator, &mut gate),
        tools,
    )
    .with_skill_review(false)
    .with_skill_invocation_port(Arc::new(RecordingSkillInvocationPort::default()));

    assert!(block_on(turn.run_queued_turn()).unwrap().unwrap().ok);
    assert_eq!(unacknowledged(&fx), vec![skill, after]);
    let first = request_texts(&fx, 0);
    assert!(first.iter().any(|text| text == "prompt before the skill"));
    assert!(
        !first
            .iter()
            .any(|text| text.contains("forked") || text.contains("after the skill")),
        "the barrier and later prompts stay out of the first turn: {first:?}"
    );

    assert!(block_on(turn.run_queued_turn()).unwrap().unwrap().ok);
    assert_eq!(unacknowledged(&fx), vec![after]);
    let events = fx.store.events();
    assert!(
        events.iter().any(
            |event| matches!(event.kind, EventKind::QueuedSkillStarted { id } if id == skill)
        )
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event.kind, EventKind::SkillInstructionAdmitted { .. }))
    );
    assert!(
        !events.iter().any(|event| matches!(
            &event.kind,
            EventKind::UserPrompt { text, .. } if text.contains("/forked")
        )),
        "the skill command is never a user prompt"
    );
    let second = request_texts(&fx, 1);
    assert!(second.iter().any(|text| text.contains("skill arguments")));
    assert!(!second.iter().any(|text| text.contains("after the skill")));

    assert!(block_on(turn.run_queued_turn()).unwrap().unwrap().ok);
    assert!(unacknowledged(&fx).is_empty());
    assert!(
        request_texts(&fx, 2)
            .iter()
            .any(|text| text == "prompt after the skill")
    );
    assert_eq!(fx.generator.calls().len(), 3);
}

// Catches: a queued skill the current catalogue no longer offers stays at the
// FIFO head and blocks every later entry, or reaches the provider.
#[test]
fn stale_queued_skill_is_consumed_and_refused_without_generation() {
    let skill = QueuedPromptId::new();
    let fx = Fixture::new(vec![]);
    let state = seed(
        &fx,
        vec![queued(
            skill,
            "/missing",
            Some(QueuedSkill {
                name: "missing".to_owned(),
                arguments: String::new(),
            }),
        )],
    );
    let evidence = SkillEvidence::new();
    let mut gate = fx.gate.borrow_mut();
    let tools = Tools::from_registry(
        &[RegisteredTool::skill(catalogue())],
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
    let mut turn = TurnLoop::open(
        session(state, &fx.store, &fx.clock, &fx.sink, CancelToken::new()),
        model_for(&fx, &fx.generator, &mut gate),
        tools,
    )
    .with_skill_review(false);

    let outcome = block_on(turn.run_queued_turn()).unwrap().unwrap();
    assert_eq!(outcome.exit_reason, ExitReason::Usage);
    assert!(unacknowledged(&fx).is_empty());
    assert!(fx.generator.calls().is_empty());
    assert!(block_on(turn.run_queued_turn()).unwrap().is_none());
}
