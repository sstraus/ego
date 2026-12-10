use super::*;
use ego_core::generation_model_source::{
    GenerationModelError, GenerationModelRequest, GenerationModelSource, GenerationProfile,
};

include!("../common/foreground_child_lifecycle.rs");

const TASK_SECRET: &str = "task-secret-274-unique";

fn call(id: &str, name: &str, args: serde_json::Value) -> AiEvent {
    AiEvent::ToolCall {
        call_id: id.into(),
        name: name.into(),
        args: args.to_string(),
    }
}

fn run_tasks<G: Generator + 'static>(
    fx: &Fixture,
    generator: &Arc<G>,
    cancel: CancelToken,
    ceiling: Option<u64>,
) -> (ExitReason, SessionState) {
    run_named_tasks(fx, generator, cancel, ceiling, Vec::new())
}

fn run_named_tasks<G: Generator + 'static>(
    fx: &Fixture,
    generator: &Arc<G>,
    cancel: CancelToken,
    ceiling: Option<u64>,
    agents: Vec<ego_core::turn::NamedAgent>,
) -> (ExitReason, SessionState) {
    run_named_tasks_with_roots(fx, generator, cancel, ceiling, agents, Vec::new())
}

struct RootedTaskPolicy {
    owner: Arc<FixedPolicySource>,
    roots: Vec<ego_core::permit::ProfileRoot>,
}
impl GenerationPolicySource for RootedTaskPolicy {
    fn current(&self) -> Result<Arc<PolicyEngine>, String> {
        Ok(self.capture()?.policy())
    }
    fn capture(&self) -> Result<GenerationPolicyCapture, String> {
        GenerationPolicyCapture::with_profile_roots(
            CanonPath::new("/ws"),
            self.roots.clone(),
            self.owner.mode,
            self.owner.permissions.clone(),
            self.owner.human.clone(),
        )
        .map_err(|error| error.to_string())
    }
    fn restore(
        &self,
        snapshot: Arc<GenerationPolicySnapshot>,
    ) -> Result<GenerationPolicyCapture, String> {
        self.owner.restore(snapshot)
    }
}

fn run_named_tasks_with_roots<G: Generator + 'static>(
    fx: &Fixture,
    generator: &Arc<G>,
    cancel: CancelToken,
    ceiling: Option<u64>,
    agents: Vec<ego_core::turn::NamedAgent>,
    roots: Vec<ego_core::permit::ProfileRoot>,
) -> (ExitReason, SessionState) {
    run_task_host_case(
        fx,
        generator,
        cancel,
        ceiling,
        agents,
        roots,
        TaskHost::default(),
    )
}

#[derive(Default)]
struct TaskHost {
    background: Option<Arc<dyn ego_core::turn::BackgroundTaskPort>>,
    prior_snapshot: Option<ego_core::session::PromptSnapshot>,
    fork_from_snapshot: bool,
    refresh: bool,
    child_defaults: ego_core::turn::ChildDefaults,
    goal: Option<String>,
    catalogue: Option<ego_core::model_catalogue::ModelCatalogue>,
    effort_support: Option<ReasoningEffortSupport>,
    orchestration_guidance: bool,
    worker: bool,
    pause: Option<PauseToken>,
}

struct CatalogueSource {
    owner: Arc<dyn GenerationModelSource>,
    metadata: ego_core::model_catalogue::ModelCatalogue,
}
impl GenerationModelSource for CatalogueSource {
    fn catalogue(&self) -> Result<ego_core::model_catalogue::ModelCatalogue, String> {
        Ok(self.metadata.clone())
    }
    fn resolve(
        &self,
        request: GenerationModelRequest,
    ) -> BoxFuture<'_, Result<GenerationProfile, GenerationModelError>> {
        self.owner.resolve(request)
    }
}

fn run_task_host_case<G: Generator + 'static>(
    fx: &Fixture,
    generator: &Arc<G>,
    cancel: CancelToken,
    ceiling: Option<u64>,
    agents: Vec<ego_core::turn::NamedAgent>,
    roots: Vec<ego_core::permit::ProfileRoot>,
    host: TaskHost,
) -> (ExitReason, SessionState) {
    let mut registry: Vec<_> = fx
        .registry
        .iter()
        .cloned()
        .map(RegisteredTool::Effect)
        .collect();
    if !host.worker {
        registry.push(RegisteredTool::Task);
    }
    registry.push(RegisteredTool::Plan);
    registry.push(RegisteredTool::ModelCatalogue);
    let tools = Tools::from_registry(
        &registry,
        ToolEffectPorts::new(
            &fx.fs,
            fx.process.as_ref(),
            &fx.evidence,
            Arc::new(NoResolver),
            Arc::new(NoHop),
            Arc::new(NoDuplex),
        )
        .with_cancel(cancel.clone())
        .with_secret_values(ego_core::secrets::SecretValues::new([TASK_SECRET
            .as_bytes()
            .to_vec()])),
        CanonPath::new("/ws"),
    );
    let tools = tools
        .with_named_agents(agents)
        .with_child_defaults(host.child_defaults.clone());
    let mut settings = config();
    settings.parallel_tool_calls = true;
    if let Some(support) = host.effort_support {
        settings.reasoning_efforts = support;
    }
    let mut runtime = model_with(
        generator,
        &mut fx.gate.borrow_mut(),
        metering(),
        Some(rates()),
        ceiling,
        settings,
    );
    if let Some(metadata) = host.catalogue {
        runtime.source = Arc::new(CatalogueSource {
            owner: runtime.source,
            metadata,
        });
    }
    runtime.policy_source = Arc::new(RootedTaskPolicy {
        owner: fx.policy_source.clone(),
        roots,
    });
    runtime.config.identity = Some(ego_core::turn::AgentIdentity {
        version: "test".into(),
        sandbox: Confinement::Workspace,
        offline: true,
        host: None,
        background_completion_wakes: false,
        config_notes: Vec::new(),
    });
    let mut initial = SessionState::default();
    initial.prompt_snapshot = host.prior_snapshot;
    if host.fork_from_snapshot {
        let fork = ego_core::session::PreparedFork::new(
            SessionId::new(),
            &initial,
            Timestamp::from_millis(1_787_000_000_000),
        )
        .unwrap();
        initial = SessionState::replay(fork.seed().events().cloned());
    }
    let mut loop_ = CoreTurnLoop::new(
        session(initial, &fx.store, &fx.clock, &fx.sink, cancel),
        runtime,
        tools,
    )
    .unwrap();
    if let Some(pause) = host.pause {
        loop_ = loop_.with_pause_token(pause);
    }
    if host.worker {
        loop_ = loop_.with_internal_child_role();
    } else if host.orchestration_guidance {
        loop_ = loop_.with_orchestration_guidance();
    }
    if host.refresh {
        loop_ = loop_.with_prompt_refresh();
    }
    if let Some(port) = host.background {
        loop_ = loop_.with_background_task_port(port);
    }
    if host.goal.is_some() {
        loop_ = loop_.with_goal(host.goal, 1);
    }
    let outcome = block_on(loop_.run("parent")).unwrap();
    (outcome.exit_reason, loop_.into_state().unwrap())
}

#[test]
fn model_catalogue_tool_preserves_empty_providers_unknown_efforts_and_pages() {
    // Catches: listing invents availability, loses empty providers or repeats a page.
    use ego_core::generator::capabilities::ReasoningEffortSupport;
    use ego_core::model_catalogue::{CatalogueModel, CatalogueProvider, ModelCatalogue};
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call("catalogue1", "model_catalogue", json!({"limit":1})),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            call(
                "catalogue2",
                "model_catalogue",
                json!({"offset":1,"limit":1}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let metadata = ModelCatalogue {
        accounts: vec![],
        snapshot: "fixture-snapshot".into(),
        effort_ceiling: None,
        providers: vec![
            CatalogueProvider {
                id: "empty".into(),
                configured: Some(true),
            },
            CatalogueProvider {
                id: "test".into(),
                configured: Some(true),
            },
        ],
        models: ["test/first", "test/second"]
            .into_iter()
            .map(|id| CatalogueModel {
                purpose: None,
                id: id.into(),
                efforts: ReasoningEffortSupport::Unknown,
                selection_allowed: true,
                availability: "unknown".into(),
                freshness: "cached".into(),
                provenance: "provider:test".into(),
            })
            .collect(),
    };
    let (exit, state) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            catalogue: Some(metadata),
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    let mut pages: Vec<serde_json::Value> = state
        .items
        .values()
        .filter(|item| item.tool_name.as_deref() == Some("model_catalogue"))
        .map(|item| serde_json::from_str(&tool_result_text(item)).unwrap())
        .collect();
    pages.sort_by_key(|page| page["models"][0]["id"].as_str().unwrap().to_owned());
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0]["providers"][0]["id"], "empty");
    assert_eq!(pages[0]["models"][0]["id"], "test/first");
    assert_eq!(pages[0]["models"][0]["availability"], "unknown");
    assert_eq!(pages[0]["models"][0]["efforts"], "unknown");
    assert_eq!(pages[0]["next_offset"], 1);
    assert_eq!(pages[1]["models"][0]["id"], "test/second");
    assert!(pages[1]["next_offset"].is_null());
    assert_eq!(pages[0]["current"]["model"], generator.calls()[0].model);
    assert_eq!(
        pages[0]["current"]["effort"],
        serde_json::to_value(generator.calls()[0].thinking).unwrap()
    );
}

#[test]
fn model_catalogue_tool_rejects_invalid_input_without_returning_inventory() {
    // Catches: malformed calls, ignored unknown fields, numeric coercion or
    // missing range/provider validation produce a successful catalogue page.
    let cases = [
        ("malformed", "{", "not JSON"),
        ("unknown_field", r#"{"refresh":true}"#, "unknown field"),
        ("negative_offset", r#"{"offset":-1}"#, "invalid value"),
        ("fractional_offset", r#"{"offset":0.5}"#, "invalid type"),
        ("string_limit", r#"{"limit":"1"}"#, "invalid type"),
        ("zero_limit", r#"{"limit":0}"#, "between 1 and 32"),
        ("excess_limit", r#"{"limit":33}"#, "between 1 and 32"),
        (
            "unknown_provider",
            r#"{"provider":"missing"}"#,
            "unknown catalogue provider `missing`",
        ),
    ];
    let fx = Fixture::new(vec![]);
    let mut calls: Vec<_> = cases
        .iter()
        .map(|(id, args, _)| AiEvent::ToolCall {
            call_id: (*id).into(),
            name: "model_catalogue".into(),
            args: (*args).into(),
        })
        .collect();
    calls.push(AiEvent::Stop(StopReason::ToolUse));
    let generator = Arc::new(FakeGenerator::new([
        calls,
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (exit, state) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            catalogue: Some(ego_core::model_catalogue::ModelCatalogue {
                accounts: vec![],
                snapshot: "invalid-input-snapshot".into(),
                providers: vec![],
                models: vec![],
                effort_ceiling: None,
            }),
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    let mut failures = Vec::new();
    for (id, _, expected) in cases {
        let Some(item) = state.items.values().find(|item| {
            item.tool_name.as_deref() == Some("model_catalogue")
                && item.call_id.as_deref() == Some(id)
        }) else {
            failures.push(format!("{id}: missing tool result"));
            continue;
        };
        let text = tool_result_text(item);
        if item.ok != Some(false) || !text.contains(expected) {
            failures.push(format!("{id}: ok={:?}, result={text:?}", item.ok));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[derive(Default)]
struct RecordingBackgroundPort(Mutex<Vec<ego_core::turn::BackgroundTaskLaunch>>);
impl ego_core::turn::BackgroundTaskPort for RecordingBackgroundPort {
    fn launch_task(
        &self,
        task: ego_core::turn::BackgroundTaskLaunch,
    ) -> BoxFuture<'_, Result<(), String>> {
        self.0.lock().unwrap().push(task);
        Box::pin(std::future::ready(Ok(())))
    }
    fn refresh_tasks(&self, _: SessionState) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

#[test]
fn pause_before_task_batch_does_not_launch_a_background_child() {
    // Catches: the task prepass bypasses the stop check for ordinary tools.
    let fx = Fixture::new(vec![]);
    let pause = PauseToken::new();
    let generator = Arc::new(SignallingGenerator {
        events: Mutex::new(vec![
            call(
                "held",
                "task",
                json!({"name":"audit", "prompt":"check", "background":true}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ]),
        after: 2,
        signal: pauses(&pause, request_id(7)),
    });
    let port = Arc::new(RecordingBackgroundPort::default());
    let (exit, state) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            background: Some(port.clone()),
            pause: Some(pause),
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Paused);
    assert!(port.0.lock().unwrap().is_empty());
    let task = state
        .items
        .values()
        .find(|item| item.kind == ItemKind::ToolCall)
        .unwrap();
    assert_eq!(task.ok, Some(false));
    assert_eq!(tool_result_text(task), "interrupted: not run");
}

#[test]
fn background_task_call_selection_captures_each_override_and_default() {
    // Catches: background dispatch silently ignores task model/effort or drops defaults.
    for (model, effort) in [
        (Some("other/child"), Some("low")),
        (Some("test/child"), None),
        (None, Some("high")),
        (None, None),
    ] {
        let fx = Fixture::new(vec![]);
        let mut args = json!({"name":"audit","prompt":"Inspect","background":true});
        if let Some(model) = model {
            args["model"] = json!(model);
        }
        if let Some(effort) = effort {
            args["effort"] = json!(effort);
        }
        let generator = Arc::new(FakeGenerator::new([
            vec![call("bg", "task", args), AiEvent::Stop(StopReason::ToolUse)],
            vec![AiEvent::Stop(StopReason::Stop)],
        ]));
        let port = Arc::new(RecordingBackgroundPort::default());
        let (exit, _) = run_task_host_case(
            &fx,
            &generator,
            CancelToken::new(),
            None,
            vec![],
            vec![],
            TaskHost {
                background: Some(port.clone()),
                child_defaults: ego_core::turn::ChildDefaults {
                    model: Some(ModelRef("test/default".into())),
                    effort: Some(ThinkingLevel::Medium),
                },
                ..TaskHost::default()
            },
        );
        assert_eq!(exit, ExitReason::Completed);
        let launches = port.0.lock().unwrap();
        assert_eq!(
            launches[0].model.as_ref().unwrap().0,
            model.unwrap_or("test/default")
        );
        assert_eq!(
            launches[0].effort.unwrap().as_str(),
            effort.unwrap_or("medium")
        );
        assert_eq!(generator.calls()[1].model, "test-model");
        assert_eq!(generator.calls()[1].thinking, ThinkingLevel::Off);
    }
}

#[test]
fn first_task_request_launches_once_without_regeneration() {
    // Catches: discarding the only launch request or briefing the root too late.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "first",
                "task",
                json!({"name":"audit", "prompt":"You are my worker. Check the cache and return evidence and blockers to me.", "background":true}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let port = Arc::new(RecordingBackgroundPort::default());
    let (exit, state) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            background: Some(port.clone()),
            orchestration_guidance: true,
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    let launches = port.0.lock().unwrap();
    assert_eq!(
        launches.len(),
        1,
        "the first tool call must launch exactly once"
    );
    assert!(
        launches[0]
            .prompt
            .contains("return evidence and blockers to me")
    );
    let calls = generator.calls();
    assert_eq!(calls.len(), 2);
    let role = "You are coordinating delegated work for this session.";
    let rendered = calls
        .iter()
        .map(|request| serde_json::to_string(request).unwrap())
        .collect::<Vec<_>>();
    for request in rendered {
        assert_eq!(request.matches(role).count(), 1);
    }
    let result = state
        .items
        .values()
        .find(|item| item.call_id.as_deref() == Some("first"))
        .unwrap();
    assert_eq!(result.ok, Some(true));
}

#[test]
fn a_resumed_root_does_not_hold_its_second_delegation_again() {
    // Catches: forgetting the delivered role on reload and repeatedly
    // discarding real worker launches in the same session.
    let fx = Fixture::new(vec![]);
    let first = Arc::new(FakeGenerator::new([
        vec![
            call(
                "first",
                "task",
                json!({"name":"one","prompt":"Inspect","background":true}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (_, state) = run_task_host_case(
        &fx,
        &first,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            orchestration_guidance: true,
            ..TaskHost::default()
        },
    );
    let snapshot = state
        .prompt_snapshot
        .expect("new model request recorded its role snapshot");
    for refresh in [false, true] {
        // Catches: instruction refresh dropping the durable role or
        // appending it twice before a resumed delegation.
        let resumed_fx = Fixture::new(vec![]);
        let port = Arc::new(RecordingBackgroundPort::default());
        let resumed = Arc::new(FakeGenerator::new([
            vec![
                call(
                    "second",
                    "task",
                    json!({"name":"two","prompt":"You are my worker. Return evidence.","background":true}),
                ),
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![AiEvent::Stop(StopReason::Stop)],
        ]));
        let (exit, _) = run_task_host_case(
            &resumed_fx,
            &resumed,
            CancelToken::new(),
            None,
            vec![],
            vec![],
            TaskHost {
                orchestration_guidance: true,
                background: Some(port.clone()),
                prior_snapshot: Some(snapshot.clone()),
                refresh,
                ..TaskHost::default()
            },
        );
        assert_eq!(exit, ExitReason::Completed, "refresh={refresh}");
        assert_eq!(resumed.calls().len(), 2, "the next task is not held again");
        assert_eq!(port.0.lock().unwrap().len(), 1);
        assert_eq!(
            serde_json::to_string(&resumed.calls()[0])
                .unwrap()
                .matches("You are coordinating delegated work for this session.")
                .count(),
            1
        );
    }
}

#[test]
fn new_forked_root_keeps_the_delivered_parent_role_bytes() {
    // Catches: a fork rewriting the inherited developer item, which
    // changes the provider cache key and loses the source prefix.
    let leading = |request: &GenRequest| {
        request
            .messages
            .messages()
            .iter()
            .take_while(|message| message.role == Role::System)
            .cloned()
            .collect::<Vec<_>>()
    };
    let parent_fx = Fixture::new(vec![]);
    let parent = Arc::new(FakeGenerator::new([
        vec![
            call(
                "parent-first",
                "task",
                json!({"name":"inspect","prompt":"Check"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (_, state) = run_task_host_case(
        &parent_fx,
        &parent,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            orchestration_guidance: true,
            ..TaskHost::default()
        },
    );
    let fork_fx = Fixture::new(vec![]);
    let port = Arc::new(RecordingBackgroundPort::default());
    let child_root = Arc::new(FakeGenerator::new([
        vec![
            call(
                "fork-first",
                "task",
                json!({"name":"inspect","prompt":"You are my worker. Return evidence.","background":true}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (exit, _) = run_task_host_case(
        &fork_fx,
        &child_root,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            background: Some(port.clone()),
            prior_snapshot: state.prompt_snapshot,
            fork_from_snapshot: true,
            orchestration_guidance: true,
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    let source = parent.calls();
    let requests = child_root.calls();
    assert_eq!(requests.len(), 2);
    let role = "You are coordinating delegated work for this session.";
    let inherited = leading(source.last().unwrap());
    assert!(
        inherited
            .iter()
            .any(|message| message_text(message).contains(role)),
        "the source delivered the role before the fork"
    );
    assert_eq!(leading(&requests[0]), inherited);
    // The inherited prefix already briefs the coordinator, so the
    // fork's first launch runs and the prefix does not change again.
    assert_eq!(leading(&requests[1]), inherited);
    assert_eq!(port.0.lock().unwrap().len(), 1);
}

#[test]
fn first_root_request_after_worker_fork_has_only_root_instructions() {
    // Catches: the fork carries conflicting worker and root roles into its first request.
    let worker_role = "You are an ego child agent.";
    let root_role = "You are coordinating delegated work for this session.";
    let worker_fx = Fixture::new(vec![]);
    let worker = Arc::new(FakeGenerator::new([vec![AiEvent::Stop(StopReason::Stop)]]));
    let (exit, worker_state) = run_task_host_case(
        &worker_fx,
        &worker,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            orchestration_guidance: true,
            worker: true,
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    let worker_request = serde_json::to_string(&worker.calls()[0]).unwrap();
    assert!(worker_request.contains(worker_role));
    assert!(!worker_request.contains(root_role));

    let root_fx = Fixture::new(vec![]);
    let root = Arc::new(FakeGenerator::new([vec![AiEvent::Stop(StopReason::Stop)]]));
    let (exit, _) = run_task_host_case(
        &root_fx,
        &root,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            prior_snapshot: Some(worker_state.prompt_snapshot.unwrap()),
            fork_from_snapshot: true,
            orchestration_guidance: true,
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    let first_request = serde_json::to_string(&root.calls()[0]).unwrap();
    assert_eq!(first_request.matches(root_role).count(), 1);
    assert_eq!(
        first_request.matches(worker_role).count(),
        0,
        "worker instructions leaked into the first root request"
    );
}

struct CapturedSpawnTool(&'static str);
impl ego_core::permit::Tool for CapturedSpawnTool {
    fn descriptor(&self) -> ego_core::permit::ToolDescriptor {
        ego_core::permit::ToolDescriptor {
            name: self.0.into(),
            description: "Captured MCP worker action".into(),
            schema: serde_json::from_value(json!({"type":"object"})).unwrap(),
        }
    }
    fn prepare(
        &self,
        params: serde_json::Value,
        _: &PrepareCtx<'_>,
    ) -> Result<PreparedCall, ToolError> {
        use ego_core::mcp::{McpAdmissionFingerprint, McpOperationKind, McpSubject};
        use ego_core::permit::{
            ForeignToolId, ForeignTransportTarget, HttpRoute, HttpScheme, InvocationDigest,
            NetworkTarget,
        };
        let digest = InvocationDigest::parse(&format!("sha256:{:064x}", 1)).unwrap();
        let route = ForeignTransportTarget::http(
            HttpRoute::new(
                HttpScheme::Https,
                NetworkTarget::new("mcp.example", 443).unwrap(),
            )
            .unwrap(),
        );
        PreparedCall::mcp(
            McpSubject::Tool {
                server: "tuic".into(),
                name: self.0.into(),
            },
            McpOperationKind::CallTool,
            vec![(ForeignToolId::new("tuic", self.0).unwrap(), digest)],
            McpAdmissionFingerprint::new("capture", self.0, "schema").unwrap(),
            "profile",
            route,
            &params,
        )
        .map_err(|error| ToolError::InvalidParams(error.to_string()))
    }
    fn execute<'a, 'io>(
        &'a self,
        _: PreparedCall,
        _: &'a dyn GuardedIo<'io>,
    ) -> BoxFuture<'a, Result<ToolExecution, ToolError>>
    where
        'io: 'a,
    {
        panic!("MCP calls without network permission must not execute")
    }
}

struct CapturedInspectionTool;
impl ego_core::permit::Tool for CapturedInspectionTool {
    fn descriptor(&self) -> ego_core::permit::ToolDescriptor {
        CapturedSpawnTool("spawn_status").descriptor()
    }
    fn prepare(
        &self,
        params: serde_json::Value,
        ctx: &PrepareCtx<'_>,
    ) -> Result<PreparedCall, ToolError> {
        CapturedSpawnTool("spawn_status").prepare(params, ctx)
    }
    fn execute<'a, 'io>(
        &'a self,
        _: PreparedCall,
        _: &'a dyn GuardedIo<'io>,
    ) -> BoxFuture<'a, Result<ToolExecution, ToolError>>
    where
        'io: 'a,
    {
        Box::pin(std::future::ready(Ok(ToolExecution::Complete(
            ToolResult::builtin("inspection"),
        ))))
    }
}

#[test]
fn mcp_inspection_with_spawn_in_its_name_is_not_a_worker_launch() {
    // Catches: cancelling a non-launch MCP effect merely because its
    // name contains spawn, including when it has an action field.
    let mut fx = Fixture::new(vec![]);
    fx.registry.push(Arc::new(CapturedInspectionTool));
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "inspect",
                "spawn_status",
                json!({"action":"inspect", "prompt":"status"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (exit, state) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            orchestration_guidance: true,
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::PermissionRequired);
    assert_eq!(
        generator.calls().len(),
        1,
        "inspection reaches normal admission without a held-call regeneration"
    );
    assert!(
        state
            .items
            .values()
            .any(|item| item.call_id.as_deref() == Some("inspect"))
    );
}

#[test]
fn first_mcp_spawn_reaches_normal_permission_admission() {
    // Catches: holding the first spawn instead of applying normal permissions.
    for (name, args) in [
        ("agent", json!({"action":"spawn", "prompt":"Go"})),
        (
            "agent",
            json!({"action":"launch", "idempotency_key":"one", "spawn":{"prompt":"Go"}}),
        ),
        (
            "call_tool",
            json!({"tool_name":"agent", "arguments":{"action":"spawn", "prompt":"Go"}}),
        ),
        (
            "call_tool",
            json!({"tool_name":"agent", "arguments":{"action":"launch", "spawn":{"prompt":"Go"}}}),
        ),
    ] {
        let mut fx = Fixture::new(vec![]);
        fx.registry.push(Arc::new(CapturedSpawnTool(name)));
        let generator = Arc::new(FakeGenerator::new([
            vec![
                call("first", name, args),
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![AiEvent::Stop(StopReason::Stop)],
        ]));
        let (exit, state) = run_task_host_case(
            &fx,
            &generator,
            CancelToken::new(),
            None,
            vec![],
            vec![],
            TaskHost {
                orchestration_guidance: true,
                ..TaskHost::default()
            },
        );
        assert_eq!(exit, ExitReason::PermissionRequired, "{name}");
        let calls = generator.calls();
        assert_eq!(
            calls.len(),
            1,
            "{name}: must reach permission on the first call"
        );
        let brief = serde_json::to_string(&calls[0]).unwrap();
        assert!(brief.contains("You are coordinating delegated work for this session."));
        assert!(brief.contains("explicitly tell that agent it is your worker"));
        assert!(brief.contains("explicit completion criteria"));
        assert!(brief.contains("return channel"));
        assert!(
            brief.contains("concrete recipient"),
            "an unregistered coordinator alias cannot receive a worker report"
        );
        let first = state
            .items
            .values()
            .find(|item| item.call_id.as_deref() == Some("first"))
            .unwrap();
        assert_eq!(
            first.ok,
            Some(false),
            "{name}: the original call was denied"
        );
    }
}

#[test]
fn ordinary_effect_with_spawn_text_is_not_held() {
    // Catches: treating an action string or task data as an MCP
    // worker launch without an admitted MCP effect envelope.
    let fx = Fixture::new(vec![]).with_read_tool();
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "ordinary",
                "read",
                json!({"path":"/ws/spawn-notes", "action":"spawn"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (exit, state) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            orchestration_guidance: true,
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    assert_eq!(generator.calls().len(), 2, "the effect was not held");
    assert!(
        state
            .items
            .values()
            .any(|item| item.call_id.as_deref() == Some("ordinary"))
    );
}

#[test]
fn forked_worker_gets_child_role_without_inheriting_the_root_role() {
    // Catches: a fork retaining its parent's coordinator identity or
    // receiving a named-agent task as if it were privileged role text.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "worker",
                "task",
                json!({"name":"inspect", "prompt":"Check and return blockers to me", "fork":true}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            AiEvent::TextDelta {
                text: "Verified.".into(),
            },
            AiEvent::Stop(StopReason::Stop),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (exit, _) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            orchestration_guidance: true,
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    let requests = generator.calls();
    assert_eq!(requests.len(), 3);
    let parent = serde_json::to_string(&requests[0]).unwrap();
    let child = serde_json::to_string(&requests[1]).unwrap();
    assert!(parent.contains("You are coordinating delegated work for this session."));
    assert!(child.contains("You are an ego child agent."));
    assert!(!child.contains("You are coordinating delegated work for this session."));
    // Catches: inherited host reporting instructions making a task child
    // send a second completion under its parent's external identity.
    let completion = "Return your completion or blocker in your final response";
    assert!(child.contains(completion));
    assert!(child.contains("do not send a duplicate completion through them"));
    assert!(!parent.contains(completion));
}

#[test]
fn background_task_launch_returns_id_without_running_an_ephemeral_child() {
    // Catches: background=true falling through to the foreground child wait path.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "bg",
                "task",
                json!({"name":"long check", "prompt":"Inspect", "background":true}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let port = Arc::new(RecordingBackgroundPort::default());
    let (exit, state) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            background: Some(port.clone()),
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    assert_eq!(generator.calls().len(), 2, "no ephemeral child generation");
    let launches = port.0.lock().unwrap();
    assert_eq!(launches.len(), 1);
    let task = state
        .items
        .values()
        .find(|item| item.tool_name.as_deref() == Some("task"))
        .unwrap();
    assert_eq!(task.ok, Some(true));
    assert!(tool_result_text(task).contains(&launches[0].invocation.to_string()));
}

#[test]
fn recorded_empty_worklist_step_does_not_block_background_research() {
    // Catches: provider-emitted empty optional bindings reject a real background launch.
    let recorded: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/task-plan-step-recorded.json")).unwrap();
    for binding in ["", " \t "] {
        let fx = Fixture::new(vec![]);
        let mut args = recorded["payloads"]["empty"]["args"].clone();
        // Keep the historical recording intact; only the local tool field was renamed.
        args.as_object_mut().unwrap().remove("plan_step");
        args["worklist_step"] = json!(binding);
        let generator = Arc::new(FakeGenerator::new([
            vec![
                call("recorded", "task", args),
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![AiEvent::Stop(StopReason::Stop)],
        ]));
        let port = Arc::new(RecordingBackgroundPort::default());
        let (exit, state) = run_task_host_case(
            &fx,
            &generator,
            CancelToken::new(),
            None,
            vec![],
            vec![],
            TaskHost {
                background: Some(port.clone()),
                ..TaskHost::default()
            },
        );
        assert_eq!(exit, ExitReason::Completed);
        let task = state
            .items
            .values()
            .find(|item| item.tool_name.as_deref() == Some("task"))
            .unwrap();
        assert_eq!(
            task.ok,
            Some(true),
            "{binding:?}: {}",
            tool_result_text(task)
        );
        let launches = port.0.lock().unwrap();
        assert_eq!(launches.len(), 1, "{binding:?}");
        assert!(tool_result_text(task).contains(&launches[0].invocation.to_string()));
        assert_eq!(generator.calls().len(), 2, "no foreground child wait");
        assert!(
            state.plan.steps.is_empty(),
            "unbound tasks do not invent a plan"
        );
        let calls = generator.calls();
        let descriptor = calls[0]
            .tools
            .iter()
            .find(|tool| tool.name == "task")
            .unwrap();
        assert!(
            descriptor.parameters["properties"]["worklist_step"]["description"]
                .as_str()
                .unwrap()
                .contains("Omit or leave empty when unbound")
        );
    }
}

#[test]
fn recorded_unknown_worklist_step_without_a_plan_explains_how_to_retry() {
    // Catches: a placeholder binding is rejected without telling the model to omit it.
    let recorded: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/task-plan-step-recorded.json")).unwrap();
    // The original recording predates the model-facing field rename.
    let mut args = recorded["payloads"]["unknown"]["args"].clone();
    let binding = args.as_object_mut().unwrap().remove("plan_step").unwrap();
    args["worklist_step"] = binding;
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call("recorded", "task", args),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let port = Arc::new(RecordingBackgroundPort::default());
    let (_, state) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            background: Some(port.clone()),
            ..TaskHost::default()
        },
    );
    let task = state
        .items
        .values()
        .find(|item| item.tool_name.as_deref() == Some("task"))
        .unwrap();
    assert_eq!(task.ok, Some(false));
    assert!(tool_result_text(task).contains("no worklist actions are defined; omit worklist_step"));
    assert!(port.0.lock().unwrap().is_empty());
    assert!(state.plan.steps.is_empty());
}

#[test]
fn child_task_keeps_its_own_web_search_count() {
    // Catches (1346-e43c): a child sharing the parent's per-turn
    // web_search count, in either direction: the child starting from
    // the parent's spent searches, or the child's searches using up
    // the parent's turn budget.
    let mut fx = Fixture::new(vec![]);
    fx.registry = vec![ego_tools::tools::selected_web_search()];
    let spent = |searches| {
        AiEvent::Usage(Usage {
            web_search_requests: searches,
            ..Usage::IDENTITY
        })
    };
    let generator = Arc::new(NativeSearchGenerator(FakeGenerator::new([
        vec![
            spent(2),
            call(
                "child",
                "task",
                json!({"name":"research", "prompt":"Search"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        // The child spends a whole budget of its own.
        vec![spent(5), AiEvent::Stop(StopReason::Stop)],
        vec![AiEvent::Stop(StopReason::Stop)],
    ])));
    run_tasks(&fx, &generator, CancelToken::new(), None);
    let calls = generator.0.calls();
    assert_eq!(calls.len(), 3);
    let used = |request: &GenRequest| request.web_search.map(|search| search.used_in_turn);
    assert_eq!(used(&calls[0]), Some(0));
    assert_eq!(used(&calls[1]), Some(0), "the child starts its own count");
    assert_eq!(
        used(&calls[2]),
        Some(2),
        "the child's searches do not spend the parent's turn budget"
    );
}

#[test]
fn background_task_without_owner_is_refused_instead_of_running_foreground() {
    // Catches: an unsupported host silently blocking on a background task.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "bg",
                "task",
                json!({"name":"long check", "prompt":"Inspect", "background":true}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (_, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    assert_eq!(generator.calls().len(), 2);
    let task = state
        .items
        .values()
        .find(|item| item.tool_name.as_deref() == Some("task"))
        .unwrap();
    assert_eq!(task.ok, Some(false));
    assert!(tool_result_text(task).contains("unavailable"));
}

#[test]
fn background_research_guidance_keeps_parent_validation_moving() {
    // Catches: background research guidance omits independent work or mistakes launch for completion.
    let mut fx = Fixture::new(vec![]).with_write_tool();
    fx.set_mode(Mode::Yolo);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "research",
                "task",
                json!({"name":"research", "prompt":"Inspect unrelated layout", "background":true}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            call(
                "validation",
                "fake_write",
                json!({"path":"/ws/validation.txt", "contents":"validation completed"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let port = Arc::new(RecordingBackgroundPort::default());
    let (exit, state) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            background: Some(port.clone()),
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    assert_eq!(port.0.lock().unwrap().len(), 1);
    assert_eq!(
        fx.fs.read(&CanonPath::new("/ws/validation.txt")).unwrap(),
        b"validation completed"
    );
    let task_item = state
        .items
        .values()
        .find(|item| item.tool_name.as_deref() == Some("task"))
        .unwrap();
    assert!(tool_result_text(task_item).starts_with("background agent "));
    let calls = generator.calls();
    for request in &calls {
        let descriptor = request
            .tools
            .iter()
            .find(|tool| tool.name == "task")
            .unwrap();
        for instruction in [
            "Continue ready, non-overlapping work while the child runs",
            "Wait only when the next action depends on the child's result or no independent work remains",
            "A launch receipt or running lifecycle status is not a completed result",
        ] {
            assert!(
                descriptor.description.contains(instruction),
                "task descriptor missing: {instruction}"
            );
        }
    }
}

#[test]
fn task_guidance_matches_the_durable_task_contract() {
    // Catches: a host-specific retired bridge displaces the supported durable task API.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([vec![AiEvent::Stop(StopReason::Stop)]]));
    run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            refresh: true,
            ..TaskHost::default()
        },
    );
    let calls = generator.calls();
    let task = calls[0]
        .tools
        .iter()
        .find(|tool| tool.name == "task")
        .unwrap();
    // Catches: a default native route is presented as a ban on an explicit managed coordinator.
    let override_clause = "Explicit user or applicable workspace instructions may select another available coordination mechanism";
    assert!(task.description.contains(override_clause));
    let default_route = "For delegation, use task by default.";
    assert!(task.description.contains(default_route));
    assert_eq!(
        serde_json::to_string(&calls[0])
            .unwrap()
            .matches(default_route)
            .count(),
        1
    );
    assert!(!task.description.contains("orchestrator_active"));
}

// Catches: stale tracking names or treating waiting/blocked/cancelled work as executable.
#[test]
fn worklist_continues_only_actionable_states_at_a_natural_stop() {
    for (status, continuations) in [
        ("pending", 1),
        ("in_progress", 1),
        ("completed", 0),
        ("blocked", 0),
        ("waiting", 0),
        ("cancelled", 0),
    ] {
        let fx = Fixture::new(vec![]);
        let generator = Arc::new(FakeGenerator::new([
            vec![
                call(
                    "tracking",
                    "worklist",
                    json!({"operation":"replace","reason":null,"id":null,"status":null, "steps":[
                        {"id":"action", "text":"Perform authorized work", "status":status,"reason":if matches!(status, "waiting" | "blocked") { Some("external dependency") } else { None }}
                    ]}),
                ),
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![AiEvent::Stop(StopReason::Stop)],
            vec![AiEvent::Stop(StopReason::Stop)],
        ]));
        let (exit, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
        assert_eq!(exit, ExitReason::Completed, "{status}");
        let recorded = fx
            .store
            .events()
            .iter()
            .filter(|event| matches!(event.kind, EventKind::WorklistContinuation { .. }))
            .count();
        assert_eq!(recorded, continuations, "{status}");
        assert_eq!(generator.calls().len(), 2 + continuations, "{status}");
        assert_eq!(
            serde_json::to_value(&state.plan.steps[0]).unwrap()["status"],
            status
        );
        let descriptors = &generator.calls()[0].tools;
        assert!(descriptors.iter().any(|tool| tool.name == "worklist"));
        assert!(!descriptors.iter().any(|tool| tool.name == "plan"));
    }
}

// Catches: one waiting dependency suppresses independent work, or productive work stops early.
// Catches: model tools invent concurrency, reset started IDs through detours,
// or use replace/removal to bypass the same journal admission as step.
#[test]
fn worklist_dispatch_refuses_fabricated_execution_and_started_regressions_atomically() {
    let fx = Fixture::new(vec![]);
    let requests = [
        (
            "seed",
            json!({"operation":"replace","reason":null,"id":null,"status":null,"steps":[
                    {"id":"a","text":"First action","status":"pending","reason":null},
                    {"id":"b","text":"Second action","status":"pending","reason":null}]}),
        ),
        (
            "start",
            json!({"operation":"step","reason":null,"steps":null,"id":"a","status":"in_progress"}),
        ),
        (
            "fake-concurrency",
            json!({"operation":"step","reason":null,"steps":null,"id":"b","status":"in_progress"}),
        ),
        (
            "missing-cause",
            json!({"operation":"step","reason":null,"steps":null,"id":"a","status":"waiting"}),
        ),
        (
            "suspend",
            json!({"operation":"step","reason":"waiting for authorized evidence","steps":null,"id":"a","status":"waiting"}),
        ),
        (
            "reset",
            json!({"operation":"step","reason":null,"steps":null,"id":"a","status":"pending"}),
        ),
        (
            "replace-reset",
            json!({"operation":"replace","reason":null,"id":null,"status":null,"steps":[
                    {"id":"a","text":"First action","status":"pending","reason":null}]}),
        ),
        (
            "hide-started",
            json!({"operation":"replace","reason":null,"id":null,"status":null,"steps":[]}),
        ),
        (
            "finish",
            json!({"operation":"step","reason":null,"steps":null,"id":"a","status":"completed"}),
        ),
        (
            "clear",
            json!({"operation":"replace","reason":null,"id":null,"status":null,"steps":[]}),
        ),
        (
            "readd",
            json!({"operation":"replace","reason":null,"id":null,"status":null,"steps":[
                    {"id":"a","text":"First action","status":"pending","reason":null}]}),
        ),
    ];
    let mut scripts = requests
        .iter()
        .map(|(id, args)| {
            vec![
                call(id, "worklist", args.clone()),
                AiEvent::Stop(StopReason::ToolUse),
            ]
        })
        .collect::<Vec<_>>();
    scripts.push(vec![AiEvent::Stop(StopReason::Stop)]);
    let generator = Arc::new(FakeGenerator::new(scripts));
    let (_, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    for (id, _) in &requests {
        let item = state
            .items
            .values()
            .find(|item| item.call_id.as_deref() == Some(*id))
            .unwrap();
        let expected = matches!(*id, "seed" | "start" | "suspend" | "finish" | "clear");
        assert_eq!(item.ok, Some(expected), "{id}: {}", item.text);
    }
    assert!(state.plan.steps.is_empty());
    assert!(state.plan.started.contains("a"));
    assert_eq!(
        fx.store
            .events()
            .iter()
            .filter(|event| matches!(event.kind, EventKind::PlanUpdated { .. }))
            .count(),
        5,
        "refused requests must not publish plan facts"
    );
}

#[test]
fn worklist_finishes_independent_actions_while_another_action_waits() {
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "tracking",
                "worklist",
                json!({"operation":"replace","reason":null,"id":null,"status":null, "steps":[
                    {"id":"first", "text":"First action", "status":"pending","reason":null},
                    {"id":"dependency", "text":"Wait for an external result", "status":"waiting","reason":"external dependency"},
                    {"id":"second", "text":"Second action", "status":"pending","reason":null}
                ]}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
        vec![
            call(
                "finish-first",
                "worklist",
                json!({"operation":"step","reason":null,"steps":null, "id":"first", "status":"completed"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
        vec![
            call(
                "finish-second",
                "worklist",
                json!({"operation":"step","reason":null,"steps":null, "id":"second", "status":"completed"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (_, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    assert_eq!(generator.calls().len(), 6);
    assert_eq!(
        state
            .plan
            .steps
            .iter()
            .map(|step| step.status)
            .collect::<Vec<_>>(),
        [
            StepStatus::Completed,
            StepStatus::Waiting,
            StepStatus::Completed
        ]
    );
    assert_eq!(
        fx.store
            .events()
            .iter()
            .filter(|event| matches!(event.kind, EventKind::WorklistContinuation { .. }))
            .count(),
        2
    );
}

// Catches: admitted reads or repeated status updates buy unlimited empty continuations.
#[test]
fn worklist_tool_traffic_and_status_toggles_do_not_count_as_progress() {
    let fx = Fixture::new(vec![]).with_read_tool();
    fx.fs.file("/ws/probe", "ordinary read evidence");
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "tracking",
                "worklist",
                json!({"operation":"replace","reason":null,"id":null,"status":null, "steps":[
                    {"id":"work", "text":"Finish authorized work", "status":"pending","reason":null}
                ]}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
        vec![
            call("read", "read", json!({"path":"/ws/probe"})),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            call(
                "toggle",
                "worklist",
                json!({"operation":"step","reason":null,"steps":null, "id":"work", "status":"in_progress"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (_, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    assert_eq!(generator.calls().len(), 5);
    assert_eq!(state.plan.steps[0].status, StepStatus::InProgress);
    assert_eq!(
        fx.store
            .events()
            .iter()
            .filter(|event| matches!(event.kind, EventKind::WorklistContinuation { .. }))
            .count(),
        1
    );
    assert_eq!(state.plan.continuation_completed, Some(vec![]));
}

// Catches: Stop erases unfinished work, reopens withdrawn work, or starts another turn.
#[test]
fn worklist_user_cancellation_preserves_intent_without_continuing() {
    struct CancelAfterUpdate {
        fake: Arc<FakeGenerator>,
        cancel: CancelToken,
    }
    impl Generator for CancelAfterUpdate {
        fn ensure_expressible(
            &self,
            request: &GenRequest,
        ) -> Result<(), RequestExpressibilityError> {
            self.fake.ensure_expressible(request)
        }
        fn generate(&self, request: GenRequest, attempt: GenerationAttempt) -> AttemptStream {
            if !self.fake.calls().is_empty() {
                self.cancel.cancel(CancelCause::User);
            }
            self.fake.generate(request, attempt)
        }
    }
    let fx = Fixture::new(vec![]);
    let cancel = CancelToken::new();
    let fake = Arc::new(FakeGenerator::new([
        vec![
            call(
                "tracking",
                "worklist",
                json!({"operation":"replace","reason":null,"id":null,"status":null, "steps":[
                    {"id":"queued", "text":"Authorized action", "status":"pending","reason":null},
                    {"id":"started", "text":"Started action", "status":"in_progress","reason":null},
                    {"id":"withdrawn", "text":"Withdrawn action", "status":"cancelled","reason":null}
                ]}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let generator = Arc::new(CancelAfterUpdate {
        fake,
        cancel: cancel.clone(),
    });
    let (exit, state) = run_tasks(&fx, &generator, cancel, None);
    assert_eq!(exit, ExitReason::Cancelled(CancelCause::User));
    assert_eq!(
        state
            .plan
            .steps
            .iter()
            .map(|step| (step.id.as_str(), step.status))
            .collect::<Vec<_>>(),
        [
            ("queued", StepStatus::Pending),
            ("started", StepStatus::InProgress),
            ("withdrawn", StepStatus::Cancelled),
        ]
    );
    let events = fx.store.events();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::TurnCompleted { .. }))
            .count(),
        1
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, EventKind::WorklistContinuation { .. }))
    );
}

const PLAN_REMINDER: &str = "Worklist status: actions [";

enum PlanScript {
    Reads(usize),
    Update(&'static str),
}

fn open_plan() -> serde_json::Value {
    json!([
        {"id":"one", "text":"First", "status":"pending","reason":null},
        {"id":"two", "text":"Second", "status":"pending","reason":null}
    ])
}

fn reminders(request: &str) -> usize {
    request.matches(PLAN_REMINDER).count()
}

/// One plan, then the scripted `read` calls and plan updates, then a final answer.
/// Returns every provider request, serialized, the final state and the fixture.
fn plan_reminder_run(
    steps: serde_json::Value,
    script: &[PlanScript],
) -> (Vec<String>, SessionState, Fixture) {
    let fx = Fixture::new(vec![]).with_read_tool();
    let mut generations = vec![vec![
        call(
            "plan-0",
            "worklist",
            json!({"operation":"replace","reason":null,"id":null,"status":null, "steps":steps}),
        ),
        AiEvent::Stop(StopReason::ToolUse),
    ]];
    let mut next = 0;
    for part in script {
        match part {
            PlanScript::Reads(count) => {
                for _ in 0..*count {
                    next += 1;
                    // A different file each time: identical repeated calls trip the
                    // loop guard and end the turn early.
                    let path = format!("/ws/a{next}.txt");
                    fx.fs.file(&path, "x");
                    generations.push(vec![
                        call(&format!("read-{next}"), "read", json!({ "path": path })),
                        AiEvent::Stop(StopReason::ToolUse),
                    ]);
                }
            }
            PlanScript::Update(id) => {
                next += 1;
                generations.push(vec![
                            call(
                                &format!("plan-{next}"),
                                "worklist",
                                json!({"operation":"step","reason":null,"steps":null, "id":id, "status":"in_progress"}),
                            ),
                            AiEvent::Stop(StopReason::ToolUse),
                        ]);
            }
        }
    }
    generations.push(vec![AiEvent::Stop(StopReason::Stop)]);
    let generator = Arc::new(FakeGenerator::new(generations));
    let (_, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    let requests = generator
        .calls()
        .iter()
        .map(|request| serde_json::to_string(request).unwrap())
        .collect();
    (requests, state, fx)
}

#[test]
fn stale_plan_gets_one_reminder_after_n_tool_calls() {
    // Catches: no reminder is ever added, so a stale plan stays stale.
    let (requests, _, _) = plan_reminder_run(open_plan(), &[PlanScript::Reads(10)]);
    let last = requests.last().unwrap();
    assert_eq!(reminders(last), 1, "{last}");
    assert!(
        last.contains("Worklist status: actions [one, two]"),
        "the note names the open steps"
    );
    // Only pending and in-progress steps are open: a blocked or completed step is
    // not listed, and ids keep the plan's order.
    let mixed = json!([
        {"id":"a", "text":"A", "status":"pending","reason":null},
        {"id":"b", "text":"B", "status":"blocked","reason":"external dependency"},
        {"id":"c", "text":"C", "status":"completed","reason":null},
        {"id":"d", "text":"D", "status":"in_progress","reason":null}
    ]);
    let (requests, _, _) = plan_reminder_run(mixed, &[PlanScript::Reads(10)]);
    assert!(
        requests
            .last()
            .unwrap()
            .contains("Worklist status: actions [a, d] are unfinished"),
        "only pending and in-progress steps are open"
    );
}

#[test]
fn reminder_fires_exactly_at_the_threshold() {
    // Catches: an off-by-one at N. Nine calls without an update add nothing; the
    // tenth adds exactly one reminder (N is STALE_PLAN_AFTER_CALLS = 10).
    assert_eq!(ego_core::plan::STALE_PLAN_AFTER_CALLS, 10);
    let (nine, _, _) = plan_reminder_run(open_plan(), &[PlanScript::Reads(9)]);
    assert_eq!(
        nine.iter().map(|request| reminders(request)).sum::<usize>(),
        0
    );
    let (ten, _, _) = plan_reminder_run(open_plan(), &[PlanScript::Reads(10)]);
    assert_eq!(reminders(ten.last().unwrap()), 1);
    assert_eq!(reminders(&ten[10]), 0, "nine calls were not enough");
}

#[test]
fn plan_update_resets_the_stale_counter() {
    // Catches: a reminder that fires again right after the model updated the plan, or
    // a counter that is not reset, so the second window never produces a reminder.
    let (early, _, _) = plan_reminder_run(
        open_plan(),
        &[
            PlanScript::Reads(10),
            PlanScript::Update("one"),
            PlanScript::Reads(9),
        ],
    );
    assert_eq!(
        reminders(early.last().unwrap()),
        1,
        "nine calls after the update"
    );
    let (full, _, _) = plan_reminder_run(
        open_plan(),
        &[
            PlanScript::Reads(10),
            PlanScript::Update("one"),
            PlanScript::Reads(10),
        ],
    );
    assert_eq!(
        reminders(full.last().unwrap()),
        2,
        "one reminder per stale window"
    );
}

#[test]
fn no_reminder_without_unfinished_steps() {
    // Catches: a note for an empty plan, a plan whose steps are all completed, or a
    // plan whose only open work is blocked on something outside the model.
    let done = json!([{"id":"one", "text":"First", "status":"completed","reason":null}]);
    let blocked = json!([
        {"id":"one", "text":"First", "status":"completed","reason":null},
        {"id":"two", "text":"Second", "status":"blocked","reason":"external dependency"}
    ]);
    for steps in [json!([]), done, blocked] {
        let (requests, _, _) = plan_reminder_run(steps, &[PlanScript::Reads(12)]);
        assert_eq!(reminders(requests.last().unwrap()), 0);
    }
}

#[test]
fn reminder_is_not_repeated_every_turn() {
    // Catches: one stale window producing a reminder on every later request, which
    // churns the prompt cache and teaches the model to ignore the note.
    let (requests, _, _) = plan_reminder_run(open_plan(), &[PlanScript::Reads(25)]);
    assert_eq!(reminders(requests.last().unwrap()), 1);
}

#[test]
fn replay_of_a_session_with_a_reminder_is_deterministic() {
    // Catches: a counter that lives only in memory, so a resumed or replayed session
    // loses the stale window and never reminds.
    let (_, state, fx) = plan_reminder_run(open_plan(), &[PlanScript::Reads(10)]);
    let replayed = SessionState::replay(fx.store.events());
    assert_eq!(state.plan_calls_since_update, 10);
    assert_eq!(
        replayed.plan_calls_since_update,
        state.plan_calls_since_update
    );
    let expected = ego_core::plan::stale_plan_reminder(&state.plan, state.plan_calls_since_update);
    assert!(expected.is_some());
    // Catches: a fork inherits the parent's stale window rather than starting
    // a fresh, journal-derived window for its inherited plan.
    let fork = ego_core::session::PreparedFork::new(
        ego_core::event::id::SessionId::new(),
        &state,
        ego_core::event::time::Timestamp::from_millis(1),
    )
    .unwrap();
    let forked = SessionState::replay(fork.seed().events().cloned());
    assert_eq!(forked.plan, state.plan);
    assert_eq!(forked.plan_calls_since_update, 0);
    assert!(
        ego_core::plan::stale_plan_reminder(&forked.plan, forked.plan_calls_since_update).is_none()
    );
    assert_eq!(
        ego_core::plan::stale_plan_reminder(&replayed.plan, replayed.plan_calls_since_update),
        expected
    );
}

#[test]
fn plan_tool_and_linked_child_progress_share_durable_state() {
    // Catches: child progress is ephemeral, affects the wrong ID, or completes a failed task.
    use ego_core::plan::StepStatus;
    for failed in [false, true] {
        let fx = Fixture::new(vec![]);
        let child = if failed {
            vec![
                AiEvent::Error {
                    message: "child cannot continue".into(),
                    kind: ErrorKind::Unclassified,
                },
                AiEvent::Stop(StopReason::Error),
            ]
        } else {
            vec![
                AiEvent::TextDelta {
                    text: "child finished".into(),
                },
                AiEvent::Stop(StopReason::Stop),
            ]
        };
        let generator = Arc::new(FakeGenerator::new([
            vec![
                call(
                    "worklist",
                    "worklist",
                    json!({"operation":"replace","reason":null,"id":null,"status":null,"steps":[
                        {"id":"child", "text":"Verify artifact", "status":"pending","reason":null},
                        {"id":"other", "text":"Independent work", "status":"pending","reason":null}
                    ]}),
                ),
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![
                call(
                    "task",
                    "task",
                    json!({"name":"verify", "prompt":"check", "worklist_step":"child"}),
                ),
                AiEvent::Stop(StopReason::ToolUse),
            ],
            child,
            vec![AiEvent::Stop(StopReason::Stop)],
        ]));
        let (_, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
        assert_eq!(
            state.plan.steps[0].status,
            if failed {
                StepStatus::Blocked
            } else {
                StepStatus::Completed
            }
        );
        assert_eq!(state.plan.steps[1].status, StepStatus::Pending);
        assert!(state.goal.is_none());
        let updates = fx
            .sink
            .events()
            .into_iter()
            .filter_map(|event| match event {
                PublicEvent::PlanUpdated { update, .. } => Some(update),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(updates.len(), 3);
        assert!(
            matches!(&updates[1], ego_core::plan::PlanUpdate::Step { id, status: StepStatus::InProgress , .. } if id == "child")
        );
        let last = serde_json::to_string(generator.calls().last().unwrap()).unwrap();
        assert!(last.contains("Current durable worklist"));
        assert!(last.contains(if failed { "blocked" } else { "completed" }));
    }
}

#[test]
fn task_plan_links_reject_unknown_and_duplicate_ids_before_starting_children() {
    // Catches: duplicate owners race one step, or unknown links still start a child.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "worklist",
                "worklist",
                json!({"operation":"replace","reason":null,"id":null,"status":null,"steps":[
                    {"id":"one", "text":"One owner", "status":"pending","reason":null}
                ]}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            call(
                "first",
                "task",
                json!({"name":"first", "prompt":"check", "worklist_step":"one"}),
            ),
            call(
                "duplicate",
                "task",
                json!({"name":"duplicate", "prompt":"check", "worklist_step":"one"}),
            ),
            call(
                "unknown",
                "task",
                json!({"name":"unknown", "prompt":"check", "worklist_step":"missing"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            AiEvent::TextDelta {
                text: "verified".into(),
            },
            AiEvent::Stop(StopReason::Stop),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (_, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    assert_eq!(
        generator.calls().len(),
        4,
        "only one child reaches the generator"
    );
    let tasks: Vec<_> = state
        .items
        .values()
        .filter(|item| item.tool_name.as_deref() == Some("task"))
        .collect();
    assert_eq!(tasks.iter().filter(|item| item.ok == Some(true)).count(), 1);
    assert_eq!(
        tasks.iter().filter(|item| item.ok == Some(false)).count(),
        2
    );
    let results = tasks
        .iter()
        .map(|item| item.tool_result.as_ref().unwrap().model_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(results.contains("unknown worklist action: missing; available worklist actions: one"));
    assert!(results.contains("worklist action already assigned in this batch: one"));
    assert_eq!(
        state.plan.steps[0].status,
        ego_core::plan::StepStatus::Completed
    );
}

#[test]
fn task_child_cannot_escape_workspace_mode_or_recursively_delegate() {
    // Catches: a child widening the parent workspace/mode or retaining task.
    let fx = Fixture::new(vec![]).with_write_tool();
    fx.fs.file("/outside/stolen", "original");
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call("task1", "task", json!({"name":"review", "prompt":"child"})),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            call(
                "escape",
                "fake_write",
                json!({"path":"/outside/stolen", "contents":"bad"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            AiEvent::TextDelta {
                text: "The boundary refused the child write.".into(),
            },
            AiEvent::Stop(StopReason::Stop),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (exit, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    assert_eq!(exit, ExitReason::Completed);
    assert!(generator.calls()[1].tools.iter().all(|t| t.name != "task"));
    let task = state
        .items
        .values()
        .find(|i| i.tool_name.as_deref() == Some("task"))
        .unwrap();
    assert_eq!(task.ok, Some(false));
    assert_eq!(
        fx.fs.read(&CanonPath::new("/outside/stolen")).unwrap(),
        b"original"
    );
    let result = task.tool_result.as_ref().unwrap().model_text();
    assert!(result.to_lowercase().contains("permission"), "{result}");
    assert!(
        state
            .items
            .values()
            .all(|i| i.tool_name.as_deref() != Some("fake_write")),
        "child transcript leaked into parent"
    );
}

/// One parent round with narration and a failed tool call, so the
/// inherited history holds an assistant answer and a tool result.
fn parent_round_then_fork(child: Vec<AiEvent>) -> Vec<Vec<AiEvent>> {
    vec![
        vec![
            AiEvent::TextDelta {
                text: "Earlier parent answer.".into(),
            },
            call("probe", "missing_tool", json!({})),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            call(
                "fork1",
                "task",
                json!({"name":"tests", "prompt":"Check the tests", "fork":true}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        child,
        vec![AiEvent::Stop(StopReason::Stop)],
    ]
}

fn task_result(state: &SessionState) -> (Option<bool>, String) {
    let task = state
        .items
        .values()
        .find(|item| item.tool_name.as_deref() == Some("task"))
        .unwrap();
    (task.ok, tool_result_text(task))
}

#[test]
fn forked_task_child_sends_the_parent_prefix_then_its_directive() {
    // Catches: fork ignored (clean child), a child that drops the task
    // descriptor or system block, or a new routing key per child.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new(parent_round_then_fork(vec![
        AiEvent::TextDelta {
            text: "Tests pass.".into(),
        },
        AiEvent::Stop(StopReason::Stop),
    ])));
    let (exit, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    assert_eq!(exit, ExitReason::Completed);
    let calls = generator.calls();
    assert_eq!(calls.len(), 4);
    let (parent, child) = (&calls[1], &calls[2]);
    assert_eq!(child.tools, parent.tools, "identical tool prefix");
    assert!(child.tools.iter().any(|tool| tool.name == "task"));
    // Providers cache content blocks in order. A directive after a tool
    // result shares that result's user message, so compare the block
    // sequence: the parent's blocks, then the directive.
    let blocks = |request: &ego_core::generator::types::GenRequest| {
        serde_json::to_value(&request.messages)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|message| {
                message["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|block| (message["role"].clone(), block.clone()))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    let (parent_blocks, child_blocks) = (blocks(parent), blocks(child));
    assert!(parent_blocks.len() >= 5, "{parent_blocks:?}");
    assert_eq!(child_blocks[0].0, "system");
    assert!(
        child_blocks[0]
            .1
            .to_string()
            .contains("You are an ego child agent.")
    );
    assert_eq!(
        &child_blocks[1..parent_blocks.len()],
        &parent_blocks[1..],
        "inherited history stays byte-identical after the child-only identity"
    );
    let directive = &child_blocks[parent_blocks.len()];
    assert_eq!(directive.0, "user");
    assert_eq!(directive.1["text"], "Check the tests");
    assert_eq!(
        child.cache.as_ref().unwrap().lineage_root,
        parent.cache.as_ref().unwrap().lineage_root,
        "shared routing key"
    );
    assert_eq!(task_result(&state), (Some(true), "Tests pass.".into()));
}

#[test]
fn forked_task_child_returns_only_its_own_final_answer() {
    // Catches: the inherited parent answer returned as the child's result.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new(parent_round_then_fork(vec![
        AiEvent::Stop(StopReason::Stop),
    ])));
    let (exit, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    assert_eq!(exit, ExitReason::Completed);
    let (ok, text) = task_result(&state);
    assert_eq!(ok, Some(true));
    assert!(!text.contains("Earlier parent answer."), "{text}");
    assert_eq!(
        state
            .items
            .values()
            .filter(|item| item.kind == ItemKind::Assistant)
            .count(),
        1,
        "the child transcript stays out of the parent"
    );
}

#[test]
fn forked_task_child_cannot_delegate() {
    // Catches: the kept task descriptor letting a fork start a grandchild.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "fork1",
                "task",
                json!({"name":"tests", "prompt":"Check", "fork":true}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            call("nested", "task", json!({"name":"deeper", "prompt":"More"})),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            AiEvent::TextDelta {
                text: "Done alone.".into(),
            },
            AiEvent::Stop(StopReason::Stop),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (exit, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    assert_eq!(exit, ExitReason::Completed);
    let calls = generator.calls();
    assert_eq!(calls.len(), 4, "no grandchild generation");
    assert!(
        serde_json::to_string(&calls[2].messages)
            .unwrap()
            .contains("cannot delegate")
    );
    assert_eq!(task_result(&state), (Some(true), "Done alone.".into()));
    assert_eq!(
        fx.store
            .events()
            .iter()
            .filter(|ev| matches!(
                ev.kind,
                EventKind::GenerationStarted {
                    role: GenerationRole::Subagent,
                    ..
                }
            ))
            .count(),
        2,
        "both child attempts are booked to the parent as subagent"
    );
}

#[test]
fn forked_task_child_runs_one_turn_without_a_goal_check() {
    // Catches: the inherited active goal making the child run a paid goal check.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "fork1",
                "task",
                json!({"name":"tests", "prompt":"Check", "fork":true}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            AiEvent::TextDelta {
                text: "Child done.".into(),
            },
            AiEvent::Stop(StopReason::Stop),
        ],
        vec![
            AiEvent::TextDelta {
                text: "Parent done.".into(),
            },
            AiEvent::Stop(StopReason::Stop),
        ],
        vec![
            AiEvent::TextDelta {
                text: r#"{"verdict":"achieved","reason":"the child checked"}"#.into(),
            },
            AiEvent::Stop(StopReason::Stop),
        ],
    ]));
    let (exit, state) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            goal: Some("ship the fix".into()),
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    let calls = generator.calls();
    assert!(
        serde_json::to_string(&calls[1].messages)
            .unwrap()
            .contains("Active session goal: ship the fix")
    );
    assert_eq!(task_result(&state), (Some(true), "Child done.".into()));
    assert_eq!(
        calls.len(),
        4,
        "one child generation, one parent goal check"
    );
}

#[test]
fn fork_refuses_background_and_named_agents() {
    // Catches: fork silently dropped on a durable or named child.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "bg",
                "task",
                json!({"name":"a", "prompt":"x", "fork":true, "background":true}),
            ),
            call(
                "named",
                "task",
                json!({"name":"b", "prompt":"y", "fork":true, "agent":"reviewer"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (_, state) = run_named_tasks(&fx, &generator, CancelToken::new(), None, vec![reviewer()]);
    assert_eq!(generator.calls().len(), 2, "no child generation");
    let mut results: Vec<_> = state
        .items
        .values()
        .filter(|item| item.tool_name.as_deref() == Some("task"))
        .map(|item| (item.ok, tool_result_text(item)))
        .collect();
    results.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|(ok, _)| *ok == Some(false)));
    assert!(results[0].1.contains("fork does not accept agent"));
    assert!(results[1].1.contains("fork does not accept background"));
}

fn reviewer() -> ego_core::turn::NamedAgent {
    ego_core::turn::NamedAgent {
        name: "reviewer".into(),
        prompt: "Review, never modify.".into(),
        model: None,
        effort: None,
        tools: Some(BTreeSet::new()),
        mode: Some(Mode::Plan),
        deny: Vec::new(),
        sandbox: Some(Confinement::Workspace),
        roots: None,
    }
}

struct FixtureSearch(Arc<AtomicUsize>);
impl TypedTool for FixtureSearch {
    type Params = ego_tools::tools::WebSearchParams;
    fn name(&self) -> &str {
        "web_search_external"
    }
    fn description(&self) -> &str {
        "Fixture external search."
    }
    fn prepare_typed(
        &self,
        params: Self::Params,
        _: &PrepareCtx<'_>,
    ) -> Result<PreparedCall, ToolError> {
        assert_eq!(params.query, "child query");
        assert!(params.allow_paid);
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(PreparedCall::new(
            "web_search_external",
            Op::Read {
                path: CanonPath::new("/ws/source"),
            },
        ))
    }
    fn execute<'a, 'io>(
        &'a self,
        _: PreparedCall,
        _: &'a dyn GuardedIo<'io>,
    ) -> BoxFuture<'a, Result<ToolResult, ToolError>>
    where
        'io: 'a,
    {
        Box::pin(async { Ok(ToolResult::builtin("fake Exa source")) })
    }
}

#[test]
fn named_agent_preserves_explicit_search_recipient_on_model_change() {
    // Catches: an unsupported child model gaining external search from a native selector.
    for external in [false, true] {
        let reached = Arc::new(AtomicUsize::new(0));
        let local = Arc::new(Typed(FixtureSearch(reached.clone())));
        let mut fx = Fixture::new(vec![]);
        fx.registry = vec![ego_tools::tools::selected_web_search(), local];
        let generator = Arc::new(FakeGenerator::new([
            vec![
                call(
                    "task1",
                    "task",
                    json!({"name":"lookup", "agent":"reviewer", "prompt":"search"}),
                ),
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![
                call(
                    "search1",
                    "web_search_external",
                    json!({"query":"child query", "allow_paid":true}),
                ),
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![AiEvent::Stop(StopReason::Stop)],
            vec![AiEvent::Stop(StopReason::Stop)],
        ]));
        let mut definition = reviewer();
        definition.model = Some(ModelRef("other/fixture".into()));
        definition.mode = None;
        definition.tools = Some(BTreeSet::from([if external {
            "web_search_external"
        } else {
            "web_search"
        }
        .into()]));
        let (exit, _) =
            run_named_tasks(&fx, &generator, CancelToken::new(), None, vec![definition]);
        assert_eq!(exit, ExitReason::Completed);
        let calls = generator.calls();
        assert_eq!(calls[1].model, "other/fixture");
        assert!(calls[1].web_search.is_none());
        assert_eq!(
            calls[1]
                .tools
                .iter()
                .any(|tool| tool.name == "web_search_external"),
            external
        );
        assert_eq!(reached.load(Ordering::SeqCst), usize::from(external));
        assert_eq!(
            format!("{:?}", calls[2].messages).contains("fake Exa source"),
            external
        );
    }
}

#[test]
fn task_without_named_definitions_does_not_offer_an_agent_role() {
    // Catches: advertising an unrestricted agent string and prompting guessed role names.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "guessed",
                "task",
                json!({"name":"audit", "agent":"sonnet", "prompt":"Inspect"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (_, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    let task = generator.calls()[0]
        .tools
        .iter()
        .find(|tool| tool.name == "task")
        .unwrap()
        .clone();
    assert!(task.parameters["properties"].get("agent").is_none());
    let rejected = state
        .items
        .values()
        .find(|item| item.tool_name.as_deref() == Some("task"))
        .unwrap();
    assert_eq!(rejected.ok, Some(false));
    assert!(tool_result_text(rejected).contains("omit agent"));
}

#[test]
fn named_task_intersects_tools_and_injects_definition_without_child_delegation() {
    // Catches: named tool ceilings only changing the prompt, not executable tools.
    let fx = Fixture::new(vec![]).with_write_tool();
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "task1",
                "task",
                json!({"name":"audit", "agent":"reviewer", "prompt":"Inspect"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            call(
                "denied",
                "fake_write",
                json!({"path":"/ws/stolen", "contents":"bad"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let mut definition = reviewer();
    definition.model = Some(ModelRef("test/reviewer".into()));
    let (exit, _) = run_named_tasks(&fx, &generator, CancelToken::new(), None, vec![definition]);
    assert_eq!(exit, ExitReason::Completed);
    let calls = generator.calls();
    assert_eq!(calls[1].model, "test/reviewer");
    assert_eq!(calls.last().unwrap().model, calls[0].model);
    assert_ne!(calls[0].model, calls[1].model);
    let task = calls[0]
        .tools
        .iter()
        .find(|tool| tool.name == "task")
        .unwrap();
    assert_eq!(
        task.parameters["properties"]["agent"]["enum"],
        json!(["reviewer"])
    );
    assert!(calls[1].tools.is_empty());
    assert!(format!("{:?}", calls[1].messages).contains("Review, never modify."));
    assert!(fx.fs.read(&CanonPath::new("/ws/stolen")).is_err());
}

/// Run one `task` call and return the requests of the parent and the child.
fn child_selection(
    agent: Option<ego_core::turn::NamedAgent>,
    defaults: ego_core::turn::ChildDefaults,
) -> (ThinkingLevel, String, ThinkingLevel, String) {
    let fx = Fixture::new(vec![]);
    let mut args = json!({"name":"audit", "prompt":"Inspect"});
    if let Some(agent) = &agent {
        args["agent"] = json!(agent.name);
    }
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call("task1", "task", args),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (exit, _) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        agent.into_iter().collect(),
        vec![],
        TaskHost {
            child_defaults: defaults,
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    let calls = generator.calls();
    (
        calls[0].thinking,
        calls[0].model.clone(),
        calls[1].thinking,
        calls[1].model.clone(),
    )
}

#[test]
fn child_effort_and_model_follow_definition_then_default_then_parent() {
    // Catches: a default overriding a definition's own effort or model, a default
    // that never reaches an ordinary task, or a child that ignores effort entirely.
    let defaults = ego_core::turn::ChildDefaults {
        model: Some(ModelRef("test/default-child".into())),
        effort: Some(ThinkingLevel::Low),
    };
    let none = ego_core::turn::ChildDefaults::default();
    let high = ThinkingLevel::High;

    // No default and no definition value: the child inherits the parent.
    let (pt, pm, ct, cm) = child_selection(None, none.clone());
    assert_eq!((ct, cm), (pt, pm.clone()));

    // Default only: an ordinary task and a definition without values both use it.
    let (_, _, ct, cm) = child_selection(None, defaults.clone());
    assert_eq!(
        (ct, cm.as_str()),
        (ThinkingLevel::Low, "test/default-child")
    );
    let (_, _, ct, cm) = child_selection(Some(reviewer()), defaults.clone());
    assert_eq!(
        (ct, cm.as_str()),
        (ThinkingLevel::Low, "test/default-child")
    );

    // Definition values win over the default, field by field.
    let mut definition = reviewer();
    definition.effort = Some(high);
    let (_, _, ct, cm) = child_selection(Some(definition.clone()), defaults.clone());
    assert_eq!((ct, cm.as_str()), (high, "test/default-child"));
    definition.model = Some(ModelRef("test/definition".into()));
    let (_, _, ct, cm) = child_selection(Some(definition), defaults);
    assert_eq!((ct, cm.as_str()), (high, "test/definition"));
}

#[test]
fn task_call_overrides_pin_each_field_and_preserve_parent_requests() {
    // Catches: per-call fields lose to agent/defaults, forks ignore explicit fields,
    // or a child model/effort leaks into the parent's next request.
    for fork in [false, true] {
        for (model, effort) in [
            (Some("other/child"), Some("low")),
            (Some("test/child"), None),
            (None, Some("high")),
        ] {
            let fx = Fixture::new(vec![]);
            let mut args = json!({"name":"audit", "prompt":"Inspect", "fork":fork});
            if let Some(model) = model {
                args["model"] = json!(model);
            }
            if let Some(effort) = effort {
                args["effort"] = json!(effort);
            }
            if !fork {
                args["agent"] = json!("reviewer");
            }
            let generator = Arc::new(FakeGenerator::new([
                vec![
                    call("task1", "task", args),
                    AiEvent::Stop(StopReason::ToolUse),
                ],
                vec![AiEvent::Stop(StopReason::Stop)],
                vec![AiEvent::Stop(StopReason::Stop)],
            ]));
            let mut agent = reviewer();
            agent.model = Some(ModelRef("test/agent".into()));
            agent.effort = Some(ThinkingLevel::Medium);
            let (exit, state) = run_task_host_case(
                &fx,
                &generator,
                CancelToken::new(),
                None,
                vec![agent],
                vec![],
                TaskHost {
                    child_defaults: ego_core::turn::ChildDefaults {
                        model: Some(ModelRef("test/default".into())),
                        effort: Some(ThinkingLevel::Max),
                    },
                    ..TaskHost::default()
                },
            );
            assert_eq!(exit, ExitReason::Completed);
            let calls = generator.calls();
            assert_eq!(calls.len(), 3);
            let profile = state
                .task_profiles
                .values()
                .next()
                .expect("actual child profile is retained");
            assert_eq!(
                profile.model.0,
                model.unwrap_or(if fork { "test-model" } else { "test/agent" })
            );
            assert_eq!(
                profile.effort.as_str(),
                effort.unwrap_or(if fork { "off" } else { "medium" })
            );
            assert_eq!(
                state.execution_profile.as_ref().unwrap().model.0,
                "test-model"
            );
            assert!(fx.sink.events().iter().any(|event| matches!(event, PublicEvent::GenerationProfileSelected { item: Some(_), profile: observed, .. } if observed == profile)));

            assert_eq!(
                calls[1].model,
                model.unwrap_or(if fork { "test-model" } else { "test/agent" })
            );
            assert_eq!(
                calls[1].thinking.as_str(),
                effort.unwrap_or(if fork { "off" } else { "medium" })
            );
            assert_eq!(
                (calls[2].model.as_str(), calls[2].thinking),
                ("test-model", ThinkingLevel::Off)
            );
            if fork {
                assert!(
                    format!("{:?}", calls[1].messages).contains("parent"),
                    "fork keeps inherited conversation"
                );
            }
        }
    }
}

#[test]
fn task_call_unsupported_effort_never_reaches_child_generator() {
    // Catches: explicit unsupported effort is ignored, downgraded or submitted.
    for fork in [false, true] {
        let fx = Fixture::new(vec![]);
        let generator = Arc::new(FakeGenerator::new([
            vec![
                call(
                    "task1",
                    "task",
                    json!({"name":"audit","prompt":"Inspect","fork":fork,"effort":"low"}),
                ),
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![AiEvent::Stop(StopReason::Stop)],
        ]));
        let (exit, state) = run_task_host_case(
            &fx,
            &generator,
            CancelToken::new(),
            None,
            vec![],
            vec![],
            TaskHost {
                effort_support: Some(ReasoningEffortSupport::Only([ThinkingLevel::Off].into())),
                ..TaskHost::default()
            },
        );
        assert_eq!(exit, ExitReason::Completed);
        assert_eq!(task_result(&state).0, Some(false));
        assert!(
            state.task_profiles.is_empty(),
            "a refused profile never claims execution"
        );
        assert_eq!(
            generator.calls().len(),
            2,
            "no unsupported child submission"
        );
    }
}

#[test]
fn forked_child_ignores_child_defaults_to_keep_the_parent_cache_prefix() {
    // Catches: a task.model/task.effort default switching a forked child away from the
    // parent's model when the call omits explicit overrides.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new(parent_round_then_fork(vec![
        AiEvent::Stop(StopReason::Stop),
    ])));
    let (exit, _) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            child_defaults: ego_core::turn::ChildDefaults {
                model: Some(ModelRef("test/default-child".into())),
                effort: Some(ThinkingLevel::Low),
            },
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    let calls = generator.calls();
    assert_eq!(calls[2].model, calls[1].model);
    assert_eq!(calls[2].thinking, calls[1].thinking);
}

#[test]
fn named_task_mode_is_a_ceiling_not_a_replacement_for_parent_authority() {
    // Catches: a named yolo overriding parent plan, or a named plan being ignored.
    for (parent, requested) in [(Mode::Plan, Mode::Yolo), (Mode::Yolo, Mode::Plan)] {
        let mut fx = Fixture::new(vec![]).with_write_tool();
        fx.set_mode(parent);
        let mut definition = reviewer();
        definition.tools = None;
        definition.mode = Some(requested);
        let generator = Arc::new(FakeGenerator::new([
            vec![
                call(
                    "task1",
                    "task",
                    json!({"name":"audit", "agent":"reviewer", "prompt":"Inspect"}),
                ),
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![
                call(
                    "denied",
                    "fake_write",
                    json!({"path":"/ws/stolen", "contents":"bad"}),
                ),
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![AiEvent::Stop(StopReason::Stop)],
        ]));
        let (exit, state) =
            run_named_tasks(&fx, &generator, CancelToken::new(), None, vec![definition]);
        assert_eq!(exit, ExitReason::Completed);
        assert_eq!(
            state
                .items
                .values()
                .find(|item| item.tool_name.as_deref() == Some("task"))
                .unwrap()
                .ok,
            Some(false)
        );
        assert!(fx.fs.read(&CanonPath::new("/ws/stolen")).is_err());
    }
}

#[test]
fn named_task_deny_rule_cannot_be_overridden_by_parent_yolo_mode() {
    // Catches: named denies being parsed but omitted from the child's captured policy.
    let mut fx = Fixture::new(vec![]).with_write_tool();
    fx.set_mode(Mode::Yolo);
    let mut definition = reviewer();
    definition.tools = None;
    definition.mode = Some(Mode::Yolo);
    definition.deny = vec![Rule::load("write(**)").unwrap()];
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "task1",
                "task",
                json!({"name":"audit", "agent":"reviewer", "prompt":"Inspect"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            call(
                "denied",
                "fake_write",
                json!({"path":"/ws/stolen", "contents":"bad"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (exit, _) = run_named_tasks(&fx, &generator, CancelToken::new(), None, vec![definition]);
    assert_eq!(exit, ExitReason::Completed);
    assert!(fx.fs.read(&CanonPath::new("/ws/stolen")).is_err());
}

#[test]
fn named_workspace_roots_do_not_leave_exec_access_to_parent_extra_root() {
    // Catches: a workspace-only policy ceiling retaining the parent's wider executor.
    let extra = std::env::temp_dir().join(format!("ego-named-root-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&extra).unwrap();
    let extra = std::fs::canonicalize(extra).unwrap();
    let root = ego_core::permit::ProfileRoot::new(
        CanonPath::new(&extra),
        ego_core::permit::RootAccess::ReadWrite,
    );
    let mut fx = Fixture::new(vec![]).with_exec_tool();
    fx.set_mode(Mode::Yolo);
    let mut definition = reviewer();
    definition.mode = Some(Mode::Yolo);
    definition.roots = Some(vec![CanonPath::new("/ws")]);
    definition.tools = None;
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "task1",
                "task",
                json!({"name":"audit", "agent":"reviewer", "prompt":"Inspect"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (exit, state) = run_named_tasks_with_roots(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![definition],
        vec![root],
    );
    std::fs::remove_dir(&extra).unwrap();
    assert_eq!(exit, ExitReason::Completed);
    assert_eq!(
        generator.calls().len(),
        2,
        "root narrowing must refuse before child generation"
    );
    let task = state
        .items
        .values()
        .find(|item| item.tool_name.as_deref() == Some("task"))
        .unwrap();
    assert_eq!(task.ok, Some(false));
    assert!(tool_result_text(task).contains("inherited process confinement"));
}

#[test]
fn named_task_conflicting_roots_or_sandbox_refuse_before_child_generation() {
    // Catches: a definition relocating the workspace or replacing its sandbox backend.
    for conflicting_root in [true, false] {
        let fx = Fixture::new(vec![]);
        let mut definition = reviewer();
        if conflicting_root {
            definition.roots = Some(vec![CanonPath::new("/outside")]);
        } else {
            definition.sandbox = Some(Confinement::Off);
        }
        let generator = Arc::new(FakeGenerator::new([
            vec![
                call(
                    "task1",
                    "task",
                    json!({"name":"audit", "agent":"reviewer", "prompt":"Inspect"}),
                ),
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![AiEvent::Stop(StopReason::Stop)],
        ]));
        let (exit, state) =
            run_named_tasks(&fx, &generator, CancelToken::new(), None, vec![definition]);
        assert_eq!(exit, ExitReason::Completed);
        assert_eq!(generator.calls().len(), 2);
        assert_eq!(
            state
                .items
                .values()
                .find(|item| item.tool_name.as_deref() == Some("task"))
                .unwrap()
                .ok,
            Some(false)
        );
    }
}

#[test]
fn unknown_named_task_is_not_silently_run_with_parent_authority() {
    // Catches: an unknown name falling back to an unrestricted ordinary child.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "task1",
                "task",
                json!({"name":"audit", "agent":"missing", "prompt":"Inspect"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (exit, state) =
        run_named_tasks(&fx, &generator, CancelToken::new(), None, vec![reviewer()]);
    assert_eq!(exit, ExitReason::Completed);
    assert_eq!(generator.calls().len(), 2);
    assert_eq!(
        state
            .items
            .values()
            .find(|item| item.tool_name.as_deref() == Some("task"))
            .unwrap()
            .ok,
        Some(false)
    );
}

struct NetworkAttempt;
impl TypedTool for NetworkAttempt {
    type Params = ReadParams;
    fn name(&self) -> &str {
        "network_attempt"
    }
    fn description(&self) -> &str {
        "attempt a network effect"
    }
    fn prepare_typed(
        &self,
        params: ReadParams,
        _: &PrepareCtx<'_>,
    ) -> Result<PreparedCall, ToolError> {
        Ok(PreparedCall::new(
            self.name(),
            Op::ProtocolConnect {
                target: ego_core::permit::NetworkTarget::parse(&params.path)
                    .map_err(|error| ToolError::InvalidParams(error.to_string()))?,
            },
        ))
    }
    fn execute<'a, 'io>(
        &'a self,
        _: PreparedCall,
        _: &'a dyn GuardedIo<'io>,
    ) -> BoxFuture<'a, Result<ToolResult, ToolError>>
    where
        'io: 'a,
    {
        panic!("offline parent's denied network effect reached execution")
    }
}

#[test]
fn task_child_keeps_offline_posture_and_cannot_drop_parent_network_denial() {
    // Catches: offline child advertising online posture or losing the parent network ceiling.
    let mut fx = Fixture::new(vec![]).with_rules(&[], &["net(*)"]);
    fx.registry.push(Arc::new(Typed(NetworkAttempt)));
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call(
                "task1",
                "task",
                json!({"name":"offline", "prompt":"try network"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            call(
                "net1",
                "network_attempt",
                json!({"path":"api.example.test:443"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (_, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    let requests = generator.calls();
    for request in &requests[..2] {
        assert!(request.messages.messages().iter().flat_map(|message| &message.content).any(|block| {
                    matches!(block, ContentBlock::Text { text } if text.contains("sandbox: workspace; network: offline"))
                }), "parent and child must both receive the authoritative offline context");
    }
    assert_eq!(
        state
            .items
            .values()
            .find(|item| item.tool_name.as_deref() == Some("task"))
            .unwrap()
            .ok,
        Some(false)
    );
}

#[derive(Debug, Default)]
struct NamedHuman(Mutex<Vec<PermissionRequest>>);
impl HumanApprover for NamedHuman {
    fn decide<'a>(
        &'a self,
        _: ItemId,
        request: &'a PermissionRequest,
    ) -> BoxFuture<'a, PermissionDecision> {
        self.0.lock().unwrap().push(request.clone());
        Box::pin(futures::future::ready(PermissionDecision::Deny))
    }
}

#[test]
fn task_child_permission_reaches_parent_human_with_name_without_autoapproval() {
    // Catches: a dropped, unnamed or automatically approved child permission.
    let mut fx = Fixture::new(vec![]).with_write_tool();
    let human = Arc::new(NamedHuman::default());
    fx.policy_source = Arc::new(FixedPolicySource {
        mode: Mode::Default,
        permissions: Ruleset::default(),
        human: Some(human.clone()),
    });
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call("task1", "task", json!({"name":"review", "prompt":"child"})),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            call(
                "write1",
                "fake_write",
                json!({"path":"/ws/note.txt", "contents":"bad"}),
            ),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (_, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    let requests = human.0.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].child_name(), Some("review"));
    assert_eq!(requests[0].tool(), "fake_write");
    assert_eq!(
        state
            .items
            .values()
            .find(|i| i.tool_name.as_deref() == Some("task"))
            .unwrap()
            .ok,
        Some(false)
    );
}

#[test]
fn task_books_child_usage_once_and_returns_only_masked_bounded_final_text() {
    // Catches: unmetered/double-booked spend, child transcript leakage, and unmasked task results.
    let fx = Fixture::new(vec![]);
    let child_text = format!("{TASK_SECRET}{}", "é".repeat(40_000));
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call("task1", "task", json!({"name":"review", "prompt":"child"})),
            AiEvent::Usage(tokens(1, 0, 0, 1)),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            AiEvent::TextDelta { text: child_text },
            AiEvent::Usage(tokens(3, 0, 0, 2)),
            AiEvent::Stop(StopReason::Stop),
        ],
        vec![
            AiEvent::Usage(tokens(0, 0, 0, 0)),
            AiEvent::Stop(StopReason::Stop),
        ],
    ]));
    let (_, state) = run_tasks(&fx, &generator, CancelToken::new(), None);
    assert_eq!(state.usage.uncached_input_tokens, 4);
    assert_eq!(state.usage.output_tokens, 3);
    assert_eq!(state.cost.known(), Some(&usd("0.000057")));
    let task = state
        .items
        .values()
        .find(|i| i.tool_name.as_deref() == Some("task"))
        .unwrap();
    let result = task.tool_result.as_ref().unwrap().model_text();
    assert!(!result.contains(TASK_SECRET));
    assert!(result.contains("[REDACTED]"));
    let parent_request = serde_json::to_string(generator.calls().last().unwrap()).unwrap();
    assert!(!parent_request.contains(TASK_SECRET));
    assert!(parent_request.contains("[REDACTED]"));
    assert!(result.len() <= 65_536);
    assert!(
        task.tool_result
            .as_ref()
            .unwrap()
            .model_text()
            .contains("truncated")
    );
    assert_eq!(
        state
            .items
            .values()
            .filter(|i| i.kind == ItemKind::Assistant)
            .count(),
        0
    );
    assert_eq!(
        fx.store
            .events()
            .iter()
            .filter(|ev| matches!(
                ev.kind,
                EventKind::GenerationStarted {
                    role: GenerationRole::Subagent,
                    ..
                }
            ))
            .count(),
        1
    );
    assert!(state.refusals.is_empty());
}

#[test]
fn task_cumulative_token_ceiling_includes_parent_spend() {
    // Catches: a child resetting the cumulative token allowance.
    let fx = Fixture::new(vec![]);
    let generator = Arc::new(FakeGenerator::new([
        vec![
            call("task1", "task", json!({"name":"review", "prompt":"child"})),
            AiEvent::Usage(tokens(10, 0, 0, 0)),
            AiEvent::Stop(StopReason::ToolUse),
        ],
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let (exit, state) = run_tasks(&fx, &generator, CancelToken::new(), Some(10));
    assert_eq!(exit, ExitReason::Budget);
    assert_eq!(
        generator.calls().len(),
        1,
        "child spent beyond the parent token ceiling"
    );
    assert_eq!(
        state
            .items
            .values()
            .find(|i| i.tool_name.as_deref() == Some("task"))
            .unwrap()
            .ok,
        Some(false)
    );
}
struct ConcurrentCancelGenerator {
    calls: AtomicUsize,
    cancel: CancelToken,
}
impl Generator for ConcurrentCancelGenerator {
    fn ensure_expressible(
        &self,
        _: &GenRequest,
    ) -> Result<(), ego_core::generator::port::RequestExpressibilityError> {
        Ok(())
    }
    fn generate(&self, _: GenRequest, attempt: GenerationAttempt) -> AttemptStream {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            return AttemptStream::new(
                attempt,
                Box::pin(futures::stream::iter(vec![
                    call("one", "task", json!({"name":"one","prompt":"first"})),
                    call("two", "task", json!({"name":"two","prompt":"second"})),
                    AiEvent::Stop(StopReason::ToolUse),
                ])),
            );
        }
        if n == 2 {
            self.cancel.cancel(CancelCause::User);
        }
        AttemptStream::new(attempt, Box::pin(futures::stream::pending()))
    }
}

#[test]
fn task_batch_starts_both_children_and_cancellation_settles_every_attempt() {
    // Catches: sequential children deadlocking, orphan streams or unpaid cancellation.
    let fx = Fixture::new(vec![]);
    let cancel = CancelToken::new();
    let generator = Arc::new(ConcurrentCancelGenerator {
        calls: AtomicUsize::new(0),
        cancel: cancel.clone(),
    });
    let watchdog_cancel = cancel.clone();
    let (stop, watchdog_rx) = std::sync::mpsc::channel();
    let watchdog = std::thread::spawn(move || {
        if watchdog_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .is_err()
        {
            watchdog_cancel.cancel(CancelCause::User);
        }
    });
    let (exit, state) = run_tasks(&fx, &generator, cancel, None);
    let _ = stop.send(());
    watchdog.join().unwrap();
    assert_eq!(
        generator.calls.load(Ordering::SeqCst),
        3,
        "both children must reach generation before cancellation"
    );
    assert_eq!(exit, ExitReason::Cancelled(CancelCause::User));
    assert!(state.live_attempts.is_empty());
    let tasks: Vec<_> = state
        .items
        .values()
        .filter(|i| i.tool_name.as_deref() == Some("task"))
        .collect();
    assert_eq!(tasks.len(), 2);
    assert!(tasks.iter().all(|task| {
        task.ok == Some(false)
            && task
                .tool_result
                .as_ref()
                .unwrap()
                .model_text()
                .contains("Child ended: cancelled by the user after")
    }));
    assert!(state.refusals.is_empty());
}

const PACKET_A: &str = "Task: audit the cache layer. Acceptance criteria: every eviction path is listed; no file is modified. Report to me (the coordinator) the result, the evidence and every blocker.";
const PACKET_B: &str = "Task: audit the retry layer. Acceptance criteria: every backoff constant is listed; no file is modified. Report to me (the coordinator) the result, the evidence and every blocker.";

/// Root: asks for two independent children, first thin, then briefed.
/// Children: each waits until the other has also reached generation.
struct RendezvousGenerator {
    calls: AtomicUsize,
    children_started: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<String>>>,
    started_at: Arc<Mutex<Vec<std::time::Instant>>>,
}
impl Generator for RendezvousGenerator {
    fn ensure_expressible(
        &self,
        _: &GenRequest,
    ) -> Result<(), ego_core::generator::port::RequestExpressibilityError> {
        Ok(())
    }
    fn generate(&self, request: GenRequest, attempt: GenerationAttempt) -> AttemptStream {
        self.requests
            .lock()
            .unwrap()
            .push(serde_json::to_string(&request).unwrap());
        let batch = |ids: [&str; 2], first: &str, second: &str| {
            vec![
                call(ids[0], "task", json!({"name":"cache", "prompt":first})),
                call(ids[1], "task", json!({"name":"retry", "prompt":second})),
                AiEvent::Stop(StopReason::ToolUse),
            ]
        };
        let events = match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => batch(["one", "two"], PACKET_A, PACKET_B),
            1 | 2 => {
                self.started_at
                    .lock()
                    .unwrap()
                    .push(std::time::Instant::now());
                self.children_started.fetch_add(1, Ordering::SeqCst);
                let started = Arc::clone(&self.children_started);
                let rendezvous = futures::stream::once(futures::future::poll_fn(move |cx| {
                    if started.load(Ordering::SeqCst) >= 2 {
                        std::task::Poll::Ready(())
                    } else {
                        cx.waker().wake_by_ref();
                        std::task::Poll::Pending
                    }
                }));
                let done = futures::stream::iter(vec![
                    AiEvent::TextDelta {
                        text: "done".to_owned(),
                    },
                    AiEvent::Stop(StopReason::Stop),
                ]);
                return AttemptStream::new(
                    attempt,
                    Box::pin(rendezvous.flat_map(move |()| done.clone())),
                );
            }
            _ => vec![AiEvent::Stop(StopReason::Stop)],
        };
        AttemptStream::new(attempt, Box::pin(futures::stream::iter(events)))
    }
}

#[test]
fn parallel_children_start_together_and_each_packet_is_complete() {
    // Catches: serialized children (the second never reaches generation
    // while the first waits for it) and a child request that drops the
    // parent's task, acceptance criteria or reporting contract.
    let fx = Fixture::new(vec![]);
    let cancel = CancelToken::new();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let generator = Arc::new(RendezvousGenerator {
        calls: AtomicUsize::new(0),
        children_started: Arc::new(AtomicUsize::new(0)),
        requests: Arc::clone(&requests),
        started_at: Arc::new(Mutex::new(Vec::new())),
    });
    let watchdog_cancel = cancel.clone();
    let (stop, watchdog_rx) = std::sync::mpsc::channel();
    let watchdog = std::thread::spawn(move || {
        if watchdog_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .is_err()
        {
            watchdog_cancel.cancel(CancelCause::User);
        }
    });
    let (exit, state) = run_task_host_case(
        &fx,
        &generator,
        cancel,
        None,
        vec![],
        vec![],
        TaskHost {
            orchestration_guidance: true,
            ..TaskHost::default()
        },
    );
    let _ = stop.send(());
    watchdog.join().unwrap();
    assert_eq!(exit, ExitReason::Completed, "children waited on each other");
    let requests = requests.lock().unwrap();
    // Root, child, child, then the final root request.
    assert_eq!(requests.len(), 4);
    assert!(
        requests[0].contains("You are coordinating delegated work for this session."),
        "the first call must see the briefing rules"
    );
    for (child, packet) in [(&requests[1], PACKET_A), (&requests[2], PACKET_B)] {
        assert!(child.contains(packet), "child lost the parent's packet");
        assert!(
            child.contains("Return a bounded report with the result, evidence"),
            "child lacks the reporting contract"
        );
        assert!(
            child.contains("report the blocker to the parent"),
            "child lacks the blocker route"
        );
    }
    let results: Vec<_> = state
        .items
        .values()
        .filter(|i| i.tool_name.as_deref() == Some("task") && i.ok == Some(true))
        .collect();
    assert_eq!(results.len(), 2, "both children return to the parent");
}

// Catches: unscoped/current-provider facts or provider-local number collisions
// override an explicitly selected account, or introspection needs an exec tool.
#[test]
fn model_catalogue_account_scope_works_without_subprocess_tools() {
    use ego_core::config::ConnectionAccess;
    use ego_core::generator::capabilities::ReasoningEffortSupport;
    use ego_core::model_catalogue::{
        CatalogueAccount, CatalogueModel, CatalogueProvider, ModelCatalogue,
    };
    let cases = [
        (
            "a1",
            json!({"provider":"anthropic","account":1}),
            Some("unknown"),
        ),
        (
            "a2",
            json!({"provider":"anthropic","account":2}),
            Some("credential_not_observed"),
        ),
        (
            "b1",
            json!({"provider":"other","account":1}),
            Some("source_unreachable"),
        ),
        ("stale", json!({"provider":"other","account":2}), None),
    ];
    let mut calls: Vec<_> = cases
        .iter()
        .map(|(id, args, _)| call(id, "model_catalogue", args.clone()))
        .collect();
    calls.push(call(
        "list",
        "model_catalogue",
        json!({"provider":"anthropic"}),
    ));
    for (id, args) in [
        ("no_provider", json!({"account":1})),
        ("zero", json!({"provider":"anthropic","account":0})),
        ("unknown", json!({"provider":"anthropic","account":3})),
        ("bad_provider", json!({"provider":"missing","account":1})),
    ] {
        calls.push(call(id, "model_catalogue", args));
    }
    calls.push(AiEvent::Stop(StopReason::ToolUse));
    let generator = Arc::new(FakeGenerator::new([
        calls,
        vec![AiEvent::Stop(StopReason::Stop)],
    ]));
    let accounts = cases
        .iter()
        .map(|(_, args, availability)| {
            let provider = args["provider"].as_str().unwrap();
            CatalogueAccount {
                provider: provider.into(),
                account: args["account"].as_u64().unwrap() as u32,
                access: ConnectionAccess::Oauth,
                credential: if *availability == Some("credential_not_observed") {
                    "not_observed"
                } else {
                    "present"
                }
                .into(),
                snapshot: availability.map(|_| format!("{provider}-{}", args["account"])),
                models: availability
                    .map(|availability| {
                        vec![CatalogueModel {
                            id: format!("{provider}/shared"),
                            purpose: None,
                            efforts: ReasoningEffortSupport::Unknown,
                            selection_allowed: false,
                            availability: availability.into(),
                            freshness: "cached".into(),
                            provenance: "supplied".into(),
                        }]
                    })
                    .unwrap_or_default(),
            }
        })
        .collect();
    let fx = Fixture::new(vec![]);
    // No effect tools are registered, including exec. The real turn routes the native call.
    let (exit, state) = run_task_host_case(
        &fx,
        &generator,
        CancelToken::new(),
        None,
        vec![],
        vec![],
        TaskHost {
            catalogue: Some(ModelCatalogue {
                snapshot: "captured-fixture".into(),
                accounts,
                providers: ["anthropic", "other"]
                    .into_iter()
                    .map(|id| CatalogueProvider {
                        id: id.into(),
                        configured: None,
                    })
                    .collect(),
                models: vec![],
                effort_ceiling: None,
            }),
            ..TaskHost::default()
        },
    );
    assert_eq!(exit, ExitReason::Completed);
    let result = |id: &str| {
        state
            .items
            .values()
            .find(|item| item.call_id.as_deref() == Some(id))
            .unwrap()
    };
    for (id, args, availability) in cases {
        let item = result(id);
        assert_eq!(item.ok, Some(true), "{id}: {}", tool_result_text(item));
        let value: serde_json::Value = serde_json::from_str(&tool_result_text(item)).unwrap();
        assert_eq!(value["scope"]["provider"], args["provider"]);
        assert_eq!(value["scope"]["account"], args["account"]);
        assert_eq!(value["current"]["model"], generator.calls()[0].model);
        if let Some(expected) = availability {
            assert_eq!(value["models"][0]["availability"], expected);
            assert_eq!(value["models"][0]["freshness"], "cached");
            assert_eq!(value["models"][0]["selection_allowed"], false);
        } else {
            assert_eq!(value["models"], json!([]));
            assert!(value["scope"]["snapshot"].is_null());
        }
    }
    let listing: serde_json::Value =
        serde_json::from_str(&tool_result_text(result("list"))).unwrap();
    assert_eq!(listing["accounts"].as_array().unwrap().len(), 2);
    assert!(listing["accounts"][0].get("models").is_none());
    assert!(listing["accounts"][0].get("connection").is_none());
    assert!(listing["accounts"][0].get("key_env").is_none());
    for (id, message) in [
        ("no_provider", "requires provider"),
        ("zero", "positive stable"),
        ("unknown", "unknown catalogue account 3"),
        ("bad_provider", "unknown catalogue provider"),
    ] {
        assert_eq!(result(id).ok, Some(false), "{id}");
        assert!(tool_result_text(result(id)).contains(message), "{id}");
    }
}
