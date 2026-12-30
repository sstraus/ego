use super::*;
use ego_core::compact::{CompactionConfig, ContextPercent};
use ego_core::event::domain::OccupancyProvenance;
use ego_core::state::ContextWindow;

fn run_window(
    used: Option<u64>,
    reported: Option<Usage>,
) -> (ExitReason, SessionState, usize, Vec<DomainEvent>) {
    let trace = GenerationTrace::default();
    let mut script = Vec::new();
    if let Some(usage) = reported {
        script.push(AiEvent::Usage(usage));
    }
    script.push(AiEvent::Stop(StopReason::Stop));
    let source = Arc::new(ScriptedGenerationSource::new([Ok(profile_with_settings(
        "openai/windowed",
        script,
        &trace,
        Some(1_024),
        Some(272_000),
        ThinkingLevel::Off,
        false,
    ))]));
    let fx = Fixture::new(vec![]);
    let mut state = SessionState::default();
    state.context = ContextWindow {
        used_tokens: used,
        window: Some(272_000),
        provenance: used.map(|_| OccupancyProvenance::GenerationBoundary),
    };
    let (exit, _, state) = run_scripted(
        &fx,
        state,
        "continue",
        source,
        TurnConfig {
            cache: Some(CacheRetention::Short),
            system: None,
            identity: None,
            token_ceiling: None,
            retry: 0,
            fallbacks: vec![],
        },
    );
    let requests = trace.requests.lock().unwrap().len();
    (exit, state, requests, fx.store.events())
}

// Catches: a resumed known-full context sent to the provider again.
#[test]
fn known_full_context_refuses_before_provider_request() {
    for used in [272_000, 356_048] {
        let (exit, state, requests, events) = run_window(Some(used), None);
        assert_eq!(
            requests, 0,
            "known-full context must not reach the provider"
        );
        assert_eq!(exit, ExitReason::ContextOverflow);
        assert_eq!(state.context.used_tokens, Some(used));
        assert!(events.iter().any(|event| matches!(&event.kind,
            EventKind::Error { message, kind: ErrorKind::ContextOverflow }
            if message.contains("/compact") && message.contains(&used.to_string()))));
    }
}

// Catches: failing a delivered answer or clamping over-window provider accounting.
#[test]
fn over_window_report_completes_and_preserves_provider_accounting() {
    let usage = tokens(100_000, 250_000, 0, 6_048);
    let (exit, state, requests, _) = run_window(None, Some(usage));
    assert_eq!(exit, ExitReason::Completed);
    assert_eq!(requests, 1);
    assert_eq!(state.usage, usage);
    assert_eq!(state.context.used_tokens, Some(356_048));
    assert_eq!(state.context.window, Some(272_000));
}

// Catches: unknown occupancy or a still-fitting context refused as already full.
#[test]
fn unknown_and_below_window_context_can_generate() {
    for used in [None, Some(271_999)] {
        let (exit, _, requests, _) = run_window(used, Some(tokens(10, 20, 0, 3)));
        assert_eq!(exit, ExitReason::Completed);
        assert_eq!(requests, 1);
    }
}

// Catches: an opted-in tool turn sends another request after measured pressure.
#[test]
fn automatic_context_pressure_yields_before_next_tool_generation() {
    let (exit, requests, used) = pressure_run(244_796, 90);
    assert_eq!(exit, ExitReason::ContextOverflow);
    assert_eq!(requests, 1);
    assert_eq!(used, Some(244_800));
}

// Catches: a configured threshold ignored by the turn loop (still fixed at 90%).
#[test]
fn configured_threshold_moves_the_turn_yield_point() {
    // 136_000 of 272_000 is 50%: it yields at 50 and keeps going at the default.
    let (exit, requests, _) = pressure_run(135_996, 50);
    assert_eq!((exit, requests), (ExitReason::ContextOverflow, 1));
    let (exit, requests, _) = pressure_run(135_996, 90);
    assert_eq!((exit, requests), (ExitReason::Completed, 2));
}

fn pressure_run(input: u64, percent: u8) -> (ExitReason, usize, Option<u64>) {
    let trace = GenerationTrace::default();
    let source = Arc::new(ScriptedGenerationSource::new([
        Ok(profile_with_settings(
            "openai/windowed",
            vec![
                AiEvent::Usage(tokens(input, 0, 0, 4)),
                AiEvent::ToolCall {
                    call_id: "pressure-read".into(),
                    name: "read".into(),
                    args: r#"{"path":"/ws/notes.md"}"#.into(),
                },
                AiEvent::Stop(StopReason::ToolUse),
            ],
            &trace,
            Some(1024),
            Some(272_000),
            ThinkingLevel::Off,
            false,
        )),
        Ok(profile_with_settings(
            "openai/windowed",
            vec![AiEvent::Stop(StopReason::Stop)],
            &trace,
            Some(1024),
            Some(272_000),
            ThinkingLevel::Off,
            false,
        )),
    ]));
    let fx = Fixture::new(vec![]);
    let (exit, _, state) = run_scripted_mode(
        &fx,
        SessionState::default(),
        "continue",
        source,
        TurnConfig {
            cache: Some(CacheRetention::Short),
            system: None,
            identity: None,
            token_ceiling: None,
            retry: 0,
            fallbacks: vec![],
        },
        Some(ContextPercent::try_from(percent).unwrap()),
    );
    if exit == ExitReason::ContextOverflow {
        assert!(state.live_attempts.is_empty());
        // Catches: routine pressure recovery being reported as a failure.
        assert!(state.errors.is_empty(), "{:?}", state.errors);
    }
    let requests = trace.requests.lock().unwrap().len();
    (exit, requests, state.context.used_tokens)
}

// Catches: rounding, overflow, or unknown occupancy inventing a pressure trigger.
#[test]
fn compaction_pressure_uses_only_measured_ninety_percent_boundary() {
    for (used, window, expected) in [
        (None, Some(272_000), false),
        (Some(244_799), Some(272_000), false),
        (Some(244_800), Some(272_000), true),
        (Some(272_000), Some(272_000), true),
        (Some(u64::MAX), Some(u64::MAX), true),
        (Some(1), Some(0), false),
    ] {
        assert_eq!(
            ego_core::turn::compaction_due(
                ContextWindow {
                    used_tokens: used,
                    window,
                    provenance: None,
                },
                CompactionConfig::default().threshold
            ),
            expected
        );
    }
}

// Catches: a configured threshold ignored, or its boundary rounded the wrong way.
#[test]
fn compaction_pressure_follows_the_configured_threshold() {
    let at = |percent: u8, used| {
        ego_core::turn::compaction_due(
            ContextWindow {
                used_tokens: Some(used),
                window: Some(1_000),
                provenance: None,
            },
            ContextPercent::try_from(percent).unwrap(),
        )
    };
    assert!(!at(50, 499));
    assert!(at(50, 500));
    assert!(!at(99, 989));
    assert!(at(99, 990));
    assert!(at(1, 10));
}

// ---- Blocked session a16e5f9b (internals/2026-11-26-blocked-session-context-overflow.md) ----

fn varied(len: usize) -> String {
    (0..len)
        .map(|i| char::from(b'a' + ((i * 7 + i / 26) % 26) as u8))
        .collect()
}

fn flood_config(retry: u32) -> TurnConfig {
    TurnConfig {
        cache: Some(CacheRetention::Short),
        system: None,
        identity: None,
        token_ceiling: None,
        retry,
        fallbacks: vec![],
    }
}

fn scripted_profiles(
    scripts: Vec<Vec<AiEvent>>,
    trace: &GenerationTrace,
) -> Arc<ScriptedGenerationSource> {
    Arc::new(ScriptedGenerationSource::new(scripts.into_iter().map(
        |script| {
            Ok(profile_with_settings(
                "openai/windowed",
                script,
                trace,
                Some(1_024),
                Some(272_000),
                ThinkingLevel::Off,
                false,
            ))
        },
    )))
}

fn call(id: &str, args: String) -> AiEvent {
    AiEvent::ToolCall {
        call_id: id.into(),
        name: "read".into(),
        args,
    }
}

fn largest_journaled_args(events: &[DomainEvent]) -> usize {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::ToolCallStarted { args, .. } => Some(args.len()),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

fn request_bytes(trace: &GenerationTrace, index: usize) -> usize {
    serde_json::to_vec(&trace.requests.lock().unwrap()[index])
        .unwrap()
        .len()
}

// Catches: a whitespace flood streamed as tool arguments being journaled and replayed
// (blocked session: +90k tokens in one request). Adjacent: repetition flood, no retry
// budget, and a large but varied argument that must NOT be treated as a flood.
#[test]
fn degenerate_argument_flood_aborts_generation_retries_and_is_never_stored() {
    let whitespace = format!("{{\"path\":\"/ws/a\",{}\"x\":1}}", "\t ".repeat(150_000));
    let repeated = format!("{{\"path\":\"{}\"}}", "ab".repeat(100_000));
    for flood in [whitespace, repeated] {
        let trace = GenerationTrace::default();
        let source = scripted_profiles(
            vec![
                vec![call("flood", flood), AiEvent::Stop(StopReason::ToolUse)],
                vec![AiEvent::Stop(StopReason::Stop)],
            ],
            &trace,
        );
        let fx = Fixture::new(vec![]);
        let (exit, _, _) =
            run_scripted(&fx, SessionState::default(), "go", source, flood_config(1));
        assert_eq!(
            exit,
            ExitReason::Completed,
            "the flood is a retryable failure"
        );
        assert_eq!(trace.requests.lock().unwrap().len(), 2);
        assert_eq!(
            largest_journaled_args(&fx.store.events()),
            0,
            "flood stored"
        );
        assert!(request_bytes(&trace, 1) < 20_000, "flood replayed");
    }
    // Adjacent: no retry budget -> the turn ends and still stores nothing.
    let trace = GenerationTrace::default();
    let source = scripted_profiles(
        vec![vec![
            call("flood", format!("{{\"p\":\"{}\"}}", " ".repeat(300_000))),
            AiEvent::Stop(StopReason::ToolUse),
        ]],
        &trace,
    );
    let fx = Fixture::new(vec![]);
    let (exit, _, state) =
        run_scripted(&fx, SessionState::default(), "go", source, flood_config(0));
    assert_ne!(exit, ExitReason::Completed);
    assert_eq!(largest_journaled_args(&fx.store.events()), 0);
    assert!(state.items.values().all(|item| item.args.len() < 1_000));
    // Adjacent: varied 100 KB arguments are a call, not a flood.
    let trace = GenerationTrace::default();
    let source = scripted_profiles(
        vec![
            vec![
                call(
                    "big",
                    format!("{{\"path\":\"/ws/a\",\"pad\":\"{}\"}}", varied(100_000)),
                ),
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![AiEvent::Stop(StopReason::Stop)],
        ],
        &trace,
    );
    let fx = Fixture::new(vec![]);
    let (exit, _, _) = run_scripted(&fx, SessionState::default(), "go", source, flood_config(0));
    assert_eq!(exit, ExitReason::Completed);
    assert!(largest_journaled_args(&fx.store.events()) >= 100_000);
}

// Catches: an interrupted call (stream ended in an HTTP timeout) replaying its whole
// argument blob in the next turn's request. Adjacent: a call just under the replay bound
// stays verbatim; an accepted large call is bounded on replay too.
#[test]
fn interrupted_call_arguments_replay_bounded_with_marker() {
    let huge = format!("{{\"path\":\"/ws/a\",\"pad\":\"{}\"}}", varied(120_000));
    let trace = GenerationTrace::default();
    let source = scripted_profiles(
        vec![vec![
            call("cut", huge.clone()),
            AiEvent::Error {
                message: "HTTP call timed out (chatgpt.com)".into(),
                kind: ErrorKind::Transient,
            },
        ]],
        &trace,
    );
    let fx = Fixture::new(vec![]);
    let (_, _, state) = run_scripted(&fx, SessionState::default(), "go", source, flood_config(0));
    let next = GenerationTrace::default();
    let source = scripted_profiles(vec![vec![AiEvent::Stop(StopReason::Stop)]], &next);
    let fx2 = Fixture::new(vec![]);
    let _ = run_scripted(&fx2, state, "next", source, flood_config(0));
    assert!(
        request_bytes(&next, 0) < 20_000,
        "{}",
        request_bytes(&next, 0)
    );
    let rendered = serde_json::to_string(&next.requests.lock().unwrap()[0].messages).unwrap();
    assert!(rendered.contains("ego_truncated_arguments"));
    assert!(rendered.contains(&format!("original_bytes\\\":{}", huge.len())));
}

// Catches: a call over the accepted size limit being dispatched or replayed whole.
// Adjacent: the refusal is model-visible with cause, retry advice and shape.
#[test]
fn oversize_call_is_refused_visibly_and_replayed_bounded() {
    let huge = format!("{{\"path\":\"/ws/a\",\"pad\":\"{}\"}}", varied(300_000));
    let trace = GenerationTrace::default();
    let source = scripted_profiles(
        vec![
            vec![call("huge", huge), AiEvent::Stop(StopReason::ToolUse)],
            vec![AiEvent::Stop(StopReason::Stop)],
        ],
        &trace,
    );
    let fx = Fixture::new(vec![]);
    let (exit, _, _) = run_scripted(&fx, SessionState::default(), "go", source, flood_config(0));
    assert_eq!(exit, ExitReason::Completed);
    assert!(largest_journaled_args(&fx.store.events()) < 20_000);
    assert!(request_bytes(&trace, 1) < 20_000);
    let rendered = serde_json::to_string(&trace.requests.lock().unwrap()[1].messages).unwrap();
    assert!(rendered.contains("refused again") && rendered.contains("split the content"));
}

// Catches: the guard measuring only after the fact: a measured 100k context plus a huge
// unsent prompt (est. 200k tokens) went to the provider. Adjacent: unknown occupancy
// still sends; a small prompt still sends; automatic mode yields to compaction when the
// projection (not the measurement) crosses the threshold; oversized unmeasured input
// is refused without inventing measured occupancy, even with automatic compaction.
#[test]
fn projected_request_size_is_checked_before_sending() {
    let measured = |used| ContextWindow {
        used_tokens: used,
        window: Some(272_000),
        provenance: used.map(|_| OccupancyProvenance::GenerationBoundary),
    };
    let run = |used: Option<u64>, prompt: &str, automatic| {
        let trace = GenerationTrace::default();
        let source = scripted_profiles(vec![vec![AiEvent::Stop(StopReason::Stop)]], &trace);
        let fx = Fixture::new(vec![]);
        let mut state = SessionState::default();
        state.context = measured(used);
        let (exit, _, state) =
            run_scripted_mode(&fx, state, prompt, source, flood_config(0), automatic);
        let sent = trace.requests.lock().unwrap().len();
        (exit, sent, fx.store.events(), state.context)
    };
    let big = "x y ".repeat(150_000);
    let (exit, sent, events, _) = run(Some(100_000), &big, None);
    assert_eq!((exit, sent), (ExitReason::ContextOverflow, 0));
    assert!(events.iter().any(|event| matches!(&event.kind,
        EventKind::Error { message, .. } if message.contains("projected") && message.contains("/compact"))));
    assert_eq!(run(None, &big, None).1, 1);
    assert_eq!(run(Some(100_000), "small", None).1, 1);
    let percent = Some(ContextPercent::try_from(50).unwrap());
    let medium = "x y ".repeat(50_000);
    let (exit, sent, _, _) = run(Some(100_000), &medium, percent);
    assert_eq!((exit, sent), (ExitReason::ContextOverflow, 0));

    let oversized = varied(2_000_000);
    for automatic in [None, percent] {
        let (exit, sent, events, context) = run(None, &oversized, automatic);
        assert_eq!((exit, sent), (ExitReason::Usage, 0));
        assert_eq!(context.used_tokens, None);
        assert_eq!(context.provenance, None);
        let errors = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Error {
                    message,
                    kind: ErrorKind::Unclassified,
                } => Some(message.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            errors,
            vec![
                "The unsent text alone is estimated at about 666666 tokens against a 272000-token model window, so the request was not sent. Context occupancy has not been measured. Start a new session with a smaller prompt, or select a model with a larger window."
            ]
        );
    }
}

// Catches: a long session on a provider that reports no usage ended as an invalid
// request ("submit a smaller prompt") instead of yielding to automatic compaction.
#[test]
fn unmeasured_history_pressure_yields_to_compaction() {
    let percent = Some(ContextPercent::try_from(90).unwrap());
    let mut state = SessionState::default();
    let mut exits = Vec::new();
    // Each prompt alone fits; three of them (2.1 MB) cannot fit 272k tokens.
    for _ in 0..3 {
        let trace = GenerationTrace::default();
        let script = vec![
            AiEvent::TextDelta { text: "ok".into() },
            AiEvent::Stop(StopReason::Stop),
        ];
        let source = scripted_profiles(vec![script], &trace);
        let fx = Fixture::new(vec![]);
        let (exit, _, next) = run_scripted_mode(
            &fx,
            state,
            &varied(700_000),
            source,
            flood_config(0),
            percent,
        );
        state = next;
        exits.push(exit);
    }
    assert_eq!(state.context.used_tokens, None);
    assert_eq!(exits.first(), Some(&ExitReason::Completed));
    assert!(!exits.contains(&ExitReason::Usage), "{exits:?}");
    assert_eq!(exits.last(), Some(&ExitReason::ContextOverflow));
}

// Catches: a first prompt of plain English (about 4.5 bytes a token, so about 200k
// tokens) refused by the 3-bytes-a-token estimate although it fits the 272k window.
#[test]
fn unmeasured_english_prompt_that_fits_the_window_is_sent() {
    let prose = "The build finished and the next step is to review the log. ";
    let prompt = prose.repeat(900_000 / prose.len());
    let trace = GenerationTrace::default();
    let source = scripted_profiles(vec![vec![AiEvent::Stop(StopReason::Stop)]], &trace);
    let fx = Fixture::new(vec![]);
    let (exit, _, _) = run_scripted(
        &fx,
        SessionState::default(),
        &prompt,
        source,
        flood_config(0),
    );
    let sent = trace.requests.lock().unwrap().len();
    assert_eq!((exit, sent), (ExitReason::Completed, 1));
}

// Catches: replay sends every historical image even when their combined bytes
// recreate the incident's unsendable request. Contract: newest images survive,
// oldest payloads become explicit text, and native/tool histories use one cap.
#[test]
fn image_history_byte_budget_keeps_newest_payloads() {
    use ego_core::generator::types::{ContentBlock, ImageMediaType, ImageRef};
    use ego_core::store::blob::BlobStore;
    for native in [false, true] {
        let evidence = SkillEvidence::new();
        let mut events = Vec::new();
        let mut seq = Seq::ZERO;
        for index in 0..3_u8 {
            // Existing valid PNG fixture with opaque trailing bytes, not a
            // fabricated provider response or a call to a live provider.
            let mut bytes = PNG_1X1.to_vec();
            bytes.resize(2 * 1024 * 1024, index);
            let mut writer = evidence.blobs.begin().unwrap();
            writer.append(&bytes).unwrap();
            let image = ImageRef::new(writer.commit().unwrap(), ImageMediaType::Png, 1, 1).unwrap();
            let mut part = image_seed_events(&evidence, native);
            for event in &mut part {
                event.env.seq = seq.next();
                seq = event.env.seq;
                match &mut event.kind {
                    EventKind::UserPrompt { images, .. } => *images = vec![image.clone()],
                    EventKind::ToolCallStarted { call_id, .. } => {
                        *call_id = Some(format!("image-{index}"))
                    }
                    EventKind::ToolCallCompleted { result, .. } => {
                        *result = ToolResult::builtin(format!("coordinates-{index}"))
                            .with_images(vec![image.clone()]);
                    }
                    _ => {}
                }
            }
            if native {
                let mut answer = part.last().unwrap().clone();
                answer.env.seq = seq.next();
                seq = answer.env.seq;
                answer.env.item = Some(ItemId::new());
                answer.kind = EventKind::AssistantMessage { text: "ok".into() };
                part.push(answer);
            }
            events.extend(part);
        }
        let seed = SessionState::replay(events);
        let trace = GenerationTrace::default();
        let source = Arc::new(ScriptedGenerationSource::new([Ok(image_profile(
            "fixture/main",
            true,
            vec![AiEvent::Stop(StopReason::Stop)],
            &trace,
        ))]));
        let fx = Fixture::new(vec![]);
        let (_, ok, _) = run_image_profiles(&fx, seed, &evidence, source, false);
        assert!(ok);
        let requests = trace.requests.lock().unwrap();
        let images = request_images(&requests[0]);
        assert_eq!(
            images
                .iter()
                .map(|bytes| bytes[bytes.len() - 1])
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(
            images.iter().map(|bytes| bytes.len()).sum::<usize>(),
            2 * 1024 * 1024
        );
        let text = requests[0]
            .messages
            .messages()
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                ContentBlock::ToolResult { output, .. } => Some(output.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("[Older image omitted: session image byte budget exceeded.]"));
        if !native {
            assert!(text.contains("coordinates-0"));
        }
    }
}

// Catches: the budget cut frees headroom out of the images one prompt or one
// tool result just delivered, so the model sees two of six new screenshots
// although five fit the 4 MiB budget.
#[test]
fn images_delivered_together_use_the_full_history_budget() {
    use ego_core::generator::types::{ImageMediaType, ImageRef};
    use ego_core::store::blob::BlobStore;
    for native in [false, true] {
        let evidence = SkillEvidence::new();
        let delivered = (0..6_u8)
            .map(|index| {
                let mut bytes = PNG_1X1.to_vec();
                bytes.resize(800 * 1024, index);
                let mut writer = evidence.blobs.begin().unwrap();
                writer.append(&bytes).unwrap();
                ImageRef::new(writer.commit().unwrap(), ImageMediaType::Png, 1, 1).unwrap()
            })
            .collect::<Vec<_>>();
        let mut events = image_seed_events(&evidence, native);
        for event in &mut events {
            match &mut event.kind {
                EventKind::UserPrompt { images, .. } => *images = delivered.clone(),
                EventKind::ToolCallCompleted { result, .. } => {
                    *result = ToolResult::builtin("six screenshots").with_images(delivered.clone());
                }
                _ => {}
            }
        }
        let trace = GenerationTrace::default();
        let source = Arc::new(ScriptedGenerationSource::new([Ok(image_profile(
            "fixture/main",
            true,
            vec![AiEvent::Stop(StopReason::Stop)],
            &trace,
        ))]));
        let fx = Fixture::new(vec![]);
        let seed = SessionState::replay(events);
        let (_, ok, _) = run_image_profiles(&fx, seed, &evidence, source, false);
        assert!(ok);
        let requests = trace.requests.lock().unwrap();
        let kept: Vec<_> = request_images(&requests[0])
            .iter()
            .map(|bytes| bytes[bytes.len() - 1])
            .collect();
        assert_eq!(kept, vec![1, 2, 3, 4, 5], "native={native}");
    }
}

// N2 provider replay inputs: five through seven 1 MiB tool images.
// Failure: every appended image rewrites the earlier request prefix.
#[test]
fn image_history_budget_preserves_two_appended_turn_prefixes() {
    use ego_core::generator::types::{ImageMediaType, ImageRef};
    use ego_core::store::blob::BlobStore;
    let evidence = SkillEvidence::new();
    let mut events = Vec::new();
    let mut seq = Seq::ZERO;
    let mut previous = Vec::new();
    let mut outcomes = Vec::new();
    let mut retained = Vec::new();
    for index in 0..7_u8 {
        let mut bytes = PNG_1X1.to_vec();
        bytes.resize(1024 * 1024, index);
        let mut writer = evidence.blobs.begin().unwrap();
        writer.append(&bytes).unwrap();
        let image = ImageRef::new(writer.commit().unwrap(), ImageMediaType::Png, 1, 1).unwrap();
        let mut part = image_seed_events(&evidence, false);
        for event in &mut part {
            event.env.seq = seq.next();
            seq = event.env.seq;
            match &mut event.kind {
                EventKind::ToolCallStarted { call_id, .. } => {
                    *call_id = Some(format!("image-{index}"));
                }
                EventKind::ToolCallCompleted { result, .. } => {
                    *result = ToolResult::builtin(format!("coordinates-{index}"))
                        .with_images(vec![image.clone()]);
                }
                _ => {}
            }
        }
        events.extend(part);
        if index < 4 {
            continue;
        }
        let trace = GenerationTrace::default();
        let source = Arc::new(ScriptedGenerationSource::new([Ok(image_profile(
            "fixture/main",
            true,
            vec![AiEvent::Stop(StopReason::Stop)],
            &trace,
        ))]));
        let fx = Fixture::new(vec![]);
        let (_, ok, _) = run_image_profiles(
            &fx,
            SessionState::replay(events.clone()),
            &evidence,
            source,
            false,
        );
        assert!(ok);
        let requests = trace.requests.lock().unwrap();
        let request = &requests[0];
        let ids = request_images(request)
            .iter()
            .map(|bytes| bytes[bytes.len() - 1])
            .collect::<Vec<_>>();
        assert_eq!(ids.last(), Some(&index));
        // Remove only the helper's extra current prompt: compare the
        // projected image histories themselves, byte for byte. With equal
        // settings, Continuation::request uses this same starts_with rule.
        let messages = request.messages.messages();
        let input = messages[..messages.len() - 1]
            .iter()
            .map(|message| serde_json::to_vec(message).unwrap())
            .collect::<Vec<_>>();
        if !previous.is_empty() {
            let stable = input.starts_with(&previous);
            outcomes.push((
                index + 1,
                ids.len() * 1024 * 1024,
                stable,
                previous.len(),
                input.len(),
            ));
        }
        retained.push(ids);
        previous = input;
    }
    assert_eq!(
        outcomes,
        vec![(6, 3_145_728, true, 9, 11), (7, 4_194_304, true, 11, 13)]
    );
    assert_eq!(retained, vec![vec![3, 4], vec![3, 4, 5], vec![3, 4, 5, 6]]);
}

// N2 provider replay inputs: 101 through 103 tool images above the model count limit.
// Failure: every appended image rewrites the earlier request prefix.
#[test]
fn image_count_limit_preserves_two_appended_turn_prefixes() {
    use ego_core::generator::types::{ImageMediaType, ImageRef};
    use ego_core::store::blob::BlobStore;
    let evidence = SkillEvidence::new();
    let mut events = Vec::new();
    let mut seq = Seq::ZERO;
    let mut previous = Vec::new();
    let mut outcomes = Vec::new();
    let mut retained = Vec::new();
    for index in 0..103_u8 {
        let mut bytes = PNG_1X1.to_vec();
        bytes.resize(64 * 1024, index);
        let mut writer = evidence.blobs.begin().unwrap();
        writer.append(&bytes).unwrap();
        let image = ImageRef::new(writer.commit().unwrap(), ImageMediaType::Png, 1, 1).unwrap();
        let mut part = image_seed_events(&evidence, false);
        for event in &mut part {
            event.env.seq = seq.next();
            seq = event.env.seq;
            match &mut event.kind {
                EventKind::ToolCallStarted { call_id, .. } => {
                    *call_id = Some(format!("image-{index}"));
                }
                EventKind::ToolCallCompleted { result, .. } => {
                    *result = ToolResult::builtin(format!("coordinates-{index}"))
                        .with_images(vec![image.clone()]);
                }
                _ => {}
            }
        }
        events.extend(part);
        if index < 100 {
            continue;
        }
        let trace = GenerationTrace::default();
        let source = Arc::new(ScriptedGenerationSource::new([Ok(image_profile(
            "fixture/main",
            true,
            vec![AiEvent::Stop(StopReason::Stop)],
            &trace,
        ))]));
        let fx = Fixture::new(vec![]);
        let (_, ok, _) = run_image_profiles(
            &fx,
            SessionState::replay(events.clone()),
            &evidence,
            source,
            false,
        );
        assert!(ok);
        let requests = trace.requests.lock().unwrap();
        let request = &requests[0];
        let ids = request_images(request)
            .iter()
            .map(|bytes| bytes[bytes.len() - 1])
            .collect::<Vec<_>>();
        assert_eq!(ids.last(), Some(&index));
        // Remove only the helper's extra current prompt: compare the
        // projected image histories themselves, byte for byte. With equal
        // settings, Continuation::request uses this same starts_with rule.
        let messages = request.messages.messages();
        let input = messages[..messages.len() - 1]
            .iter()
            .map(|message| serde_json::to_vec(message).unwrap())
            .collect::<Vec<_>>();
        if !previous.is_empty() {
            let stable = input.starts_with(&previous);
            outcomes.push((
                index + 1,
                ids.len() * 64 * 1024,
                stable,
                previous.len(),
                input.len(),
            ));
        }
        retained.push(ids);
        previous = input;
    }
    assert_eq!(
        outcomes,
        vec![
            (102, 2_359_296, true, 201, 203),
            (103, 2_424_832, true, 203, 205)
        ]
    );
    assert_eq!(
        retained,
        vec![
            (66..101).collect::<Vec<_>>(),
            (66..102).collect(),
            (66..103).collect()
        ]
    );
}

// Catches: one screenshot larger than the whole history budget is replaced by
// the "older image" marker, so the model never sees the only image it was given.
#[test]
fn newest_image_above_the_history_budget_reaches_the_provider() {
    use ego_core::generator::types::{ImageMediaType, ImageRef};
    use ego_core::store::blob::BlobStore;
    for native in [false, true] {
        let evidence = SkillEvidence::new();
        let mut bytes = PNG_1X1.to_vec();
        bytes.resize(5 * 1024 * 1024, 7);
        let mut writer = evidence.blobs.begin().unwrap();
        writer.append(&bytes).unwrap();
        let image = ImageRef::new(writer.commit().unwrap(), ImageMediaType::Png, 1, 1).unwrap();
        let mut events = image_seed_events(&evidence, native);
        for event in &mut events {
            match &mut event.kind {
                EventKind::UserPrompt { images, .. } => *images = vec![image.clone()],
                EventKind::ToolCallCompleted { result, .. } => {
                    *result =
                        ToolResult::builtin("large screenshot").with_images(vec![image.clone()]);
                }
                _ => {}
            }
        }
        let trace = GenerationTrace::default();
        let source = Arc::new(ScriptedGenerationSource::new([Ok(image_profile(
            "fixture/main",
            true,
            vec![AiEvent::Stop(StopReason::Stop)],
            &trace,
        ))]));
        let fx = Fixture::new(vec![]);
        let seed = SessionState::replay(events);
        let (_, ok, _) = run_image_profiles(&fx, seed, &evidence, source, false);
        assert!(ok);
        let requests = trace.requests.lock().unwrap();
        let sizes: Vec<_> = request_images(&requests[0])
            .iter()
            .map(|image| image.len())
            .collect();
        assert_eq!(sizes, vec![5 * 1024 * 1024], "native={native}");
    }
}

// Catches: a native attachment accepted by the first binding exceeds
// the next binding's per-image byte limit. Both later text-only turns must reach
// generation with a source-named receipt and a byte-stable appended prefix.
#[test]
fn old_native_image_above_switched_provider_limit_becomes_a_receipt() {
    use ego_core::generator::capabilities::{ImageInputSupport, ImageLimits, Transport};
    use ego_core::generator::types::{ImageMediaType, ImageRef};
    use ego_core::store::blob::BlobStore;
    use std::num::NonZeroU64;

    for transport in [
        Transport::Sse,
        Transport::WebSocket,
        Transport::AmazonEventStream,
    ] {
        let evidence = SkillEvidence::new();
        let mut bytes = PNG_1X1.to_vec();
        bytes.resize(2 * 1024 * 1024, 7);
        let mut writer = evidence.blobs.begin().unwrap();
        writer.append(&bytes).unwrap();
        let image = ImageRef::new(writer.commit().unwrap(), ImageMediaType::Png, 1, 1).unwrap();
        let trace = GenerationTrace::default();
        let profiles = (0..3)
            .map(|index| {
                let mut profile = image_profile(
                    if index == 0 {
                        "fixture/original"
                    } else {
                        "fixture/switched"
                    },
                    true,
                    vec![
                        AiEvent::TextDelta { text: "ok".into() },
                        AiEvent::Stop(StopReason::Stop),
                    ],
                    &trace,
                );
                profile.capabilities.transport = transport;
                if index > 0 {
                    profile.capabilities.image_input = ImageInputSupport::Supported(
                        ImageLimits::new(
                            BTreeSet::from([ImageMediaType::Png]),
                            None,
                            NonZeroU64::new(1024 * 1024),
                            None,
                            None,
                            None,
                            None,
                        )
                        .unwrap(),
                    );
                }
                Ok(profile)
            })
            .collect::<Vec<_>>();
        let source = Arc::new(ScriptedGenerationSource::new(profiles));
        let fx = Fixture::new(vec![]);
        let (first_exit, first_ok, mut state) = run_current_image_profile(
            &fx,
            SessionState::default(),
            &evidence,
            source.clone(),
            vec![image.clone()],
        );
        assert_eq!((first_exit, first_ok), (ExitReason::Completed, true));
        assert_eq!(
            request_images(&trace.requests.lock().unwrap()[0])[0].len(),
            2 * 1024 * 1024
        );
        let mut outcomes = Vec::new();
        for _ in 0..2 {
            let (exit, ok, next) =
                run_current_image_profile(&fx, state, &evidence, source.clone(), vec![]);
            outcomes.push((exit, ok));
            state = next;
        }
        let requests = trace.requests.lock().unwrap();
        assert_eq!(outcomes, vec![(ExitReason::Completed, true); 2]);
        assert_eq!(requests.len(), 3);
        assert_eq!(state.errors, Vec::<String>::new());
        let receipt = format!(
            "[Image {} omitted: replay byte limit exceeded.]",
            image.reference()
        );
        for request in &requests[1..] {
            assert_eq!(request_images(request).len(), 0);
            let receipts = request
                .messages
                .messages()
                .iter()
                .flat_map(|message| &message.content)
                .filter_map(|block| match block {
                    ContentBlock::Text { text } if text == &receipt => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(receipts, vec![receipt.clone()]);
        }
        let previous = requests[1]
            .messages
            .messages()
            .iter()
            .map(|message| serde_json::to_vec(message).unwrap())
            .collect::<Vec<_>>();
        let current = requests[2]
            .messages
            .messages()
            .iter()
            .map(|message| serde_json::to_vec(message).unwrap())
            .collect::<Vec<_>>();
        assert!(current.starts_with(&previous));
    }
}

// One permanently unsendable image must cause one named refusal, not poison
// every future turn. Exercise both native attachments and external evidence.
#[test]
fn oversized_single_image_is_refused_once_and_later_turns_recover() {
    use ego_core::generator::types::{ImageMediaType, ImageRef};
    use ego_core::store::blob::BlobStore;
    let evidence = SkillEvidence::new();
    let mut bytes = PNG_1X1.to_vec();
    bytes.resize(13 * 1024 * 1024, 7);
    let mut writer = evidence.blobs.begin().unwrap();
    writer.append(&bytes).unwrap();
    let image = ImageRef::new(writer.commit().unwrap(), ImageMediaType::Png, 1, 1).unwrap();
    let trace = GenerationTrace::default();
    let source = Arc::new(ScriptedGenerationSource::new([0, 1, 2].map(|_| {
        Ok(image_profile(
            "fixture/main",
            true,
            vec![AiEvent::Stop(StopReason::Stop)],
            &trace,
        ))
    })));
    let fx = Fixture::new(vec![]);
    let (exit, ok, state) = run_current_image_profile(
        &fx,
        SessionState::default(),
        &evidence,
        source.clone(),
        vec![image.clone()],
    );
    assert_eq!((exit, ok), (ExitReason::Usage, false));
    assert_eq!(trace.requests.lock().unwrap().len(), 0);
    let refusal = format!(
        "Image {} refused: 13631488 raw bytes exceed the 11010048-byte replay limit. Resize or compress this image and attach it again; its payload is omitted while this replay limit applies.",
        image.reference(),
    );
    assert_eq!(state.errors, vec![refusal.clone()]);
    let (exit, ok, state) = run_image_profiles(&fx, state, &evidence, source.clone(), false);
    assert_eq!((exit, ok), (ExitReason::Completed, true));
    assert_eq!(state.errors, vec![refusal.clone()]);
    let requests = trace.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(request_images(&requests[0]).len(), 0);
    let text = requests[0]
        .messages
        .messages()
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains(&format!(
        "[Image {} omitted: replay byte limit exceeded.]",
        image.reference()
    )));
    drop(requests);
    let (exit, ok, state) = run_current_image_profile(&fx, state, &evidence, source, vec![image]);
    assert_eq!((exit, ok), (ExitReason::Usage, false));
    assert_eq!(state.errors, vec![refusal.clone(), refusal]);
    assert_eq!(trace.requests.lock().unwrap().len(), 1);
}

// Catches: a provider's base64 limit admitted as raw bytes sends an image
// unchanged, and the same image poisons the next text-only turn.
#[test]
fn encoded_image_limit_refuses_current_attachment_and_recovers_next_turn() {
    assert_declared_image_limit("anthropic/claude-haiku-5-5", 7_864_320);
}

// Catches: the binding replays an image above its measured safe admission
// ceiling until every subsequent turn fails at WebSocket send.
#[test]
fn measured_image_limit_refuses_current_attachment_and_recovers_next_turn() {
    assert_declared_image_limit("openai-codex/gpt-6.1-terra", 6_171_040);
}

fn assert_declared_image_limit(slug: &str, maximum: usize) {
    use ego_core::generator::capabilities::{ImageInputSupport, Transport};
    use ego_core::generator::types::{ImageMediaType, ImageRef};
    use ego_core::store::blob::BlobStore;
    let catalogue: toml::Value = toml::from_str(include_str!(
        "../../../ego-cli/catalogue/models.generated.toml"
    ))
    .unwrap();
    let declared = &catalogue["model"][slug]["capabilities"];
    let limits: ImageInputSupport = declared["image_input"].clone().try_into().unwrap();
    let transport: Transport = declared["transport"].clone().try_into().unwrap();
    // Capture and replay of the capability must retain its encoded-byte unit.
    let limits: ImageInputSupport =
        serde_json::from_value(serde_json::to_value(limits).unwrap()).unwrap();
    // The oversized source is live-refused. Exact fit and one byte over
    // check the declared policy boundary, not a guessed provider maximum.
    for (size, expected_exit, expected_images) in [
        (8_309_055, ExitReason::Usage, 0),
        (maximum + 1, ExitReason::Usage, 0),
        (maximum, ExitReason::Completed, 1),
    ] {
        let evidence = SkillEvidence::new();
        let mut bytes = PNG_1X1.to_vec();
        bytes.resize(size, 7);
        let mut writer = evidence.blobs.begin().unwrap();
        writer.append(&bytes).unwrap();
        let image = ImageRef::new(writer.commit().unwrap(), ImageMediaType::Png, 1, 1).unwrap();
        let trace = GenerationTrace::default();
        let source = Arc::new(ScriptedGenerationSource::new([0, 1].map(|_| {
            let mut profile = image_profile(
                "fixture/main",
                true,
                vec![AiEvent::Stop(StopReason::Stop)],
                &trace,
            );
            profile.capabilities.transport = transport;
            profile.capabilities.image_input = limits.clone();
            Ok(profile)
        })));
        let fx = Fixture::new(vec![]);
        let (exit, _, state) = run_current_image_profile(
            &fx,
            SessionState::default(),
            &evidence,
            source.clone(),
            vec![image.clone()],
        );
        assert_eq!(exit, expected_exit, "raw bytes: {size}");
        assert_eq!(trace.requests.lock().unwrap().len(), expected_images);
        let expected_errors = if expected_exit == ExitReason::Usage {
            vec![format!(
                "Image {} refused: {size} raw bytes exceed the {maximum}-byte replay limit. Resize or compress this image and attach it again; its payload is omitted while this replay limit applies.",
                image.reference(),
            )]
        } else {
            vec![]
        };
        assert_eq!(state.errors, expected_errors);
        let (exit, ok, state) = run_image_profiles(&fx, state, &evidence, source, false);
        assert_eq!((exit, ok), (ExitReason::Completed, true));
        assert_eq!(state.errors, expected_errors);
        let requests = trace.requests.lock().unwrap();
        let replay = requests.last().unwrap();
        assert_eq!(request_images(replay).len(), expected_images);
        if expected_images == 0 {
            let receipt = format!(
                "[Image {} omitted: replay byte limit exceeded.]",
                image.reference()
            );
            assert_eq!(
                replay
                    .messages
                    .messages()
                    .iter()
                    .flat_map(|m| &m.content)
                    .filter_map(|block| {
                        match block {
                            ContentBlock::Text { text } if text == &receipt => Some(text.as_str()),
                            _ => None,
                        }
                    })
                    .collect::<Vec<_>>(),
                vec![receipt.as_str()]
            );
        }
    }
}

// Catches: a `read` of one large image ends the whole turn with a usage error,
// where the tool-image projection gives the model a text receipt and continues.
#[test]
fn oversized_tool_image_becomes_a_receipt_without_ending_the_turn() {
    use ego_core::generator::types::{ImageMediaType, ImageRef};
    use ego_core::store::blob::BlobStore;
    for vision in [false, true] {
        let evidence = SkillEvidence::new();
        let mut bytes = PNG_1X1.to_vec();
        bytes.resize(13 * 1024 * 1024, 7);
        let mut writer = evidence.blobs.begin().unwrap();
        writer.append(&bytes).unwrap();
        let image = ImageRef::new(writer.commit().unwrap(), ImageMediaType::Png, 1, 1).unwrap();
        let mut events = image_seed_events(&evidence, false);
        for event in &mut events {
            if let EventKind::ToolCallCompleted { result, .. } = &mut event.kind {
                *result = ToolResult::builtin("large screenshot").with_images(vec![image.clone()]);
            }
        }
        let trace = GenerationTrace::default();
        let source = Arc::new(ScriptedGenerationSource::new([Ok(image_profile(
            "fixture/main",
            vision,
            vec![AiEvent::Stop(StopReason::Stop)],
            &trace,
        ))]));
        let fx = Fixture::new(vec![]);
        let seed = SessionState::replay(events);
        let (exit, ok, state) = run_image_profiles(&fx, seed, &evidence, source, false);
        assert_eq!(
            (exit, ok),
            (ExitReason::Completed, true),
            "vision={vision}: {:?}",
            state.errors
        );
        let requests = trace.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "vision={vision}");
        assert!(request_images(&requests[0]).is_empty(), "vision={vision}");
    }
}

// Catches: a replay ceiling that leaves less room than ordinary session text
// needs, or one that drops an image the transport can carry with that text.
#[test]
fn largest_replayed_image_leaves_transport_room_for_session_text() {
    use ego_core::generator::types::{ImageMediaType, ImageRef};
    use ego_core::store::blob::BlobStore;
    const TRANSPORT_MESSAGE: usize = 16_777_216;
    const SESSION_TEXT: usize = 256 * 1024;
    // The second image alone fits the message, but leaves 87,380 bytes for text.
    for (size, sent) in [(11_010_048, 1), (12_517_376, 0)] {
        let evidence = SkillEvidence::new();
        let mut bytes = PNG_1X1.to_vec();
        bytes.resize(size, 7);
        let mut writer = evidence.blobs.begin().unwrap();
        writer.append(&bytes).unwrap();
        let image = ImageRef::new(writer.commit().unwrap(), ImageMediaType::Png, 1, 1).unwrap();
        let mut events = image_seed_events(&evidence, false);
        for event in &mut events {
            if let EventKind::ToolCallCompleted { result, .. } = &mut event.kind {
                *result = ToolResult::builtin("large screenshot").with_images(vec![image.clone()]);
            }
        }
        let trace = GenerationTrace::default();
        let source = Arc::new(ScriptedGenerationSource::new([Ok(image_profile(
            "fixture/main",
            true,
            vec![AiEvent::Stop(StopReason::Stop)],
            &trace,
        ))]));
        let fx = Fixture::new(vec![]);
        run_image_profiles(&fx, SessionState::replay(events), &evidence, source, false);
        let requests = trace.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "size={size}");
        let images = request_images(&requests[0]);
        assert_eq!(images.len(), sent, "size={size}");
        let encoded: usize = images.iter().map(|bytes| bytes.len().div_ceil(3) * 4).sum();
        assert!(
            encoded + SESSION_TEXT <= TRANSPORT_MESSAGE,
            "{encoded} base64 bytes leave no room for {SESSION_TEXT} bytes of text"
        );
    }
}

// Catches: applying the WebSocket ceiling to an unbounded transport despite a
// model limit that accepts the current attachment.
#[test]
fn unbounded_transport_sends_image_above_websocket_ceiling() {
    use ego_core::generator::capabilities::Transport;
    use ego_core::generator::types::{ImageMediaType, ImageRef};
    use ego_core::store::blob::BlobStore;
    let evidence = SkillEvidence::new();
    let mut bytes = PNG_1X1.to_vec();
    bytes.resize(13 * 1024 * 1024, 7);
    let mut writer = evidence.blobs.begin().unwrap();
    writer.append(&bytes).unwrap();
    let image = ImageRef::new(writer.commit().unwrap(), ImageMediaType::Png, 1, 1).unwrap();
    let trace = GenerationTrace::default();
    let mut profile = image_profile(
        "fixture/main",
        true,
        vec![AiEvent::Stop(StopReason::Stop)],
        &trace,
    );
    profile.capabilities.transport = Transport::Sse;
    profile.capabilities.image_input =
        ego_core::generator::capabilities::ImageInputSupport::Supported(
            ego_core::generator::capabilities::ImageLimits::new(
                BTreeSet::from([ImageMediaType::Png]),
                None,
                std::num::NonZeroU64::new(14 * 1024 * 1024),
                None,
                None,
                None,
                None,
            )
            .unwrap(),
        );
    let source = Arc::new(ScriptedGenerationSource::new([Ok(profile)]));
    let fx = Fixture::new(vec![]);
    let (exit, ok, state) =
        run_current_image_profile(&fx, SessionState::default(), &evidence, source, vec![image]);
    assert_eq!((exit, ok), (ExitReason::Completed, true));
    assert_eq!(state.errors, Vec::<String>::new());
    let requests = trace.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(request_images(&requests[0]), vec![bytes.as_slice()]);
}

// Catches: a fallback whose per-image limit is below the new attachment ends
// the turn, where the walk must skip it and send the image to the next one.
#[test]
fn fallback_below_the_new_image_size_is_skipped_for_the_next_candidate() {
    use ego_core::generator::capabilities::{ImageInputSupport, ImageLimits, Transport};
    use ego_core::generator::types::{ImageMediaType, ImageRef};
    use ego_core::store::blob::BlobStore;
    let evidence = SkillEvidence::new();
    let mut bytes = PNG_1X1.to_vec();
    bytes.resize(2 * 1024 * 1024, 7);
    let mut writer = evidence.blobs.begin().unwrap();
    writer.append(&bytes).unwrap();
    let image = ImageRef::new(writer.commit().unwrap(), ImageMediaType::Png, 1, 1).unwrap();
    let trace = GenerationTrace::default();
    let candidate = |slug: &str, limit: u64, script: Vec<AiEvent>| {
        let mut profile = image_profile(slug, true, script, &trace);
        profile.capabilities.transport = Transport::Sse;
        profile.capabilities.image_input = ImageInputSupport::Supported(
            ImageLimits::new(
                BTreeSet::from([ImageMediaType::Png]),
                None,
                std::num::NonZeroU64::new(limit),
                None,
                None,
                None,
                None,
            )
            .unwrap(),
        );
        Ok(profile)
    };
    let source = Arc::new(ScriptedGenerationSource::new([
        candidate(
            "fixture/primary",
            4 * 1024 * 1024,
            vec![
                AiEvent::Error {
                    message: "refused before write".into(),
                    kind: ErrorKind::Transient,
                },
                AiEvent::DeliveryObserved(DeliveryCertainty::DefinitelyUnsent),
                AiEvent::Stop(StopReason::Error),
            ],
        ),
        candidate("fixture/small", 1024 * 1024, vec![]),
        candidate(
            "fixture/large",
            4 * 1024 * 1024,
            vec![AiEvent::Stop(StopReason::Stop)],
        ),
    ]));
    let fx = Fixture::new(vec![]);
    let (exit, ok, _) = run_current_image_candidates(
        &fx,
        SessionState::default(),
        &evidence,
        source,
        vec![image],
        vec![
            ModelRef("fixture/small".into()),
            ModelRef("fixture/large".into()),
        ],
    );
    assert_eq!((exit, ok), (ExitReason::Completed, true));
    let requests = trace.requests.lock().unwrap();
    let sent: Vec<_> = requests
        .iter()
        .map(|request| (request.model.as_str(), request_images(request)))
        .collect();
    assert_eq!(
        sent,
        vec![
            ("primary", vec![bytes.as_slice()]),
            ("large", vec![bytes.as_slice()]),
        ]
    );
}

fn run_current_image_profile(
    fx: &Fixture,
    state: SessionState,
    evidence: &SkillEvidence,
    source: Arc<ScriptedGenerationSource>,
    images: Vec<ego_core::generator::types::ImageRef>,
) -> (ExitReason, bool, SessionState) {
    run_current_image_candidates(fx, state, evidence, source, images, vec![])
}

fn run_current_image_candidates(
    fx: &Fixture,
    state: SessionState,
    evidence: &SkillEvidence,
    source: Arc<ScriptedGenerationSource>,
    images: Vec<ego_core::generator::types::ImageRef>,
    fallbacks: Vec<ModelRef>,
) -> (ExitReason, bool, SessionState) {
    let gate = fx.gate.borrow_mut();
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let mut turn = TurnLoop::open(
        session(state, &fx.store, &fx.clock, &fx.sink, CancelToken::new()),
        GenerationRuntime {
            policy_source: fx.policy_source.clone(),
            source,
            gate: gate.clone(),
            config: TurnConfig {
                cache: Some(CacheRetention::None),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks,
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: Arc::new(NoRetryPause),
        },
        tools,
    );
    let outcome = block_on(turn.run_with_images("inspect this image", images)).unwrap();
    (outcome.exit_reason, outcome.ok, turn.into_state().unwrap())
}
