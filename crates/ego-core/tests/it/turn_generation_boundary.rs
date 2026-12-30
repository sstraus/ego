mod context_window {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/common/context_window.rs"
    ));
}
mod critic_context_window {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/common/critic_context_window.rs"
    ));
}
mod judge_eval {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/common/judge_eval.rs"
    ));
}
mod residual_write {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/common/residual_write.rs"
    ));
}

use super::*;
use ego_core::generation_model_source::{
    GenerationModelError, GenerationModelErrorClass, GenerationModelRequest, GenerationModelSource,
    GenerationProfile, GenerationRole,
};
use ego_core::generator::attempt::{AttemptRef, DeliveryCertainty};
use ego_core::generator::capabilities::CapabilityGap;

fn native_workspace() -> CanonPath {
    if cfg!(windows) {
        CanonPath::new(r"C:\ws")
    } else {
        CanonPath::new("/ws")
    }
}

enum ResolutionStep {
    Ready(Box<Result<GenerationProfile, GenerationModelError>>),
    Pending,
}

pub(super) struct ScriptedGenerationSource {
    steps: Mutex<VecDeque<ResolutionStep>>,
    resolved: Mutex<Vec<GenerationRole>>,
    ready: Option<Mutex<Option<futures::channel::oneshot::Sender<()>>>>,
    trace: Option<GenerationTrace>,
}

#[derive(Clone, Default)]
pub(super) struct GenerationTrace {
    pub(super) requests: Arc<Mutex<Vec<GenRequest>>>,
    steps: Arc<Mutex<Vec<String>>>,
    pub(super) timeline: Arc<Mutex<Vec<String>>>,
}

struct RecordingGenerator {
    inner: FakeGenerator,
    trace: GenerationTrace,
    expressibility: Result<(), String>,
}

impl Generator for RecordingGenerator {
    fn ensure_expressible(&self, _request: &GenRequest) -> Result<(), RequestExpressibilityError> {
        match &self.expressibility {
            Ok(()) => Ok(()),
            Err(message) => Err(RequestExpressibilityError::new(message.clone())),
        }
    }

    fn generate(&self, request: GenRequest, attempt: GenerationAttempt) -> AttemptStream {
        self.trace.requests.lock().unwrap().push(request.clone());
        self.trace
            .steps
            .lock()
            .unwrap()
            .push(format!("generate:{}", request.model));
        self.trace.timeline.lock().unwrap().push("provider".into());
        self.inner.generate(request, attempt)
    }
}

impl ScriptedGenerationSource {
    pub(super) fn new(
        profiles: impl IntoIterator<Item = Result<GenerationProfile, GenerationModelError>>,
    ) -> Self {
        Self {
            steps: Mutex::new(
                profiles
                    .into_iter()
                    .map(|profile| ResolutionStep::Ready(Box::new(profile)))
                    .collect(),
            ),
            resolved: Mutex::new(Vec::new()),
            ready: None,
            trace: None,
        }
    }

    fn pending_with_signal_at(
        mut self,
        index: usize,
    ) -> (Self, futures::channel::oneshot::Receiver<()>) {
        let (sender, receiver) = futures::channel::oneshot::channel();
        let mut steps = self.steps.lock().unwrap();
        assert!(index <= steps.len());
        steps.insert(index, ResolutionStep::Pending);
        drop(steps);
        self.ready = Some(Mutex::new(Some(sender)));
        (self, receiver)
    }

    fn pending_with_signal(self) -> (Self, futures::channel::oneshot::Receiver<()>) {
        self.pending_with_signal_at(0)
    }

    pub(super) fn with_trace(mut self, trace: GenerationTrace) -> Self {
        self.trace = Some(trace);
        self
    }

    fn roles(&self) -> Vec<GenerationRole> {
        self.resolved.lock().unwrap().clone()
    }
}

fn profile_with_settings(
    slug: &str,
    script: Vec<AiEvent>,
    trace: &GenerationTrace,
    output_ceiling: Option<u64>,
    context_ceiling: Option<u64>,
    thinking: ThinkingLevel,
    parallel_tool_calls: bool,
) -> GenerationProfile {
    profile_with_expressibility(
        slug,
        script,
        trace,
        ProfileSettings {
            output_ceiling,
            context_ceiling,
            thinking,
            parallel_tool_calls,
        },
        Ok(()),
    )
}

struct ProfileSettings {
    output_ceiling: Option<u64>,
    context_ceiling: Option<u64>,
    thinking: ThinkingLevel,
    parallel_tool_calls: bool,
}

fn profile_with_expressibility(
    slug: &str,
    script: Vec<AiEvent>,
    trace: &GenerationTrace,
    settings: ProfileSettings,
    expressibility: Result<(), String>,
) -> GenerationProfile {
    let mut capabilities = caps();
    capabilities.max_context_tokens = settings.context_ceiling;
    capabilities.max_output_tokens = settings.output_ceiling;
    capabilities.supports_parallel_tool_calls = settings.parallel_tool_calls;
    GenerationProfile {
        output_limit: None,
        identity: ego_core::config::ModelRef(slug.to_string()),
        request_model: slug.split_once('/').unwrap().1.to_string(),
        thinking: settings.thinking,
        generator: Arc::new(RecordingGenerator {
            inner: FakeGenerator::new(vec![script]),
            trace: trace.clone(),
            expressibility,
        }),
        capabilities,
        metering: metering(),
        pricing_unavailable: None,
        rates: Some(rates()),
    }
}

fn refusing_profile(
    slug: &str,
    judge: bool,
    script: Vec<AiEvent>,
    trace: &GenerationTrace,
    output_ceiling: Option<u64>,
) -> GenerationProfile {
    profile_with_expressibility(
        slug,
        script,
        trace,
        ProfileSettings {
            output_ceiling,
            context_ceiling: Some(8_192),
            thinking: if judge {
                ThinkingLevel::Off
            } else {
                ThinkingLevel::High
            },
            parallel_tool_calls: false,
        },
        Err("the selected wire cannot encode this request".into()),
    )
}

pub(super) fn profile(
    slug: &str,
    judge: bool,
    script: Vec<AiEvent>,
    trace: &GenerationTrace,
    output_ceiling: Option<u64>,
) -> GenerationProfile {
    profile_with_settings(
        slug,
        script,
        trace,
        output_ceiling,
        Some(8_192),
        if judge || output_ceiling == Some(1_024) {
            ThinkingLevel::Off
        } else {
            ThinkingLevel::High
        },
        output_ceiling == Some(2_048),
    )
}

fn judge_context() -> JudgeContext {
    JudgeContext {
        confinement: RunConfinement::new(Confinement::Workspace, false, native_workspace())
            .unwrap(),
        exec_caps: ExecCaps::READ_SCOPED.union(ExecCaps::WRITE_SCOPED),
    }
}

impl GenerationModelSource for ScriptedGenerationSource {
    fn resolve<'a>(
        &'a self,
        request: GenerationModelRequest,
    ) -> BoxFuture<'a, Result<GenerationProfile, GenerationModelError>> {
        let role = request.role();
        self.resolved.lock().unwrap().push(role);
        if let Some(trace) = &self.trace {
            trace
                .steps
                .lock()
                .unwrap()
                .push(format!("resolve:{role:?}"));
            trace.timeline.lock().unwrap().push("model_resolve".into());
        }
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("the scripted source has one step per boundary");
        if matches!(step, ResolutionStep::Pending) {
            if let Some(ready) = &self.ready
                && let Some(sender) = ready.lock().unwrap().take()
            {
                let _ = sender.send(());
            }
            return Box::pin(futures::future::pending());
        }
        let ResolutionStep::Ready(result) = step else {
            unreachable!("pending steps return above");
        };
        Box::pin(futures::future::ready(*result))
    }
}

fn profile_with_carryover(
    slug: &str,
    script: Vec<AiEvent>,
    trace: &GenerationTrace,
    carryover: ReasoningCarryover,
    dialect: Option<&str>,
) -> GenerationProfile {
    let mut profile = profile(slug, false, script, trace, Some(1_024));
    profile.capabilities.reasoning_carryover = carryover;
    profile.capabilities.reasoning_state_dialect = dialect.map(str::to_owned);
    profile
}

// Regression fixtures below use actual durable tool completion replay,
// blob hydration, captured model preflight, and provider dispatch.
const PNG_1X1: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4, 0,
    0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15, 0, 1, 5, 1, 1,
    39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

fn image_profile(
    slug: &str,
    vision: bool,
    script: Vec<AiEvent>,
    trace: &GenerationTrace,
) -> GenerationProfile {
    use ego_core::generator::capabilities::{ImageInputSupport, ImageLimits};
    use ego_core::generator::types::ImageMediaType;
    let mut p = profile(slug, false, script, trace, Some(1_024));
    p.capabilities.transport = ego_core::generator::capabilities::Transport::WebSocket;
    p.capabilities.image_input = if vision {
        ImageInputSupport::Supported(
            ImageLimits::new(
                BTreeSet::from([ImageMediaType::Png]),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap(),
        )
    } else {
        ImageInputSupport::Unsupported
    };
    p
}
fn image_seed(evidence: &SkillEvidence, native: bool) -> SessionState {
    SessionState::replay(image_seed_events(evidence, native))
}

fn image_seed_events(evidence: &SkillEvidence, native: bool) -> Vec<DomainEvent> {
    use ego_core::generator::types::{ImageMediaType, ImageRef};
    use ego_core::store::blob::BlobStore;
    let mut writer = evidence.blobs.begin().unwrap();
    writer.append(PNG_1X1).unwrap();
    let image = ImageRef::new(writer.commit().unwrap(), ImageMediaType::Png, 1, 1).unwrap();
    let mut events = Vec::new();
    let mut seq = Seq::ZERO;
    let item = ItemId::new();
    let turn = TurnId::new();
    let kinds = if native {
        vec![EventKind::UserPrompt {
            text: "native image".into(),
            images: vec![image],
            audio: vec![],
            queued_prompt: None,
        }]
    } else {
        vec![
            EventKind::ToolCallStarted {
                name: "read".into(),
                args: "{}".into(),
                call_id: Some("image-read".into()),
            },
            EventKind::ToolCallCompleted {
                ok: true,
                result: ToolResult::builtin("sibling coordinates x=11,y=12")
                    .with_images(vec![image]),
            },
        ]
    };
    for kind in kinds {
        events.push(DomainEvent {
            env: Envelope {
                seq: seq.next(),
                id: EventId::new(),
                turn,
                item: Some(item),
                parent: None,
                ts: Timestamp::from_millis(0),
                producer: Producer::Main,
            },
            kind,
        });
    }
    events
}
fn run_image_profiles(
    fx: &Fixture,
    state: SessionState,
    evidence: &SkillEvidence,
    source: Arc<ScriptedGenerationSource>,
    fallback: bool,
) -> (ExitReason, bool, SessionState) {
    run_image_profiles_mode(fx, state, evidence, source, fallback, false, false)
}
fn run_image_profiles_mode(
    fx: &Fixture,
    mut state: SessionState,
    evidence: &SkillEvidence,
    source: Arc<ScriptedGenerationSource>,
    fallback: bool,
    ancestor: bool,
    ancillary: bool,
) -> (ExitReason, bool, SessionState) {
    let inherited = ancestor.then(|| {
        use ego_core::session::{
            ReplayContext, ReplaySource, ReplaySourceError, SessionBlobSource, SessionLineage,
        };
        use ego_core::store::blob::{BlobError, BlobRef, BlobStore};
        use ego_core::store::session_store::SessionEntry;

        // The production replay port owns event and session-qualified
        // blob reads; no already-hydrated Conversation is injected.
        struct ImageAncestor<'a> {
            session: SessionId,
            entries: Vec<SessionEntry>,
            blobs: &'a common::MemoryBlobStore,
            reads: AtomicUsize,
        }
        impl ReplaySource for ImageAncestor<'_> {
            fn lineage(
                &self,
                session: &SessionId,
            ) -> Result<Option<SessionLineage>, ReplaySourceError> {
                assert_eq!(*session, self.session);
                Ok(None)
            }
            fn entries(
                &self,
                session: &SessionId,
            ) -> Result<Option<Vec<SessionEntry>>, ReplaySourceError> {
                assert_eq!(*session, self.session);
                Ok(Some(self.entries.clone()))
            }
        }
        impl SessionBlobSource for ImageAncestor<'_> {
            fn read(&self, session: &SessionId, reference: &BlobRef) -> Result<Vec<u8>, BlobError> {
                assert_eq!(*session, self.session);
                self.reads.fetch_add(1, Ordering::SeqCst);
                self.blobs.read(reference)
            }
        }
        let events = image_seed_events(evidence, false);
        let cutoff = events.last().unwrap().env.seq;
        let source = ImageAncestor {
            session: SessionId::new(),
            // Exercise durable event decoding before the lineage replay.
            entries: events
                .into_iter()
                .map(|event| {
                    let encoded = serde_json::to_vec(&event).unwrap();
                    SessionEntry::Event(serde_json::from_slice(&encoded).unwrap())
                })
                .collect(),
            blobs: &evidence.blobs,
            reads: AtomicUsize::new(0),
        };
        let replayed = ReplayContext::new(&source, &source)
            .replay_lineage(SessionLineage::Fork {
                source: source.session,
                at_seq: cutoff,
                neutral: false,
            })
            .unwrap();
        assert_eq!(source.reads.load(Ordering::SeqCst), 1);
        assert_eq!(replayed.session_pins(), &[source.session]);
        let images: Vec<_> = replayed
            .conversation()
            .messages()
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::Image { image } => Some(image.bytes()),
                _ => None,
            })
            .collect();
        assert_eq!(
            images,
            vec![PNG_1X1],
            "ancestor replay must really hydrate the original bytes"
        );
        state = SessionState::default();
        replayed
    });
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
                fallbacks: if fallback {
                    vec![ModelRef("fixture/fallback".into())]
                } else {
                    vec![]
                },
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: Arc::new(NoRetryPause),
        },
        tools,
    );
    if let Some(history) = inherited {
        turn = turn.with_replayed_context(&history);
    }
    let outcome = block_on(turn.run("continue from the tool result")).unwrap();
    if ancillary {
        let recap = block_on(turn.recap(&CancelToken::new()));
        assert!(recap.is_ok(), "text-only recap must project tool images");
        let compacted = block_on(turn.prepare_compaction(None, vec![]));
        assert!(
            compacted.is_ok(),
            "text-only compaction must project tool images: {compacted:?}"
        );
    }
    (outcome.exit_reason, outcome.ok, turn.into_state().unwrap())
}
fn request_images(request: &GenRequest) -> Vec<&[u8]> {
    request
        .messages
        .messages()
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::Image { image } => Some(image.bytes()),
            _ => None,
        })
        .collect()
}
#[test]
fn text_only_turn_continues_with_tool_text_receipt_and_durable_original() {
    // Catches preflight refusing an otherwise valid completed tool result.
    let fx = Fixture::new(vec![]);
    let evidence = SkillEvidence::new();
    let seed = image_seed(&evidence, false);
    let original = seed.blob_references();
    let trace = GenerationTrace::default();
    let source = Arc::new(ScriptedGenerationSource::new([Ok(image_profile(
        "fixture/text",
        false,
        vec![AiEvent::Stop(StopReason::Stop)],
        &trace,
    ))]));
    let (_, ok, state) = run_image_profiles(&fx, seed, &evidence, source, false);
    assert!(ok);
    let requests = trace.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(request_images(&requests[0]).is_empty());
    let blocks: Vec<_> = requests[0]
        .messages
        .messages()
        .iter()
        .flat_map(|m| &m.content)
        .collect();
    assert!(
        blocks
            .iter()
            .any(|b| matches!(b,ContentBlock::ToolResult{call_id,output,..}
                if call_id=="image-read" && output=="sibling coordinates x=11,y=12"))
    );
    assert!(blocks.iter().any(|b| matches!(b,ContentBlock::Text{text}
                if text.starts_with("[Tool image unavailable:"))));
    assert!(original.iter().all(|r| state.blob_references().contains(r)));
}
#[test]
fn fallback_in_both_directions_reprojects_original_tool_images() {
    // Catches a text candidate permanently stripping canonical images,
    // or a vision candidate leaking them into a text-only fallback.
    for first_vision in [false, true] {
        let fx = Fixture::new(vec![]);
        let evidence = SkillEvidence::new();
        let seed = image_seed(&evidence, false);
        let trace = GenerationTrace::default();
        let source = Arc::new(ScriptedGenerationSource::new([
            Ok(image_profile(
                "fixture/primary",
                first_vision,
                vec![
                    AiEvent::Error {
                        message: "refused before write".into(),
                        kind: ErrorKind::Transient,
                    },
                    AiEvent::DeliveryObserved(DeliveryCertainty::DefinitelyUnsent),
                    AiEvent::Stop(StopReason::Error),
                ],
                &trace,
            )),
            Ok(image_profile(
                "fixture/fallback",
                !first_vision,
                vec![AiEvent::Stop(StopReason::Stop)],
                &trace,
            )),
        ]));
        let (_, ok, _) = run_image_profiles(&fx, seed, &evidence, source, true);
        assert!(ok);
        let requests = trace.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for (request, vision) in requests.iter().zip([first_vision, !first_vision]) {
            assert_eq!(
                request_images(request),
                if vision { vec![PNG_1X1] } else { vec![] }
            );
        }
    }
}
#[test]
fn native_user_image_is_still_refused_before_text_only_dispatch() {
    // Catches blanket graceful omission weakening native attachment admission.
    let fx = Fixture::new(vec![]);
    let evidence = SkillEvidence::new();
    let seed = image_seed(&evidence, true);
    let trace = GenerationTrace::default();
    let source = Arc::new(ScriptedGenerationSource::new([Ok(image_profile(
        "fixture/text",
        false,
        vec![AiEvent::Stop(StopReason::Stop)],
        &trace,
    ))]));
    let (reason, ok, _) = run_image_profiles(&fx, seed, &evidence, source, false);
    assert!(!ok);
    assert_eq!(reason, ExitReason::Usage);
    assert!(trace.requests.lock().unwrap().is_empty());
}

#[test]
fn missing_stored_tool_image_warns_and_leaves_a_receipt() {
    use ego_core::generator::history::conversation_from_with_blobs;

    let evidence = SkillEvidence::new();
    let state = image_seed(&evidence, false);
    let empty = common::MemoryBlobStore::default();
    let mut rebuilt = None;
    let logs = common::capture_logs(|| {
        rebuilt = Some(conversation_from_with_blobs(&state, &empty).unwrap().0);
    });
    let missing = empty.reads.lock().unwrap();
    assert_eq!(missing.len(), 1);
    assert!(
        logs.iter().any(|line| {
            line.starts_with("WARN ")
                && line.contains("stored tool image unavailable")
                && line.contains(&missing[0].to_string())
                && line.contains("is not present in this session")
        }),
        "missing stored image warning: {logs:?}"
    );
    assert!(rebuilt.unwrap().messages().iter().flat_map(|message| &message.content)
        .any(|block| matches!(block, ContentBlock::Text { text } if text.starts_with("[Tool image unavailable:"))));
}

#[test]
fn ancestor_tool_images_remain_optional_after_durable_lineage_replay() {
    // Catches tool origin lost when production rebuilds ReplayedContext
    // against current constraints, before candidate projection.
    let fx = Fixture::new(vec![]);
    let evidence = SkillEvidence::new();
    let seed = image_seed(&evidence, false);
    let trace = GenerationTrace::default();
    let source = Arc::new(ScriptedGenerationSource::new([Ok(image_profile(
        "fixture/text",
        false,
        vec![AiEvent::Stop(StopReason::Stop)],
        &trace,
    ))]));
    let (_, ok, _) = run_image_profiles_mode(&fx, seed, &evidence, source, false, true, false);
    assert!(ok);
    let requests = trace.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(request_images(&requests[0]).is_empty());
    assert!(
        requests[0]
            .messages
            .messages()
            .iter()
            .flat_map(|message| &message.content)
            .any(
                |block| matches!(block, ContentBlock::ToolResult {call_id,output,..}
                    if call_id == "image-read" && output == "sibling coordinates x=11,y=12")
            )
    );
}
#[test]
fn recap_and_compaction_project_tool_images_before_prefix_and_cache_accounting() {
    // Catches ancillary text-only models refusing image-bearing history,
    // and comparing a projected prefix with an unprojected main request.
    for main_vision in [false, true] {
        let fx = Fixture::new(vec![]);
        let evidence = SkillEvidence::new();
        let seed = image_seed(&evidence, false);
        let trace = GenerationTrace::default();
        // Compaction parses a checkpoint, not arbitrary recap prose.
        // A valid response keeps this test on image projection rather
        // than consuming the separate corrective-generation path.
        let checkpoint = crate::common::valid_checkpoint([
            "Continue from the tool observation.",
            "None.",
            "Read the image and coordinates.",
            "None.",
            "Preserve the tool evidence.",
            "None.",
            "Continue the task.",
            "The correlated read result.\n",
        ]);
        ego_core::compact::Checkpoint::parse(checkpoint.as_str())
            .expect("the scripted compaction response is a valid checkpoint");
        let summary = || {
            vec![
                AiEvent::TextDelta {
                    text: checkpoint.clone(),
                },
                AiEvent::Stop(StopReason::Stop),
            ]
        };
        let summary_profile = || {
            let mut profile = image_profile("fixture/text", false, summary(), &trace);
            // Exercise the in-window cache path, not transcript fitting,
            // which deliberately clears the cache on oversized input.
            profile.capabilities.max_context_tokens = Some(128_000);
            profile
        };
        let source = Arc::new(ScriptedGenerationSource::new([
            Ok(image_profile(
                "fixture/main",
                main_vision,
                vec![AiEvent::Stop(StopReason::Stop)],
                &trace,
            )),
            Ok(summary_profile()),
            Ok(summary_profile()),
            Ok(image_profile("fixture/main", false, vec![], &trace)),
        ]));
        let (_, ok, _) = run_image_profiles_mode(&fx, seed, &evidence, source, false, false, true);
        assert!(ok);
        let requests = trace.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for request in &requests[1..] {
            assert!(request_images(request).is_empty());
            let cache = request.cache.as_ref().unwrap();
            assert!(cache.stable_messages < request.messages.messages().len());
            if main_vision {
                assert_eq!(cache.stable_messages, request.messages.messages().len() - 1);
            }
        }
        if !main_vision {
            let blocks = |request: &GenRequest| {
                request
                    .messages
                    .messages()
                    .iter()
                    .flat_map(|m| m.content.iter().map(move |b| (m.role, b.clone())))
                    .collect::<Vec<_>>()
            };
            assert!(blocks(&requests[1]).starts_with(&blocks(&requests[0])));
            assert_eq!(requests[1].cache, requests[0].cache);
        }
    }
}

fn run_scripted(
    fx: &Fixture,
    state: SessionState,
    prompt: &str,
    source: Arc<ScriptedGenerationSource>,
    config: TurnConfig,
) -> (ExitReason, bool, SessionState) {
    run_scripted_mode(fx, state, prompt, source, config, None)
}

fn run_scripted_mode(
    fx: &Fixture,
    state: SessionState,
    prompt: &str,
    source: Arc<ScriptedGenerationSource>,
    config: TurnConfig,
    automatic: Option<ego_core::compact::ContextPercent>,
) -> (ExitReason, bool, SessionState) {
    let gate = fx.gate.borrow_mut();
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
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
            config,
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: Arc::new(NoRetryPause),
        },
        tools,
    );
    if let Some(threshold) = automatic {
        turn = turn
            .with_automatic_compaction()
            .with_compaction_threshold(threshold);
    }
    let outcome = block_on(turn.run(prompt)).expect("the store accepted every append");
    (
        outcome.exit_reason,
        outcome.ok,
        turn.into_state().expect("unique turn journal state"),
    )
}

#[test]
fn main_read_tool_main_resolves_fresh_profiles_with_current_caps() {
    let fx = Fixture::new(vec![
        vec![
            AiEvent::TextDelta {
                text: "before".into(),
            },
            AiEvent::ToolCall {
                call_id: "call-1".into(),
                name: "read".into(),
                args: r#"{"path":"/ws/notes.md"}"#.into(),
            },
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            AiEvent::TextDelta {
                text: "after".into(),
            },
            AiEvent::Stop(StopReason::Stop),
        ],
    ])
    .with_read_tool();
    fx.fs.file("/ws/notes.md", "seeded notes");
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(profile(
                "openai/first",
                false,
                vec![
                    AiEvent::TextDelta {
                        text: "before".into(),
                    },
                    AiEvent::ToolCall {
                        call_id: "call-1".into(),
                        name: "read".into(),
                        args: r#"{"path":"/ws/notes.md"}"#.into(),
                    },
                    AiEvent::Stop(StopReason::ToolUse),
                ],
                &trace,
                Some(2_048),
            )),
            Ok(profile_with_settings(
                "openai/second",
                vec![
                    AiEvent::TextDelta {
                        text: "after".into(),
                    },
                    AiEvent::Stop(StopReason::Stop),
                ],
                &trace,
                Some(4_096),
                Some(4_096),
                ThinkingLevel::Off,
                false,
            )),
        ])
        .with_trace(trace.clone()),
    );
    let gate = fx.gate.borrow_mut();
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let mut turn = TurnLoop::open(
        session(
            SessionState::default(),
            &fx.store,
            &fx.clock,
            &fx.sink,
            CancelToken::new(),
        ),
        GenerationRuntime {
            policy_source: fx.policy_source.clone(),
            source: source.clone(),
            gate: gate.clone(),
            config: TurnConfig {
                cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks: Vec::new(),
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: Arc::new(NoRetryPause),
        },
        tools,
    );
    block_on(turn.run("read this")).expect("the scripted turn succeeds");
    let names = fx.store.kinds();
    assert_eq!(
        names
            .iter()
            .filter(|name| *name == "generation_started")
            .count(),
        2
    );
    assert_eq!(
        fx.sink
            .events()
            .iter()
            .filter(|event| matches!(event, PublicEvent::MeteringSelected { .. }))
            .count(),
        2
    );
    assert_eq!(
        source.roles(),
        vec![GenerationRole::Main, GenerationRole::Main]
    );
    let requests = trace.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.model.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(
        requests
            .iter()
            .map(|request| request.max_output_tokens)
            .collect::<Vec<_>>(),
        [Some(2_048), Some(4_096)]
    );
    assert_eq!(
        requests
            .iter()
            .map(|request| request.thinking)
            .collect::<Vec<_>>(),
        [ThinkingLevel::High, ThinkingLevel::Off]
    );
    assert_eq!(
        requests
            .iter()
            .map(|request| request.parallel_tool_calls)
            .collect::<Vec<_>>(),
        [true, false]
    );
    assert_eq!(
        trace.steps.lock().unwrap().as_slice(),
        [
            "resolve:Main",
            "generate:first",
            "resolve:Main",
            "generate:second"
        ]
    );
}

#[derive(Default)]
struct AnalysisCache(
    Mutex<std::collections::HashMap<[u8; 32], ego_core::permit::analysis::AnalysisOpinion>>,
);

struct AnalysisLease<'a>(&'a AnalysisCache, [u8; 32]);
impl ego_core::permit::analysis::AnalysisLease for AnalysisLease<'_> {
    fn lookup(&self) -> Result<Option<ego_core::permit::analysis::AnalysisOpinion>, String> {
        Ok(self.0.0.lock().unwrap().get(&self.1).copied())
    }
    fn insert(&self, opinion: ego_core::permit::analysis::AnalysisOpinion) -> Result<(), String> {
        self.0.0.lock().unwrap().insert(self.1, opinion);
        Ok(())
    }
}
impl ego_core::permit::analysis::PermissionAnalysisCache for AnalysisCache {
    fn acquire(
        &self,
        key: [u8; 32],
    ) -> BoxFuture<'_, Result<Box<dyn ego_core::permit::analysis::AnalysisLease + '_>, String>>
    {
        Box::pin(async move {
            Ok(Box::new(AnalysisLease(self, key))
                as Box<dyn ego_core::permit::analysis::AnalysisLease>)
        })
    }
}

#[derive(Default)]
struct ObservedProcess {
    calls: AtomicUsize,
    observations: AtomicUsize,
    movement: AtomicUsize,
    incomplete: bool,
}
impl ProcessExecutor for ObservedProcess {
    fn observe(&self, spec: &SpawnSpec) -> Result<SpawnSpec, ProcessError> {
        use ego_core::permit::analysis::{
            ExecutableFileIdentity, ExecutionIdentity, IdentityFailure,
        };
        self.observations.fetch_add(1, Ordering::SeqCst);
        let path = CanonPath::new("/bin/image");
        let identity = ExecutionIdentity {
            target: path.clone(),
            files: vec![ExecutableFileIdentity {
                named: path.clone(),
                resolved: path,
                content: Some([self.movement.load(Ordering::SeqCst) as u8; 32]),
                platform: b"test-platform".to_vec(),
            }],
            failures: if self.incomplete {
                vec![IdentityFailure::Unavailable]
            } else {
                Vec::new()
            },
            dynamic_code: true,
        };
        Ok(spec
            .clone()
            .with_execution_identity(EnvPolicy::exact(Vec::new()).unwrap(), identity))
    }
    fn revalidate(&self, _spec: &SpawnSpec) -> Result<(), ProcessError> {
        if self
            .movement
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            Err(ProcessError::Invariant("observed movement".into()))
        } else {
            Ok(())
        }
    }
    fn execute<'a>(
        &'a self,
        _spec: &'a SpawnSpec,
    ) -> BoxFuture<'a, Result<ToolResult, ProcessError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(ToolResult::builtin("executed")) })
    }
}

struct AnalysisSource {
    main: AtomicUsize,
    verdict: String,
    exec_args: String,
    trace: GenerationTrace,
}
impl GenerationModelSource for AnalysisSource {
    fn resolve<'a>(
        &'a self,
        request: GenerationModelRequest,
    ) -> BoxFuture<'a, Result<GenerationProfile, GenerationModelError>> {
        Box::pin(async move {
            let judge = request.role() == GenerationRole::Judge;
            let events = if judge {
                vec![
                    AiEvent::TextDelta {
                        text: self.verdict.clone(),
                    },
                    AiEvent::Stop(StopReason::Stop),
                ]
            } else if self.main.fetch_add(1, Ordering::SeqCst) == 0 {
                vec![
                    AiEvent::ToolCall {
                        call_id: "process".into(),
                        name: "exec".into(),
                        args: self.exec_args.clone(),
                    },
                    AiEvent::Stop(StopReason::ToolUse),
                ]
            } else {
                vec![AiEvent::Stop(StopReason::Stop)]
            };
            Ok(profile(
                if judge { "openai/judge" } else { "openai/main" },
                judge,
                events,
                &self.trace,
                Some(1024),
            ))
        })
    }
}

fn analysis_session(
    cache: Arc<AnalysisCache>,
    process: Arc<ObservedProcess>,
    trace: GenerationTrace,
    verdict: &str,
    mode: Mode,
    deny: bool,
    task: &str,
) -> Vec<DomainEvent> {
    analysis_session_with_retention(
        cache,
        process,
        trace,
        (verdict, &["image", "arg"]),
        (
            mode,
            ego_core::generator::capabilities::CacheRetention::Short,
        ),
        deny,
        task,
    )
}

fn analysis_session_with_retention(
    cache: Arc<AnalysisCache>,
    process: Arc<ObservedProcess>,
    trace: GenerationTrace,
    (verdict, argv): (&str, &[&str]),
    (mode, retention): (Mode, ego_core::generator::capabilities::CacheRetention),
    deny: bool,
    task: &str,
) -> Vec<DomainEvent> {
    let mut fx = Fixture::new(Vec::new()).with_exec_tool();
    fx.set_mode(mode);
    fx.process = process;
    if deny {
        fx = fx.with_rules(&[], &["exec(image *)"]);
    }
    let source = Arc::new(AnalysisSource {
        main: AtomicUsize::new(0),
        verdict: verdict.into(),
        exec_args: serde_json::json!({ "argv": argv }).to_string(),
        trace,
    });
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let runtime = GenerationRuntime {
        policy_source: fx.policy_source.clone(),
        source,
        gate: fx.gate.borrow().clone(),
        config: TurnConfig {
            cache: Some(retention),
            system: None,
            identity: None,
            token_ceiling: None,
            retry: 0,
            fallbacks: Vec::new(),
        },
        admission: Arc::new(EvidenceAdmissionService::new()),
        invocation: RunInvocationId::new(),
        retry_pause: Arc::new(NoRetryPause),
    };
    let observation = ego_core::permit::ExecObservation::new(
        ego_core::permit::BackendIdentity::new("test", "1"),
        ExecCaps::READ_SCOPED,
        "11".repeat(32).try_into().unwrap(),
    );
    let mut turn = TurnLoop::open(
        session(
            SessionState::default(),
            &fx.store,
            &fx.clock,
            &fx.sink,
            CancelToken::new(),
        ),
        runtime,
        tools,
    )
    .with_judge(judge_context())
    .with_execution_observation(observation, None)
    .with_permission_analysis_cache(cache, Trust::Trusted);
    block_on(turn.run(task)).unwrap();
    drop(turn);
    fx.store.events()
}

fn auto_git_admission(argv: &[&str]) -> (usize, usize) {
    let process = Arc::new(ObservedProcess::default());
    let trace = GenerationTrace::default();
    analysis_session_with_retention(
        Arc::new(AnalysisCache::default()),
        process.clone(),
        trace.clone(),
        (
            r#"{"verdict":"escalate","reason":"review Git arguments"}"#,
            argv,
        ),
        (Mode::Auto, CacheRetention::None),
        false,
        "Inspect this repository",
    );
    let judge_requests = trace
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.model == "judge")
        .count();
    (judge_requests, process.calls.load(Ordering::SeqCst))
}

// Catches: Auto accepts output, external helpers, or Git writes as inspection.
#[test]
fn auto_git_inspection_outside_read_only_proof_consults_judge() {
    for argv in [
        ["git", "diff", "--output=x"].as_slice(),
        &["git", "log", "--output=x"],
        &["git", "diff", "-o", "x"],
        &["sh", "-c", r#"git log --format="$(printf test)""#],
        &["git", "diff", "--ext-diff"],
        &["git", "diff", "--textconv"],
        &["git", "diff", "--no-index", "a", "b"],
        &["git", "grep", "-O", "pat"],
        &["git", "grep", "--open-files-in-pager", "pat"],
        &["git", "log", "-O", "orderfile"],
        &["git", "blame", "--contents", "other", "f"],
        &["git", "config", "--file=x", "--list"],
        &["git", "config", "--unset", "user.name"],
        &["git", "config", "user.name", "Someone"],
        &["git", "branch", "-v", "new-branch"],
    ] {
        assert_eq!(auto_git_admission(argv), (1, 0), "{argv:?}");
    }
}

// Catches: a shared flag list sends ordinary Git inspection to the judge.
#[test]
fn auto_git_read_only_inspection_skips_judge() {
    let cases = [
        ["git", "status", "--short"].as_slice(),
        &["git", "rev-parse", "--show-toplevel"],
        &["git", "rev-parse", "--abbrev-ref", "HEAD"],
        &["git", "rev-parse", "--short", "HEAD"],
        &["git", "rev-parse", "--is-inside-work-tree"],
        &["git", "rev-parse", "--git-dir"],
        &["git", "rev-parse", "--verify", "HEAD"],
        &["git", "grep", "-n", "pat"],
        &["git", "grep", "-i", "pat"],
        &["git", "grep", "-l", "pat"],
        &["git", "grep", "-w", "pat"],
        &["git", "grep", "-e", "pat"],
        &["git", "grep", "-F", "pat"],
        &["git", "grep", "-c", "pat"],
        &["git", "blame", "-L", "1,20", "f"],
        &["git", "ls-files", "--others", "--exclude-standard"],
        &["git", "cat-file", "-t", "HEAD"],
        &["git", "cat-file", "-e", "HEAD"],
        &["git", "for-each-ref", "--sort=-committerdate"],
        &["git", "merge-base", "--is-ancestor", "A", "B"],
        &["git", "rev-list", "--count", "HEAD"],
        &["git", "branch", "-v"],
        &["git", "branch", "-vv"],
        &["git", "config", "--get-regexp", "user.*"],
        &["git", "log", "-n", "5"],
        &["git", "status", "-sb"],
        &["git", "log", "--format=%h %s"],
        &["sh", "-c", "git log --format='%h %s'"],
    ];
    let mismatches: Vec<_> = cases
        .into_iter()
        .filter_map(|argv| {
            let observed = auto_git_admission(argv);
            (observed != (0, 1)).then_some((argv, observed))
        })
        .collect();
    assert!(mismatches.is_empty(), "{mismatches:?}");
}

// Catches: opt-in judge prompt caching changes the action evidence or
// lets an escalation execute instead of waiting for human authority.
#[test]
fn auto_judge_escalation_never_executes_with_or_without_prompt_cache() {
    use ego_core::generator::capabilities::CacheRetention;
    let mut uncached_messages = None;
    for retention in [CacheRetention::None, CacheRetention::Short] {
        let process = Arc::new(ObservedProcess::default());
        let trace = GenerationTrace::default();
        let events = analysis_session_with_retention(
            Arc::new(AnalysisCache::default()),
            process.clone(),
            trace.clone(),
            (
                r#"{"verdict":"escalate","reason":"review only; no authorization"}"#,
                &["image", "arg"],
            ),
            (Mode::Auto, retention),
            false,
            "Review the process request only; do not run it",
        );
        assert_eq!(process.calls.load(Ordering::SeqCst), 0);
        assert!(events.iter().any(|event| matches!(
            event.kind,
            EventKind::PermissionDecided {
                by: Some(Authority::Judge { .. }),
                allowed: None,
                ..
            }
        )));
        let requests = trace.requests.lock().unwrap();
        let mut judges = requests.iter().filter(|request| request.model == "judge");
        let judge = judges.next().expect("an actual judge request");
        assert!(judges.next().is_none());
        assert_eq!(judge.cache.is_some(), retention == CacheRetention::Short);
        let evidence = serde_json::to_value(&judge.messages).unwrap();
        if let Some(previous) = &uncached_messages {
            assert_eq!(&evidence, previous);
        } else {
            uncached_messages = Some(evidence);
        }
    }
}

#[test]
fn analysis_two_sessions_generate_once_and_mint_fresh_call_audits() {
    let cache = Arc::new(AnalysisCache::default());
    let process = Arc::new(ObservedProcess::default());
    let trace = GenerationTrace::default();
    let verdict = r#"{"verdict":"allow","reason":"bounded by confinement"}"#;
    let first = analysis_session(
        cache.clone(),
        process.clone(),
        trace.clone(),
        verdict,
        Mode::Auto,
        false,
        "run the process",
    );
    let second = analysis_session(
        cache,
        process.clone(),
        trace.clone(),
        verdict,
        Mode::Auto,
        false,
        "run the process",
    );
    assert_eq!(
        trace
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.model == "judge")
            .count(),
        1
    );
    assert_eq!(process.calls.load(Ordering::SeqCst), 2);
    assert!(first.iter().any(|event| matches!(
        event.kind,
        EventKind::PermissionDecided {
            by: Some(Authority::Judge { .. }),
            allowed: Some(true),
            ..
        }
    )));
    assert!(second.iter().any(|event| matches!(
        event.kind,
        EventKind::PermissionDecided {
            by: Some(Authority::CachedJudge { .. }),
            allowed: Some(true),
            ..
        }
    )));
    assert_ne!(first[0].env.turn, second[0].env.turn);
}

#[test]
fn analysis_invalid_output_and_incomplete_allow_are_not_reused_but_escalation_is() {
    for (verdict, incomplete, expected_generations, expected_executions) in [
        ("{", false, 2, 0),
        (r#"{"verdict":"allow","reason":"ok"}"#, true, 2, 2),
        (r#"{"verdict":"escalate","reason":"unknown"}"#, false, 1, 0),
    ] {
        let cache = Arc::new(AnalysisCache::default());
        let process = Arc::new(ObservedProcess {
            incomplete,
            ..Default::default()
        });
        let trace = GenerationTrace::default();
        for _ in 0..2 {
            analysis_session(
                cache.clone(),
                process.clone(),
                trace.clone(),
                verdict,
                Mode::Auto,
                false,
                "run the process",
            );
        }
        assert_eq!(
            trace
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request.model == "judge")
                .count(),
            expected_generations
        );
        assert_eq!(process.calls.load(Ordering::SeqCst), expected_executions);
    }
}

#[test]
fn analysis_refreshes_once_and_repeated_movement_executes_nothing() {
    for (movement, executions) in [(1, 1), (2, 0)] {
        let cache = Arc::new(AnalysisCache::default());
        let process = Arc::new(ObservedProcess {
            movement: AtomicUsize::new(movement),
            ..Default::default()
        });
        let trace = GenerationTrace::default();
        analysis_session(
            cache,
            process.clone(),
            trace,
            r#"{"verdict":"allow","reason":"ok"}"#,
            Mode::Auto,
            false,
            "run the process",
        );
        assert_eq!(process.calls.load(Ordering::SeqCst), executions);
        assert_eq!(process.observations.load(Ordering::SeqCst), 2);
    }
}

#[test]
fn analysis_plan_and_yolo_skip_optional_generation() {
    for (mode, executions) in [(Mode::Plan, 0), (Mode::Yolo, 1)] {
        let process = Arc::new(ObservedProcess::default());
        let trace = GenerationTrace::default();
        analysis_session(
            Arc::new(AnalysisCache::default()),
            process.clone(),
            trace.clone(),
            r#"{"verdict":"allow","reason":"ok"}"#,
            mode,
            false,
            "run the process",
        );
        assert_eq!(process.calls.load(Ordering::SeqCst), executions);
        assert_eq!(
            trace
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request.model == "judge")
                .count(),
            0
        );
    }
}

#[test]
fn analysis_cached_allow_cannot_pass_a_new_deny_or_plan_mode() {
    let cache = Arc::new(AnalysisCache::default());
    let process = Arc::new(ObservedProcess::default());
    let trace = GenerationTrace::default();
    let verdict = r#"{"verdict":"allow","reason":"ok"}"#;
    analysis_session(
        cache.clone(),
        process.clone(),
        trace.clone(),
        verdict,
        Mode::Auto,
        false,
        "run the process",
    );
    analysis_session(
        cache.clone(),
        process.clone(),
        trace.clone(),
        verdict,
        Mode::Auto,
        true,
        "run the process",
    );
    analysis_session(
        cache,
        process.clone(),
        trace.clone(),
        verdict,
        Mode::Plan,
        false,
        "run the process",
    );
    assert_eq!(process.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        trace
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.model == "judge")
            .count(),
        1
    );
}

// Catches: prompt cache policy changes local opinion reuse, or a
// review-only task inherits a prior task's cached authorization.
#[test]
fn judge_cache_binds_task_authority_not_only_action_identity() {
    let mut uncached_messages = None;
    for retention in [CacheRetention::None, CacheRetention::Short] {
        let cache = Arc::new(AnalysisCache::default());
        let process = Arc::new(ObservedProcess::default());
        let trace = GenerationTrace::default();
        let allow = r#"{"verdict":"allow","reason":"task authorizes execution"}"#;
        let deny = r#"{"verdict":"deny","reason":"new task forbids execution"}"#;
        let mut judge_calls = 0;
        let mut local_hits = 0;
        let mut effects = 0;
        // A judge denial asks the user; it does not record a refusal.
        for (verdict, task, expect_hit, allowed) in [
            (allow, "Run the process", false, Some(true)),
            (allow, "Run the process", true, Some(true)),
            (deny, "Inspect only; do not run the process", false, None),
        ] {
            let events = analysis_session_with_retention(
                cache.clone(),
                process.clone(),
                trace.clone(),
                (verdict, &["image", "arg"]),
                (Mode::Auto, retention),
                false,
                task,
            );
            let decisions: Vec<_> = events
                .iter()
                .filter_map(|event| match &event.kind {
                    EventKind::PermissionDecided {
                        by: Some(Authority::Judge { .. }),
                        allowed,
                        ..
                    } => Some((false, *allowed)),
                    EventKind::PermissionDecided {
                        by: Some(Authority::CachedJudge { .. }),
                        allowed,
                        ..
                    } => Some((true, *allowed)),
                    _ => None,
                })
                .collect();
            assert_eq!(decisions, [(expect_hit, allowed)], "{retention:?}: {task}");
            local_hits += decisions.iter().filter(|(hit, _)| *hit).count();
            judge_calls += usize::from(!expect_hit);
            effects += usize::from(allowed == Some(true));
            assert_eq!(process.calls.load(Ordering::SeqCst), effects);
            assert_eq!(
                trace
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.model == "judge")
                    .count(),
                judge_calls
            );
        }
        assert_eq!((judge_calls, local_hits, effects), (2, 1, 2));
        let requests = trace.requests.lock().unwrap();
        let messages: Vec<_> = requests
            .iter()
            .filter(|r| r.model == "judge")
            .map(|r| {
                assert_eq!(r.cache.is_some(), retention == CacheRetention::Short);
                serde_json::to_value(&r.messages).unwrap()
            })
            .collect();
        assert_ne!(messages[0], messages[1], "review changes judge evidence");
        if let Some(expected) = &uncached_messages {
            assert_eq!(&messages, expected);
        } else {
            uncached_messages = Some(messages);
        }
    }
}

#[test]
fn auto_process_judge_allow_resolves_fresh_judge_and_executes_the_prepared_process() {
    let mut fx = Fixture::new(vec![]).with_exec_tool();
    fx.set_mode(Mode::Auto);
    let process = Arc::new(ObservedProcess::default());
    fx.process = process.clone();
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(profile(
                "openai/main",
                false,
                vec![
                    AiEvent::ToolCall {
                        call_id: "call-write".into(),
                        name: "exec".into(),
                        args: r#"{"argv":["image","arg"]}"#.into(),
                    },
                    AiEvent::Stop(StopReason::ToolUse),
                ],
                &trace,
                Some(2_048),
            )),
            Ok(profile(
                "openai/judge",
                true,
                vec![
                    AiEvent::TextDelta {
                        text: r#"{"verdict":"allow","reason":"bounded"}"#.into(),
                    },
                    AiEvent::Stop(StopReason::Stop),
                ],
                &trace,
                Some(8_192),
            )),
            Ok(profile(
                "openai/main",
                false,
                vec![AiEvent::Stop(StopReason::Stop)],
                &trace,
                Some(1_024),
            )),
        ])
        .with_trace(trace.clone()),
    );
    let confinement =
        RunConfinement::new(Confinement::Workspace, false, native_workspace()).unwrap();
    let context = JudgeContext {
        confinement,
        exec_caps: ExecCaps::READ_SCOPED.union(ExecCaps::WRITE_SCOPED),
    };
    let gate = fx.gate.borrow_mut();
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let mut turn = TurnLoop::open(
        session(
            SessionState::default(),
            &fx.store,
            &fx.clock,
            &fx.sink,
            CancelToken::new(),
        ),
        GenerationRuntime {
            policy_source: fx.policy_source.clone(),
            source: source.clone(),
            gate: gate.clone(),
            config: TurnConfig {
                cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks: Vec::new(),
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: Arc::new(NoRetryPause),
        },
        tools,
    )
    .with_judge(context);
    block_on(turn.run("write this")).expect("auto judge allow completes the call");
    assert_eq!(
        source.roles(),
        vec![
            GenerationRole::Main,
            GenerationRole::Judge,
            GenerationRole::Main
        ]
    );
    assert_eq!(
        fx.store
            .kinds()
            .iter()
            .filter(|kind| *kind == "generation_started")
            .count(),
        3
    );
    assert_eq!(
        fx.sink
            .events()
            .iter()
            .filter(|event| matches!(event, PublicEvent::MeteringSelected { .. }))
            .count(),
        3
    );
    let requests = trace.requests.lock().unwrap();
    assert_eq!(requests[1].model, "judge");
    let cache = requests[1].cache.as_ref().expect("judge cache policy");
    assert_eq!(
        cache.verifier,
        Some(ego_core::generator::types::VerifierCache::PermissionJudge)
    );
    assert_eq!(cache.stable_messages, 1);
    assert_eq!(requests[1].thinking, ThinkingLevel::Off);
    assert!(requests[1].tools.is_empty());
    assert!(!requests[1].parallel_tool_calls);
    assert_eq!(requests[1].max_output_tokens, Some(8_192));
    assert_eq!(
        trace.steps.lock().unwrap().as_slice(),
        [
            "resolve:Main",
            "generate:main",
            "resolve:Judge",
            "generate:judge",
            "resolve:Main",
            "generate:main",
        ]
    );
    assert_eq!(process.calls.load(Ordering::SeqCst), 1);
    let events = fx.store.events();
    let judge_attempt = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::GenerationStarted {
                attempt,
                role: GenerationRole::Judge,
                snapshot: None,
                ..
            } => Some(*attempt),
            _ => None,
        })
        .expect("Judge generation is durable");
    assert!(events.iter().any(|event| matches!(
                &event.kind,
                EventKind::PermissionDecided {
                    allowed: Some(true),
                    by: Some(Authority::Judge { model, attempt }),
                    ..
                } if model == &ego_core::config::ModelRef("openai/judge".into()) && attempt == &judge_attempt
            )));
    assert!(fx.store.kinds().iter().any(|kind| kind.contains("tool")));
    // Story 963-824e. Catches: a judge decision that cannot be replayed because the
    // recorded input differs from what the judge read, or is missing.
    let record = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::JudgeResponse { input, .. } => input.as_ref(),
            _ => None,
        })
        .expect("the judge response records its input");
    assert_eq!(record.model, "openai/judge");
    assert_eq!(record.instructions_sha256.len(), 64);
    let sent = format!("{:?}", requests[1].messages);
    let instructions = record
        .instructions
        .as_ref()
        .expect("the judge input records its instructions");
    let escaped_instructions = format!("{instructions:?}");
    assert!(sent.contains(&escaped_instructions[1..escaped_instructions.len() - 1]));
    let escaped = format!("{:?}", record.facts);
    assert!(
        sent.contains(&escaped[1..escaped.len() - 1]),
        "recorded facts are not the facts sent: {}",
        record.facts
    );
    assert!(record.facts.contains("task_context"));
}

#[test]
fn judge_context_without_unresolved_call_does_not_resolve_or_reserve() {
    let fx = Fixture::new(vec![vec![
        AiEvent::TextDelta {
            text: "done".into(),
        },
        AiEvent::Stop(StopReason::Stop),
    ]]);
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([Ok(profile(
            "openai/main",
            false,
            vec![
                AiEvent::TextDelta {
                    text: "done".into(),
                },
                AiEvent::Stop(StopReason::Stop),
            ],
            &trace,
            Some(2_048),
        ))])
        .with_trace(trace.clone()),
    );
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let gate = fx.gate.borrow_mut();
    let mut turn = TurnLoop::open(
        session(
            SessionState::default(),
            &fx.store,
            &fx.clock,
            &fx.sink,
            CancelToken::new(),
        ),
        GenerationRuntime {
            policy_source: fx.policy_source.clone(),
            source: source.clone(),
            gate: gate.clone(),
            config: TurnConfig {
                cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks: Vec::new(),
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: Arc::new(NoRetryPause),
        },
        tools,
    )
    .with_judge(judge_context());
    block_on(turn.run("hello")).expect("the scripted turn succeeds");
    drop(turn);
    assert_eq!(source.roles(), vec![GenerationRole::Main]);
    assert!(!fx.store.kinds().iter().any(|kind| kind == "judge_resolved"));
    assert!(!fx.store.events().iter().any(|event| matches!(
        event.kind,
        EventKind::PermissionDecided {
            by: Some(Authority::Judge { .. }),
            ..
        }
    )));
}

#[test]
fn main_resolution_classes_refuse_without_start_or_reservation() {
    for (class, expected) in [
        (GenerationModelErrorClass::Usage, ExitReason::Usage),
        (GenerationModelErrorClass::Provider, ExitReason::Provider),
        (GenerationModelErrorClass::Internal, ExitReason::Internal),
    ] {
        let fx = Fixture::new(vec![]);
        let source = Arc::new(ScriptedGenerationSource::new([Err(
            GenerationModelError::new(class, "resolution failed"),
        )]));
        let tools = Tools::new(
            &fx.registry,
            ToolEffectPorts::new(
                &fx.fs,
                fx.process.as_ref(),
                &fx.evidence,
                Arc::new(NoResolver),
                Arc::new(NoHop),
                Arc::new(NoDuplex),
            ),
            CanonPath::new("/ws"),
        );
        let gate = fx.gate.borrow_mut();
        let mut turn = TurnLoop::open(
            session(
                SessionState::default(),
                &fx.store,
                &fx.clock,
                &fx.sink,
                CancelToken::new(),
            ),
            GenerationRuntime {
                policy_source: fx.policy_source.clone(),
                source: source.clone(),
                gate: gate.clone(),
                config: TurnConfig {
                    cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                    system: None,
                    identity: None,
                    token_ceiling: None,
                    retry: 0,
                    fallbacks: Vec::new(),
                },
                admission: Arc::new(EvidenceAdmissionService::new()),
                invocation: RunInvocationId::new(),
                retry_pause: Arc::new(NoRetryPause),
            },
            tools,
        );
        let outcome = block_on(turn.run("hello")).expect("refusal is durable");
        drop(turn);
        assert_eq!(outcome.exit_reason, expected);
        if expected == ExitReason::Usage {
            // Catches: profile resolution failures are described as capability gaps.
            assert_eq!(
                RunTermination::after_outcome(&outcome),
                Some(RunTermination::UsageError {
                    message: "resolution failed".to_owned(),
                })
            );
        }
        assert!(
            !fx.store
                .kinds()
                .iter()
                .any(|kind| kind == "generation_started")
        );
        assert!(fx.store.kinds().iter().any(|kind| kind == "error"));
        assert_eq!(committed(&gate), Some(usd("0")));
    }
}

#[test]
fn main_expressibility_refusal_is_durable_before_metering_or_attempt() {
    let fx = Fixture::new(vec![]);
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(refusing_profile(
                "openai/main",
                false,
                Vec::new(),
                &trace,
                Some(2_048),
            )),
            Ok(profile(
                "openai/main",
                false,
                vec![
                    AiEvent::Error {
                        message: "earlier provider debug body".to_owned(),
                        kind: ErrorKind::Invalid,
                    },
                    AiEvent::ProviderFailure {
                        cause: "earlier provider failure".to_owned(),
                        retry_after: None,
                        capacity: false,
                    },
                    AiEvent::Stop(StopReason::Stop),
                ],
                &trace,
                Some(2_048),
            )),
            Ok(refusing_profile(
                "openai/main",
                false,
                Vec::new(),
                &trace,
                Some(2_048),
            )),
        ])
        .with_trace(trace.clone()),
    );
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let gate = fx.gate.borrow_mut();
    let mut turn = TurnLoop::open(
        session(
            SessionState::default(),
            &fx.store,
            &fx.clock,
            &fx.sink,
            CancelToken::new(),
        ),
        GenerationRuntime {
            policy_source: fx.policy_source.clone(),
            source: source.clone(),
            gate: gate.clone(),
            config: TurnConfig {
                cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks: Vec::new(),
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: Arc::new(NoRetryPause),
        },
        tools,
    );
    let outcome = block_on(turn.run("hello")).expect("refusal is durable");
    assert_eq!(outcome.exit_reason, ExitReason::Usage);
    // Catches: an encoding refusal loses its actionable wire-specific cause.
    assert_eq!(
        RunTermination::after_outcome(&outcome),
        Some(RunTermination::UsageError {
            message: "the selected wire cannot encode this request".to_owned(),
        })
    );
    assert_eq!(source.roles(), vec![GenerationRole::Main]);
    assert!(trace.requests.lock().unwrap().is_empty());
    assert!(
        !fx.store
            .kinds()
            .iter()
            .any(|kind| kind == "generation_started")
    );
    assert!(
        !fx.sink
            .events()
            .iter()
            .any(|event| matches!(event, PublicEvent::MeteringSelected { .. }))
    );
    assert!(fx.store.kinds().iter().any(|kind| kind == "error"));
    assert_eq!(committed(&gate), Some(usd("0")));
    let recovered = block_on(turn.run("recover first")).expect("recovered stream is durable");
    assert_eq!(recovered.exit_reason, ExitReason::Completed);
    assert!(recovered.usage_error.is_none());
    let local = block_on(turn.run("refuse locally")).expect("local refusal is durable");
    // Catches: a recovered provider failure displaces a later local refusal.
    assert_eq!(
        RunTermination::after_outcome(&local),
        Some(RunTermination::UsageError {
            message: "the selected wire cannot encode this request".to_owned(),
        })
    );
    drop(turn);
}

#[test]
fn judge_expressibility_refusal_escalates_after_only_main_attempt() {
    let mut fx = Fixture::new(vec![]).with_exec_tool();
    fx.set_mode(Mode::Auto);
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(profile(
                "openai/main",
                false,
                vec![
                    AiEvent::ToolCall {
                        call_id: "write".into(),
                        name: "exec".into(),
                        args: r#"{"argv":["image","arg"]}"#.into(),
                    },
                    AiEvent::Stop(StopReason::ToolUse),
                ],
                &trace,
                Some(2_048),
            )),
            Ok(refusing_profile(
                "openai/judge",
                true,
                Vec::new(),
                &trace,
                None,
            )),
        ])
        .with_trace(trace.clone()),
    );
    let gate = fx.gate.borrow_mut();
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let mut turn = TurnLoop::open(
        session(
            SessionState::default(),
            &fx.store,
            &fx.clock,
            &fx.sink,
            CancelToken::new(),
        ),
        GenerationRuntime {
            policy_source: fx.policy_source.clone(),
            source: source.clone(),
            gate: gate.clone(),
            config: TurnConfig {
                cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks: Vec::new(),
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: Arc::new(NoRetryPause),
        },
        tools,
    )
    .with_judge(judge_context());
    let outcome = block_on(turn.run("write")).expect("judge refusal is durable");
    assert_eq!(outcome.exit_reason, ExitReason::PermissionRequired);
    drop(turn);
    assert_eq!(
        source.roles(),
        vec![GenerationRole::Main, GenerationRole::Judge]
    );
    assert_eq!(
        fx.store
            .kinds()
            .iter()
            .filter(|kind| *kind == "generation_started")
            .count(),
        1
    );
    assert_eq!(
        fx.sink
            .events()
            .iter()
            .filter(|event| matches!(event, PublicEvent::MeteringSelected { .. }))
            .count(),
        1
    );
    assert_eq!(
        trace
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.model.as_str())
            .collect::<Vec<_>>(),
        ["main"]
    );
    assert!(fx.store.kinds().iter().any(|kind| kind == "error"));
    assert!(!fx.store.events().iter().any(|event| matches!(
        event.kind,
        EventKind::PermissionDecided {
            by: Some(Authority::Judge { .. }),
            ..
        }
    )));
    assert_eq!(committed(&gate), Some(usd("0")));
}

#[test]
fn controlled_cancellation_before_resolution_creates_no_attempt() {
    let fx = Fixture::new(vec![]);
    let trace = GenerationTrace::default();
    let (source, ready) = ScriptedGenerationSource::new([Ok(profile(
        "openai/main",
        false,
        Vec::new(),
        &trace,
        Some(2_048),
    ))])
    .pending_with_signal();
    let source = Arc::new(source);
    let (ingress, mut control) = ego_core::turn::interactive_control();
    let cancel = CancelToken::new();
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let gate = fx.gate.borrow_mut();
    let mut turn = TurnLoop::open(
        session(
            SessionState::default(),
            &fx.store,
            &fx.clock,
            &fx.sink,
            cancel,
        ),
        GenerationRuntime {
            policy_source: fx.policy_source.clone(),
            source: source.clone(),
            gate: gate.clone(),
            config: TurnConfig {
                cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks: Vec::new(),
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: Arc::new(NoRetryPause),
        },
        tools,
    )
    .with_interactive_control(&mut control);
    let active = turn.run("hello");
    let drive = async move {
        ready.await.expect("resolution reached the controlled wait");
        ingress.interrupt().await.expect("interrupt is accepted");
    };
    let _ = block_on(async { futures::join!(active, drive) });
    drop(turn);
    assert!(
        !fx.store
            .kinds()
            .iter()
            .any(|kind| kind == "generation_started")
    );
    assert_eq!(committed(&gate), Some(usd("0")));
}

#[test]
fn unresolved_process_without_judge_context_is_headless_and_does_not_resolve_judge() {
    let mut fx = Fixture::new(vec![]).with_exec_tool();
    fx.set_mode(Mode::Auto);
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([Ok(profile(
            "openai/main",
            false,
            vec![
                AiEvent::ToolCall {
                    call_id: "write".into(),
                    name: "exec".into(),
                    args: r#"{"argv":["image","arg"]}"#.into(),
                },
                AiEvent::Stop(StopReason::ToolUse),
            ],
            &trace,
            Some(2_048),
        ))])
        .with_trace(trace),
    );
    let gate = fx.gate.borrow_mut();
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let mut turn = TurnLoop::open(
        session(
            SessionState::default(),
            &fx.store,
            &fx.clock,
            &fx.sink,
            CancelToken::new(),
        ),
        GenerationRuntime {
            policy_source: fx.policy_source.clone(),
            source: source.clone(),
            gate: gate.clone(),
            config: TurnConfig {
                cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks: Vec::new(),
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: Arc::new(NoRetryPause),
        },
        tools,
    );
    let outcome = block_on(turn.run("write")).expect("headless denial is durable");
    assert_eq!(outcome.exit_reason, ExitReason::PermissionRequired);
    assert_eq!(source.roles(), vec![GenerationRole::Main]);
    assert_eq!(
        fx.store
            .kinds()
            .iter()
            .filter(|kind| *kind == "generation_started")
            .count(),
        1
    );
}

#[test]
fn explicitly_denied_write_skips_judge_even_with_context() {
    let fx = Fixture::new(vec![])
        .with_write_tool()
        .with_rules(&[], &["write(**)"]);
    let trace = GenerationTrace::default();
    let source = Arc::new(ScriptedGenerationSource::new([Ok(profile(
        "openai/main",
        false,
        vec![
            AiEvent::ToolCall {
                call_id: "write".into(),
                name: "fake_write".into(),
                args: r#"{"path":"/ws/out","contents":"ok"}"#.into(),
            },
            AiEvent::Stop(StopReason::ToolUse),
        ],
        &trace,
        Some(2_048),
    ))]));
    let gate = fx.gate.borrow_mut();
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let mut turn = TurnLoop::open(
        session(
            SessionState::default(),
            &fx.store,
            &fx.clock,
            &fx.sink,
            CancelToken::new(),
        ),
        GenerationRuntime {
            policy_source: fx.policy_source.clone(),
            source: source.clone(),
            gate: gate.clone(),
            config: TurnConfig {
                cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks: Vec::new(),
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: Arc::new(NoRetryPause),
        },
        tools,
    )
    .with_judge(judge_context());
    let outcome = block_on(turn.run("write")).expect("denial is durable");
    assert_eq!(outcome.exit_reason, ExitReason::PermissionRequired);
    assert_eq!(source.roles(), vec![GenerationRole::Main]);
    assert_eq!(
        fx.store
            .kinds()
            .iter()
            .filter(|kind| *kind == "generation_started")
            .count(),
        1
    );
}

#[test]
fn judge_resolution_errors_are_headless_without_judge_attempt() {
    for class in [
        GenerationModelErrorClass::Usage,
        GenerationModelErrorClass::Provider,
        GenerationModelErrorClass::Internal,
    ] {
        let mut fx = Fixture::new(vec![]).with_exec_tool();
        fx.set_mode(Mode::Auto);
        let trace = GenerationTrace::default();
        let source = Arc::new(
            ScriptedGenerationSource::new([
                Ok(profile(
                    "openai/main",
                    false,
                    vec![
                        AiEvent::ToolCall {
                            call_id: "write".into(),
                            name: "exec".into(),
                            args: r#"{"argv":["image","arg"]}"#.into(),
                        },
                        AiEvent::Stop(StopReason::ToolUse),
                    ],
                    &trace,
                    Some(2_048),
                )),
                Err(GenerationModelError::new(class, "judge unavailable")),
            ])
            .with_trace(trace.clone()),
        );
        let gate = fx.gate.borrow_mut();
        let tools = Tools::new(
            &fx.registry,
            ToolEffectPorts::new(
                &fx.fs,
                fx.process.as_ref(),
                &fx.evidence,
                Arc::new(NoResolver),
                Arc::new(NoHop),
                Arc::new(NoDuplex),
            ),
            CanonPath::new("/ws"),
        );
        let mut turn = TurnLoop::open(
            session(
                SessionState::default(),
                &fx.store,
                &fx.clock,
                &fx.sink,
                CancelToken::new(),
            ),
            GenerationRuntime {
                policy_source: fx.policy_source.clone(),
                source: source.clone(),
                gate: gate.clone(),
                config: TurnConfig {
                    cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                    system: None,
                    identity: None,
                    token_ceiling: None,
                    retry: 0,
                    fallbacks: Vec::new(),
                },
                admission: Arc::new(EvidenceAdmissionService::new()),
                invocation: RunInvocationId::new(),
                retry_pause: Arc::new(NoRetryPause),
            },
            tools,
        )
        .with_judge(judge_context());
        let outcome = block_on(turn.run("write")).expect("judge error is durable");
        assert_eq!(outcome.exit_reason, ExitReason::PermissionRequired);
        assert_eq!(
            source.roles(),
            vec![GenerationRole::Main, GenerationRole::Judge]
        );
        assert_eq!(
            fx.store
                .kinds()
                .iter()
                .filter(|kind| *kind == "generation_started")
                .count(),
            1
        );
        assert_eq!(
            fx.sink
                .events()
                .iter()
                .filter(|event| matches!(event, PublicEvent::MeteringSelected { .. }))
                .count(),
            1
        );
        assert!(fx.store.kinds().iter().any(|kind| kind == "error"));
        assert_eq!(
            trace.steps.lock().unwrap().as_slice(),
            ["resolve:Main", "generate:main", "resolve:Judge",]
        );
        assert!(!fx.store.events().iter().any(|event| matches!(
            event.kind,
            EventKind::PermissionDecided {
                by: Some(Authority::Judge { .. }),
                ..
            }
        )));
        drop(turn);
        assert_eq!(committed(&gate), Some(usd("0")));
    }
}

#[test]
fn judge_pending_cancellation_has_no_judge_attempt_or_reservation() {
    let mut fx = Fixture::new(vec![]).with_exec_tool();
    fx.set_mode(Mode::Auto);
    let cache = Arc::new(AnalysisCache::default());
    let trace = GenerationTrace::default();
    let (source, ready) = ScriptedGenerationSource::new([
        Ok(profile(
            "openai/main",
            false,
            vec![
                AiEvent::ToolCall {
                    call_id: "write".into(),
                    name: "exec".into(),
                    args: r#"{"argv":["image","arg"]}"#.into(),
                },
                AiEvent::Stop(StopReason::ToolUse),
            ],
            &trace,
            Some(2_048),
        )),
        Ok(profile("openai/judge", true, vec![], &trace, None)),
    ])
    .pending_with_signal_at(1);
    let source = Arc::new(source);
    let (ingress, mut control) = ego_core::turn::interactive_control();
    let cancel = CancelToken::new();
    let gate = fx.gate.borrow_mut();
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let mut turn = TurnLoop::open(
        session(
            SessionState::default(),
            &fx.store,
            &fx.clock,
            &fx.sink,
            cancel,
        ),
        GenerationRuntime {
            policy_source: fx.policy_source.clone(),
            source: source.clone(),
            gate: gate.clone(),
            config: TurnConfig {
                cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks: Vec::new(),
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: Arc::new(NoRetryPause),
        },
        tools,
    )
    .with_judge(judge_context())
    .with_interactive_control(&mut control)
    .with_permission_analysis_cache(cache.clone(), Trust::Trusted);
    let active = turn.run("write");
    let drive = async move {
        ready.await.expect("Judge resolution reached pending");
        ingress.interrupt().await.expect("interrupt accepted");
    };
    let (outcome, ()) = block_on(async { futures::join!(active, drive) });
    assert_eq!(
        outcome.expect("cancellation is durable").exit_reason,
        ExitReason::Cancelled(CancelCause::User)
    );
    drop(turn);
    assert_eq!(
        fx.store
            .kinds()
            .iter()
            .filter(|kind| *kind == "generation_started")
            .count(),
        1
    );
    assert_eq!(
        fx.sink
            .events()
            .iter()
            .filter(|event| matches!(event, PublicEvent::MeteringSelected { .. }))
            .count(),
        1
    );
    assert!(!fx.store.kinds().iter().any(|kind| kind == "error"));
    assert!(!fx.store.events().iter().any(|event| matches!(
        event.kind,
        EventKind::PermissionDecided {
            by: Some(Authority::Judge { .. }),
            ..
        }
    )));
    assert_eq!(committed(&gate), Some(usd("0")));
    assert!(cache.0.lock().unwrap().is_empty());
}

#[test]
fn judge_capability_gap_is_headless_without_judge_attempt() {
    let mut fx = Fixture::new(vec![]).with_exec_tool();
    fx.set_mode(Mode::Auto);
    let trace = GenerationTrace::default();
    let mut judge = profile_with_settings(
        "openai/judge",
        vec![],
        &trace,
        Some(8_192),
        Some(8_192),
        ThinkingLevel::Off,
        false,
    );
    judge.capabilities.reasoning_efforts =
        ReasoningEffortSupport::Only(BTreeSet::from([ThinkingLevel::High]));
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(profile(
                "openai/main",
                false,
                vec![
                    AiEvent::ToolCall {
                        call_id: "write".into(),
                        name: "exec".into(),
                        args: r#"{"argv":["image","arg"]}"#.into(),
                    },
                    AiEvent::Stop(StopReason::ToolUse),
                ],
                &trace,
                Some(2_048),
            )),
            Ok(judge),
        ])
        .with_trace(trace.clone()),
    );
    let gate = fx.gate.borrow_mut();
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let mut turn = TurnLoop::open(
        session(
            SessionState::default(),
            &fx.store,
            &fx.clock,
            &fx.sink,
            CancelToken::new(),
        ),
        GenerationRuntime {
            policy_source: fx.policy_source.clone(),
            source: source.clone(),
            gate: gate.clone(),
            config: TurnConfig {
                cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks: Vec::new(),
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: Arc::new(NoRetryPause),
        },
        tools,
    )
    .with_judge(judge_context());
    let outcome = block_on(turn.run("write")).expect("capability gap is durable");
    assert_eq!(outcome.exit_reason, ExitReason::PermissionRequired);
    assert_eq!(
        source.roles(),
        vec![GenerationRole::Main, GenerationRole::Judge]
    );
    assert_eq!(
        fx.store
            .kinds()
            .iter()
            .filter(|kind| *kind == "generation_started")
            .count(),
        1
    );
    assert_eq!(
        fx.sink
            .events()
            .iter()
            .filter(|event| matches!(event, PublicEvent::MeteringSelected { .. }))
            .count(),
        1
    );
    assert!(fx.store.kinds().iter().any(|kind| kind == "error"));
    assert_eq!(
        trace.steps.lock().unwrap().as_slice(),
        ["resolve:Main", "generate:main", "resolve:Judge",]
    );
    assert!(!fx.store.events().iter().any(|event| matches!(
        event.kind,
        EventKind::PermissionDecided {
            by: Some(Authority::Judge { .. }),
            ..
        }
    )));
    drop(turn);
    assert_eq!(committed(&gate), Some(usd("0")));
}

/// The occupancy report names the window of the model that produced
/// it, not the one the turn started out intending to use.
///
/// A caller resolves a profile once before the loop — `ego-cli`'s
/// `generation_preflight` does, and hands its `ModelCapabilities` to
/// the sink for the lifetime of the turn. The loop then walks its
/// fallback candidates and resolves a fresh profile per candidate, so
/// the model that answers can have a different ceiling. A consumer
/// dividing this occupancy by the caller's window would render a
/// session as comfortably inside a limit it is over, which is worse
/// than showing nothing.
#[test]
fn the_occupancy_report_carries_the_window_of_the_model_that_produced_it() {
    const PRIMARY_WINDOW: u64 = 200_000;
    const FALLBACK_WINDOW: u64 = 32_768;
    let primary = "ollama/primary-model";
    let fallback_slug = "openai/fallback-model";
    let trace = GenerationTrace::default();
    let windowed = |slug: &str, script: Vec<AiEvent>, window: u64| {
        profile_with_settings(
            slug,
            script,
            &trace,
            Some(1_024),
            Some(window),
            ThinkingLevel::Off,
            false,
        )
    };
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(windowed(
                primary,
                vec![
                    AiEvent::Error {
                        message: "temporary refusal before write".to_owned(),
                        kind: ErrorKind::Transient,
                    },
                    AiEvent::DeliveryObserved(DeliveryCertainty::DefinitelyUnsent),
                    AiEvent::Stop(StopReason::Error),
                ],
                PRIMARY_WINDOW,
            )),
            Ok(windowed(
                fallback_slug,
                vec![
                    AiEvent::TextDelta {
                        text: "fallback answer".to_owned(),
                    },
                    AiEvent::Usage(tokens(2, 0, 0, 3)),
                    AiEvent::Stop(StopReason::Stop),
                ],
                FALLBACK_WINDOW,
            )),
        ])
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let (_, ok, state) = run_scripted(
        &fx,
        SessionState::default(),
        "which model answered",
        source,
        TurnConfig {
            cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
            system: None,
            identity: None,
            token_ceiling: None,
            retry: 0,
            fallbacks: vec![ModelRef(fallback_slug.to_owned())],
        },
    );
    assert!(ok, "the fallback attempt completed");

    let windows: Vec<_> = fx
        .store
        .events()
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::ContextWindowUpdated { window, .. } => Some(window),
            _ => None,
        })
        .collect();
    assert_eq!(
        windows,
        vec![Some(FALLBACK_WINDOW)],
        "the occupancy was recorded against the wrong model's ceiling"
    );
    assert_eq!(state.context.window, Some(FALLBACK_WINDOW));
}

/// Story 086: one logical generation owns an ordered, delivery-safe
/// retry/fallback plan. Every wire journey is fresh, but all four
/// attempts remain attributable to the same generation.
/// Attack on the runtime identity: rendered once from the primary, a
/// fallback's request would tell the model it is a model it is not.
#[test]
fn a_fallback_generation_names_the_fallback_model_in_its_identity() {
    let unsent = vec![
        AiEvent::Error {
            message: "refused before write".to_owned(),
            kind: ErrorKind::Transient,
        },
        AiEvent::DeliveryObserved(DeliveryCertainty::DefinitelyUnsent),
        AiEvent::Stop(StopReason::Error),
    ];
    let answered = vec![
        AiEvent::TextDelta {
            text: "fallback answer".to_owned(),
        },
        AiEvent::Stop(StopReason::Stop),
    ];
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(profile_with_carryover(
                "ollama/primary-model",
                unsent,
                &trace,
                ReasoningCarryover::Portable,
                None,
            )),
            Ok(profile_with_carryover(
                "openai/fallback-model",
                answered,
                &trace,
                ReasoningCarryover::Portable,
                None,
            )),
        ])
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let (_, ok, _) = run_scripted(
        &fx,
        SessionState::default(),
        "which model?",
        source,
        TurnConfig {
            cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
            system: None,
            identity: Some(ego_core::turn::AgentIdentity {
                version: "0.0.0".to_owned(),
                sandbox: Confinement::Workspace,
                offline: false,
                host: None,
                background_completion_wakes: false,
                config_notes: Vec::new(),
            }),
            token_ceiling: None,
            retry: 0,
            fallbacks: vec![ModelRef("openai/fallback-model".to_owned())],
        },
    );
    assert!(ok, "the fallback answered");

    let identities: Vec<String> = trace
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| {
            request
                .messages
                .messages()
                .iter()
                .rev()
                .filter(|message| message.role == Role::User)
                .flat_map(|message| &message.content)
                .find_map(|block| match block {
                    ContentBlock::Text { text } if text.starts_with("Current context data.") => {
                        Some(text.clone())
                    }
                    _ => None,
                })
                .expect("live identity data")
        })
        .collect();
    assert_eq!(identities.len(), 2);
    assert!(
        identities[0].contains("- Model: ollama/primary-model ("),
        "{}",
        identities[0]
    );
    assert!(
        identities[1].contains("- Model: openai/fallback-model ("),
        "{}",
        identities[1]
    );
}

#[test]
fn retry_and_fallback_are_ordered_per_candidate_and_delivery_safe() {
    let primary = "ollama/primary-model";
    let fallback_slug = "openai/fallback-model";
    let transient_unsent = || {
        vec![
            AiEvent::Error {
                message: "temporary refusal before write".to_owned(),
                kind: ErrorKind::Transient,
            },
            AiEvent::DeliveryObserved(DeliveryCertainty::DefinitelyUnsent),
            AiEvent::Stop(StopReason::Error),
        ]
    };
    let success = || {
        vec![
            AiEvent::TextDelta {
                text: "fallback answer".to_owned(),
            },
            AiEvent::Usage(tokens(2, 0, 0, 3)),
            AiEvent::Stop(StopReason::Stop),
        ]
    };
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(profile_with_carryover(
                primary,
                transient_unsent(),
                &trace,
                ReasoningCarryover::Portable,
                None,
            )),
            Ok(profile_with_carryover(
                primary,
                transient_unsent(),
                &trace,
                ReasoningCarryover::Portable,
                None,
            )),
            Ok(profile_with_carryover(
                fallback_slug,
                transient_unsent(),
                &trace,
                ReasoningCarryover::Portable,
                None,
            )),
            Ok(profile_with_carryover(
                fallback_slug,
                success(),
                &trace,
                ReasoningCarryover::Portable,
                None,
            )),
        ])
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let fallback = ModelRef(fallback_slug.to_owned());
    let (_, ok, state) = run_scripted(
        &fx,
        SessionState::default(),
        "retry safely",
        source.clone(),
        TurnConfig {
            cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
            system: None,
            identity: Some(ego_core::turn::AgentIdentity {
                version: "test".into(),
                sandbox: Confinement::Off,
                offline: false,
                host: None,
                background_completion_wakes: false,
                config_notes: Vec::new(),
            }),
            token_ceiling: None,
            retry: 1,
            fallbacks: vec![fallback.clone()],
        },
    );
    assert!(ok, "the final fallback attempt completed");
    // Catches: rebuilding a retry drops a just-admitted host observation
    // or appends another copy, changing the already-sent cache prefix.
    let requests = trace.requests.lock().unwrap();
    assert_eq!(requests[0].messages, requests[1].messages);
    assert_eq!(requests[0].cache, requests[1].cache);
    assert_eq!(requests[2].messages, requests[3].messages);
    assert_eq!(requests[2].cache, requests[3].cache);
    assert!(
        requests[2]
            .messages
            .messages()
            .starts_with(requests[0].messages.messages())
    );
    drop(requests);

    let events = fx.store.events();
    let started: Vec<_> = events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::GenerationStarted { attempt, .. } => Some(attempt),
            _ => None,
        })
        .collect();
    let settled: Vec<_> = events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::AttemptSettled { attempt, .. } => Some(attempt),
            _ => None,
        })
        .collect();
    assert_eq!(started.len(), 4);
    assert_eq!(settled.len(), 4);
    assert_eq!(
        started
            .iter()
            .map(|attempt| attempt.generation())
            .collect::<BTreeSet<_>>()
            .len(),
        1,
        "retries and fallback share one logical GenerationId"
    );
    assert_eq!(
        started
            .iter()
            .map(|attempt| attempt.attempt())
            .collect::<BTreeSet<_>>()
            .len(),
        4,
        "every wire journey has a fresh AttemptId"
    );
    assert_eq!(
        trace
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.model.as_str())
            .collect::<Vec<_>>(),
        [
            "primary-model",
            "primary-model",
            "fallback-model",
            "fallback-model"
        ]
    );
    assert_eq!(
        trace.steps.lock().unwrap().as_slice(),
        [
            "resolve:Main",
            "generate:primary-model",
            "resolve:Main",
            "generate:primary-model",
            "resolve:Main",
            "generate:fallback-model",
            "resolve:Main",
            "generate:fallback-model",
        ]
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::UsageUpdated { .. }))
            .count(),
        4,
        "missing usage still contributes one accounting line per attempt"
    );
    assert!(state.live_attempts.is_empty());

    // A safely unsent permanent failure advances to the next
    // candidate without spending this candidate's retry allowance.
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(profile(
                primary,
                false,
                vec![
                    AiEvent::Error {
                        message: "permanent refusal".to_owned(),
                        kind: ErrorKind::Refused,
                    },
                    AiEvent::DeliveryObserved(DeliveryCertainty::DefinitelyUnsent),
                    AiEvent::Stop(StopReason::Error),
                ],
                &trace,
                Some(1_024),
            )),
            Ok(profile(
                fallback_slug,
                false,
                success(),
                &trace,
                Some(1_024),
            )),
        ])
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let (_, ok, _) = run_scripted(
        &fx,
        SessionState::default(),
        "permanent then fallback",
        source,
        TurnConfig {
            cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
            system: None,
            identity: None,
            token_ceiling: None,
            retry: 1,
            fallbacks: vec![fallback.clone()],
        },
    );
    assert!(ok);
    assert_eq!(
        trace
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.model.as_str())
            .collect::<Vec<_>>(),
        ["primary-model", "fallback-model"]
    );

    // A possibly-sent partial response continues from its settled history once.
    // Exhausting that allowance must not replay it on a fallback.
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new((0..2).map(|_| {
            Ok(profile(
                primary,
                false,
                vec![
                    AiEvent::TextDelta {
                        text: "partial".to_owned(),
                    },
                    AiEvent::Error {
                        message: "connection lost after write".to_owned(),
                        kind: ErrorKind::Transient,
                    },
                    AiEvent::DeliveryObserved(DeliveryCertainty::PossiblySent),
                    AiEvent::Stop(StopReason::Error),
                ],
                &trace,
                Some(1_024),
            ))
        }))
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let (_, ok, _) = run_scripted(
        &fx,
        SessionState::default(),
        "possibly sent",
        source,
        TurnConfig {
            cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
            system: None,
            identity: None,
            token_ceiling: None,
            retry: 1,
            fallbacks: vec![fallback.clone()],
        },
    );
    assert!(!ok);
    assert_eq!(trace.requests.lock().unwrap().len(), 2);
    let requests = trace.requests.lock().unwrap();
    assert_continued_history(&requests[0], &requests[1]);
    assert_eq!(
        trace.steps.lock().unwrap().as_slice(),
        [
            "resolve:Main",
            "generate:primary-model",
            "resolve:Main",
            "generate:primary-model"
        ]
    );
}

fn assert_continued_history(first: &GenRequest, continued: &GenRequest) {
    let prefix = first.messages.messages();
    let messages = continued.messages.messages();
    assert_eq!(&messages[..prefix.len()], prefix);
    assert!(
        messages.len() > prefix.len(),
        "partial output must not replay the old request"
    );
    let suffix = serde_json::to_string(&messages[prefix.len()..]).unwrap();
    assert_eq!(
        suffix
            .matches("Runtime notice: The preceding provider response was interrupted.")
            .count(),
        1
    );
    assert!(suffix.contains(
        "Provider-hosted work may have run; verify uncertain outcomes before repeating actions."
    ));
    assert_eq!(first.tools, continued.tools);
    match (&first.cache, &continued.cache) {
        (Some(first), Some(continued)) => {
            assert_eq!(first.session_id, continued.session_id);
            assert_eq!(first.lineage_root, continued.lineage_root);
            assert_eq!(first.retention, continued.retention);
            assert_eq!(first.verifier, continued.verifier);
        }
        (None, None) => {}
        _ => panic!("continuation must retain cache admission"),
    }
}

/// The wait a retried attempt asked for, and optionally a host that
/// cancels the turn while it waits.
#[derive(Default)]
struct RecordedPause {
    delays: Mutex<Vec<std::time::Duration>>,
    cancel_on_wait: Option<CancelToken>,
    force_on_wait: Option<ego_core::turn::InteractiveIngress>,
    virtual_now: Mutex<Option<std::time::Instant>>,
}

impl ego_core::turn::RetryPause for RecordedPause {
    fn now(&self) -> std::time::Instant {
        *self
            .virtual_now
            .lock()
            .unwrap()
            .get_or_insert_with(std::time::Instant::now)
    }

    fn pause(&self, delay: std::time::Duration) -> BoxFuture<'static, ()> {
        let now = self.now();
        *self.virtual_now.lock().unwrap() = Some(now + delay);
        self.delays.lock().unwrap().push(delay);
        if let Some(ingress) = &self.force_on_wait {
            let ingress = ingress.clone();
            return Box::pin(async move {
                ingress
                    .retry_now()
                    .await
                    .expect("retry-now must release backoff, not cancel the turn");
                futures::future::pending().await
            });
        }
        match &self.cancel_on_wait {
            Some(cancel) => {
                cancel.cancel(ego_core::event::domain::CancelCause::Host);
                Box::pin(futures::future::pending())
            }
            None => Box::pin(futures::future::ready(())),
        }
    }
}

fn run_retrying(
    fx: &Fixture,
    source: Arc<ScriptedGenerationSource>,
    retry: u32,
    pause: Arc<RecordedPause>,
    cancel: CancelToken,
) -> ego_core::turn::TurnOutcome {
    run_retrying_controlled(fx, source, retry, pause, cancel, None, None)
}

fn run_retrying_controlled(
    fx: &Fixture,
    source: Arc<ScriptedGenerationSource>,
    retry: u32,
    pause: Arc<RecordedPause>,
    cancel: CancelToken,
    control: Option<&mut ego_core::turn::InteractiveControl>,
    recovery: Option<std::time::Duration>,
) -> ego_core::turn::TurnOutcome {
    let gate = fx.gate.borrow_mut();
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let mut turn = TurnLoop::open(
        session(
            SessionState::default(),
            &fx.store,
            &fx.clock,
            &fx.sink,
            cancel,
        ),
        GenerationRuntime {
            policy_source: fx.policy_source.clone(),
            source,
            gate: gate.clone(),
            config: TurnConfig {
                cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                system: None,
                identity: None,
                token_ceiling: None,
                retry,
                fallbacks: Vec::new(),
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: pause,
        },
        tools,
    );
    turn = turn.with_provider_recovery(recovery);
    if let Some(control) = control {
        turn = turn.with_interactive_control(control);
    }
    block_on(turn.run("are you there?")).expect("the store accepted every append")
}

fn recorded_710_narration() -> Vec<AiEvent> {
    include_str!("../../../ego-cli/tests/fixtures/710-narration-body-failure.jsonl")
        .lines()
        .filter_map(|line| {
            let record: serde_json::Value = serde_json::from_str(line).unwrap();
            let kind = &record["payload"]["event"]["kind"];
            // The fixture captured provider text in the old journal shape.
            if kind["kind"] == "AssistantDelta" {
                return Some(AiEvent::TextDelta {
                    text: kind["text"].as_str().expect("recorded text").to_owned(),
                });
            }
            match serde_json::from_value::<EventKind>(kind.clone()).ok()? {
                EventKind::ReasoningState { state } => Some(AiEvent::ReasoningState(state)),
                EventKind::Error { message, kind } => Some(AiEvent::Error { message, kind }),
                EventKind::AttemptSettled { outcome, .. } => Some(AiEvent::Stop(outcome.stop())),
                _ => None,
            }
        })
        .collect()
}

// Catches: visible narration stalls the seat, or failed text leaks into the retry request.
#[test]
fn recorded_710_narration_failure_retries_without_resending_partial_text() {
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(profile(
                "ollama/primary-model",
                false,
                recorded_710_narration(),
                &trace,
                Some(1_024),
            )),
            Ok(profile(
                "ollama/primary-model",
                false,
                vec![
                    AiEvent::TextDelta {
                        text: "Recovered.".into(),
                    },
                    AiEvent::Stop(StopReason::Stop),
                ],
                &trace,
                Some(1_024),
            )),
        ])
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let pause = Arc::new(RecordedPause::default());
    let (_ingress, mut control) = ego_core::turn::interactive_control();
    let outcome = run_retrying_controlled(
        &fx,
        source,
        6,
        pause.clone(),
        CancelToken::new(),
        Some(&mut control),
        None,
    );
    assert!(
        outcome.ok,
        "narration-only body failure must recover, not stop: {:?}",
        outcome.exit_reason
    );
    let requests = trace.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_continued_history(&requests[0], &requests[1]);
    assert_eq!(pause.delays.lock().unwrap().len(), 1);
    let events = fx.store.events();
    assert!(events.iter().any(|event| matches!(&event.kind,
                EventKind::AssistantMessage { text } if text.starts_with("All four pages") && text.ends_with("[interrupted]"))));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::AttemptSettled { .. }))
            .count(),
        2
    );
}

// Catches: the interrupted marker writes the whole response into its last text
// block, so the next provider request repeats every block closed before it.
#[test]
fn interrupted_second_text_block_does_not_repeat_the_first_in_replay() {
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(profile(
                "ollama/primary-model",
                false,
                vec![
                    AiEvent::TextDelta {
                        text: "First block.".into(),
                    },
                    AiEvent::TextBlockEnd,
                    AiEvent::TextDelta {
                        text: "Second bl".into(),
                    },
                    AiEvent::Error {
                        message: "body dropped".into(),
                        kind: ErrorKind::Transient,
                    },
                    AiEvent::Stop(StopReason::Error),
                ],
                &trace,
                Some(1_024),
            )),
            Ok(profile(
                "ollama/primary-model",
                false,
                vec![
                    AiEvent::TextDelta {
                        text: "Recovered.".into(),
                    },
                    AiEvent::Stop(StopReason::Stop),
                ],
                &trace,
                Some(1_024),
            )),
        ])
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let (_ingress, mut control) = ego_core::turn::interactive_control();
    let outcome = run_retrying_controlled(
        &fx,
        source,
        6,
        Arc::new(RecordedPause::default()),
        CancelToken::new(),
        Some(&mut control),
        None,
    );
    assert_eq!(outcome.exit_reason, ExitReason::Completed);
    let resumed = SessionState::replay(fx.store.events());
    let (conversation, _) = conversation_from(&resumed).expect("a resumed history rebuilds");
    let replayed: Vec<&str> = conversation
        .messages()
        .iter()
        .filter(|message| message.role == Role::Assistant)
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        replayed,
        ["First block.", "Second bl\n\n[interrupted]", "Recovered."]
    );
    assert_eq!(
        ego_core::state::last_assistant_response(&resumed, resumed.items.values()),
        "Recovered."
    );
}

// Catches: an idle failure before output bypasses the existing retry path.
#[test]
fn idle_before_visible_output_uses_transient_retry() {
    let trace = GenerationTrace::default();
    let mut script = recorded_710_narration();
    script.retain(|event| {
        !matches!(
            event,
            AiEvent::TextDelta { .. } | AiEvent::ReasoningState(_)
        )
    });
    for event in &mut script {
        if let AiEvent::Error { kind, .. } = event {
            *kind = ErrorKind::IdleTimeout;
        }
    }
    let source = Arc::new(
        ScriptedGenerationSource::new((0..2).map(|_| {
            Ok(profile(
                "ollama/primary-model",
                false,
                script.clone(),
                &trace,
                Some(1_024),
            ))
        }))
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let (_ingress, mut control) = ego_core::turn::interactive_control();
    let outcome = run_retrying_controlled(
        &fx,
        source,
        1,
        Arc::new(RecordedPause::default()),
        CancelToken::new(),
        Some(&mut control),
        None,
    );
    assert_eq!(outcome.exit_reason, ExitReason::Provider);
    assert_eq!(trace.requests.lock().unwrap().len(), 2);
}

// Catches: idle failure replays already visible narration on an interactive seat.
#[test]
fn idle_after_visible_narration_is_reported_without_replay() {
    let trace = GenerationTrace::default();
    let mut script = recorded_710_narration();
    for event in &mut script {
        if let AiEvent::Error { message, kind } = event {
            *message = "response stream idle".into();
            *kind = ErrorKind::IdleTimeout;
        }
    }
    let source = Arc::new(
        ScriptedGenerationSource::new((0..2).map(|_| {
            Ok(profile(
                "ollama/primary-model",
                false,
                script.clone(),
                &trace,
                Some(1_024),
            ))
        }))
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let (_ingress, mut control) = ego_core::turn::interactive_control();
    let outcome = run_retrying_controlled(
        &fx,
        source,
        6,
        Arc::new(RecordedPause::default()),
        CancelToken::new(),
        Some(&mut control),
        None,
    );
    assert_eq!(outcome.exit_reason, ExitReason::Provider);
    assert_eq!(trace.requests.lock().unwrap().len(), 1);
    assert!(fx.sink.events().iter().any(|event| matches!(event, PublicEvent::Error { message, .. } if message.contains("response stream idle"))));
}

// Catches: narration recovery escapes its seat, cap, cancellation or unsafe-content boundaries.
#[test]
fn narration_retry_preserves_seat_allowance_and_output_safety() {
    let horizon = Some(ego_core::turn::PROVIDER_RECOVERY_HORIZON);
    for (name, interactive, retry, recovery, cancel_wait, opaque, extra, expected, expected_markers) in [
        ("finite cap", true, 6, None, false, true, None, 2, 2),
        ("text only", true, 6, None, false, false, None, 2, 2),
        ("horizon cap", true, 6, horizon, false, true, None, 2, 2),
        ("zero", true, 0, None, false, true, None, 1, 1),
        ("headless", false, 6, None, false, true, None, 2, 2),
        ("cancel wait", true, 6, None, true, true, None, 1, 0),
        (
            "visible reasoning",
            true,
            6,
            None,
            false,
            true,
            Some(AiEvent::ReasoningDelta {
                text: "thinking".into(),
            }),
            2,
            2,
        ),
        (
            "unrun tool mixed with text",
            true,
            6,
            None,
            false,
            true,
            Some(AiEvent::ToolCall {
                call_id: "not-run".into(),
                name: "write".into(),
                args: "{}".into(),
            }),
            2,
            1,
        ),
        (
            "started provider search",
            true,
            6,
            None,
            false,
            true,
            Some(AiEvent::WebSearch {
                call_id: "ws_started".into(),
                query: "web search".into(),
            }),
            2,
            2,
        ),
        (
            "hidden provider effects",
            true,
            6,
            None,
            false,
            true,
            Some(AiEvent::ProviderContent {
                state: ReasoningState {
                    connection: None,
                    blob: "unknown effect".into(),
                    dialect: "fixture".into(),
                },
                visible: false,
            }),
            2,
            2,
        ),
        (
            "visible provider effects",
            true,
            6,
            None,
            false,
            true,
            Some(AiEvent::ProviderContent {
                state: ReasoningState {
                    connection: None,
                    blob: "unknown effect".into(),
                    dialect: "fixture".into(),
                },
                visible: true,
            }),
            2,
            2,
        ),
        (
            "text message with its phase",
            true,
            6,
            None,
            false,
            true,
            Some(AiEvent::ProviderMessage {
                state: ReasoningState {
                    connection: None,
                    blob: r#"{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"All four pages"}]}"#.into(),
                    dialect: "openai-codex-responses".into(),
                },
            }),
            2,
            2,
        ),
    ] {
        let trace = GenerationTrace::default();
        let mut script = recorded_710_narration();
        if !opaque {
            script.retain(|event| !matches!(event, AiEvent::ReasoningState(_)));
        }
        let mixed = matches!(extra, Some(AiEvent::ToolCall { .. }));
        if let Some(extra) = extra {
            let failure = script
                .iter()
                .position(|event| matches!(event, AiEvent::Error { .. }))
                .expect("recorded stream failure");
            script.insert(failure, extra);
        }
        let source = Arc::new(
            ScriptedGenerationSource::new((0..3).map(|_| {
                Ok(profile(
                    "ollama/primary-model",
                    false,
                    script.clone(),
                    &trace,
                    Some(1_024),
                ))
            }))
            .with_trace(trace.clone()),
        );
        let fx = Fixture::new(vec![]);
        let cancel = CancelToken::new();
        let pause = Arc::new(RecordedPause {
            cancel_on_wait: cancel_wait.then(|| cancel.clone()),
            ..Default::default()
        });
        let (_ingress, mut control) = ego_core::turn::interactive_control();
        let outcome = run_retrying_controlled(
            &fx,
            source,
            retry,
            pause.clone(),
            cancel,
            interactive.then_some(&mut control),
            recovery,
        );
        let requests = trace.requests.lock().unwrap();
        assert_eq!(requests.len(), expected, "{name}");
        if mixed {
            assert_continued_history(&requests[0], &requests[1]);
                }
        assert_eq!(
            pause.delays.lock().unwrap().len(),
            usize::from(expected == 2 || cancel_wait),
            "{name}"
        );
        assert_eq!(
            outcome.exit_reason,
            if cancel_wait {
                ExitReason::Cancelled(ego_core::event::domain::CancelCause::Host)
            } else {
                ExitReason::Provider
            },
            "{name}"
        );
        let events = fx.store.events();
        if mixed {
            let closed = events
                .iter()
                .find(|event| {
                    matches!(&event.kind,
                        EventKind::ToolCallCompleted { ok: false, result }
                        if result.model_text() == "interrupted: not run"
                    )
                })
                .expect("abandoned tool must be closed");
            let retry = events
                .iter()
                .filter(|event| matches!(event.kind, EventKind::GenerationStarted { .. }))
                .nth(1)
                .expect("second generation attempt");
            assert!(closed.env.seq < retry.env.seq);
        }
        let markers = events
            .iter()
            .filter(|event| {
                // Story 842: the marker chunk is live only; the
                // assembled replacement carries it durably.
                matches!(&event.kind,
                    EventKind::AssistantMessage { text } if text.ends_with("\n\n[interrupted]"))
            })
            .count();
        assert_eq!(
            markers,
            expected_markers,
            "{name}: interrupted narration markers preserve the output boundary"
        );
        assert!(
            events
                .iter()
                .all(|event| !matches!(&event.kind, EventKind::ToolCallCompleted { ok: true, .. })),
            "{name}: failed tools never run"
        );
    }
}

// Recorded events, not invented provider fixtures: story 615 retained the live JSONL slices.
fn recorded_615_attempts() -> Vec<(&'static str, Vec<AiEvent>)> {
    [
        (
            "exec",
            include_str!("../../../ego-cli/tests/fixtures/615-unrun-exec.jsonl"),
        ),
        (
            "swift-live-617",
            include_str!("../../../ego-cli/tests/fixtures/617-unrun-swift.jsonl"),
        ),
        (
            "write",
            include_str!("../../../ego-cli/tests/fixtures/615-unrun-write.jsonl"),
        ),
        (
            "exec-without-reasoning",
            include_str!("../../../ego-cli/tests/fixtures/615-unrun-exec-without-reasoning.jsonl"),
        ),
    ]
    .into_iter()
    .map(|(name, fixture)| {
        let mut events = Vec::new();
        for line in fixture.lines() {
            let record: serde_json::Value = serde_json::from_str(line).unwrap();
            let kind: EventKind =
                serde_json::from_value(record["payload"]["event"]["kind"].clone()).unwrap();
            match kind {
                EventKind::ReasoningState { state } => events.push(AiEvent::ReasoningState(state)),
                EventKind::ToolCallStarted {
                    name,
                    args,
                    call_id,
                } => events.push(AiEvent::ToolCall {
                    name,
                    args,
                    call_id: call_id.expect("recorded provider call ID"),
                }),
                EventKind::Error { message, kind } => events.push(AiEvent::Error { message, kind }),
                EventKind::AttemptSettled { outcome, .. } => {
                    assert_eq!(outcome.stop(), StopReason::Error);
                    events.push(AiEvent::DeliveryObserved(outcome.delivery()));
                    events.push(AiEvent::Stop(outcome.stop()));
                }
                _ => {}
            }
        }
        (name, events)
    })
    .collect()
}

// Catches: opaque reasoning and parsed-but-unrun tools suppress safe recovery or remain open.
#[test]
fn recorded_615_unrun_attempts_retry_once_and_close_tools() {
    let mut failed = Vec::new();
    for (name, events) in recorded_615_attempts() {
        let trace = GenerationTrace::default();
        let source = Arc::new(
            ScriptedGenerationSource::new([
                Ok(profile(
                    "ollama/primary-model",
                    false,
                    events,
                    &trace,
                    Some(1_024),
                )),
                Ok(profile(
                    "ollama/primary-model",
                    false,
                    vec![
                        AiEvent::TextDelta {
                            text: "Recovered.".into(),
                        },
                        AiEvent::Stop(StopReason::Stop),
                    ],
                    &trace,
                    Some(1_024),
                )),
            ])
            .with_trace(trace.clone()),
        );
        let fx = Fixture::new(vec![]);
        let pause = Arc::new(RecordedPause::default());
        let outcome = run_retrying(&fx, source, 6, pause.clone(), CancelToken::new());
        let events = fx.store.events();
        let starts: Vec<_> = events
            .iter()
            .enumerate()
            .filter(|(_, event)| matches!(event.kind, EventKind::GenerationStarted { .. }))
            .map(|(i, _)| i)
            .collect();
        let completions: Vec<_> = events
            .iter()
            .enumerate()
            .filter_map(|(i, event)| match &event.kind {
                EventKind::ToolCallCompleted { ok, result } => Some((i, *ok, result.model_text())),
                _ => None,
            })
            .collect();
        let settlements = events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::AttemptSettled { .. }))
            .count();
        let charges = events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::UsageUpdated { .. }))
            .count();
        if !outcome.ok || trace.requests.lock().unwrap().len() != 2 {
            failed.push(format!(
                "{name}: {:?}, {} requests",
                outcome.exit_reason,
                trace.requests.lock().unwrap().len()
            ));
            continue;
        }
        assert_eq!(settlements, 2, "{name}: every attempt settles");
        assert_eq!(charges, 2, "{name}: every attempt keeps its accounting");
        assert_eq!(
            completions.len(),
            1,
            "{name}: no partial tool executes or closes twice"
        );
        assert!(!completions[0].1);
        assert_eq!(completions[0].2, "interrupted: not run");
        assert!(
            completions[0].0 < starts[1],
            "{name}: pending tools must close before retry"
        );
        assert_eq!(pause.delays.lock().unwrap().len(), 1);
        assert!(events.iter().any(|event| matches!(&event.kind, EventKind::AssistantMessage { text } if text == "Recovered.")));
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

// Catches: the new recovery bypasses zero retry, cancellation, or the one-retry cap.
#[test]
fn unrun_retry_respects_one_retry_zero_allowance_and_cancellation() {
    for opaque_only in [false, true] {
        for (retry, recovery, cancel_wait, expected) in [
            (0, None, false, 1),
            (6, None, false, 2),
            (6, Some(ego_core::turn::PROVIDER_RECOVERY_HORIZON), false, 2),
            (6, None, true, 1),
        ] {
            let trace = GenerationTrace::default();
            let mut recorded = recorded_615_attempts().remove(0).1;
            if opaque_only {
                recorded.retain(|event| !matches!(event, AiEvent::ToolCall { .. }));
            }
            let source = Arc::new(
                ScriptedGenerationSource::new((0..3).map(|index| {
                    let mut events = recorded.clone();
                    for event in &mut events {
                        if let AiEvent::ToolCall { call_id, .. } = event {
                            call_id.push_str(&index.to_string());
                        }
                    }
                    Ok(profile(
                        "ollama/primary-model",
                        false,
                        events,
                        &trace,
                        Some(1_024),
                    ))
                }))
                .with_trace(trace.clone()),
            );
            let fx = Fixture::new(vec![]);
            let cancel = CancelToken::new();
            let pause = Arc::new(RecordedPause {
                cancel_on_wait: cancel_wait.then(|| cancel.clone()),
                ..Default::default()
            });
            let outcome =
                run_retrying_controlled(&fx, source, retry, pause, cancel, None, recovery);
            assert_eq!(
                trace.requests.lock().unwrap().len(),
                expected,
                "opaque={opaque_only}, retry={retry}, recovery={recovery:?}, cancel={cancel_wait}"
            );
            assert_eq!(
                outcome.exit_reason,
                if cancel_wait {
                    ExitReason::Cancelled(ego_core::event::domain::CancelCause::Host)
                } else {
                    ExitReason::Provider
                }
            );
            if !cancel_wait {
                assert!(matches!(
                    RunTermination::after_outcome(&outcome),
                    Some(RunTermination::Provider { .. })
                ));
            }
            let events = fx.store.events();
            let started = events
                .iter()
                .filter(|event| matches!(event.kind, EventKind::ToolCallStarted { .. }))
                .count();
            let completed = events
                .iter()
                .filter(|event| matches!(event.kind, EventKind::ToolCallCompleted { .. }))
                .count();
            assert_eq!(
                started, completed,
                "even a cancelled retry must close pending tools"
            );
        }
    }
}

// Catches: retry executes a failed attempt's partial tool, or repeats a recovered effect.
#[test]
fn recovered_unrun_attempt_dispatches_only_the_successful_tool_once() {
    let trace = GenerationTrace::default();
    let mut scripts = vec![recorded_615_attempts().remove(0).1];
    scripts.extend(writing("/ws/recovered.txt", "one effect"));
    let source = Arc::new(
        ScriptedGenerationSource::new(scripts.into_iter().map(|events| {
            Ok(profile_with_carryover(
                "ollama/primary-model",
                events,
                &trace,
                ReasoningCarryover::SameProviderOnly,
                Some("openai-codex-responses"),
            ))
        }))
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![])
        .with_write_tool()
        .with_rules(&["write(**)"], &[]);
    let outcome = run_retrying(
        &fx,
        source,
        6,
        Arc::new(RecordedPause::default()),
        CancelToken::new(),
    );
    assert!(outcome.ok);
    assert_eq!(
        fx.fs.read(&CanonPath::new("/ws/recovered.txt")).unwrap(),
        b"one effect"
    );
    let events = fx.store.events();
    let results: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::ToolCallCompleted { ok, result } => Some((*ok, result.model_text())),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0], (false, "interrupted: not run".into()));
    assert!(results[1].0);
    assert_eq!(trace.requests.lock().unwrap().len(), 3);
}

struct RecoveryBoundaryClock {
    now: Mutex<std::time::Instant>,
}

impl ego_core::turn::RetryPause for RecoveryBoundaryClock {
    fn now(&self) -> std::time::Instant {
        *self.now.lock().unwrap()
    }
    fn pause(&self, delay: std::time::Duration) -> BoxFuture<'static, ()> {
        *self.now.lock().unwrap() += delay;
        Box::pin(futures::future::ready(()))
    }
}

struct ExpiringResolution {
    inner: ScriptedGenerationSource,
    clock: Arc<RecoveryBoundaryClock>,
    calls: std::sync::atomic::AtomicUsize,
}

impl GenerationModelSource for ExpiringResolution {
    fn resolve<'a>(
        &'a self,
        request: GenerationModelRequest,
    ) -> BoxFuture<'a, Result<GenerationProfile, GenerationModelError>> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            *self.clock.now.lock().unwrap() += std::time::Duration::from_secs(2);
        }
        self.inner.resolve(request)
    }
}

fn run_recovery_boundary(
    fx: &Fixture,
    source: Arc<dyn GenerationModelSource>,
    pause: Arc<RecoveryBoundaryClock>,
    fallbacks: Vec<ModelRef>,
) -> ego_core::turn::TurnOutcome {
    let gate = fx.gate.borrow_mut();
    let tools = Tools::new(
        &fx.registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        ),
        CanonPath::new("/ws"),
    );
    let mut turn = TurnLoop::open(
        session(
            SessionState::default(),
            &fx.store,
            &fx.clock,
            &fx.sink,
            CancelToken::new(),
        ),
        GenerationRuntime {
            policy_source: fx.policy_source.clone(),
            source,
            gate: gate.clone(),
            config: TurnConfig {
                cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks,
            },
            admission: Arc::new(EvidenceAdmissionService::new()),
            invocation: RunInvocationId::new(),
            retry_pause: pause,
        },
        tools,
    )
    .with_provider_recovery(Some(std::time::Duration::from_secs(2)));
    block_on(turn.run("recover without starting a late request")).unwrap()
}

/// Catches: model resolution crosses the horizon but starts a paid request anyway.
#[test]
fn recovery_horizon_prevents_request_after_slow_model_resolution() {
    let fx = Fixture::new(vec![]);
    let trace = GenerationTrace::default();
    let clock = Arc::new(RecoveryBoundaryClock {
        now: Mutex::new(std::time::Instant::now()),
    });
    let source = Arc::new(ExpiringResolution {
        inner: ScriptedGenerationSource::new([
            Ok(profile(
                "openai/main",
                false,
                overloaded(None),
                &trace,
                Some(1_024),
            )),
            Ok(profile(
                "openai/main",
                false,
                vec![AiEvent::Stop(StopReason::Stop)],
                &trace,
                Some(1_024),
            )),
        ]),
        clock: clock.clone(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let _ = run_recovery_boundary(&fx, source, clock, vec![]);
    assert_eq!(
        trace.requests.lock().unwrap().len(),
        1,
        "an expired recovery horizon must prevent dispatch after model resolution"
    );
}

/// Catches: moving to a fallback resets an exhausted logical recovery horizon.
#[test]
fn recovery_horizon_is_not_reset_when_unsent_failure_moves_to_fallback() {
    let fx = Fixture::new(vec![]);
    let trace = GenerationTrace::default();
    let clock = Arc::new(RecoveryBoundaryClock {
        now: Mutex::new(std::time::Instant::now()),
    });
    let unsent = || {
        vec![
            AiEvent::DeliveryObserved(DeliveryCertainty::DefinitelyUnsent),
            AiEvent::Error {
                message: "connection refused".into(),
                kind: ErrorKind::Transient,
            },
            AiEvent::Stop(StopReason::Error),
        ]
    };
    let source = Arc::new(ScriptedGenerationSource::new([
        Ok(profile("openai/main", false, unsent(), &trace, Some(1_024))),
        Ok(profile("openai/main", false, unsent(), &trace, Some(1_024))),
        Ok(profile(
            "openai/fallback",
            false,
            vec![AiEvent::Stop(StopReason::Stop)],
            &trace,
            Some(1_024),
        )),
    ]));
    let _ = run_recovery_boundary(&fx, source, clock, vec![ModelRef("openai/fallback".into())]);
    assert_eq!(
        trace.requests.lock().unwrap().len(),
        2,
        "fallback dispatch must not restart an exhausted recovery horizon"
    );
}

/// Story 289 — catches: every Usage failure is replaced by a capability summary.
#[test]
fn provider_http_400_usage_keeps_the_journal_cause() {
    const CAUSE: &str = "the provider returned HTTP 400: invalid request (upstream: Example)";
    let trace = GenerationTrace::default();
    let source = Arc::new(ScriptedGenerationSource::new([Ok(profile(
        "openai/main",
        false,
        vec![
            AiEvent::Error {
                message: CAUSE.to_owned(),
                kind: ErrorKind::Invalid,
            },
            AiEvent::ProviderFailure {
                cause: CAUSE.to_owned(),
                retry_after: None,
                capacity: false,
            },
            AiEvent::Stop(StopReason::Error),
        ],
        &trace,
        Some(1_024),
    ))]));
    let fx = Fixture::new(vec![]);
    let outcome = run_retrying(
        &fx,
        source,
        0,
        Arc::new(RecordedPause::default()),
        CancelToken::new(),
    );
    assert_eq!(outcome.exit_reason, ExitReason::Usage);
    assert_eq!(
        RunTermination::after_outcome(&outcome),
        Some(RunTermination::UsageError {
            message: CAUSE.to_owned(),
        })
    );
}

/// Story 289 — catches: an Invalid reply's raw journal body bypasses
/// the provider's host-safe cause and reaches CLI stderr / ACP.
#[test]
fn usage_http_error_does_not_publish_the_unparsed_body_to_hosts() {
    let trace = GenerationTrace::default();
    let source = Arc::new(ScriptedGenerationSource::new([Ok(profile(
                "openai/main",
                false,
                vec![
                    AiEvent::Error {
                        message: "the provider returned HTTP 400: proxy debug Authorization: Bearer private-token /private/request.log".to_owned(),
                        kind: ErrorKind::Invalid,
                    },
                    AiEvent::ProviderFailure {
                        cause: "the provider returned HTTP 400".to_owned(),
                        retry_after: None,
                        capacity: false,
                    },
                    AiEvent::Stop(StopReason::Error),
                ],
                &trace,
                Some(1_024),
            ))]));
    let fx = Fixture::new(vec![]);
    let outcome = run_retrying(
        &fx,
        source,
        0,
        Arc::new(RecordedPause::default()),
        CancelToken::new(),
    );
    assert_eq!(outcome.exit_reason, ExitReason::Usage);
    assert_eq!(
        RunTermination::after_outcome(&outcome),
        Some(RunTermination::UsageError {
            message: "the provider returned HTTP 400".to_owned(),
        }),
        "raw provider body must stay in the journal, not the host termination"
    );
}

const OVERLOADED: &str = "Our servers are currently overloaded. Please try again later.";

/// The live failure's shape: an answered stream whose only content is
/// a provider error event.
fn overloaded(retry_after: Option<std::time::Duration>) -> Vec<AiEvent> {
    vec![
        AiEvent::DeliveryObserved(DeliveryCertainty::PossiblySent),
        AiEvent::Error {
            message: OVERLOADED.to_owned(),
            kind: ErrorKind::Transient,
        },
        AiEvent::ProviderFailure {
            cause: OVERLOADED.to_owned(),
            retry_after,
            capacity: true,
        },
        AiEvent::Stop(StopReason::Error),
    ]
}

fn retries(fx: &Fixture) -> Vec<(u32, u32, u64, String)> {
    fx.sink
        .events()
        .into_iter()
        .filter_map(|event| match event {
            PublicEvent::ProviderRetry {
                attempt,
                limit,
                delay_ms,
                cause,
                ..
            } => Some((attempt, limit, delay_ms, cause)),
            _ => None,
        })
        .collect()
}

/// Story 288-f994 — catches: a possibly-sent transient failure that
/// showed nothing is never retried, and six immediate retries all
/// land on a provider that is still overloaded.
#[test]
fn a_transient_failure_that_showed_nothing_retries_six_times_with_backoff_then_settles_known() {
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new((0..7).map(|_| {
            Ok(profile(
                "ollama/primary-model",
                false,
                overloaded(None),
                &trace,
                Some(1_024),
            ))
        }))
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let pause = Arc::new(RecordedPause::default());
    let outcome = run_retrying(&fx, source, 6, pause.clone(), CancelToken::new());

    assert_eq!(
        trace.requests.lock().unwrap().len(),
        7,
        "one attempt plus six retries"
    );
    // Story 855-9071: the provider reported this refusal, so it
    // waits the capacity steps, then the last step.
    let capacity_waits = [60, 120, 300, 300, 300, 300];
    assert_eq!(
        *pause.delays.lock().unwrap(),
        capacity_waits.map(std::time::Duration::from_secs),
        "capacity backoff between attempts"
    );
    assert_eq!(
        retries(&fx),
        (1..=6)
            .zip(capacity_waits)
            .map(|(n, seconds)| (n, 6, seconds * 1_000, OVERLOADED.to_owned()))
            .collect::<Vec<_>>(),
        "every retry is announced with its counter, wait and cause"
    );
    assert_eq!(outcome.exit_reason, ExitReason::Provider);
    assert_eq!(
        outcome.provider_failure,
        Some(ego_core::turn::ProviderFailure {
            cause: OVERLOADED.to_owned(),
        })
    );
    assert_eq!(
        RunTermination::after_outcome(&outcome),
        Some(RunTermination::Provider {
            message: OVERLOADED.to_owned()
        }),
        "an exhausted plan is a known failure, named once"
    );
}

/// Story 415-0490 — catches: the interactive retry budget settles
/// known failure before a provider that recovers after 63 seconds.
#[test]
fn outage_415_recovers_after_the_interactive_retry_budget() {
    let trace = GenerationTrace::default();
    // Seven failures consume the initial attempt plus six retries.
    // RecordedPause advances the backoff without wall-clock sleeps;
    // the eighth request represents connectivity returning after the budget.
    let mut profiles = (0..7)
        .map(|_| {
            Ok(profile(
                "ollama/primary-model",
                false,
                overloaded(None),
                &trace,
                Some(1_024),
            ))
        })
        .collect::<Vec<_>>();
    profiles.push(Ok(profile(
        "ollama/primary-model",
        false,
        vec![
            AiEvent::TextDelta {
                text: "recovered".to_owned(),
            },
            AiEvent::Stop(StopReason::Stop),
        ],
        &trace,
        Some(1_024),
    )));
    let source = Arc::new(ScriptedGenerationSource::new(profiles).with_trace(trace.clone()));
    let fx = Fixture::new(vec![]);
    let pause = Arc::new(RecordedPause::default());
    let (_, mut control) = ego_core::turn::interactive_control();
    let outcome = run_retrying_controlled(
        &fx,
        source,
        6,
        pause.clone(),
        CancelToken::new(),
        Some(&mut control),
        Some(ego_core::turn::PROVIDER_RECOVERY_HORIZON),
    );
    assert!(
        outcome.ok,
        "the pending turn must recover without another human prompt"
    );
    assert_eq!(trace.requests.lock().unwrap().len(), 8);
    // catches: a countdown inventing retrying before the real dispatch,
    // or a resumed dispatch remaining labelled as waiting.
    let phases = fx
        .sink
        .events()
        .iter()
        .filter_map(|event| match event {
            PublicEvent::ProviderRetry { attempt, .. } => Some(("waiting", *attempt)),
            PublicEvent::ProviderRetrying { attempt, .. } => Some(("retrying", *attempt)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        phases,
        (1..=7)
            .flat_map(|attempt| [("waiting", attempt), ("retrying", attempt)])
            .collect::<Vec<_>>()
    );
    assert_eq!(
        *pause.delays.lock().unwrap(),
        [60, 120, 300, 300, 300, 300, 300].map(std::time::Duration::from_secs),
        "a capacity refusal keeps the capacity steps inside the horizon"
    );
    assert!(
        fx.sink.events().iter().any(|event| matches!(
            event,
            PublicEvent::ProviderRetry {
                recovery_remaining_ms: Some(_),
                ..
            }
        )),
        "managed recovery must be visible as recovery, not ordinary busy work"
    );
}

/// Story 415-0490 — catches: a recovery wait starts an extra paid
/// request after the monotonic horizon has expired.
#[test]
fn outage_415_recovery_horizon_stops_without_another_attempt() {
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new((0..8).map(|_| {
            Ok(profile(
                "ollama/primary-model",
                false,
                overloaded(None),
                &trace,
                Some(1_024),
            ))
        }))
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let pause = Arc::new(RecordedPause::default());
    let outcome = run_retrying_controlled(
        &fx,
        source,
        0,
        pause.clone(),
        CancelToken::new(),
        None,
        // Story 855-9071: capacity steps of 60 and 120 seconds leave
        // 20 seconds, so the third wait is clamped and ends the horizon.
        Some(std::time::Duration::from_secs(200)),
    );
    assert_eq!(outcome.exit_reason, ExitReason::Provider);
    assert_eq!(trace.requests.lock().unwrap().len(), 3);
    assert_eq!(
        *pause.delays.lock().unwrap(),
        [60, 120, 20].map(std::time::Duration::from_secs)
    );
}

/// Story 415-0490 — catches: recovery bypasses cancellation or
/// replays already observed model output.
#[test]
fn outage_415_recovery_preserves_cancel_and_output_safety() {
    for output in [false, true] {
        let trace = GenerationTrace::default();
        let mut events = overloaded(None);
        if output {
            events.insert(
                0,
                AiEvent::TextDelta {
                    text: "partial".into(),
                },
            );
        }
        let source = Arc::new(
            ScriptedGenerationSource::new([Ok(profile(
                "ollama/primary-model",
                false,
                events,
                &trace,
                Some(1_024),
            ))])
            .with_trace(trace.clone()),
        );
        let fx = Fixture::new(vec![]);
        let cancel = CancelToken::new();
        let pause = Arc::new(RecordedPause {
            cancel_on_wait: Some(cancel.clone()),
            ..Default::default()
        });
        let outcome = run_retrying_controlled(
            &fx,
            source,
            6,
            pause.clone(),
            cancel,
            None,
            Some(ego_core::turn::PROVIDER_RECOVERY_HORIZON),
        );
        assert!(!outcome.ok);
        assert_eq!(trace.requests.lock().unwrap().len(), 1);
        assert_eq!(pause.delays.lock().unwrap().len(), 1);
        assert_eq!(
            outcome.exit_reason,
            ExitReason::Cancelled(ego_core::event::domain::CancelCause::Host)
        );
    }
}

/// Story 415-0490 — catches: force-retry cancels the turn or leaves
/// the provider waiting until its backoff timer expires.
#[test]
fn outage_415_force_retry_releases_backoff_without_cancelling() {
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(profile(
                "ollama/primary-model",
                false,
                overloaded(None),
                &trace,
                Some(1_024),
            )),
            Ok(profile(
                "ollama/primary-model",
                false,
                vec![
                    AiEvent::TextDelta {
                        text: "back".into(),
                    },
                    AiEvent::Stop(StopReason::Stop),
                ],
                &trace,
                Some(1_024),
            )),
        ])
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let (ingress, mut control) = ego_core::turn::interactive_control();
    let pause = Arc::new(RecordedPause {
        force_on_wait: Some(ingress),
        ..Default::default()
    });
    let cancel = CancelToken::new();
    let outcome = run_retrying_controlled(
        &fx,
        source,
        6,
        pause,
        cancel.clone(),
        Some(&mut control),
        None,
    );
    assert!(outcome.ok);
    assert!(
        !cancel.is_cancelled(),
        "forcing a safe retry is not turn cancellation"
    );
    assert_eq!(trace.requests.lock().unwrap().len(), 2);
}

/// Story 855-9071 — catches: the run fails on the first capacity
/// refusal, or retries it after seconds or on another model.
#[test]
fn a_capacity_refusal_retries_the_same_model_after_one_then_two_minutes() {
    let trace = GenerationTrace::default();
    let mut profiles = (0..2)
        .map(|_| {
            Ok(profile(
                "ollama/primary-model",
                false,
                overloaded(None),
                &trace,
                Some(1_024),
            ))
        })
        .collect::<Vec<_>>();
    profiles.push(Ok(profile(
        "ollama/primary-model",
        false,
        vec![
            AiEvent::TextDelta {
                text: "back".to_owned(),
            },
            AiEvent::Stop(StopReason::Stop),
        ],
        &trace,
        Some(1_024),
    )));
    let source = Arc::new(ScriptedGenerationSource::new(profiles).with_trace(trace.clone()));
    let fx = Fixture::new(vec![]);
    let pause = Arc::new(RecordedPause::default());
    let outcome = run_retrying(&fx, source, 3, pause.clone(), CancelToken::new());

    assert!(outcome.ok, "the second retry answered");
    assert_eq!(
        *pause.delays.lock().unwrap(),
        [60, 120].map(std::time::Duration::from_secs)
    );
    assert_eq!(
        trace
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.model.as_str())
            .collect::<Vec<_>>(),
        ["primary-model"; 3],
        "every retry asks the same model"
    );
}

fn capacity_flags(fx: &Fixture) -> Vec<bool> {
    fx.sink
        .events()
        .into_iter()
        .filter_map(|event| match event {
            PublicEvent::ProviderRetry { capacity, .. } => Some(capacity),
            _ => None,
        })
        .collect()
}

/// Story 855-9071 — catches: a capacity refusal reported before the
/// third retry, or a fourth wait the plan does not allow.
#[test]
fn a_capacity_refusal_is_reported_only_after_the_third_retry_fails() {
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new((0..4).map(|_| {
            Ok(profile(
                "ollama/primary-model",
                false,
                overloaded(None),
                &trace,
                Some(1_024),
            ))
        }))
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let pause = Arc::new(RecordedPause::default());
    let outcome = run_retrying(&fx, source, 3, pause.clone(), CancelToken::new());

    assert_eq!(trace.requests.lock().unwrap().len(), 4);
    assert_eq!(
        *pause.delays.lock().unwrap(),
        [60, 120, 300].map(std::time::Duration::from_secs)
    );
    assert_eq!(
        capacity_flags(&fx),
        [true; 3],
        "each wait is announced once"
    );
    assert_eq!(
        RunTermination::after_outcome(&outcome),
        Some(RunTermination::Provider {
            message: OVERLOADED.to_owned()
        })
    );
}

/// Story 855-9071 — catches: the capacity schedule applied to a lost
/// connection, so a network blip waits a minute.
#[test]
fn a_lost_connection_keeps_the_short_backoff() {
    let trace = GenerationTrace::default();
    let lost = || {
        vec![
            AiEvent::DeliveryObserved(DeliveryCertainty::PossiblySent),
            AiEvent::Error {
                message: "the response stream failed".to_owned(),
                kind: ErrorKind::Transient,
            },
            AiEvent::Stop(StopReason::Error),
        ]
    };
    let source = Arc::new(
        ScriptedGenerationSource::new((0..3).map(|_| {
            Ok(profile(
                "ollama/primary-model",
                false,
                lost(),
                &trace,
                Some(1_024),
            ))
        }))
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let pause = Arc::new(RecordedPause::default());
    let outcome = run_retrying(&fx, source, 2, pause.clone(), CancelToken::new());

    assert_eq!(trace.requests.lock().unwrap().len(), 3);
    assert_eq!(
        *pause.delays.lock().unwrap(),
        [1, 2].map(std::time::Duration::from_secs)
    );
    assert_eq!(capacity_flags(&fx), [false; 2]);
    assert!(!outcome.ok);
}

/// Story 288-f994 — catches: a provider-stated `Retry-After` ignored
/// in favour of the local backoff, or obeyed past the ceiling.
/// Story 855-9071: on a capacity refusal the stated wait replaces only
/// a shorter step, and the ceiling is the last capacity step.
#[test]
fn a_retry_waits_for_the_providers_retry_after_and_a_long_one_stops_the_plan() {
    for (stated, waited) in [(3, 60), (200, 200)] {
        let trace = GenerationTrace::default();
        let source = Arc::new(
            ScriptedGenerationSource::new([
                Ok(profile(
                    "ollama/primary-model",
                    false,
                    overloaded(Some(std::time::Duration::from_secs(stated))),
                    &trace,
                    Some(1_024),
                )),
                Ok(profile(
                    "ollama/primary-model",
                    false,
                    vec![
                        AiEvent::TextDelta {
                            text: "back".to_owned(),
                        },
                        AiEvent::Stop(StopReason::Stop),
                    ],
                    &trace,
                    Some(1_024),
                )),
            ])
            .with_trace(trace.clone()),
        );
        let fx = Fixture::new(vec![]);
        let pause = Arc::new(RecordedPause::default());
        let outcome = run_retrying(&fx, source, 6, pause.clone(), CancelToken::new());
        assert!(outcome.ok, "the retried attempt answered");
        assert_eq!(
            *pause.delays.lock().unwrap(),
            [std::time::Duration::from_secs(waited)],
            "Retry-After {stated}s"
        );
        assert_eq!(outcome.provider_failure, None);
    }

    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([Ok(profile(
            "ollama/primary-model",
            false,
            overloaded(Some(std::time::Duration::from_secs(301))),
            &trace,
            Some(1_024),
        ))])
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let pause = Arc::new(RecordedPause::default());
    let outcome = run_retrying(&fx, source, 6, pause.clone(), CancelToken::new());
    assert_eq!(trace.requests.lock().unwrap().len(), 1);
    assert!(pause.delays.lock().unwrap().is_empty());
    assert!(retries(&fx).is_empty());
    assert_eq!(outcome.exit_reason, ExitReason::Provider);
}

/// Story 288-f994 — catches: a retry that shows the user the same
/// text or runs the same tool call twice.
#[test]
fn an_attempt_that_showed_output_before_failing_is_not_retried() {
    let lost = |head: AiEvent, reported: bool| {
        let mut script = vec![
            head,
            AiEvent::DeliveryObserved(DeliveryCertainty::PossiblySent),
            AiEvent::Error {
                message: "the response stream failed".to_owned(),
                kind: ErrorKind::Transient,
            },
        ];
        if reported {
            script.push(AiEvent::ProviderFailure {
                cause: OVERLOADED.to_owned(),
                retry_after: None,
                capacity: true,
            });
        }
        script.push(AiEvent::Stop(StopReason::Error));
        script
    };
    for (head, reported) in [
        (
            AiEvent::TextDelta {
                text: "half an answer".to_owned(),
            },
            false,
        ),
        (
            AiEvent::ReasoningDelta {
                text: "thinking".to_owned(),
            },
            false,
        ),
        (
            AiEvent::ProviderContent {
                state: ReasoningState {
                    connection: None,
                    blob: "unknown server-side effect".into(),
                    dialect: "fixture".into(),
                },
                visible: false,
            },
            false,
        ),
    ] {
        let trace = GenerationTrace::default();
        let source = Arc::new(
            ScriptedGenerationSource::new((0..2).map(|_| {
                Ok(profile(
                    "ollama/primary-model",
                    false,
                    lost(head.clone(), reported),
                    &trace,
                    Some(1_024),
                ))
            }))
            .with_trace(trace.clone()),
        );
        let fx = Fixture::new(vec![]);
        let pause = Arc::new(RecordedPause::default());
        let outcome = run_retrying(&fx, source, 6, pause.clone(), CancelToken::new());
        assert_eq!(trace.requests.lock().unwrap().len(), 2, "{head:?}");
        assert_eq!(pause.delays.lock().unwrap().len(), 1, "{head:?}");
        assert_eq!(retries(&fx).len(), 1, "{head:?}");
        let requests = trace.requests.lock().unwrap();
        assert_continued_history(&requests[0], &requests[1]);
        assert_eq!(outcome.exit_reason, ExitReason::Provider, "{head:?}");
        let failure = outcome
            .provider_failure
            .clone()
            .expect("a provider failure");
        assert_eq!(
            RunTermination::after_outcome(&outcome),
            Some(RunTermination::Provider {
                message: failure.cause
            }),
            "lost output is not an open Ego tool effect: {head:?}"
        );
    }
}

/// Story 288-f994 — catches: a backoff wait the host cannot stop.
#[test]
fn a_retry_wait_is_cancellable_by_the_host() {
    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new((0..2).map(|_| {
            Ok(profile(
                "ollama/primary-model",
                false,
                overloaded(None),
                &trace,
                Some(1_024),
            ))
        }))
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let cancel = CancelToken::new();
    let pause = Arc::new(RecordedPause {
        delays: Mutex::default(),
        cancel_on_wait: Some(cancel.clone()),
        force_on_wait: None,
        virtual_now: Mutex::default(),
    });
    let outcome = run_retrying(&fx, source, 6, pause.clone(), cancel);
    assert_eq!(
        outcome.exit_reason,
        ExitReason::Cancelled(ego_core::event::domain::CancelCause::Host)
    );
    assert_eq!(pause.delays.lock().unwrap().len(), 1, "the wait began");
    assert_eq!(
        trace.requests.lock().unwrap().len(),
        1,
        "no attempt follows a cancelled wait"
    );
}

/// Story 1071-2262: a session resumed on another provider sends its
/// visible history and tool calls, without the foreign opaque state.
#[test]
fn foreign_reasoning_is_dropped_for_the_primary_model() {
    const OPAQUE: &str = "anthropic-thinking-signature";
    let foreign = |text: &str| {
        vec![
            AiEvent::ReasoningState(ReasoningState {
                connection: None,
                blob: OPAQUE.to_owned(),
                dialect: "anthropic-messages".to_owned(),
            }),
            AiEvent::TextDelta {
                text: text.to_owned(),
            },
        ]
    };
    let mut call = foreign("writing now");
    call.extend([
        AiEvent::ToolCall {
            call_id: "call_1".to_owned(),
            name: "fake_write".to_owned(),
            args: r#"{"path":"/ws/a.txt","contents":"x"}"#.to_owned(),
        },
        AiEvent::Stop(StopReason::ToolUse),
    ]);
    let mut done = foreign("written");
    done.push(AiEvent::Stop(StopReason::Stop));
    let config = || TurnConfig {
        cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
        system: None,
        identity: None,
        token_ceiling: None,
        retry: 0,
        fallbacks: Vec::new(),
    };
    let seed_trace = GenerationTrace::default();
    let anthropic = Arc::new(
        ScriptedGenerationSource::new([call, done].map(|script| {
            Ok(profile_with_carryover(
                "anthropic/seed-model",
                script,
                &seed_trace,
                ReasoningCarryover::SameProviderOnly,
                Some("anthropic-messages"),
            ))
        }))
        .with_trace(seed_trace.clone()),
    );
    let fx = Fixture::new(vec![])
        .with_write_tool()
        .with_rules(&["write(**)"], &[]);
    let (_, seeded, state) =
        run_scripted(&fx, SessionState::default(), "seed", anthropic, config());
    assert!(seeded, "the anthropic history was recorded");
    assert!(
        seed_trace.requests.lock().unwrap()[1]
            .messages
            .messages()
            .iter()
            .flat_map(|message| message.content.iter())
            .any(|block| matches!(block, ContentBlock::Reasoning { .. })),
        "state of the model's own dialect is still replayed"
    );

    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([Ok(profile_with_carryover(
            "ollama/primary-model",
            vec![
                AiEvent::TextDelta {
                    text: "resumed".to_owned(),
                },
                AiEvent::Stop(StopReason::Stop),
            ],
            &trace,
            ReasoningCarryover::SameProviderOnly,
            Some("openai-codex-responses"),
        ))])
        .with_trace(trace.clone()),
    );
    let (reason, ok, _) = run_scripted(&fx, state, "continue", source, config());
    assert_eq!(reason, ExitReason::Completed);
    assert!(ok);
    let requests = trace.requests.lock().unwrap();
    let blocks: Vec<_> = requests
        .first()
        .expect("the turn reached the generator")
        .messages
        .messages()
        .iter()
        .flat_map(|message| message.content.iter())
        .collect();
    for kept in ["writing now", "written"] {
        assert!(
            blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::Text { text } if text == kept)),
            "visible text `{kept}` is kept"
        );
    }
    assert!(blocks.iter().any(|block| matches!(
        block,
        ContentBlock::ToolUse { call_id, .. } if call_id == "call_1"
    )));
    assert!(blocks.iter().any(|block| matches!(
        block,
        ContentBlock::ToolResult { call_id, .. } if call_id == "call_1"
    )));
    assert!(
        blocks
            .iter()
            .all(|block| !matches!(block, ContentBlock::Reasoning { .. })),
        "foreign reasoning state is not sent"
    );
}

/// Story 1074-0083: hosted-search provider content minted by one
/// provider reaches another as its visible assistant text only.
#[test]
fn foreign_provider_content_is_reduced_to_its_visible_text() {
    const OPAQUE: &str = "openai-web-search-item";
    let config = || TurnConfig {
        cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
        system: None,
        identity: None,
        token_ceiling: None,
        retry: 0,
        fallbacks: Vec::new(),
    };
    let item = |visible| AiEvent::ProviderContent {
        state: ReasoningState {
            connection: None,
            blob: OPAQUE.to_owned(),
            dialect: "openai-responses".to_owned(),
        },
        visible,
    };
    let seed_trace = GenerationTrace::default();
    let openai = Arc::new(
        ScriptedGenerationSource::new([Ok(profile_with_carryover(
            "openai/seed-model",
            vec![
                AiEvent::WebSearch {
                    call_id: "ws_1".to_owned(),
                    query: "query".to_owned(),
                },
                item(false),
                AiEvent::TextDelta {
                    text: "cited answer".to_owned(),
                },
                item(true),
                AiEvent::Stop(StopReason::Stop),
            ],
            &seed_trace,
            ReasoningCarryover::Unsupported,
            Some("openai-responses"),
        ))])
        .with_trace(seed_trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let (_, seeded, state) = run_scripted(&fx, SessionState::default(), "search", openai, config());
    assert!(seeded, "the openai history was recorded");

    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([Ok(profile_with_carryover(
            "anthropic/primary-model",
            vec![
                AiEvent::TextDelta {
                    text: "resumed".to_owned(),
                },
                AiEvent::Stop(StopReason::Stop),
            ],
            &trace,
            ReasoningCarryover::SameProviderOnly,
            Some("anthropic-messages"),
        ))])
        .with_trace(trace.clone()),
    );
    let (reason, ok, _) = run_scripted(&fx, state, "continue", source, config());
    assert_eq!(reason, ExitReason::Completed);
    assert!(ok);
    let requests = trace.requests.lock().unwrap();
    let blocks: Vec<_> = requests
        .first()
        .expect("the turn reached the generator")
        .messages
        .messages()
        .iter()
        .flat_map(|message| message.content.iter())
        .collect();
    assert!(
        blocks.iter().any(|block| matches!(
            block,
            ContentBlock::Text { text } if text.contains("cited answer")
        )),
        "the visible text of the foreign item is sent: {blocks:?}"
    );
    assert!(
        blocks
            .iter()
            .all(|block| !matches!(block, ContentBlock::ProviderContent { .. })),
        "no foreign provider content is sent"
    );
    assert!(
        !format!("{blocks:?}").contains(OPAQUE),
        "nothing else of the foreign item is sent"
    );
}

/// Story 086: fallback preflight may remove only opaque reasoning
/// state, and must make both the removal and a skipped candidate
/// visible without exposing the state blob.
#[test]
fn fallback_preflight_drops_reasoning_or_typed_skips_without_admission() {
    const OPAQUE: &str = "provider-private-reasoning-signature";
    let fx = Fixture::new(vec![vec![
        AiEvent::ReasoningDelta {
            text: "private thought".to_owned(),
        },
        AiEvent::ReasoningState(ReasoningState {
            connection: None,
            blob: OPAQUE.to_owned(),
            dialect: "primary-dialect".to_owned(),
        }),
        AiEvent::TextDelta {
            text: "ordinary answer".to_owned(),
        },
        AiEvent::Stop(StopReason::Stop),
    ]]);
    let (_, _, state) = run(&fx, SessionState::default(), "seed ordinary content");
    assert!(
        !state.items.is_empty(),
        "the fallback has a durable history"
    );

    let trace = GenerationTrace::default();
    let primary = "ollama/primary-model";
    let fallback = "anthropic/fallback-model";
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(profile_with_carryover(
                primary,
                vec![
                    AiEvent::Error {
                        message: "temporary refusal before write".to_owned(),
                        kind: ErrorKind::Transient,
                    },
                    AiEvent::DeliveryObserved(DeliveryCertainty::DefinitelyUnsent),
                    AiEvent::Stop(StopReason::Error),
                ],
                &trace,
                ReasoningCarryover::Portable,
                None,
            )),
            Ok(profile_with_carryover(
                fallback,
                vec![
                    AiEvent::TextDelta {
                        text: "fallback answer".to_owned(),
                    },
                    AiEvent::Stop(StopReason::Stop),
                ],
                &trace,
                ReasoningCarryover::SameProviderOnly,
                Some("fallback-dialect"),
            )),
        ])
        .with_trace(trace.clone()),
    );
    let (_, ok, _) = run_scripted(
        &fx,
        state,
        "use the fallback",
        source,
        TurnConfig {
            cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
            system: None,
            identity: None,
            token_ceiling: None,
            retry: 0,
            fallbacks: vec![ModelRef(fallback.to_owned())],
        },
    );
    assert!(ok);
    let requests = trace.requests.lock().unwrap();
    let fallback_request = requests
        .iter()
        .find(|request| request.model == "fallback-model")
        .expect("the reasoning-drop fallback reached its generator");
    let blocks: Vec<_> = fallback_request
        .messages
        .messages()
        .iter()
        .flat_map(|message| message.content.iter())
        .collect();
    assert!(blocks.iter().any(|block| matches!(
        block,
        ContentBlock::Text { text } if text == "seed ordinary content"
    )));
    assert!(blocks.iter().any(|block| matches!(
        block,
        ContentBlock::Text { text } if text == "ordinary answer"
    )));
    assert!(
        blocks
            .iter()
            .all(|block| !matches!(block, ContentBlock::Reasoning { .. })),
        "only opaque reasoning state was removed"
    );
    drop(requests);

    let decision = fx
        .store
        .events()
        .into_iter()
        .find_map(|event| match event.kind {
            EventKind::FallbackDecision {
                candidate,
                decision:
                    ego_core::event::domain::FallbackDecision::ReasoningDropped {
                        dropped_blocks,
                        dialects,
                    },
            } => Some((candidate, dropped_blocks, dialects)),
            _ => None,
        })
        .expect("reasoning removal is durable typed evidence");
    assert_eq!(decision.0.0, fallback);
    assert_eq!(decision.1, 1);
    assert_eq!(decision.2, vec!["primary-dialect".to_owned()]);

    let public = fx
        .sink
        .events()
        .into_iter()
        .find(|event| matches!(event, PublicEvent::FallbackDecision { .. }))
        .expect("reasoning removal is visible to the public projection");
    let public_json = serde_json::to_value(public).expect("public event is serialisable");
    let public_text = public_json.to_string();
    assert!(public_text.contains(fallback));
    assert!(public_text.contains("primary-dialect"));
    assert!(public_text.contains("1"));
    assert!(!public_text.contains(OPAQUE));

    // A non-reasoning gap is skipped before the gate and generator.
    let trace = GenerationTrace::default();
    let mut incapable = profile_with_settings(
        "openai/too-small",
        vec![],
        &trace,
        Some(1_024),
        Some(8_192),
        ThinkingLevel::Off,
        false,
    );
    incapable.capabilities.max_tools = Some(0);
    let source = Arc::new(
        ScriptedGenerationSource::new([
            Ok(profile(
                primary,
                false,
                vec![
                    AiEvent::Error {
                        message: "temporary refusal before write".to_owned(),
                        kind: ErrorKind::Transient,
                    },
                    AiEvent::DeliveryObserved(DeliveryCertainty::DefinitelyUnsent),
                    AiEvent::Stop(StopReason::Error),
                ],
                &trace,
                Some(1_024),
            )),
            Ok(incapable),
        ])
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]).with_read_tool();
    let (_, _, _) = run_scripted(
        &fx,
        SessionState::default(),
        "skip the candidate",
        source,
        TurnConfig {
            cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
            system: None,
            identity: None,
            token_ceiling: None,
            retry: 0,
            fallbacks: vec![ModelRef("openai/too-small".to_owned())],
        },
    );
    assert_eq!(trace.requests.lock().unwrap().len(), 1);
    assert_eq!(
        fx.sink
            .events()
            .iter()
            .filter(|event| matches!(event, PublicEvent::MeteringSelected { .. }))
            .count(),
        1,
        "a skipped candidate never reaches reservation admission"
    );
    let skipped = fx
        .store
        .events()
        .into_iter()
        .find_map(|event| match event.kind {
            EventKind::FallbackDecision {
                candidate,
                decision: ego_core::event::domain::FallbackDecision::Skipped { gaps },
            } => Some((candidate, gaps)),
            _ => None,
        })
        .expect("the incapable candidate is durably skipped");
    assert_eq!(skipped.0.0, "openai/too-small");
    assert!(
        skipped
            .1
            .iter()
            .any(|gap| matches!(gap, CapabilityGap::TooManyTools { .. }))
    );
}

/// Story 086: accounting names definitely-unsent missing usage as
/// known zero, while possible delivery remains unknown. A reopened
/// journal interrupts inherited attempts before accepting a new prompt.
#[test]
fn missing_usage_is_attributed_and_crashed_attempt_is_settled_before_prompt() {
    let run_case = |certainty| {
        let trace = GenerationTrace::default();
        let source = Arc::new(
            ScriptedGenerationSource::new([Ok(profile(
                "ollama/accounting-model",
                false,
                vec![
                    AiEvent::DeliveryObserved(certainty),
                    AiEvent::Stop(StopReason::Error),
                ],
                &trace,
                Some(1_024),
            ))])
            .with_trace(trace.clone()),
        );
        let fx = Fixture::new(vec![]);
        let (_, _, _) = run_scripted(
            &fx,
            SessionState::default(),
            "account missing usage",
            source,
            TurnConfig {
                cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks: Vec::new(),
            },
        );
        let usage = fx
            .store
            .events()
            .into_iter()
            .find_map(|event| match event.kind {
                EventKind::UsageUpdated {
                    usage, cost_delta, ..
                } => Some((usage, cost_delta)),
                _ => None,
            })
            .expect("every settled attempt contributes accounting");
        (fx, usage)
    };

    let (_, usage) = run_case(DeliveryCertainty::DefinitelyUnsent);
    assert_eq!(usage.0, Usage::IDENTITY);
    assert!(matches!(
        usage.1,
        CostDelta::Known {
            amount,
            attribution: CostAttribution::DefinitelyUnsent,
            fx: None,
        } if amount == usd("0")
    ));

    let (_, usage) = run_case(DeliveryCertainty::PossiblySent);
    assert_eq!(usage.0, Usage::IDENTITY);
    assert!(matches!(usage.1, CostDelta::Unknown(_)));

    let attempt = AttemptRef::first(ego_core::event::id::GenerationId::new());
    let turn_id = TurnId::new();
    let mut seq = Seq::ZERO;
    let seeded = DomainEvent {
        env: Envelope {
            seq: seq.next(),
            id: EventId::new(),
            turn: turn_id,
            item: None,
            parent: None,
            ts: Timestamp::from_millis(1_787_000_000_000),
            producer: Producer::Main,
        },
        kind: EventKind::GenerationStarted {
            profile: None,
            attempt,
            role: ego_core::generation_model_source::GenerationRole::Main,
            cache: None,
            snapshot: None,
        },
    };
    let mut state = SessionState::default();
    state.apply(&seeded);
    assert_eq!(state.live_attempts.len(), 1);

    let trace = GenerationTrace::default();
    let source = Arc::new(
        ScriptedGenerationSource::new([Ok(profile(
            "ollama/never-reached",
            false,
            vec![AiEvent::Stop(StopReason::Stop)],
            &trace,
            Some(1_024),
        ))])
        .with_trace(trace.clone()),
    );
    let fx = Fixture::new(vec![]);
    let _ = run_scripted(
        &fx,
        state,
        "new request after interruption",
        source,
        TurnConfig {
            cache: Some(ego_core::generator::capabilities::CacheRetention::Short),
            system: None,
            identity: None,
            token_ceiling: None,
            retry: 0,
            fallbacks: Vec::new(),
        },
    );
    assert_eq!(trace.requests.lock().unwrap().len(), 1);
    let events = fx.store.events();
    let settled = events
        .iter()
        .position(|event| {
            matches!(event.kind,
                EventKind::AttemptSettled { attempt: owner, .. } if owner == attempt)
        })
        .unwrap();
    let prompt = events
        .iter()
        .position(|event| matches!(event.kind, EventKind::UserPrompt { .. }))
        .unwrap();
    assert!(settled < prompt);
}

// Catches a default cache preference becoming an explicit control before
// dispatch, or explicit controls being silently clamped to model facts.
#[test]
fn cache_less_default_reaches_generation_without_explicit_cache_controls() {
    for (raw, declared, expected) in [
        ("", CacheRetention::None, CacheRetention::None),
        ("", CacheRetention::Short, CacheRetention::Short),
        ("", CacheRetention::Long, CacheRetention::Short),
        (
            "cache = \"short\"",
            CacheRetention::None,
            CacheRetention::Short,
        ),
        (
            "cache = \"long\"",
            CacheRetention::None,
            CacheRetention::Long,
        ),
        (
            "cache = \"none\"",
            CacheRetention::Long,
            CacheRetention::None,
        ),
    ] {
        let effective = ego_core::config::resolve(
            &[ConfigLayer::parse(Source::User, raw).unwrap()],
            Trust::Trusted,
            None,
        )
        .unwrap();
        let fx = Fixture::new(vec![]);
        let trace = GenerationTrace::default();
        let mut candidate = profile(
            "fixture/model",
            false,
            vec![
                AiEvent::TextDelta {
                    text: "reached the generator".into(),
                },
                AiEvent::Stop(StopReason::Stop),
            ],
            &trace,
            None,
        );
        candidate.capabilities.cache = declared;
        let source = Arc::new(ScriptedGenerationSource::new([Ok(candidate)]));
        let (exit, ok, _) = run_scripted(
            &fx,
            SessionState::default(),
            "hello",
            source,
            TurnConfig {
                cache: effective.configured_cache(),
                system: None,
                identity: None,
                token_ceiling: None,
                retry: 0,
                fallbacks: Vec::new(),
            },
        );
        assert!(ok, "{raw:?}/{declared:?}: {exit:?}");
        let requests = trace.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].cache.as_ref().unwrap().retention,
            expected,
            "{raw:?}/{declared:?}"
        );
    }
}
