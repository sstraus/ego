//! The `RunExecutor` this binary hands the controller, and the adapters it
//! owns.
//!
//! `ego-core` decides *whether* a turn may run; everything here is what
//! actually happens when it may — the executor, the authority that answers a
//! child's ceiling, the compaction command, and the small projections between
//! a `RunTermination` and the typed answers the controller expects.
//!
//! Split out of `run.rs` because it is the one cluster in that file with a
//! single caller and a single trait to satisfy: the controller calls
//! `RunExecutor`, and nothing else in the CLI needs to see how it is met.

//!
//! The parent's namespace is glob-imported deliberately. This is a file split
//! for navigability, not a decoupling: the executor legitimately reaches back
//! into the composition pipeline it sits in — `settings`, `prepared_materials`,
//! `generation_preflight`, `effect_scope` — because preparing a turn is what
//! it exists to do. Ninety explicit imports would restate the parent module
//! and claim an independence this code does not have.
use super::*;

/// Retries an ACP turn spends on a transient provider failure that showed
/// nothing, before it settles as a known failure.
///
/// Boss decision 2026-10-05 (story 288-f994): a human watching an AI chat is
/// served better by six visible retries with backoff than by a turn that dies
/// on the first overload. A headless `ego run` uses two finite retries by
/// default; a script can select `--retry 0` and own recovery after exit 4.
pub(super) const ACP_PROVIDER_RETRIES: u32 = crate::cli::INTERACTIVE_PROVIDER_RETRIES;

pub(super) fn public_result_artifact(
    result: Value,
) -> Result<PublishedRunArtifact, RunExecutorError> {
    match result {
        Value::String(text) => Ok(PublishedRunArtifact::output(
            "text/plain",
            text.into_bytes(),
        )),
        structured => serde_json::to_vec(&structured)
            .map(|bytes| PublishedRunArtifact::output("application/json", bytes))
            .map_err(|error| RunExecutorError::new(error.to_string())),
    }
}

pub(super) fn run_executor_error(termination: RunTermination) -> RunExecutorError {
    RunExecutorError::new(match termination {
        RunTermination::UsageError { message }
        | RunTermination::Provider { message }
        | RunTermination::ContextOverflow { message }
        | RunTermination::Failed { message } => message,
        other => format!(
            "the prepared run stopped before submission: {}",
            other.exit_reason()
        ),
    })
}

pub(super) fn settlement(termination: RunTermination) -> Result<RunSettlement, RunExecutorError> {
    match termination {
        RunTermination::Done | RunTermination::TaskFailed | RunTermination::MaxTurns => {
            Ok(RunSettlement::completed())
        }
        RunTermination::PermissionRequired { action, by } => {
            Ok(RunSettlement::permission_required(action, by))
        }
        RunTermination::TimedOut => Ok(RunSettlement::cancelled(CancelReason::Timeout)),
        RunTermination::Signalled(Signal::Int) => Ok(RunSettlement::cancelled(CancelReason::User)),
        RunTermination::Signalled(Signal::Term) => Ok(RunSettlement::cancelled(CancelReason::Host)),
        RunTermination::BudgetExceeded => Ok(RunSettlement::completed()),
        RunTermination::ContextOverflow { .. } => Ok(RunSettlement::ContextOverflow),
        // A known failure, not an executor error: the turn ended and its
        // effect is known, so the run settles and the next prompt is admitted.
        // A post-submission UsageError also records a known refusal (such as
        // HTTP 400). Lost provider output is not an open Ego tool effect.
        RunTermination::UsageError { message } | RunTermination::Provider { message } => {
            Ok(RunSettlement::Interrupted {
                diagnostic: Some(message),
            })
        }
        // Not the catch-all below: an executor error says the run could not
        // be carried out, and a paused run was carried out exactly as far as
        // it was asked to go. It is a settlement, and the one the host that
        // asked for it is waiting to read.
        RunTermination::Paused => Ok(RunSettlement::Paused),
        // Pending input is a known boundary, not an ambiguous execution.
        // Keep the diagnostic and durable question available for explicit resume.
        RunTermination::QuestionRequired { question } => Ok(RunSettlement::Interrupted {
            diagnostic: Some(format!(
                "question {} still requires an answer",
                question.as_ref().id
            )),
        }),
        termination => Err(run_executor_error(termination)),
    }
}

#[derive(Default)]
struct CliRunAuthority {
    state: Mutex<CliRunAuthorityState>,
}

#[derive(Default)]
struct CliRunAuthorityState {
    active: Option<CancelToken>,
    pending_interrupt: bool,
    /// The hold this run is under, or the one it will start under.
    ///
    /// Two fields for one fact, exactly as cancellation has two: `holding`
    /// is the token a live turn is watching, and `pending_pause` is a
    /// request that arrived before there was one. Without the second, a
    /// pause racing the start of a run would be dropped and the host would
    /// be told a hold was in place that nothing was honouring.
    holding: Option<PauseToken>,
    pending_pause: Option<RequestId>,
    settlement: Option<RunSettlement>,
    observers: Vec<Waker>,
}

impl CliRunAuthority {
    fn begin(&self, cancel: CancelToken) -> (CancelToken, PauseToken) {
        let mut state = self.state.lock().expect("CLI run authority");
        if state.pending_interrupt {
            state.pending_interrupt = false;
            cancel.cancel(CancelCause::User);
        }
        let pause = PauseToken::new();
        if let Some(request) = state.pending_pause.take() {
            pause.pause(request);
        }
        state.active = Some(cancel.clone());
        state.holding = Some(pause.clone());
        state.settlement = None;
        (cancel, pause)
    }

    fn interrupt(&self) {
        let mut state = self.state.lock().expect("CLI run authority");
        match state.active.as_ref() {
            Some(cancel) => cancel.cancel(CancelCause::User),
            None => state.pending_interrupt = true,
        }
    }

    fn hold(&self, request: RequestId) {
        let mut state = self.state.lock().expect("CLI run authority");
        match state.holding.as_ref() {
            Some(pause) => pause.pause(request),
            None => {
                // First writer wins here too, and for the reason
                // `PauseToken::pause` gives: the boundary that eventually
                // happens belongs to whoever asked for it first.
                state.pending_pause.get_or_insert(request);
            }
        }
    }

    fn complete(&self, settlement: RunSettlement) {
        let observers = {
            let mut state = self.state.lock().expect("CLI run authority");
            state.active = None;
            state.holding = None;
            state.settlement = Some(settlement);
            std::mem::take(&mut state.observers)
        };
        for observer in observers {
            observer.wake();
        }
    }

    async fn observe(&self) -> RunSettlement {
        futures::future::poll_fn(|context| {
            let mut state = self.state.lock().expect("CLI run authority");
            match state.settlement.clone() {
                Some(settlement) => std::task::Poll::Ready(settlement),
                None => {
                    if !state
                        .observers
                        .iter()
                        .any(|observer| observer.will_wake(context.waker()))
                    {
                        state.observers.push(context.waker().clone());
                    }
                    std::task::Poll::Pending
                }
            }
        })
        .await
    }
}

/// ACP sessions that have made a generation request in this process.
pub(super) type LaunchPrompts = Mutex<BTreeSet<SessionId>>;

/// Production executor adapter for controller-owned headless turns.
#[derive(Clone)]
pub struct CliRunExecutor {
    pub(super) launch_prompts: Option<Arc<LaunchPrompts>>,
    pub(super) args: Args,
    pub(super) store: Arc<JsonlStore>,
    pub(super) concurrency: Option<Arc<Semaphore>>,
    pub(super) frozen: Option<Arc<config::FrozenRunConfig>>,
    pub(super) acp_controls: Option<Arc<crate::acp_controls::AcpSessionControls>>,
    pub(super) artifacts: Option<Arc<dyn RunArtifactStore>>,
    pub(super) admission: Arc<EvidenceAdmissionService>,
    pub(super) child_authority: Option<Arc<ChildAuthorityCeiling>>,
    pub(super) child: bool,
    pub(super) token_family: Option<SessionId>,
}

#[derive(Clone)]
pub(super) struct ChildAuthorityCeiling {
    connection: Option<String>,
    live_selection: Option<Arc<model::GenerationSelection>>,
    connections: BTreeMap<String, ego_core::config::ConnectionConfig>,
    parent_model: Option<ModelRef>,
    instance_routes: BTreeSet<String>,
    refresh_commands: BTreeMap<String, String>,
    mode: Mode,
    sandbox: Confinement,
    offline: bool,
    write_scope: Option<PathBuf>,
    permissions: Ruleset,
    ceilings: Ceilings,
}

impl ChildAuthorityCeiling {
    pub(super) fn from_parent(effective: &Effective, confinement: &RunConfinement) -> Self {
        Self {
            connection: effective.connection.clone(),
            live_selection: None,
            connections: effective.connections.clone(),
            parent_model: effective.model.clone(),
            refresh_commands: effective
                .auth
                .iter()
                .filter_map(|(route, auth)| {
                    auth.credential_command
                        .as_ref()
                        .map(|command| (route.clone(), command.clone()))
                })
                .collect(),
            instance_routes: effective
                .providers
                .instances
                .keys()
                .map(|id| id.as_str().to_owned())
                .collect(),
            mode: effective.mode.unwrap_or(Mode::Default),
            sandbox: effective.sandbox.unwrap_or_default(),
            offline: confinement.offline(),
            write_scope: confinement
                .write_scope()
                .map(|scope| scope.root().as_path().to_path_buf()),
            permissions: effective.permissions.clone(),
            ceilings: effective.ceilings.clone(),
        }
    }

    fn inherit_selections(&self, mut selections: RunSelections) -> Result<RunSelections, String> {
        if let Some(scope) = &self.write_scope {
            let root = ego_tools::exec::intersect_write_scopes(
                scope,
                selections.write_scope(),
                Some(scope),
            )?;
            selections = selections.with_write_scope(root.expect("inherited scope"));
        }
        let connection = self
            .live_connection()
            .map(|(id, _)| id)
            .or(self.connection.as_deref());
        if let Some(requested) = selections.connection()
            && Some(requested) != connection
        {
            return Err("child connection differs from the parent account".to_owned());
        }
        Ok(selections.with_connection(connection.map(str::to_owned)))
    }

    fn cross_provider_route<'a>(&self, selections: &'a RunSelections) -> Option<&'a str> {
        let (route, _) = selections.model()?.0.split_once('/')?;
        let parent = self
            .live_connection()
            .map(|(_, account)| account)
            .or_else(|| {
                self.connection
                    .as_ref()
                    .and_then(|id| self.connections.get(id))
            });
        let active = self
            .live_selection
            .as_ref()
            .and_then(|selection| selection.snapshot().ok());
        let parent_vendor = parent.map(|account| account.vendor.as_str()).or_else(|| {
            active
                .as_ref()
                .map(|selection| &selection.identity)
                .or(self.parent_model.as_ref())
                .and_then(|model| model.0.split_once('/'))
                .map(|(route, _)| crate::auth::connection_vendor(route))
        });
        parent_vendor
            .is_some_and(|vendor| vendor != crate::auth::connection_vendor(route))
            .then_some(route)
    }

    /// Seal the credential slot and OAuth refresh source, not secrets or display text.
    fn credential_binding(&self, id: &str, account: &ego_core::config::ConnectionConfig) -> String {
        let route = crate::auth::connection_route(account);
        let refresh = (account.access == ego_core::config::ConnectionAccess::Oauth).then(|| {
            crate::auth::connection_refresh_source(
                &route,
                self.refresh_commands.get(&route).map(String::as_str),
                config::ego_home().as_deref(),
            )
        });
        crate::auth::connection_binding(id, account, refresh.as_ref())
    }

    fn verify_recorded_account(&self, selections: &RunSelections) -> Result<(), String> {
        let Some(binding) = selections.connection_binding() else {
            return Ok(());
        };
        let id = selections
            .connection()
            .ok_or("credential binding has no account ID")?;
        let account = self
            .live_connection()
            .filter(|(live_id, _)| *live_id == id)
            .map(|(_, account)| account)
            .or_else(|| self.connections.get(id));
        if !account.is_some_and(|account| self.credential_binding(id, account) == binding) {
            return Err(crate::auth::CHANGED_CONNECTION_BINDING.into());
        }
        Ok(())
    }

    fn check_inherited_route(&self, selections: &RunSelections) -> Result<(), String> {
        let account = self
            .live_connection()
            .map(|(_, account)| account)
            .or_else(|| {
                self.connection
                    .as_ref()
                    .and_then(|id| self.connections.get(id))
            });
        if let (Some(account), Some((route, _))) = (
            account,
            selections.model().and_then(|model| model.0.split_once('/')),
        ) && !self.instance_routes.contains(route)
            && crate::auth::connection_route(account) != route
        {
            return Err(format!(
                "the inherited account cannot serve child route {route}; select a model on its admitted route"
            ));
        }
        Ok(())
    }

    fn alternate_connection(
        &self,
        selections: &RunSelections,
    ) -> Result<Option<(&str, &ego_core::config::ConnectionConfig)>, String> {
        let Some(route) = self.cross_provider_route(selections) else {
            return Ok(None);
        };
        if self.instance_routes.contains(route) {
            return Err(format!(
                "configured route {route} cannot be rebound by a cross-provider task"
            ));
        }
        let mut accounts = self.connections.iter().filter(|(_, account)| {
            account.vendor == crate::auth::connection_vendor(route)
                && crate::auth::connection_route(account) == route
        });
        let Some((id, account)) = accounts.next() else {
            return Err(format!(
                "no saved account for child route {route}; configure one with 'ego auth login {route}' before retrying"
            ));
        };
        if accounts.next().is_some() {
            return Err(format!(
                "multiple saved accounts for child route {route}; a native task requires an unambiguous account for that route"
            ));
        }
        if selections.connection().is_some_and(|pinned| pinned != id) {
            return Err(format!(
                "saved child account for {route} changed; start a new task instead of rebinding this task"
            ));
        }
        Ok(Some((id.as_str(), account)))
    }

    fn live_connection(&self) -> Option<(&str, &ego_core::config::ConnectionConfig)> {
        self.live_selection.as_ref()?.live_connection()
    }

    pub(super) fn admit(&self, effective: &Effective, offline: bool) -> Result<(), String> {
        if effective.connection != self.connection
            || self.connection.is_none() && would_select_named_account(effective)?
        {
            return Err("child connection differs from the parent account".to_owned());
        }
        let mode = effective.mode.unwrap_or(Mode::Default);
        if !mode_is_no_wider(mode, self.mode) {
            return Err(format!(
                "child profile mode {mode} widens parent mode {}",
                self.mode
            ));
        }
        let sandbox = effective.sandbox.unwrap_or_default();
        if !sandbox.within(self.sandbox) {
            return Err(format!(
                "child profile sandbox {sandbox} widens parent sandbox {}",
                self.sandbox
            ));
        }
        if self.offline && !offline {
            return Err("child profile cannot clear the parent offline ceiling".to_owned());
        }
        let child = &effective.permissions;
        let allows_no_more = child.allow.iter().all(|candidate| {
            self.permissions
                .allow
                .iter()
                .any(|parent| parent.rule() == candidate.rule())
        });
        let denies_no_less = self.permissions.deny.iter().all(|parent| {
            child
                .deny
                .iter()
                .any(|candidate| candidate.rule() == parent.rule())
        });
        if !allows_no_more || !denies_no_less {
            return Err(
                "child profile permissions are not a syntactic narrowing of the parent authority"
                    .to_owned(),
            );
        }
        let mut bounded = effective.ceilings.clone();
        bounded.clamp(&self.ceilings);
        if bounded != effective.ceilings {
            return Err("child profile budget widens the parent ceiling".to_owned());
        }
        Ok(())
    }
}

fn mode_is_no_wider(child: Mode, parent: Mode) -> bool {
    child == Mode::Plan
        || child == parent
        || matches!(parent, Mode::Edits | Mode::Yolo) && !matches!(child, Mode::Yolo)
}

#[derive(Clone)]
pub(crate) struct CliMcpRunPolicy {
    pub(crate) root: ego_core::run::RunRoot,
    pub(crate) model: ModelRef,
    pub(crate) thinking: ThinkingLevel,
    pub(crate) mode: Mode,
    pub(crate) ceilings: Ceilings,
    pub(crate) profile: Option<String>,
}

/// The configuration a protocol server resolves for its workspace.
///
/// Exactly the capture `for_mcp` performs, hoisted so `ego acp` seeds its
/// operator seat from the same resolution its runs will use. Resolving it
/// twice from two code paths is how a picker starts disagreeing with the run
/// it is meant to be steering.
pub(crate) fn protocol_effective(
    root: &Path,
    session_dir: Option<PathBuf>,
    shape: SessionShape,
) -> Result<ego_core::config::Effective, UsageError> {
    let args = protocol_args(session_dir, shape);
    let frozen = config::FrozenRunConfig::capture(root, &args, Trust::Untrusted)?;
    frozen.resolve(&args)
}

/// The headless `Args` every served protocol runs under.
///
/// Everything a protocol cannot have is fixed here; `shape` is the part the
/// launch line owns, so a host that named nothing gets exactly the session it
/// got before these flags existed ([`SessionShape::default`]).
pub(crate) fn protocol_args(session_dir: Option<PathBuf>, shape: SessionShape) -> Args {
    let exclusive = shape.exclusive_read_only;
    Args {
        worktree: None,
        read_only_dir: shape.read_only_dir,
        write_scope: shape.write_scope,
        prompt: None,
        agent_file: None,
        attach: Vec::new(),
        stdin: crate::cli::Stdin::Ambient,
        model: None,
        connection: None,
        account: None,
        offline: false,
        proxy: None,
        sandbox: None,
        thinking: None,
        system: shape.system,
        session_prompt: None,
        append_system: shape.append_system,
        output_style: shape.output_style,
        instructions: shape.instructions,
        bare: shape.bare || exclusive,
        no_hooks: shape.no_hooks || exclusive,
        no_skill_safety_check: shape.no_skill_safety_check,
        trust_workspace: false,
        trust_development_programs: false,
        mode: None,
        allow: shape.allow,
        deny: shape.deny,
        answers: Vec::new(),
        accept_authority_delta: false,
        queue: false,
        fork_for_prompt: false,
        session: SessionChoice::New,
        session_dir,
        artifact_dir: None,
        output: Output::Json,
        output_explicit: false,
        schema: None,
        schema_retries: 0,
        retry: 0,
        provider_recovery: false,
        fallbacks: Vec::new(),
        budget: None,
        max_output_tokens: None,
        goal: None,
        goal_turns: None,
        no_context_tool: false,
        context_clear: false,
        context_interval: 10,
        max_turns: None,
        timeout: None,
        // The empty builtin list wins over configuration; ACP host MCP admission is separate.
        tools: if exclusive {
            Some(Vec::new())
        } else {
            shape.tools
        },
        mcp: Vec::new(),
        mcp_only: false,
        allow_dirs: shape.allow_dirs,
        directory: None,
        set: Vec::new(),
        profile: shape.profile,
        profile_source: shape.profile_source,
        ceiling_profile: None,
        quiet: false,
        no_color: false,
        plain: false,
        vim: false,
        memory: false,
        no_session_compression: false,
        no_checkpoints: false,
        exclusive_read_only: exclusive,
    }
}

/// Compose the one complete pre-effect evidence value used by every CLI host.
pub(super) fn complete_run_context(
    args: &Args,
    effective: &Effective,
    confinement: &RunConfinement,
    cwd: &Path,
    invocation: RunInvocationId,
    run_id: RunId,
    instructions: Vec<InstructionDescriptor>,
) -> Result<RunContextEvidence, UsageError> {
    let session = run_id.session_id();
    let mut auth = effective
        .auth
        .iter()
        .map(|(provider, layer)| (provider.clone(), format!("{layer:?}")))
        .collect::<Vec<_>>();
    auth.sort();
    let mcp_config = effective
        .mcp
        .entries()
        .iter()
        .map(|(name, entry)| (name.as_str().to_owned(), format!("{entry:?}")))
        .collect::<Vec<_>>();
    let config_facts = vec![
        format!("model={:?}", effective.model),
        format!("thinking={:?}", effective.thinking),
        format!("mode={:?}", effective.mode),
        format!("sandbox={:?}", effective.sandbox),
        format!("permissions={:?}", effective.permissions),
        format!("judge={:?}", effective.judge),
        format!("posture={:?}", effective.posture),
        format!("profile={:?}", effective.active_profile),
        format!("session_dir={:?}", effective.session_dir),
        format!("artifact_dir={:?}", effective.artifact_dir),
        format!("ceilings={:?}", effective.ceilings),
        format!("clamped={:?}", effective.clamped),
        format!("ui={:?}", effective.ui),
    ];
    let config_digest = canonical_evidence_digest(&(config_facts, auth, mcp_config))?;
    let mcp = attach_mcp(args, effective, confinement, cwd)?
        .attached
        .into_iter()
        .map(|(name, server, provenance)| {
            let transport = match &server {
                McpServerConfig::Stdio(_) => McpTransportKind::Stdio,
                McpServerConfig::Http(_) => McpTransportKind::Http,
                McpServerConfig::Acp { .. } => McpTransportKind::Acp,
            };
            let provenance_digest = canonical_evidence_digest(&(
                name.as_str(),
                format!("{server:?}"),
                format!("{provenance:?}"),
            ))?;
            McpContextDescriptor::new(name.as_str(), transport, Vec::new(), provenance_digest)
                .map_err(|error| UsageError(error.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let policy = ego_core::digest::sha256_hex(format!("{:?}", effective.permissions).as_bytes());
    let policy = PolicyDigest::try_from(policy).expect("sha256_hex is a valid policy digest");
    let workspace_digest = canonical_evidence_digest(
        &confinement
            .workspace()
            .as_path()
            .to_string_lossy()
            .into_owned(),
    )?;
    let capabilities_digest = canonical_evidence_digest(&confinement.requirements().required())?;
    let execution = ExecutionAdmissionDescriptor::new(
        confinement.level(),
        !confinement.offline(),
        workspace_digest,
        capabilities_digest,
    );
    Ok(RunContextEvidence::complete(
        session,
        invocation,
        run_id,
        EgoVersion::current(),
        ConfigProvenance::resolved(effective.active_profile.clone()),
        config_digest,
        policy,
        effective.ceilings.clone(),
        instructions,
        mcp,
        execution,
    ))
}

fn canonical_evidence_digest<T: serde::Serialize>(value: &T) -> Result<EvidenceDigest, UsageError> {
    EvidenceAdmissionService::new()
        .canonical_digest(value)
        .map_err(|error| UsageError(error.to_string()))
}

/// Production composition for every host-facing compaction command.
pub struct CliCompactionCommand {
    args: Args,
    store: Arc<JsonlStore>,
    admission: Arc<EvidenceAdmissionService>,
}

impl CliCompactionCommand {
    pub fn new(
        args: Args,
        store: Arc<JsonlStore>,
        admission: Arc<EvidenceAdmissionService>,
    ) -> Self {
        Self {
            args,
            store,
            admission,
        }
    }

    pub fn for_protocol(
        root: PathBuf,
        session_dir: Option<PathBuf>,
        store: Arc<JsonlStore>,
        admission: Arc<EvidenceAdmissionService>,
    ) -> Self {
        let mut args = protocol_args(session_dir, SessionShape::default());
        args.directory = Some(root);
        Self::new(args, store, admission)
    }

    /// The durable source selections a cold compaction runs under: the
    /// recorded account and, like resume, the admitted sandbox rather than
    /// the configured default.
    fn source_args(
        &self,
        source_id: &SessionId,
        source_admission: Option<&ego_core::evidence::GenerationAdmissionEvidence>,
    ) -> Result<Args, CompactionError> {
        let store_error = |error: ego_core::store::session_store::StoreError| {
            CompactionError::Internal(error.to_string())
        };
        let connection = self
            .store
            .selected_connection(source_id)
            .map_err(store_error)?;
        let mut args =
            compaction_source_args(self.args.clone(), source_admission, connection.as_deref());
        if args.sandbox.is_none() {
            args.sandbox = self
                .store
                .selected_sandbox(source_id)
                .map_err(store_error)?;
        }
        Ok(args)
    }

    async fn prepare_source(
        &self,
        request: CompactionTransitionRequest,
        tasks: Option<Arc<ego_core::subagent::SessionBackgroundTasks>>,
    ) -> Result<PreparedCompaction, CompactionError> {
        let source_id = request.source;
        let clock = SystemClock;
        // Project the account, sandbox, model and catalogue from the same
        // source revision whose transcript the writer opens.
        let processes = tasks
            .as_ref()
            .and_then(|tasks| tasks.processes.lock().expect("session processes").clone());
        let owner = processes
            .as_ref()
            .map(RunEffectPorts::session_writer)
            .transpose()
            .map_err(|error| CompactionError::Internal(error.to_string()))?
            .flatten();
        let opened = Opened::from(match &owner {
            Some(owner) => self
                .store
                .open_retained(owner, &source_id)
                .map_err(|error| CompactionError::Internal(error.to_string()))?,
            None => session::open_candidate(self.store.as_ref(), &source_id, &clock)
                .map_err(|error| CompactionError::Internal(error.to_string()))?,
        });
        // Cold compaction has no live selection. Recover the last admitted
        // source model rather than silently using the user's current default.
        use ego_core::evidence::EvidenceLogSource;
        let records = self
            .store
            .evidence_records(&source_id)
            .map_err(|error| CompactionError::Internal(error.to_string()))?;
        let source_admission = latest_main_admission(&records);
        let source_catalogue = compaction_source_catalogue(&records, source_admission)?;
        let args = self.source_args(&source_id, source_admission)?;
        let settings = settings(&args, |_| Trust::Untrusted, &Stderr)
            .map_err(|error| CompactionError::Internal(error.to_string()))?;
        admit_compaction_connection(&args, &settings.effective)?;
        let Materials {
            system,
            registry,
            skills: _,
            compiled: _,
            text: _,
            slug,
        } = prepared_materials(
            &settings,
            &self.args,
            String::new(),
            Arc::new(self.store.history()),
            &Stderr,
        )
        .map_err(|error| CompactionError::Internal(error.to_string()))?;
        let Settings {
            run_deadline,
            root,
            cwd,
            confinement,
            effective,
            trust,
            profile_layers,
        } = settings;
        let invocation = RunInvocationId::new();
        let context = complete_run_context(
            &self.args,
            &effective,
            &confinement,
            &cwd,
            invocation,
            RunId::new(source_id, invocation.uuid()),
            system
                .as_ref()
                .map(|prompt| prompt.sources.clone())
                .unwrap_or_default(),
        )
        .map_err(|error| CompactionError::Internal(error.to_string()))?;
        let Opened(opened_session) = &opened;
        self.admission
            .admit_run_context(&opened_session.writer, context)
            .map_err(|error| CompactionError::Internal(error.to_string()))?;

        let cancel = CancelToken::new();
        let mut no_status = None;
        let GenerationPreflight {
            source,
            selection: _,
            capabilities: _,
            judge_available,
            proof_directory,
            proof_evidence,
        } = generation_preflight(
            GenerationPreflightInput {
                proxy: self.args.proxy.clone(),
                session_id: source_id,
                confinement: &confinement,
                effective: &effective,
                connection_binding: None,
                slug,
                cancel: &cancel,
                run_deadline,
                mcp_registry: None,
                native_tools: &registry,
            },
            &mut no_status,
        )
        .await
        .map_err(compaction_termination)?;
        let opening = opened.state();
        drop(proof_directory);
        drop(proof_evidence);
        let active =
            ActiveSession::durable(opened, opening.clone(), EVIDENCE_CAP, effective.checkpoints)
                .map_err(CompactionError::Internal)?;
        let mode = effective.mode.unwrap_or(Mode::Default);
        let policy_selection = GenerationPolicySelection::new(mode, effective.permissions.clone());
        let policy_source: Arc<dyn GenerationPolicySource> = Arc::new(
            CliGenerationPolicySource::new(policy_selection, CanonPath::new(&root), None)
                .with_read_perimeter(&confinement)
                .with_root_ceilings(super::profile_roots::write_ceilings(&effective).0),
        );
        let currency = CurrencyCode::new(SETTLEMENT).expect("a constant this file controls");
        let gate = SharedBudgetGate::new(budget::gate(
            &effective.ceilings,
            effective.clamped.money,
            currency,
        ));
        let config = TurnConfig {
            cache: effective.configured_cache(),
            system: system.clone(),
            identity: None,
            token_ceiling: effective.ceilings.tokens,
            retry: 0,
            fallbacks: Vec::new(),
        };
        let (ports, observation, probe_evidence) = effect_scope(
            &confinement,
            active.evidence(),
            &cancel,
            run_deadline,
            None,
            None,
        )
        .await
        .map_err(compaction_termination)?;
        let sink = NullSink;
        let journal = SharedJournal::new(Journal::new(
            active.id(),
            active.store(),
            &clock,
            &sink,
            Producer::Main,
            opening,
        ));
        let policy = policy_source.current().map_err(CompactionError::Internal)?;
        let runtime = generation_runtime(
            &source,
            &ports,
            &cancel,
            run_deadline,
            GenerationSetup {
                policy_source,
                gate: gate.clone(),
                config,
                admission: Arc::clone(&self.admission),
                invocation,
            },
        );
        let effect_ports = tool_effect_ports(&active, &ports, &cancel, run_deadline);
        let hooks = bind_session_hooks(SessionHookInput {
            session: active.id(),
            cwd: &cwd,
            journal: journal.clone(),
            run_evidence: active.run_evidence(),
            response_evidence: active.evidence(),
            admission: Arc::clone(&self.admission),
            invocation,
            gate,
            layers: profile_layers.as_deref(),
            hooks_off: args.no_hooks,
            trust,
            source,
            ports: Arc::clone(&ports),
            policy,
            effects: effect_ports.clone(),
            mcp_runtime: None,
            cancel: cancel.clone(),
            deadline: run_deadline,
            instructions_loaded: false,
        })
        .map_err(compaction_termination)?;
        let mut loop_ = build_turn_loop(
            &active,
            TurnLoopBuild {
                journal,
                cancel: &cancel,
                runtime,
                effects: effect_ports,
                registry: &registry,
                admitted_tools: None,
                cwd: &cwd,
                judge: judge_available.then_some(&confinement),
                observation,
                probe_evidence,
            },
            TurnHost {
                purpose: TurnPurpose::Compaction {
                    last_request: None,
                    source_tools: source_catalogue,
                },
                interactive: None,
                // The request owner runs PreCompact without starting a source session lifecycle.
                hooks: None,
                // Cold compaction replays rendered skill instructions from the source.
                skill_workspace: None,
                mcp_runtime: None,
                offer_mcp_batch: false,
                provider_recovery: false,
                elicitor: None,
                trust: Trust::Untrusted,
            },
        )?;
        loop_ = loop_.with_detached_exec_handover(tasks.is_some());
        let target_tools = registry.iter().map(RegisteredTool::descriptor).collect();
        prepare_with_pre_compact(
            &hooks,
            request.request_id,
            loop_.compact_in_place(request.request_id, system, target_tools),
        )
        .await
    }
}

fn latest_main_admission(
    records: &[EvidenceRecord],
) -> Option<&ego_core::evidence::GenerationAdmissionEvidence> {
    records.iter().rev().find_map(|record| match record {
        EvidenceRecord::GenerationAdmission(admission)
            if admission.role() == GenerationRole::Main =>
        {
            Some(admission)
        }
        _ => None,
    })
}

fn compaction_source_catalogue(
    records: &[EvidenceRecord],
    source_admission: Option<&ego_core::evidence::GenerationAdmissionEvidence>,
) -> Result<Option<Vec<ToolDescriptor>>, CompactionError> {
    let Some(digest) = source_admission.and_then(|admission| admission.tool_catalogue()) else {
        eprintln!(
            "Warning: source has no durable tool catalogue; cold compaction uses the current catalogue (best effort, cache prefix may differ)."
        );
        return Ok(None);
    };
    records
        .iter()
        .find_map(|record| match record {
            EvidenceRecord::ToolCatalogue(catalogue) if &catalogue.digest == digest => {
                Some(catalogue.tools.clone())
            }
            _ => None,
        })
        .map(Some)
        .ok_or_else(|| {
            CompactionError::Internal("source tool catalogue evidence is missing".to_owned())
        })
}

fn compaction_source_args(
    mut args: Args,
    source_admission: Option<&ego_core::evidence::GenerationAdmissionEvidence>,
    connection: Option<&str>,
) -> Args {
    args.connection = connection.map(str::to_owned);
    if let Some(admission) = source_admission {
        args.model = Some(admission.target().canonical_model().0.clone());
    }
    if let Some(thinking) = source_admission.and_then(|admission| admission.thinking()) {
        args.thinking = Some(thinking);
    } else {
        eprintln!(
            "Warning: source has no durable thinking effort; cold compaction uses current thinking (best effort)."
        );
    }
    args
}

/// Use the same account policy as generation: unrelated vendors cannot be adopted.
fn would_select_named_account(effective: &Effective) -> Result<bool, String> {
    let vendor = effective.model.as_ref().map(|model| {
        let route = model
            .0
            .split_once('/')
            .map_or(model.0.as_str(), |(route, _)| route);
        crate::auth::connection_vendor(route)
    });
    ego_core::config::select_connection(
        &effective.connections,
        &effective.account_numbers,
        effective.connection.as_deref(),
        vendor,
    )
    .map(|selected| selected.is_some())
}

fn admit_compaction_connection(args: &Args, effective: &Effective) -> Result<(), CompactionError> {
    if args.connection.is_none()
        && would_select_named_account(effective).map_err(CompactionError::Internal)?
    {
        return Err(CompactionError::Internal(
            "source session has no durable connection binding; cannot compact with named accounts"
                .to_owned(),
        ));
    }
    Ok(())
}

impl CompactionCommand for CliCompactionCommand {
    fn compact_bound<'a>(
        &'a self,
        request: CompactionTransitionRequest,
        tasks: Option<Arc<ego_core::subagent::SessionBackgroundTasks>>,
    ) -> CompactionFuture<'a, Result<CompactionReceipt, CompactionTransitionError>> {
        Box::pin(publish_compaction(
            self.store.as_ref(),
            request,
            self.prepare_source(request, tasks),
        ))
    }

    fn compact<'a>(
        &'a self,
        request: CompactionTransitionRequest,
    ) -> CompactionFuture<'a, Result<CompactionReceipt, CompactionTransitionError>> {
        Box::pin(publish_compaction(
            self.store.as_ref(),
            request,
            self.prepare_source(request, None),
        ))
    }
}

pub(super) fn compaction_termination(termination: RunTermination) -> CompactionError {
    CompactionError::Internal(run_executor_error(termination).to_string())
}

impl CliRunExecutor {
    pub(super) fn for_children(&self) -> Self {
        let mut executor = self.clone();
        let artifacts: Arc<dyn RunArtifactStore> = self.store.clone();
        executor.artifacts = Some(artifacts);
        executor.child = true;
        executor.acp_controls = None;
        // The top-level ceiling counts client runs; a child runs inside its parent's permit.
        executor.concurrency = None;
        executor
    }

    pub(super) fn with_child_authority(
        &self,
        effective: &Effective,
        confinement: &RunConfinement,
    ) -> Self {
        let mut executor = self.for_children();
        executor.args.connection = effective.connection.clone();
        executor.child_authority = Some(Arc::new(ChildAuthorityCeiling::from_parent(
            effective,
            confinement,
        )));
        executor
    }

    /// Bind derived runs to the account admitted by generation preflight, including
    /// an implicit single match which is not present in the resolved configuration.
    pub(super) fn with_pinned_child_authority(
        &self,
        effective: &Effective,
        confinement: &RunConfinement,
        connection: Option<&str>,
    ) -> Self {
        let mut parent = effective.clone();
        parent.connection = connection.map(str::to_owned);
        self.with_child_authority(&parent, confinement)
    }

    pub(super) fn with_live_child_selection(
        mut self,
        selection: Arc<model::GenerationSelection>,
    ) -> Self {
        if let Some(authority) = &mut self.child_authority {
            Arc::make_mut(authority).live_selection = Some(selection);
        }
        self
    }

    /// Use the live pin only for a request admitted with its exact ID. A child
    /// already started keeps its frozen ceiling; an unstarted durable request
    /// without an account inherits the current pin, as on resume.
    fn bind_child_connection(
        &self,
        connection: Option<&str>,
        trust: Option<Trust>,
    ) -> Result<Option<Self>, String> {
        let Some(authority) = self.child_authority.as_deref() else {
            return Ok(None);
        };
        let Some((id, account)) = authority
            .live_connection()
            .filter(|(id, _)| Some(*id) == connection)
        else {
            return Ok(None);
        };
        self.bind_child_account(authority, id, account, trust)
            .map(Some)
    }

    fn bind_child_account(
        &self,
        authority: &ChildAuthorityCeiling,
        id: &str,
        account: &ego_core::config::ConnectionConfig,
        trust: Option<Trust>,
    ) -> Result<Self, String> {
        let frozen = self
            .frozen
            .as_deref()
            .ok_or_else(|| "child has no frozen parent configuration".to_owned())?;
        let mut executor = self.clone();
        executor.frozen = Some(Arc::new(frozen.with_admitted_connection(
            id,
            account,
            trust.unwrap_or_else(|| frozen.trust()),
        )));
        executor.args.connection = Some(id.to_owned());
        let mut ceiling = authority.clone();
        ceiling.connection = Some(id.to_owned());
        ceiling.live_selection = None;
        executor.child_authority = Some(Arc::new(ceiling));
        Ok(executor)
    }

    pub(super) fn child_profile_executor(&self) -> Result<Option<Self>, String> {
        let connection = self
            .child_authority
            .as_deref()
            .and_then(ChildAuthorityCeiling::live_connection)
            .map(|(id, _)| id);
        self.bind_child_connection(connection, None)
    }

    pub(super) fn admit_child_selections(
        &self,
        selections: RunSelections,
        account: ego_core::subagent::ChildAccountAdmission,
    ) -> Result<RunSelections, String> {
        let authority = self
            .child_authority
            .as_deref()
            .ok_or_else(|| "child has no parent account authority".to_owned())?;
        use ego_core::subagent::ChildAccountAdmission::{
            ExplicitNativeRecovery, ImplicitNative, Inherit,
        };
        authority.verify_recorded_account(&selections)?;
        if account == ImplicitNative && authority.cross_provider_route(&selections).is_some() {
            return Err(
                "a native task must explicitly select a model to use another provider".into(),
            );
        }
        if account != Inherit
            && let Some((id, selected)) = authority.alternate_connection(&selections)?
        {
            let binding = authority.credential_binding(id, selected);
            if account == ExplicitNativeRecovery
                && (selections.connection().is_none()
                    || selections.connection_binding() != Some(binding.as_str()))
            {
                return Err("durable cross-provider task has no matching credential binding; start a new task".into());
            }
            return Ok(selections.with_connection_binding(id.to_owned(), binding));
        }
        if account != Inherit {
            authority.check_inherited_route(&selections)?;
        }
        authority.inherit_selections(selections)
    }

    pub(super) fn admit_child_authority(
        &self,
        effective: &Effective,
        offline: bool,
    ) -> Result<(), String> {
        match self.child_authority.as_deref() {
            Some(authority) => authority.admit(effective, offline),
            None => Ok(()),
        }
    }

    /// Build the fixed headless inputs for the ACP host once, before admission.
    pub fn for_acp(
        session_dir: Option<PathBuf>,
        shape: SessionShape,
        store: Arc<JsonlStore>,
        admission: Arc<EvidenceAdmissionService>,
    ) -> Self {
        let mut args = protocol_args(session_dir, shape);
        args.retry = ACP_PROVIDER_RETRIES;
        args.provider_recovery = true;
        Self {
            args,
            store,
            concurrency: None,
            frozen: None,
            acp_controls: None,
            artifacts: None,
            admission,
            child_authority: None,
            child: false,
            token_family: None,
            launch_prompts: Some(Arc::default()),
        }
    }

    pub(crate) fn with_acp_controls(
        mut self,
        controls: Arc<crate::acp_controls::AcpSessionControls>,
    ) -> Self {
        self.acp_controls = Some(controls);
        self
    }

    /// Compose the fixed MCP deployment policy.
    ///
    /// An explicit thinking ceiling is already complete policy metadata. Only
    /// an absent ceiling needs catalogue facts to resolve the model default;
    /// actual generation still resolves and validates current model facts at
    /// its ordinary preflight boundary.
    #[cfg(test)]
    pub(crate) fn for_mcp(
        root: ego_core::run::RunRoot,
        session_dir: Option<PathBuf>,
        store: Arc<JsonlStore>,
        artifacts: Arc<dyn RunArtifactStore>,
        max_concurrent_runs: NonZeroUsize,
        admission: Arc<EvidenceAdmissionService>,
        catalogue: Option<&ego_ai::catalogue::ModelCatalogueSnapshot>,
    ) -> Result<(Self, CliMcpRunPolicy), UsageError> {
        let args = protocol_args(session_dir, SessionShape::default());
        let frozen = Arc::new(config::FrozenRunConfig::capture(
            root.as_path(),
            &args,
            Trust::Untrusted,
        )?);
        Self::for_mcp_captured(
            root,
            args.session_dir.clone(),
            store,
            artifacts,
            max_concurrent_runs,
            admission,
            catalogue,
            frozen,
        )
    }

    /// Keep protocol policy and subsequent run preparation on one captured authority.
    #[expect(
        clippy::too_many_arguments,
        reason = "protocol composition passes existing independent ports and captured authority"
    )]
    pub(crate) fn for_mcp_captured(
        root: ego_core::run::RunRoot,
        session_dir: Option<PathBuf>,
        store: Arc<JsonlStore>,
        artifacts: Arc<dyn RunArtifactStore>,
        max_concurrent_runs: NonZeroUsize,
        admission: Arc<EvidenceAdmissionService>,
        catalogue: Option<&ego_ai::catalogue::ModelCatalogueSnapshot>,
        frozen: Arc<config::FrozenRunConfig>,
    ) -> Result<(Self, CliMcpRunPolicy), UsageError> {
        let args = protocol_args(session_dir, SessionShape::default());
        let effective = frozen.resolve(&args)?;
        let model = effective.model.clone().ok_or_else(|| {
            UsageError("mcp-server requires an effective configured model".to_owned())
        })?;
        let thinking = match effective.thinking {
            Some(thinking) => thinking,
            None => {
                let model_facts = catalogue
                    .and_then(|catalogue| {
                        catalogue
                            .models
                            .iter()
                            .find(|entry| entry.slug.to_string() == model.0)
                    })
                    .ok_or_else(|| {
                        UsageError(format!(
                            "mcp-server has no current capability facts for configured model \
                             `{model}` and no explicit thinking ceiling"
                        ))
                    })?;
                model_facts
                    .capabilities
                    .resolve_reasoning_effort(None)
                    .map_err(|error| UsageError(format!("configured model `{model}`: {error}")))?
            }
        };
        if effective.ceilings.money.is_none() && effective.ceilings.tokens.is_none() {
            return Err(UsageError(
                "mcp-server requires at least one effective budget ceiling".to_owned(),
            ));
        }
        let policy = CliMcpRunPolicy {
            root,
            model,
            thinking,
            mode: effective.mode.unwrap_or(Mode::Default),
            ceilings: effective.ceilings,
            profile: frozen.profile().map(str::to_owned),
        };
        Ok((
            Self {
                args,
                store,
                concurrency: Some(Arc::new(Semaphore::new(max_concurrent_runs.get()))),
                frozen: Some(frozen),
                acp_controls: None,
                artifacts: Some(artifacts),
                admission,
                child_authority: None,
                child: false,
                token_family: None,
                launch_prompts: None,
            },
            policy,
        ))
    }

    fn authority(handle: &RunHandle) -> Result<Arc<CliRunAuthority>, RunExecutorError> {
        handle
            .authority::<Arc<CliRunAuthority>>()
            .cloned()
            .ok_or_else(|| RunExecutorError::new("run handle carries another executor authority"))
    }
}

impl RunExecutor for CliRunExecutor {
    type Prepared = CliPrepared;

    fn execution_observation<'a>(
        &'a self,
        prepared: &'a mut Self::Prepared,
        cancel: CancelToken,
    ) -> futures::future::BoxFuture<
        'a,
        Result<Option<ego_core::run::RunExecutionObservation>, RunExecutorError>,
    > {
        Box::pin(async move {
            if prepared.admitted_sandbox_observation.is_none() {
                return Ok(None);
            }
            if cancel.is_cancelled() {
                return Err(RunExecutorError::new("execution observation cancelled"));
            }
            let evidence = prepared
                .store
                .probe_evidence_store(prepared.session_id, EVIDENCE_CAP)
                .map_err(|error| RunExecutorError::new(error.to_string()))?;
            let config = ego_tools::exec::ExecRunConfig::new(
                prepared.confinement.clone(),
                evidence,
                cancel.clone(),
                ego_tools::exec::ExecLimits::default(),
                ego_tools::exec::HttpCallTimeout::default(),
                prepared.run_deadline,
                Arc::new(ego_tools::http::SystemResolver::new()),
            );
            let (observed, probe_evidence) = RunEffectPorts::observe(&config)
                .await
                .map_err(|error| RunExecutorError::new(error.to_string()))?;
            if cancel.is_cancelled() {
                return Err(RunExecutorError::new("execution observation cancelled"));
            }
            prepared.admitted_sandbox_observation = Some(observed.clone());
            Ok(Some((observed, probe_evidence)))
        })
    }

    fn prepare<'a>(
        &'a self,
        request: &'a RunPreparation,
    ) -> futures::future::BoxFuture<'a, Result<RunPrepared<Self::Prepared>, RunExecutorError>> {
        Box::pin(async move {
            let permit = match &self.concurrency {
                Some(concurrency) => {
                    Some(Arc::clone(concurrency).try_acquire_owned().map_err(|_| {
                        RunExecutorError::new("run concurrency ceiling is unavailable")
                    })?)
                }
                None => None,
            };
            let connection = request.selections.connection();
            let trust = request.selections.trust();
            if let Some(authority) = self.child_authority.as_deref() {
                authority
                    .verify_recorded_account(&request.selections)
                    .map_err(RunExecutorError::new)?;
            }
            let bound = if let Some(authority) = self.child_authority.as_deref()
                && matches!(request.origin, ego_core::run::RunOrigin::Subagent { .. })
                && connection.is_some()
                && connection
                    != authority
                        .live_connection()
                        .map(|(id, _)| id)
                        .or(authority.connection.as_deref())
            {
                let (id, account) = authority
                    .alternate_connection(&request.selections)
                    .map_err(RunExecutorError::new)?
                    .ok_or_else(|| {
                        RunExecutorError::new("child account was not admitted for this model")
                    })?;
                let binding = authority.credential_binding(id, account);
                if request.selections.connection_binding() != Some(binding.as_str()) {
                    return Err(RunExecutorError::new(
                        "child account has no matching admitted credential binding",
                    ));
                }
                Some(
                    self.bind_child_account(authority, id, account, trust)
                        .map_err(RunExecutorError::new)?,
                )
            } else {
                self.bind_child_connection(connection, trust)
                    .map_err(RunExecutorError::new)?
            };
            let executor = bound.as_ref().unwrap_or(self);
            let capture = match &executor.acp_controls {
                Some(controls) => controls
                    .execution_config(request)
                    .await
                    .map_err(|error| RunExecutorError::new(error.to_string()))?,
                None => None,
            }
            .or_else(|| executor.frozen.clone());
            let mut child_executor = executor.for_children();
            child_executor.frozen = capture.clone();
            CliPrepared::prepare(
                executor.args.clone(),
                Arc::clone(&executor.store),
                executor.artifacts.clone(),
                request,
                permit,
                capture.as_deref(),
                PreparedExecutionRuntime {
                    admission: Arc::clone(&executor.admission),
                    child_executor: Arc::new(child_executor),
                    child_authority: executor.child_authority.clone(),
                    child: executor.child,
                },
            )
            .await
            .map_err(run_executor_error)
        })
    }

    fn admit_run_context<'a>(
        &'a self,
        prepared: &'a Self::Prepared,
    ) -> ego_core::run::RunFuture<'a, Result<EvidenceWrite, EvidenceError>> {
        Box::pin(async move {
            let key = EvidenceRecord::RunContext(prepared.run_context.clone()).key();
            let clock = SystemClock;
            let opened = session::open_run(
                self.store.as_ref(),
                &prepared.session_id,
                &clock,
                self.child,
            )
            .map_err(|error| EvidenceError::Store {
                key,
                diagnostic: error.to_string(),
            })?;
            self.admission
                .admit_run_context(&opened.writer, prepared.run_context.clone())
        })
    }

    fn admit_bound_run_context<'a>(
        &'a self,
        prepared: &'a Self::Prepared,
        bindings: &'a RunExecutionBindings,
    ) -> ego_core::run::RunFuture<'a, Result<EvidenceWrite, EvidenceError>> {
        Box::pin(async move {
            let processes = bindings
                .session_tasks()
                .and_then(|tasks| tasks.processes.lock().expect("session processes").clone());
            let key = EvidenceRecord::RunContext(prepared.run_context.clone()).key();
            let failed = |diagnostic| EvidenceError::Store {
                key: key.clone(),
                diagnostic,
            };
            let owner = processes
                .as_ref()
                .map(RunEffectPorts::session_writer)
                .transpose()
                .map_err(|error| failed(error.to_string()))?
                .flatten();
            match owner {
                Some(owner) => {
                    let opened = self
                        .store
                        .open_retained(&owner, &prepared.session_id)
                        .map_err(|error| failed(error.to_string()))?;
                    self.admission
                        .admit_run_context(&opened.writer, prepared.run_context.clone())
                }
                None => self.admit_run_context(prepared).await,
            }
        })
    }

    fn attach<'a>(
        &'a self,
        request: &'a RunAttachment,
    ) -> futures::future::BoxFuture<'a, Result<RunHandle, RunExecutorError>> {
        Box::pin(async move {
            Ok(RunHandle::new(
                request.run_id,
                Arc::new(CliRunAuthority::default()),
            ))
        })
    }

    fn recover<'a>(
        &'a self,
        run: &'a ego_core::run::RunId,
    ) -> futures::future::BoxFuture<'a, Result<RecoveryEvidence, RunExecutorError>> {
        Box::pin(async move {
            let clock = SystemClock;
            let opened =
                session::open_run(self.store.as_ref(), &run.session_id(), &clock, self.child)
                    .map_err(|error| RunExecutorError::new(error.to_string()))?;
            let state = &opened.state;
            // Generation streams belong to the dead process. Unlike an admitted
            // tool effect, they cannot continue locally and must never be replayed.
            let unresolved_effect = state
                .items
                .values()
                .any(|item| item.tool_call_started.is_some() && !item.completed);
            Ok(if !state.live_attempts.is_empty() && !unresolved_effect {
                RecoveryEvidence::Interrupted
            } else {
                RecoveryEvidence::NotRecoverable
            })
        })
    }

    fn observe<'a>(
        &'a self,
        handle: &'a RunHandle,
        _bindings: RunExecutionBindings,
    ) -> futures::future::BoxFuture<'a, Result<RunSettlement, RunExecutorError>> {
        Box::pin(async move { Ok(Self::authority(handle)?.observe().await) })
    }

    fn submit<'a>(
        &'a self,
        handle: &'a RunHandle,
        prompt: &'a RunPrompt,
        prepared: Self::Prepared,
        bindings: RunExecutionBindings,
    ) -> futures::future::BoxFuture<'a, Result<RunSettlement, RunExecutorError>> {
        Box::pin(async move {
            let authority = Self::authority(handle)?;
            let (cancel, pause) = authority.begin(bindings.cancel());
            let result = prepared.submit(prompt, bindings, &cancel, &pause).await;
            match result.as_ref() {
                Ok(settlement) => authority.complete(settlement.clone()),
                // The same sentence the controller would have settled this
                // turn with, so the authority's record of how it ended and the
                // durable receipt do not disagree about why.
                Err(error) => authority.complete(RunSettlement::Uncertain {
                    diagnostic: Some(error.to_string()),
                }),
            }
            result
        })
    }

    fn interrupt<'a>(
        &'a self,
        handle: &'a RunHandle,
    ) -> futures::future::BoxFuture<'a, Result<(), RunExecutorError>> {
        Box::pin(async move {
            Self::authority(handle)?.interrupt();
            Ok(())
        })
    }

    fn pause<'a>(
        &'a self,
        handle: &'a RunHandle,
        request: RequestId,
    ) -> futures::future::BoxFuture<'a, Result<(), RunExecutorError>> {
        Box::pin(async move {
            Self::authority(handle)?.hold(request);
            Ok(())
        })
    }
}

#[cfg(test)]
mod captured_instance_tests;

#[cfg(test)]
mod defaults_107_tests;

#[cfg(test)]
mod settlement_301_tests {
    use super::*;

    // Catches: regression of the existing known transient-failure path.
    #[test]
    fn known_provider_failure_keeps_its_failed_settlement() {
        assert_eq!(
            settlement(RunTermination::Provider {
                message: "the provider returned HTTP 503".to_owned(),
            })
            .expect("known provider failure"),
            RunSettlement::Interrupted {
                diagnostic: Some("the provider returned HTTP 503".to_owned()),
            }
        );
    }

    // Catches: an internal defect being classified as a known provider refusal.
    #[test]
    fn internal_failure_is_not_reclassified_as_known() {
        assert!(
            settlement(RunTermination::Failed {
                message: "journal write failed".to_owned(),
            })
            .is_err()
        );
    }

    // Catches: a known post-submission usage failure reaches the executor-error
    // path and is persisted as Uncertain instead of a failed turn.
    #[test]
    fn known_usage_failure_does_not_become_uncertain() {
        let message = "the provider returned HTTP 400".to_owned();
        assert_eq!(
            settlement(RunTermination::UsageError {
                message: message.clone(),
            })
            .expect("a known usage failure settles"),
            RunSettlement::Interrupted {
                diagnostic: Some(message),
            }
        );
    }
}

#[cfg(test)]
mod derived_connection_tests {
    use super::*;

    fn user_accounts() -> Sourced<ConfigLayer> {
        ConfigLayer::parse(
            Source::User,
            r#"
connection = "A"
[connections.A]
name = "Default account"
vendor = "anthropic"
access = "oauth"
[connections.B]
name = "Selected account"
vendor = "anthropic"
access = "oauth"
"#,
        )
        .unwrap()
    }

    fn parent() -> (Effective, RunConfinement) {
        let effective = ego_core::config::resolve(
            &[
                user_accounts(),
                ConfigLayer::parse(Source::Flags, "connection = 'B'").unwrap(),
            ],
            Trust::Untrusted,
            None,
        )
        .unwrap();
        let confinement = RunConfinement::new(
            effective.sandbox.unwrap_or_default(),
            false,
            CanonPath::new(crate::ai_test_support::native("/workspace")),
        )
        .unwrap();
        (effective, confinement)
    }

    // Catches: a protocol child keeps unbound protocol args and selects default A.
    #[test]
    fn protocol_children_use_the_prepared_parent_account() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        let store = Arc::new(JsonlStore::new(root.join("sessions"), root, Box::new(OsIo)));
        let mut executor = CliRunExecutor::for_acp(
            None,
            SessionShape::default(),
            store,
            Arc::new(EvidenceAdmissionService::new()),
        );
        executor.frozen = Some(Arc::new(config::FrozenRunConfig::from_layers(
            vec![user_accounts()],
            &executor.args,
            Trust::Untrusted,
        )));
        let default = executor
            .frozen
            .as_ref()
            .unwrap()
            .resolve(&executor.args)
            .unwrap();
        assert_eq!(default.connection.as_deref(), Some("A"));
        let (effective, confinement) = parent();
        let child = executor.with_child_authority(&effective, &confinement);
        assert_eq!(child.args.connection.as_deref(), Some("B"));
        assert_eq!(child.for_children().args.connection.as_deref(), Some("B"));
        let resolved = child.frozen.as_ref().unwrap().resolve(&child.args).unwrap();
        assert_eq!(resolved.connection.as_deref(), Some("B"));
        child.admit_child_authority(&resolved, false).unwrap();
        let mut wrong_account = effective.clone();
        wrong_account.connection = Some("A".to_owned());
        assert!(child.admit_child_authority(&wrong_account, false).is_err());
    }

    // Catches: an implicit parent pin is lost because effective.connection is still None.
    #[test]
    fn implicit_single_match_reaches_child_request_authority() {
        let layer = ConfigLayer::parse(
            Source::User,
            r#"
[connections.B]
name = "Only account"
vendor = "anthropic"
access = "oauth"
"#,
        )
        .unwrap();
        let effective = ego_core::config::resolve(&[layer], Trust::Untrusted, None).unwrap();
        assert_eq!(effective.connection, None);
        let pinned = ego_core::config::select_connection(
            &effective.connections,
            &effective.account_numbers,
            None,
            Some("anthropic"),
        )
        .unwrap()
        .unwrap()
        .0;
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        let store = Arc::new(JsonlStore::new(
            root.join("sessions"),
            root.clone(),
            Box::new(OsIo),
        ));
        let executor = CliRunExecutor::for_acp(
            None,
            SessionShape::default(),
            store,
            Arc::new(EvidenceAdmissionService::new()),
        );
        let confinement = RunConfinement::new(
            effective.sandbox.unwrap_or_default(),
            false,
            CanonPath::new(root),
        )
        .unwrap();
        let child = executor.with_pinned_child_authority(&effective, &confinement, Some(pinned));
        let admitted = child
            .admit_child_selections(
                RunSelections::empty(),
                ego_core::subagent::ChildAccountAdmission::Inherit,
            )
            .unwrap();
        assert_eq!(admitted.connection(), Some("B"));
        assert_eq!(child.args.connection.as_deref(), Some("B"));
    }

    // Catches: a child invents an account binding for an unbound parent.
    #[test]
    fn unbound_parent_does_not_grant_a_named_child_account() {
        let (mut unbound, confinement) = parent();
        unbound.connection = None;
        unbound.connections.clear();
        let authority = ChildAuthorityCeiling::from_parent(&unbound, &confinement);
        assert!(
            authority
                .inherit_selections(RunSelections::empty().with_connection(Some("A".to_owned())))
                .is_err()
        );
        assert_eq!(
            authority
                .inherit_selections(RunSelections::empty())
                .unwrap()
                .connection(),
            None
        );
        // A fresh config can have a single implicit match without a default ID.
        let mut newly_named = parent().0;
        newly_named.connection = None;
        newly_named.connections.remove("A");
        assert!(authority.admit(&newly_named, false).is_err());
        authority.admit(&unbound, false).unwrap();
        // An unrelated vendor's account cannot be adopted and must not disable legacy children.
        newly_named.model = Some(ModelRef("openai/gpt-6-luna".into()));
        authority.admit(&newly_named, false).unwrap();
        newly_named.model = Some(ModelRef("ollama".into()));
        authority.admit(&newly_named, false).unwrap();
    }

    // Catches: cold compaction keeps a caller account instead of restoring durable B.
    #[test]
    fn cold_compaction_restores_only_the_durable_connection() {
        let mut args = protocol_args(None, SessionShape::default());
        args.connection = Some("A".to_owned());
        let bound = compaction_source_args(args.clone(), None, Some("B"));
        assert_eq!(bound.connection.as_deref(), Some("B"));
        let unbound = compaction_source_args(args, None, None);
        assert_eq!(unbound.connection, None);
        let (mut effective, _) = parent();
        assert!(admit_compaction_connection(&unbound, &effective).is_err());
        assert!(admit_compaction_connection(&bound, &effective).is_ok());
        effective.connection = None;
        effective.model = Some(ModelRef("openai/gpt-6-luna".into()));
        assert!(admit_compaction_connection(&unbound, &effective).is_ok());
        effective.connections.clear();
        assert!(admit_compaction_connection(&unbound, &effective).is_ok());
    }

    // Catches: cold compaction projects a source while its writer is still settling.
    #[tokio::test]
    async fn cold_compaction_acquires_the_lease_before_projecting_the_source() {
        let home = tempfile::tempdir().unwrap();
        let store = Arc::new(JsonlStore::new(
            home.path().join("sessions"),
            home.path(),
            Box::new(OsIo),
        ));
        let source = SessionId::new();
        // A newly opened writer owns the id before its first durable event.
        let writer = session::open_candidate(&store, &source, &SystemClock).unwrap();
        let command = CliCompactionCommand::for_protocol(
            home.path().to_path_buf(),
            None,
            Arc::clone(&store),
            Arc::new(EvidenceAdmissionService::new()),
        );
        let error = command
            .compact(CompactionTransitionRequest {
                source,
                request_id: RequestId::from_uuid(uuid::Uuid::now_v7()),
            })
            .await
            .unwrap_err()
            .to_string();
        drop(writer);
        assert!(error.contains("lease"), "{error}");
        assert!(!error.contains("session not found"), "{error}");
    }

    // Catches: cold compaction drops the source's admitted `off` sandbox and
    // resolves the configured default (workspace), which Windows cannot start.
    #[test]
    fn cold_compaction_restores_the_durable_sandbox() {
        use ego_core::event::domain::{DomainEvent, Envelope, EventKind};
        use ego_core::event::id::{EventId, Producer, Seq, TurnId};
        use ego_core::event::time::Timestamp;
        use ego_core::store::session_store::SessionStore as _;
        let home = tempfile::tempdir().unwrap();
        let store = Arc::new(JsonlStore::new(
            home.path().join("sessions"),
            home.path(),
            Box::new(OsIo),
        ));
        let source = SessionId::new();
        let mut seq = Seq::ZERO;
        store
            .append(
                &source,
                &DomainEvent {
                    env: Envelope {
                        seq: seq.next(),
                        id: EventId::new(),
                        turn: TurnId::new(),
                        item: None,
                        parent: None,
                        ts: Timestamp::from_millis(1),
                        producer: Producer::Main,
                    },
                    kind: EventKind::SessionSelectionsSelected {
                        selections: ego_core::run::RunSelections::empty()
                            .with_sandbox(Confinement::Off),
                    },
                },
            )
            .unwrap();
        let command = CliCompactionCommand::for_protocol(
            home.path().to_path_buf(),
            None,
            store,
            Arc::new(EvidenceAdmissionService::new()),
        );
        assert_eq!(
            command.args.sandbox, None,
            "the protocol launch names no sandbox"
        );
        let args = command.source_args(&source, None).unwrap();
        assert_eq!(args.sandbox, Some(Confinement::Off));
    }
}

#[cfg(test)]
mod sandbox_ceiling_tests {
    use super::*;
    // Catches: a strict child is rejected under Adaptive, or Adaptive escapes a strict parent.
    #[test]
    fn adaptive_parent_admits_strict_children_but_strict_parent_rejects_adaptive() {
        let mut parent =
            ego_core::config::resolve(&[], ego_core::config::Trust::Trusted, None).unwrap();
        parent.sandbox = Some(Confinement::Adaptive);
        let policy = RunConfinement::new(
            Confinement::Adaptive,
            false,
            CanonPath::new(crate::ai_test_support::native("/workspace")),
        )
        .unwrap();
        let ceiling = ChildAuthorityCeiling::from_parent(&parent, &policy);
        for level in [Confinement::Ro, Confinement::Workspace] {
            let mut child = parent.clone();
            child.sandbox = Some(level);
            ceiling.admit(&child, false).unwrap();
            let strict = ChildAuthorityCeiling::from_parent(
                &child,
                &RunConfinement::new(
                    level,
                    false,
                    CanonPath::new(crate::ai_test_support::native("/workspace")),
                )
                .unwrap(),
            );
            assert!(strict.admit(&parent, false).is_err());
        }
    }
}

#[cfg(test)]
mod readmission_tests;
