//! Compose the CLI turn loop over a host's admitted session and effect scope.

use super::*;
use ego_core::store::evidence::EvidenceRef;
use ego_core::turn::{ChildDefaults, PROVIDER_RECOVERY_HORIZON, RootGrantPort};

pub(super) struct GenerationSetup {
    pub(super) policy_source: Arc<dyn GenerationPolicySource>,
    pub(super) gate: SharedBudgetGate,
    pub(super) config: TurnConfig,
    pub(super) admission: Arc<EvidenceAdmissionService>,
    pub(super) invocation: RunInvocationId,
}

pub(super) fn generation_runtime(
    source: &Arc<model::CliGenerationModelSource>,
    ports: &Arc<RunEffectPorts>,
    cancel: &CancelToken,
    deadline: Option<Instant>,
    setup: GenerationSetup,
) -> GenerationRuntime {
    GenerationRuntime {
        source: source.bind(
            source.provider_http(Arc::clone(ports)),
            cancel.clone(),
            deadline,
        ),
        policy_source: setup.policy_source,
        gate: setup.gate,
        config: setup.config,
        admission: setup.admission,
        invocation: setup.invocation,
        retry_pause: Arc::new(TokioRetryPause),
    }
}

// Hooks and tools share the same guarded ports and known secret values.
pub(super) fn tool_effect_ports<'a>(
    active: &'a ActiveSession<'_>,
    ports: &'a RunEffectPorts,
    cancel: &CancelToken,
    deadline: Option<Instant>,
) -> ToolEffectPorts<'a> {
    ToolEffectPorts::new(
        &active.checkpoint_fs,
        ports.process(),
        active.evidence(),
        ports.resolver_handle(),
        ports.one_hop_handle(),
        ports.duplex_handle(),
    )
    .with_secret_values(ego_tools::secrets::from_env())
    .with_cancel(cancel.clone())
    .with_deadline(deadline)
}

pub(super) struct LiveTurn<'session> {
    pub(super) child_defaults: ChildDefaults,
    pub(super) skill_review: bool,
    pub(super) skill_owner: Arc<CliSkillInvocationOwner<'session>>,
    pub(super) goal: Option<String>,
    pub(super) goal_turns: Option<u32>,
    pub(super) goal_ceilings: Ceilings,
    pub(super) worker: bool,
    pub(super) root_grants: Option<Arc<dyn RootGrantPort>>,
    pub(super) mcp_task_ledger: Option<Arc<ego_core::mcp::McpTaskLedger>>,
    pub(super) pause: Option<PauseToken>,
    pub(super) automatic_compaction: Option<ego_core::compact::ContextPercent>,
    pub(super) recovered_policy: Option<Arc<PolicyEngine>>,
    pub(super) inherited_effect_tools: Option<Arc<BTreeSet<String>>>,
}

pub(super) enum TurnPurpose<'session> {
    Live(LiveTurn<'session>),
    Compaction {
        last_request: Option<GenRequest>,
        source_tools: Option<Vec<ToolDescriptor>>,
    },
}

/// The interactive seat can activate context requests and carry detached execs.
pub(super) struct InteractiveTurnPolicy {
    pub(super) context_clear: bool,
    pub(super) context_interval: u32,
}

impl From<&Args> for InteractiveTurnPolicy {
    fn from(args: &Args) -> Self {
        Self {
            context_clear: args.context_clear,
            context_interval: args.context_interval,
        }
    }
}

pub(super) struct TurnHost<'turn, 'session> {
    pub(super) purpose: TurnPurpose<'session>,
    pub(super) interactive: Option<InteractiveTurnPolicy>,
    pub(super) hooks: Option<&'turn SessionHookComposition<'session>>,
    pub(super) skill_workspace: Option<&'turn Path>,
    pub(super) mcp_runtime: Option<&'turn dyn McpRuntimeBinding>,
    pub(super) offer_mcp_batch: bool,
    pub(super) provider_recovery: bool,
    pub(super) elicitor: Option<Arc<dyn Elicitor>>,
    pub(super) trust: Trust,
}

pub(super) struct TurnLoopBuild<'turn, 'session> {
    pub(super) journal: SharedJournal<'session>,
    pub(super) cancel: &'turn CancelToken,
    pub(super) runtime: GenerationRuntime,
    pub(super) effects: ToolEffectPorts<'turn>,
    pub(super) registry: &'turn [RegisteredTool],
    pub(super) admitted_tools: Option<Arc<dyn AdmittedToolSource>>,
    pub(super) cwd: &'turn Path,
    pub(super) judge: Option<&'turn RunConfinement>,
    pub(super) observation: ExecObservation,
    pub(super) probe_evidence: Option<EvidenceRef>,
}

pub(super) enum TurnLoopBuildError {
    ToolCatalogue(String),
    NamedAgents(String),
    Runtime(String),
}

impl From<TurnLoopBuildError> for RunTermination {
    fn from(error: TurnLoopBuildError) -> Self {
        match error {
            TurnLoopBuildError::ToolCatalogue(error) => Self::Failed {
                message: format!("the admitted MCP tool catalogue is invalid: {error}"),
            },
            TurnLoopBuildError::NamedAgents(message) => Self::UsageError { message },
            TurnLoopBuildError::Runtime(message) => Self::Failed { message },
        }
    }
}

impl From<TurnLoopBuildError> for CompactionError {
    fn from(error: TurnLoopBuildError) -> Self {
        let message = match error {
            TurnLoopBuildError::ToolCatalogue(message)
            | TurnLoopBuildError::NamedAgents(message)
            | TurnLoopBuildError::Runtime(message) => message,
        };
        Self::Internal(message)
    }
}

pub(super) fn build_turn_loop<'session: 'turn, 'turn>(
    active: &'session ActiveSession<'_>,
    input: TurnLoopBuild<'turn, 'session>,
    host: TurnHost<'turn, 'session>,
) -> Result<TurnLoop<'session, 'turn>, TurnLoopBuildError> {
    let TurnLoopBuild {
        journal,
        cancel,
        runtime,
        effects,
        registry,
        admitted_tools,
        cwd,
        judge,
        observation,
        probe_evidence,
    } = input;
    let cwd_path = CanonPath::new(cwd);
    let mut tools = match admitted_tools {
        Some(source) => Tools::from_registry_with_source(registry, source, effects, cwd_path)
            .map_err(|error| TurnLoopBuildError::ToolCatalogue(error.to_string()))?,
        None => Tools::from_registry(registry, effects, cwd_path),
    };
    if let TurnPurpose::Live(live) = &host.purpose {
        let agents = crate::named_agents::discover(cwd, host.trust)
            .map_err(|error| TurnLoopBuildError::NamedAgents(error.0))?;
        tools = tools
            .with_named_agents(agents)
            .with_child_defaults(live.child_defaults.clone());
    }
    if let Some(resume) = host.mcp_runtime.and_then(McpRuntimeBinding::resume_sealer) {
        tools = tools
            .with_resume(resume)
            .with_mcp_batch(host.offer_mcp_batch);
    }
    if let Some(root) = host.skill_workspace
        && let Some(user) = crate::config::ego_home()
    {
        let roots = ego_core::skill::SkillResourceRoots::new(
            PathBuf::from("/etc/ego"),
            user,
            root.join(".ego"),
        )
        .with_project_dir(root.to_path_buf());
        tools = tools.with_skill_resource_roots(roots);
    }
    let mut loop_ = TurnLoop::from_shared_journal(
        active.id(),
        journal,
        active.run_evidence(),
        cancel.clone(),
        runtime,
        tools,
    )
    .map_err(|error| TurnLoopBuildError::Runtime(error.to_string()))?
    .with_provider_recovery(host.provider_recovery.then_some(PROVIDER_RECOVERY_HORIZON));
    if let Some(hooks) = host.hooks {
        loop_ = loop_
            .with_hook_binding(
                hooks.state.clone(),
                Arc::clone(&hooks.binding),
                hooks.mcp.as_ref().map(Arc::clone),
            )
            .map_err(|error| TurnLoopBuildError::Runtime(error.to_string()))?;
    }
    if let Some(policy) = host.interactive {
        loop_ = loop_
            .with_context_policy(policy.context_clear, policy.context_interval)
            .with_detached_exec_handover(true);
    } else {
        loop_ = loop_.without_context_changes();
    }
    if let Some(replayed) = active.replayed() {
        loop_ = loop_.with_replayed_context(replayed);
    }
    loop_ = match host.purpose {
        TurnPurpose::Live(live) => configure_live_turn(loop_, live)?,
        TurnPurpose::Compaction {
            last_request,
            source_tools,
        } => {
            let loop_ = loop_.with_last_generation_request(last_request);
            match source_tools {
                Some(tools) => loop_.with_compaction_source_tools(tools),
                None => loop_,
            }
        }
    };
    if let Some(elicitor) = host.elicitor {
        loop_ = loop_.with_elicitor(elicitor);
    }
    if let Some(confinement) = judge {
        loop_ = loop_.with_judge(JudgeContext {
            confinement: confinement.clone(),
            exec_caps: observation.capabilities(),
        });
    }
    Ok(with_permission_analysis(loop_, host.trust)
        .with_execution_observation(observation, probe_evidence))
}

fn configure_live_turn<'session: 'turn, 'turn>(
    loop_: TurnLoop<'session, 'turn>,
    live: LiveTurn<'session>,
) -> Result<TurnLoop<'session, 'turn>, TurnLoopBuildError> {
    let mut loop_ = loop_
        .with_skill_review(live.skill_review)
        .with_skill_review_cache(crate::skill_review_cache::for_process(live.skill_review))
        .with_remote_skill_consent(
            crate::remote_skill_consent::FileRemoteSkillConsent::for_process(),
        )
        .with_goal(live.goal, live.goal_turns)
        .with_goal_policy(live.goal_ceilings)
        // The manager can reprompt its children even without its CLI on PATH.
        .with_external_reprompt(ego_tools::host::managed(
            ego_tools::host::session_marker().as_deref(),
        ))
        .with_skill_invocation_port(live.skill_owner.clone())
        .with_background_task_port(live.skill_owner);
    if let Some(pause) = live.pause {
        loop_ = loop_.with_pause_token(pause);
    }
    if let Some(threshold) = live.automatic_compaction {
        loop_ = loop_
            .with_automatic_compaction()
            .with_compaction_threshold(threshold);
    }
    if let Some(policy) = live.recovered_policy {
        loop_ = loop_
            .with_hook_policy(policy)
            .map_err(TurnLoopBuildError::Runtime)?;
    }
    if let Some(tools) = live.inherited_effect_tools {
        loop_ = loop_.with_effect_tool_ceiling(tools);
    }
    if let Some(grants) = live.root_grants {
        loop_ = loop_.with_root_grants(grants);
    }
    if let Some(port) = live.mcp_task_ledger {
        loop_ = loop_.with_mcp_task_ledger(port);
    }
    // Replay can replace the prompt snapshot. Select the live session role afterward.
    Ok(if live.worker {
        loop_.with_internal_child_role()
    } else {
        loop_.with_orchestration_guidance()
    })
}
