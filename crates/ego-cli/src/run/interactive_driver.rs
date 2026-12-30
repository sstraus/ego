//! Own interactive process entry, terminal announcements, and model switching.

use std::io::IsTerminal;

use super::*;

#[path = "native_events.rs"]
mod native_events;
pub(super) use native_events::NativeCompaction;

/// The currency a session settles in.
///
/// One constant and not a flag, because `--currency` is not in `CLI.md` §3 and
/// a currency nobody can state is worse than a stated one: every quote this
/// build can produce is either zero (a local daemon) or supplied alongside its
/// own currency.
pub(super) const SETTLEMENT: &str = "USD";

/// The active session's asynchronous authority for one staged model switch.
#[derive(Clone)]
pub struct RunModelSwitchOwner<'s> {
    selection: Arc<model::GenerationSelection>,
    config_store: Arc<dyn UserConfigStore>,
    hooks: SessionHookRuntime<'s>,
    turn: TurnId,
    parent: Option<EventId>,
}

impl<'s> RunModelSwitchOwner<'s> {
    pub fn new(
        selection: Arc<model::GenerationSelection>,
        config_store: Arc<dyn UserConfigStore>,
        hooks: SessionHookRuntime<'s>,
        turn: TurnId,
        parent: Option<EventId>,
    ) -> Self {
        Self {
            selection,
            config_store,
            hooks,
            turn,
            parent,
        }
    }

    pub(super) fn selection_snapshot(
        &self,
    ) -> Result<model::GenerationSelectionSnapshot, impl std::fmt::Display> {
        self.selection.snapshot()
    }

    pub(super) async fn before_switch(
        &self,
        target: &ModelRef,
    ) -> Result<(RequestId, Option<EventId>), RunModelSwitchError> {
        let request_id = RequestId::from_uuid(uuid::Uuid::now_v7());
        let pre = model_switch_occurrence(
            HookLifecycle::PreModelSwitch,
            request_id,
            target,
            HookCausality::request(request_id, self.turn, self.parent),
        )?;
        let pre = self
            .hooks
            .dispatch(Producer::Main, pre)
            .await
            .map_err(|error| RunModelSwitchError::PreDispatch(error.to_string()))?;
        if self.hooks.hook_state().cancel_token().is_cancelled() {
            return Err(RunModelSwitchError::PreDispatch(
                "run cancelled during pre-model-switch hook".to_owned(),
            ));
        }
        if pre.is_blocked() {
            return Err(RunModelSwitchError::PreBlocked);
        }
        Ok((request_id, pre.closure_event()))
    }

    /// Gate, publish, and install a picker request at the real run owner.
    pub async fn apply(
        &self,
        request: ModelSwitchRequest,
        effective: &Effective,
    ) -> Result<Option<UserConfigPublication>, RunModelSwitchError> {
        let target = request.target();
        let thinking = request.thinking();
        let current = self
            .selection
            .snapshot()
            .map_err(|error| RunModelSwitchError::Selection(error.to_string()))?;
        let route = |model: &ModelRef| {
            model
                .0
                .split_once('/')
                .map_or_else(|| model.0.clone(), |(provider, _)| provider.to_owned())
        };
        let target_route = route(&target);
        let instance_ref = |route: &str| {
            effective
                .providers
                .instances
                .iter()
                .find(|(id, _)| id.as_str() == route)
                .map(|(_, instance)| instance.value.credential_ref.as_ref().map(|id| id.as_str()))
        };
        let pinned = self
            .selection
            .connection()
            .or(effective.connection.as_deref())
            .or_else(|| instance_ref(&route(&current.identity)).flatten());
        if pinned.is_some_and(|id| {
            route(&current.identity) != target_route
                || request
                    .connection()
                    .is_some_and(|requested| requested != id)
        }) {
            return Err(RunModelSwitchError::Account(
                "this session is bound to its saved account; open a new session to switch accounts or providers".into(),
            ));
        }
        if request.connection().is_none() {
            self.selection
                .connection_for_route(
                    &target_route,
                    instance_ref(&target_route),
                    effective.connection.as_deref(),
                    &effective.connections,
                    &effective.account_numbers,
                )
                .map_err(RunModelSwitchError::Account)?;
        }
        if request.connection().is_none()
            && current.identity == target
            && current.thinking == thinking
            && current.explicit_thinking == Some(thinking)
        {
            return Ok(None);
        }

        let (request_id, closure) = self.before_switch(&target).await?;

        let account = match request.connection() {
            Some(id) => {
                if instance_ref(&target_route).is_some()
                    || !model::rows(&effective.auth).is_ok_and(|rows| {
                        rows.iter().any(|row| {
                            row.id() == target_route && row.credential.environment_var().is_some()
                        })
                    })
                {
                    return Err(RunModelSwitchError::Account(
                        "the selected provider does not accept a live saved API-key account".into(),
                    ));
                }
                let home = crate::config::ego_home().ok_or_else(|| {
                    RunModelSwitchError::Account(
                        "the user configuration directory is unavailable".into(),
                    )
                })?;
                let found = crate::auth::saved_key_accounts_at(&home)
                    .map_err(|_| {
                        RunModelSwitchError::Account("could not read saved accounts".into())
                    })?
                    .into_iter()
                    .find(|account| account.id == id && account.route == target_route);
                Some(found.ok_or_else(|| {
                    RunModelSwitchError::Account(
                        "the selected saved API-key account is no longer available; reopen /model"
                            .into(),
                    )
                })?)
            }
            None => None,
        };
        let requested_id = account.as_ref().map(|account| account.id.clone());
        let publication = if request.is_persistent() {
            let result = self
                .config_store
                .mutate(UserConfigMutation::ModelAndThinking {
                    model: target.0.clone(),
                    thinking,
                })
                .map_err(RunModelSwitchError::Persistence)?;
            Some(result.publication)
        } else {
            None
        };
        let journal = self.hooks.hook_state().journal();
        if let Err(message) =
            self.selection
                .install_with_commit(target.clone(), thinking, account, || {
                    let selections = journal
                        .inspect(|state| {
                            state
                                .session_selections
                                .clone()
                                .unwrap_or_else(RunSelections::empty)
                        })
                        .map_err(|error| error.to_string())?
                        .with_model_and_thinking(target.clone(), thinking);
                    let selections = if let Some(id) = requested_id {
                        selections.with_connection(Some(id))
                    } else {
                        selections
                    };
                    journal
                        .append(
                            self.turn,
                            None,
                            closure,
                            EventKind::SessionSelectionsSelected { selections },
                        )
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                })
        {
            return Err(RunModelSwitchError::Install {
                message,
                publication,
            });
        }

        let post = model_switch_occurrence(
            HookLifecycle::PostModelSwitch,
            request_id,
            &target,
            HookCausality::request(request_id, self.turn, closure),
        )?;
        self.hooks
            .dispatch(Producer::Main, post)
            .await
            .map_err(|error| RunModelSwitchError::PostDispatch {
                message: error.to_string(),
                publication: publication.clone(),
            })?;
        Ok(publication)
    }
}

pub(super) fn model_switch_occurrence(
    lifecycle: HookLifecycle,
    request: RequestId,
    target: &ModelRef,
    causality: HookCausality,
) -> Result<HookOccurrence, RunModelSwitchError> {
    HookOccurrence::new(
        HookOccurrenceKey::new(lifecycle, HookOccurrenceOwner::Request { request }),
        HookEvent::tool(lifecycle, HookSubject::Session, target.0.clone()),
        causality,
    )
    .map_err(|error| RunModelSwitchError::Occurrence(error.to_string()))
}

#[derive(Debug)]
pub enum RunModelSwitchError {
    Selection(String),
    Account(String),
    Occurrence(String),
    PreDispatch(String),
    PreBlocked,
    Persistence(UserConfigError),
    Install {
        message: String,
        publication: Option<UserConfigPublication>,
    },
    PostDispatch {
        message: String,
        publication: Option<UserConfigPublication>,
    },
}

impl RunModelSwitchError {
    pub fn publication(&self) -> Option<&UserConfigPublication> {
        match self {
            Self::Install { publication, .. } | Self::PostDispatch { publication, .. } => {
                publication.as_ref()
            }
            Self::Selection(_)
            | Self::Account(_)
            | Self::Occurrence(_)
            | Self::PreDispatch(_)
            | Self::PreBlocked
            | Self::Persistence(_) => None,
        }
    }
}

impl std::fmt::Display for RunModelSwitchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Selection(message) => {
                write!(
                    formatter,
                    "the active model selection could not be read: {message}"
                )
            }
            Self::Account(message) => formatter.write_str(message),
            Self::Occurrence(message) => {
                write!(
                    formatter,
                    "the model-switch lifecycle is invalid: {message}"
                )
            }
            Self::PreDispatch(message) => {
                write!(formatter, "the pre-model-switch gate failed: {message}")
            }
            Self::PreBlocked => formatter.write_str("the model switch was blocked by a hook"),
            Self::Persistence(error) => {
                write!(formatter, "user model defaults were not published: {error}")
            }
            Self::Install { message, .. } => {
                write!(
                    formatter,
                    "the active model selection was not installed: {message}"
                )
            }
            Self::PostDispatch { message, .. } => {
                write!(
                    formatter,
                    "the post-model-switch observer failed: {message}"
                )
            }
        }
    }
}

impl std::error::Error for RunModelSwitchError {}

pub(super) enum ResumePlan {
    Model {
        answer: QuestionAnswer,
        continuation: Box<QuestionContinuation>,
        request_event: EventId,
    },
    Foreign {
        question: ItemId,
        continuation_id: String,
        answer: Option<QuestionAnswer>,
    },
}

pub(super) fn plan_resume_answer(
    state: &SessionState,
    answers: &[ResumeAnswer],
) -> Result<ResumePlan, RunTermination> {
    let usage = |message: String| RunTermination::UsageError { message };
    if answers.is_empty() {
        let pending = state.pending_question().filter(|pending| {
            matches!(
                pending.request().mode,
                ego_core::question::QuestionMode::Round(_)
            ) && state.settled_question(pending.item_id()).is_none()
        });
        if let Some(pending) = pending
            && let QuestionTarget::ForeignContinuation {
                continuation_id, ..
            } = pending.target()
        {
            return Ok(ResumePlan::Foreign {
                question: pending.item_id(),
                continuation_id: continuation_id.clone(),
                answer: None,
            });
        }
        return Err(usage("resume answer batch is empty".to_string()));
    }
    let distinct = answers
        .iter()
        .map(|answer| answer.id)
        .collect::<std::collections::HashSet<_>>();
    if distinct.len() != answers.len() {
        return Err(usage(
            "a question answer was supplied more than once".to_string(),
        ));
    }
    if answers.len() != 1 {
        return Err(usage(
            "exactly one answer is accepted for the pending question".to_string(),
        ));
    }

    let supplied = &answers[0];
    let answer = state
        .answer_pending(supplied.id, &supplied.json)
        .map_err(|error| usage(error.to_string()))?;
    let pending = state
        .pending_question()
        .expect("answer validation found the pending question");
    match pending.target() {
        QuestionTarget::ModelTool { .. } => {
            let continuation = state
                .resume_question(supplied.id, answer.clone())
                .map_err(|error| usage(error.to_string()))?;
            Ok(ResumePlan::Model {
                answer,
                continuation: Box::new(continuation),
                request_event: pending.request_event(),
            })
        }
        QuestionTarget::ForeignContinuation {
            continuation_id, ..
        } => Ok(ResumePlan::Foreign {
            question: pending.item_id(),
            continuation_id: continuation_id.clone(),
            answer: Some(answer),
        }),
    }
}

/// Validate and apply the sole answer batch against one already-opened
/// durable session. Validation is complete before the first journal append.
pub fn apply_resume_answers_once(
    opened: &mut Opened<'_>,
    answers: &[ResumeAnswer],
) -> Result<QuestionContinuation, RunTermination> {
    let state = opened.state();
    match plan_resume_answer(&state, answers)? {
        ResumePlan::Model {
            answer,
            continuation,
            request_event,
        } => apply_model_resume_once(opened, answer, *continuation, request_event),
        ResumePlan::Foreign { .. } => Err(RunTermination::UsageError {
            message: QuestionError::ForeignContinuationRequired.to_string(),
        }),
    }
}

pub(super) fn apply_model_resume_once(
    opened: &mut Opened<'_>,
    answer: QuestionAnswer,
    continuation: QuestionContinuation,
    request_event: EventId,
) -> Result<QuestionContinuation, RunTermination> {
    let state = opened.state();
    let Opened(open) = opened;
    let clock = SystemClock;
    let sink = NullSink;
    let mut journal = Journal::new(
        open.writer.id(),
        &open.writer,
        &clock,
        &sink,
        Producer::Main,
        state,
    );
    let settlement = journal
        .append(
            continuation.turn,
            Some(continuation.question),
            Some(request_event),
            EventKind::QuestionSettled {
                outcome: QuestionOutcome::Answered(answer),
            },
        )
        .map_err(|error| RunTermination::Failed {
            message: error.to_string(),
        })?;
    journal
        .append(
            continuation.turn,
            Some(continuation.tool_call),
            Some(settlement),
            EventKind::ToolCallCompleted {
                ok: continuation.ok(),
                result: continuation.tool_result.clone(),
            },
        )
        .map_err(|error| RunTermination::Failed {
            message: error.to_string(),
        })?;
    open.state = journal.into_state();
    Ok(continuation)
}

/// How long a cancelled turn is given to unwind before the run stops waiting.
///
/// `CancelToken` is checked before each generation and after each stream event,
/// so a provider that has gone silent delays cancellation until its transport
/// gives up. Waiting forever would make `--timeout` a suggestion; not waiting
/// at all would abandon an unsettled attempt, which is what `AttemptStream`
/// exists to prevent. A bounded wait is the only honest third answer.
pub(super) const GRACE: Duration = Duration::from_secs(5);

/// Complete stdout or stderr beyond this per-stream bound fails the tool and
/// terminates its process tree. Preview memory is bounded separately by
/// [`ego_tools::exec::ExecLimits`].
pub(super) const EVIDENCE_CAP: u64 = 64 * 1024 * 1024;

/// What the run produced, beyond how it ended.
pub struct Ended {
    pub termination: RunTermination,
    pub session: SessionId,
    pub state: SessionState,
    /// The final answer: the validated document under `--schema`, the last
    /// assistant message otherwise, and the empty string when there was none.
    pub result: Value,
    /// One canonical, sanitized projection of MCP startup failures.
    pub mcp_errors: Vec<String>,
    /// Interactive selection that must re-enter admission at its recorded root.
    pub selected_session: Option<SessionReadmission>,
}

/// Session selection and its optional same-turn root continuation travel together.
/// An ordinary picker selection or root revocation never resumes a turn.
pub enum SessionReadmission {
    Resume {
        meta: Box<ego_core::store::session_store::SessionMeta>,
        root_resume: Option<TurnId>,
    },
    SwitchProvider(Box<ProviderSwitch>),
    /// A fresh session that must not inherit the source's session roots.
    New {
        target: SessionId,
        cleared_source: Option<SessionId>,
    },
}

impl From<ego_core::store::session_store::SessionMeta> for SessionReadmission {
    fn from(meta: ego_core::store::session_store::SessionMeta) -> Self {
        Self::Resume {
            meta: Box::new(meta),
            root_resume: None,
        }
    }
}

impl Ended {
    /// A run that ended before a session existed.
    pub(super) fn refused(termination: RunTermination) -> Self {
        Ended {
            termination,
            session: SessionId::new(),
            state: SessionState::default(),
            result: Value::String(String::new()),
            selected_session: None,
            mcp_errors: Vec::new(),
        }
    }
}

pub async fn run_with_mcp_registry(
    args: Args,
    out: &Stdout,
    cancel: CancelToken,
    evidence: Arc<EvidenceAdmissionService>,
) -> Ended {
    run_process(args, out, cancel, evidence, None).await
}

/// Run one direct CI invocation from the exact preflight snapshot captured
/// before the invocation-confined MCP authority is opened.
pub async fn run_with_ci_preflight(
    args: Args,
    out: &Stdout,
    cancel: CancelToken,
    evidence: Arc<EvidenceAdmissionService>,
    preflight: DirectPreflight,
) -> Ended {
    run_process(args, out, cancel, evidence, Some(preflight.0)).await
}

pub(super) async fn run_process(
    mut args: Args,
    out: &Stdout,
    cancel: CancelToken,
    evidence: Arc<EvidenceAdmissionService>,
    preflight: Option<ExecutionPreflight>,
) -> Ended {
    config::capture_profile(&mut args);
    let output = args.output;
    let quiet = args.quiet;
    // The one place the terminal is asked what it is. §4.5's "stdout is
    // protocol-clean" is why the machine-readable modes are not asked at all
    // rather than asked and ignored: there is no environment in which a JSON
    // document acquires an escape sequence.
    let environment = Environment::read();
    let capabilities = match output {
        Output::Text => Capabilities::of(&Terminal {
            flag_plain: args.plain,
            ..Terminal::from_process(args.no_color, &environment)
        }),
        Output::Json | Output::Jsonl => Capabilities::plain(),
    };
    let text_sink = TextSink::new(
        out,
        quiet,
        capabilities,
        workspace(args.directory.as_ref()).ok().as_deref(),
    )
    .with_attention_ledger(crate::mcp_attention::AttentionLedger::in_home(
        crate::config::ego_home(),
    ));
    let jsonl_sink = JsonlSink::new(out);
    let sink: &dyn EventSink = match output {
        Output::Text => &text_sink,
        Output::Jsonl => &jsonl_sink,
        // §4.1 keeps stdout for the final document. Transient filter
        // diagnostics still reach stderr without collecting model events.
        Output::Json => &crate::output::JsonDiagnosticSink,
    };

    let announce = Announce::new(out, capabilities, quiet);
    let opening_prompt = args.prompt.clone();
    let signalling = Signalling {
        inner: sink,
        announce: &announce,
        seat: None,
    };

    let ended = run_with_registry_output(
        args,
        |_| {
            announce.opening(opening_prompt.as_deref());
            &signalling
        },
        cancel,
        evidence,
        preflight,
        Some(out),
    )
    .await;

    // Draws the last block and closes the last line. A no-op unless text mode
    // has something outstanding, which is why it can run on the refusal path
    // too: a run that refused before the first token held nothing back.
    if output == Output::Text {
        text_sink.finish();
    }
    announce.closing(&ended.termination);
    ended
}

pub async fn interactive_with_mcp_registry(
    args: Args,
    out: &Stdout,
    cancel: CancelToken,
    evidence: Arc<EvidenceAdmissionService>,
) -> Ended {
    interactive_process(
        args,
        out,
        cancel,
        evidence,
        None,
        #[cfg(test)]
        repl::SeatFixture::default(),
    )
    .await
}

pub(super) async fn interactive_process(
    mut args: Args,
    out: &Stdout,
    cancel: CancelToken,
    evidence: Arc<EvidenceAdmissionService>,
    idle_wrap: Option<repl::IdleWrap>,
    #[cfg(test)] seat_fixture: repl::SeatFixture,
) -> Ended {
    config::capture_profile(&mut args);
    if ego_core::config::is_ci(args.profile.as_deref()) {
        return Ended::refused(RunTermination::UsageError {
            message: "profile 'ci' is available only through 'ego run' or 'ego resume'".to_owned(),
        });
    }
    // A machine-readable stream has no reader here. `--output json` is a
    // single document at completion and a conversation has no completion, so
    // the flag is refused by name rather than quietly producing a stream
    // nobody can consume — `CLI.md` §4.5.
    if args.output != Output::Text {
        return Ended::refused(RunTermination::UsageError {
            message: format!(
                "'--output {}' is not supported in an interactive session; \
                 use 'ego run --output {}' for a single non-interactive reply",
                args.output, args.output
            ),
        });
    }

    let quiet = args.quiet;
    let environment = Environment::read();
    let terminal = Terminal {
        flag_plain: args.plain,
        ..Terminal::from_process(args.no_color, &environment)
    };
    let capabilities = Capabilities::of(&terminal);
    // Identity precedes keyboard/configuration admission, trust, and provider/MCP
    // setup. Use observed columns, not the renderer's minimum-width clamp.
    if !quiet && std::io::stdin().is_terminal() {
        if terminal.stdout_is_terminal
            && terminal
                .columns
                .is_some_and(|width| width >= crate::render::startup_logo::WIDTH)
        {
            out.write(&crate::render::startup_logo::render(capabilities.depth));
        }
        if args.plain {
            out.note(&crate::build_info::identity());
        } else {
            out.startup_block(&crate::build_info::identity());
        }
    }
    let keyboard = match config::keyboard_preferences(args.vim) {
        Ok(preferences) => preferences,
        Err(error) => return Ended::refused(RunTermination::UsageError { message: error.0 }),
    };
    let (seat, surface) = match repl::Seat::with_keyboard(
        cancel.clone(),
        &keyboard,
        #[cfg(test)]
        seat_fixture,
    ) {
        Ok(built) => built,
        Err(err) => {
            let message = format!("could not start the terminal owner: {err}");
            return Ended::refused(if err.kind() == std::io::ErrorKind::InvalidInput {
                RunTermination::UsageError { message }
            } else {
                RunTermination::Failed { message }
            });
        }
    };
    let seat = Arc::new(seat);
    if let Some(wrap) = idle_wrap {
        seat.set_idle_wrap(wrap);
    }
    let services = InteractiveServices { evidence };

    if let Some(surface) = surface {
        let output = Arc::new(InteractiveOutput::with_capabilities(surface, capabilities));
        let ended = interactive_through(
            args,
            cancel,
            Arc::clone(&seat),
            capabilities,
            quiet,
            output.as_ref(),
            services,
        )
        .await;
        output.finish();
        seat.shutdown();
        drop(output);
        seat.join();
        ended
    } else {
        interactive_through(
            args,
            cancel,
            Arc::clone(&seat),
            capabilities,
            quiet,
            out,
            services,
        )
        .await
    }
}

pub(super) struct InteractiveServices {
    evidence: Arc<EvidenceAdmissionService>,
}

pub(super) async fn interactive_through(
    mut args: Args,
    cancel: CancelToken,
    seat: Arc<repl::Seat>,
    capabilities: Capabilities,
    quiet: bool,
    output: &dyn TextOutput,
    services: InteractiveServices,
) -> Ended {
    let text_sink = TextSink::new(
        output,
        quiet,
        capabilities,
        workspace(args.directory.as_ref()).ok().as_deref(),
    )
    .with_attention_ledger(crate::mcp_attention::AttentionLedger::in_home(
        crate::config::ego_home(),
    ));
    let announce = Announce::new(output, capabilities, quiet);
    let signalling = Signalling {
        inner: &text_sink,
        announce: &announce,
        seat: Some(&seat),
    };
    seat.announce_waits(capabilities, quiet);
    let interactive_seat: Arc<dyn InteractiveSeat> = seat.clone();
    let elicitor: Arc<dyn Elicitor> = seat.clone();
    let human = interactive_seat.has_human();
    let between = || {
        text_sink.finish();
        // A terminal output queue is asynchronous. Its empty sentinel is the
        // barrier that commits the final answer row before `seat.idle()` may
        // repaint a fresh composer for the next turn.
        output.finish();
    };
    // Choose before admission so project files and guarded adapters bind to the recorded root.
    if human && matches!(args.session, crate::cli::SessionChoice::Resume(None)) {
        let source = (|| {
            let root = workspace(args.directory.as_ref())?;
            let store = Arc::new(session::jsonl(
                rooted_path(&root, session::store_root(args.session_dir.as_ref())?),
                root.clone(),
            ));
            Ok::<_, UsageError>(crate::catalogue::ResumePicker::new(store, root, None))
        })();
        let source = match source {
            Ok(source) => source,
            Err(error) => return Ended::refused(RunTermination::UsageError { message: error.0 }),
        };
        let meta = match interactive_seat.pick_session(source) {
            crate::catalogue::SessionPick::Selected(meta) => *meta,
            crate::catalogue::SessionPick::Cancelled | crate::catalogue::SessionPick::Quit => {
                return Ended::refused(RunTermination::Done);
            }
        };
        if let Err(error) = select_recorded_session(&mut args, &meta) {
            return Ended::refused(RunTermination::UsageError { message: error.0 });
        }
    }
    let mut root_resume = None;
    let root_transition = RootTransitionSlot::default();
    let mut seed_opening_prompt = true;
    let mut pending_switch: Option<(Box<ProviderSwitch>, Args)> = None;
    let ended = loop {
        text_sink.set_workspace(workspace(args.directory.as_ref()).ok().as_deref());
        let status = InteractiveStatus {
            seat: Arc::clone(&seat),
            width: capabilities.width,
            human,
            native: human && capabilities.osc != OscProfile::None,
            picker: None,
            model_config_store: None,
        };
        let mut activated = false;
        let mut ended = match super::execution::execute_with_admission(
            args.clone(),
            |_| &signalling as &dyn EventSink,
            cancel.clone(),
            None,
            RunHost {
                driver: Driver::Interactive(InteractiveDriver {
                    seat: Arc::clone(&interactive_seat),
                    between: &between,
                    resume_after_root: root_resume.take(),
                    root_transition: Arc::clone(&root_transition),
                    seed_opening_prompt,
                }),
                elicitor: Some(Arc::clone(&elicitor)),
                status: Some(status),
                diagnostics: output,
                text_output: Some(output),
                evidence: Arc::clone(&services.evidence),
            },
            pending_switch
                .as_ref()
                .map(|(change, _)| (change.as_ref(), &mut activated)),
        )
        .await
        {
            Ok(ended) => ended,
            Err(refusal) => {
                if !activated
                    && !cancel.is_cancelled()
                    && let Some((change, source_args)) = pending_switch.take()
                {
                    let reason = match &refusal {
                        RunTermination::UsageError { message }
                        | RunTermination::Failed { message }
                        | RunTermination::Guard { message }
                        | RunTermination::Provider { message } => message.as_str(),
                        other => other.exit_reason(),
                    };
                    output.note(&format!(
                        "the provider switch could not start: {reason}; returning to original session {}",
                        change.source
                    ));
                    seat.action_registry().release_skill_view();
                    args = source_args;
                    continue;
                }
                Ended::refused(refusal)
            }
        };
        let Some(selected) = ended.selected_session.take() else {
            break ended;
        };
        seed_opening_prompt = false;
        pending_switch = None;
        seat.action_registry().release_skill_view();
        match selected {
            SessionReadmission::SwitchProvider(change) => {
                let mut recovery = args.clone();
                recovery.session = if change.source == change.id {
                    SessionChoice::Id(change.source.to_string())
                } else {
                    SessionChoice::Resume(Some(crate::cli::ResumeTarget::Id(
                        change.source.to_string(),
                    )))
                };
                recovery.accept_authority_delta = false;
                if let Some(selections) = ended.state.session_selections.as_ref() {
                    recovery.model = selections.model().map(|model| model.0.clone());
                    recovery.thinking = selections.thinking();
                    recovery.connection = selections.connection().map(str::to_owned);
                    recovery.account = None;
                }
                if change.fork.is_some() {
                    args.tools = None;
                }
                args.session = SessionChoice::Id(change.id.to_string());
                args.model = Some(change.request.target().0);
                args.thinking = Some(change.request.thinking());
                args.connection = change.destination.connection.clone();
                args.account = None;
                pending_switch = Some((change, recovery));
            }
            SessionReadmission::Resume {
                meta,
                root_resume: resume,
            } => {
                root_resume = resume;
                if matches!(
                    ended.state.lineage,
                    Some(ego_core::session::SessionLineage::Fork { neutral: true, .. })
                ) {
                    args.model = None;
                    args.thinking = None;
                    args.connection = None;
                    args.account = None;
                    args.tools = None;
                } else if meta.id != ended.session {
                    prepare_picked_session(&mut args, &meta, &ended.state);
                }
                if let Err(error) = select_recorded_session(&mut args, &meta) {
                    break Ended::refused(RunTermination::UsageError { message: error.0 });
                }
                // Picker targets already passed terminal activation in the source epoch.
                if meta.id == ended.session && !interactive_seat.activate_session(meta.id) {
                    break Ended::refused(RunTermination::UsageError {
                        message: "the terminal could not activate the selected session".into(),
                    });
                }
                output.note(&format!("resumed session {}", meta.id));
            }
            SessionReadmission::New {
                target,
                cleared_source,
            } => {
                prepare_fresh_session(&mut args, target, &ended.state);
                if let Some(source) = cleared_source {
                    output.note(&format!(
                        "Conversation cleared; previous session remains available: ego resume {source}"
                    ));
                }
                output.note("Session roots were not carried to the new session; it asks again when it needs them.");
            }
        }
        args.accept_authority_delta = false;
    };
    text_sink.finish();
    let counts = seat.exit_counts();
    output.note(&format!(
        "{} unsent drafts discarded; {} prompts waiting to run.",
        counts.drafts, counts.accepted,
    ));
    // An empty session leaves nothing on disk for `ego resume` to open.
    if !ended.state.turns.is_empty() {
        output.note(&format!("To resume: 'ego resume {}'", ended.session));
    }
    announce.closing(&ended.termination);
    ended
}

/// A seat picker selects the target's tools, not an argv override from the source.
/// Same-workspace switches retain the active model, as they did within an epoch.
fn prepare_picked_session(
    args: &mut Args,
    meta: &ego_core::store::session_store::SessionMeta,
    source: &SessionState,
) {
    if workspace(args.directory.as_ref()).is_ok_and(|root| root == meta.workspace_root)
        && let Some(selections) = &source.session_selections
    {
        args.model = selections.model().map(|model| model.0.clone());
        args.thinking = selections.thinking();
    }
    args.tools = None;
}

/// A fresh session keeps the source's model choice, not its recorded authority:
/// admission under a new ID restores no session roots.
fn prepare_fresh_session(args: &mut Args, target: SessionId, source: &SessionState) {
    args.session = crate::cli::SessionChoice::Id(target.to_string());
    if let Some(selections) = &source.session_selections {
        args.model = selections.model().map(|model| model.0.clone());
        args.thinking = selections.thinking();
    }
}

/// Keep the store location stable while normal admission resolves the selected project.
fn select_recorded_session(
    args: &mut Args,
    meta: &ego_core::store::session_store::SessionMeta,
) -> Result<(), UsageError> {
    let previous_root = workspace(args.directory.as_ref())?;
    args.session_dir = Some(rooted_path(
        &previous_root,
        session::store_root(args.session_dir.as_ref())?,
    ));
    args.directory = Some(meta.workspace_root.clone());
    args.session =
        crate::cli::SessionChoice::Resume(Some(crate::cli::ResumeTarget::Id(meta.id.to_string())));
    Ok(())
}

/// Everything ego tells the host that is *not* the answer: the marks, the
/// progress indicator, the window title, the notification.
///
/// It lives beside the run rather than inside the sink because none of it is a
/// projection of an event. "This process started producing output" and "it
/// exited 3" are facts about the *process*, and the process is what this module
/// is. The sink publishes what happened in the session; this publishes what
/// happened to the program.
///
/// Everything here is silent unless [`Capabilities`] found a screen, so no arm
/// needs to ask again — see [`crate::render::osc`].
///
/// ## What is deliberately not here
///
/// **OSC 7 (working directory)** and **OSC 133 A (prompt start)**. Both are
/// correct for a process that *occupies* the pane and wrong for one that
/// borrows it: OSC 7 tells the terminal where the shell is, and `ego -C sub`
/// announcing `sub` would leave the pane pointing at a directory the shell
/// returns from the moment ego exits. They belong to the REPL, which is also
/// where a prompt to mark exists at all.
pub(super) struct Announce<'a> {
    out: &'a dyn TextOutput,
    osc: Osc,
    quiet: bool,
    started: std::time::Instant,
    recovering: std::sync::Mutex<bool>,
    native_events: std::sync::Mutex<native_events::NativeEvents>,
    provider_notices: crate::output::ProviderTurnNotices,
}

/// How long a run has to take before finishing it is worth a desktop
/// notification.
///
/// A notification for a run the operator watched finish is an interruption
/// reporting something they already know. A minute is the point past which
/// they have plausibly looked at something else — and `-q`, which `CLI.md` §1.3
/// calls quiet progress, suppresses it at any duration.
pub(super) const NOTIFY_AFTER: Duration = Duration::from_secs(60);

impl<'a> Announce<'a> {
    pub(super) fn new(out: &'a dyn TextOutput, capabilities: Capabilities, quiet: bool) -> Self {
        Announce {
            out,
            osc: Osc::new(capabilities),
            quiet,
            started: std::time::Instant::now(),
            recovering: std::sync::Mutex::new(false),
            native_events: std::sync::Mutex::default(),
            provider_notices: crate::output::ProviderTurnNotices::default(),
        }
    }

    pub(super) fn opening(&self, prompt: Option<&str>) {
        self.emit(self.preamble(prompt));
    }

    pub(super) fn closing(&self, termination: &RunTermination) {
        self.emit(self.postamble(termination, self.started.elapsed()));
    }

    /// Write a sequence, or nothing at all.
    ///
    /// The empty check is not an optimisation: [`Stdout::write`] flushes, and a
    /// run in `--output json` would otherwise flush for the privilege of
    /// writing zero bytes.
    pub(super) fn emit(&self, sequence: String) {
        if !sequence.is_empty() {
            self.out.signal(&sequence);
        }
    }

    /// One string rather than four writes, so a pipe that breaks mid-preamble
    /// cannot leave half of an escape sequence in the stream — and so the whole
    /// announcement is a value a test can read.
    pub(super) fn preamble(&self, prompt: Option<&str>) -> String {
        [
            self.osc.title(&title(prompt)),
            // Busy belongs to TurnStarted, not to opening a session that may not run a turn.
            // Indeterminate rather than a percentage: the number of turns is
            // not known in advance, and a bar that advances on a guess is a lie
            // with a progress bar's authority.
            self.osc.progress(Progress::Indeterminate),
            self.osc.output_start(),
        ]
        .concat()
    }

    /// What one published event means for the pane, for the interactive seat.
    ///
    /// The seat is a conversation, so `preamble` and `postamble` (one run, one
    /// block) do not describe it: TUIC has to learn per turn that ego is busy and
    /// idle again (waits on a person are announced by the terminal owner).
    /// Each arm is silent unless [`Capabilities`] found a host that
    /// reads it.
    pub(super) fn signal(&self, event: &PublicEvent, state: &SessionState) -> String {
        use ego_core::public::ItemKind as Kind;
        let failure = self.provider_notices.failure(event);
        let provider_notice = failure
            .as_ref()
            .and_then(crate::output::TurnFailure::provider_notice);
        let rich = self
            .native_events
            .lock()
            .expect("native event lock")
            .observe(self.osc, event);
        let coarse = match event {
            // Resumed and automatic turns need not publish a new user message.
            PublicEvent::TurnStarted { .. } => self.osc.state(State::Busy),
            PublicEvent::ProviderRetry {
                attempt,
                delay_ms,
                cause,
                ..
            } => {
                *self.recovering.lock().expect("recovery signal lock") = true;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                let epoch_ms = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
                self.osc.recovery(
                    *attempt,
                    Some(epoch_ms.saturating_add(*delay_ms)),
                    Some(cause),
                )
            }
            PublicEvent::ProviderRetrying { attempt, .. } => {
                self.osc.recovery(*attempt, None, None)
            }
            PublicEvent::ItemStarted { .. } | PublicEvent::ItemDelta { .. } => {
                self.clear_recovery()
            }
            PublicEvent::ItemCompleted {
                kind: Kind::UserMessage,
                text: Some(prompt),
                ..
            } => self.turn_started(prompt, state.title.as_deref()),
            PublicEvent::ItemCompleted {
                kind: Kind::AgentMessage | Kind::Reasoning | Kind::Tool,
                ..
            } => self.clear_recovery(),
            // A permission request is deliberately not a signal here: it is
            // raised before a judge or a stored rule may settle it, and the
            // terminal owner announces the wait when it puts the question.
            PublicEvent::TurnCompleted {
                ok, exit_reason, ..
            } => {
                // A model turn can end before ego's own work does. The journal,
                // not the child display or OS descendants, owns this lifetime.
                let refusal = failure
                    .as_ref()
                    .and_then(crate::output::TurnFailure::refusal);
                let activity = native_activity(state, false, refusal.is_some());
                // A context-limit turn is followed at once by the automatic
                // compaction, whose turn starts busy, or by an explicit error
                // from the driver. An idle edge between them lets a supervisor
                // read a recovering session as stopped (1342-190c).
                let overflow =
                    !*ok && *exit_reason == ego_core::event::domain::ExitReason::ContextOverflow;
                let activity = (!(overflow && activity == State::Idle)).then_some(activity);
                let state = |osc: &crate::render::osc::Osc| {
                    activity
                        .map(|activity| osc.state(activity))
                        .unwrap_or_default()
                };
                // Every refusal resends its message: the host clears it when the
                // next turn starts, so a repeat after a retry needs it again.
                let message = refusal
                    .as_deref()
                    .map(|message| self.osc.error(message))
                    .unwrap_or_default();
                if let Some(notice) = provider_notice {
                    [
                        self.clear_recovery(),
                        self.osc.progress(Progress::Failed),
                        self.osc.notify(crate::DISPLAY_NAME, &notice),
                        // The turn failed, but no question owns the composer.
                        state(&self.osc),
                    ]
                    .concat()
                } else {
                    [self.clear_recovery(), message, state(&self.osc)].concat()
                }
            }
            PublicEvent::Error { message, .. }
                if state
                    .goal
                    .as_ref()
                    .and_then(|goal| goal.check_stop.as_deref())
                    == Some(message.as_str()) =>
            {
                // A goal stop is an operator pause, not a refusal: the host's
                // `error` verb would paint it as a failure. The stop reason
                // stays on screen; the state says owned work or the operator.
                [
                    self.clear_recovery(),
                    self.osc.state(native_activity(state, false, false)),
                ]
                .concat()
            }
            _ => String::new(),
        };
        [coarse, rich].concat()
    }

    fn clear_recovery(&self) -> String {
        let mut recovering = self.recovering.lock().expect("recovery signal lock");
        if std::mem::take(&mut *recovering) {
            self.osc.recovery_clear()
        } else {
            String::new()
        }
    }

    /// Announce the session title and reset progress for a new user message.
    ///
    /// Intent belongs to the assistant's declared work, not the prompt. A
    /// synthetic prompt intent would replace its contextual host title on
    /// every turn, including automatic peer-mail messages.
    fn turn_started(&self, prompt: &str, session_title: Option<&str>) -> String {
        let label = excerpt(session_title.or(Some(prompt)), TITLE_CELLS)
            .unwrap_or_else(|| crate::DISPLAY_NAME.to_string());
        [self.osc.title(&label), self.osc.progress(Progress::Cleared)].concat()
    }

    pub(super) fn postamble(&self, termination: &RunTermination, elapsed: Duration) -> String {
        let code = termination.exit_code();
        let notification = if self.quiet || elapsed < NOTIFY_AFTER {
            String::new()
        } else {
            self.osc.notify(
                crate::DISPLAY_NAME,
                &format!(
                    "{} after {}",
                    termination.exit_reason(),
                    crate::render::duration(elapsed)
                ),
            )
        };
        [
            // Cleared on the way out on *every* path, including failure: an
            // indicator left set is a tab that stays orange until the terminal
            // is restarted, and the exit status is already carried by 133 D.
            self.native_events
                .lock()
                .expect("native event lock")
                .finish(
                    self.osc,
                    if code == 0 {
                        "completed"
                    } else if code == 130 {
                        "interrupted"
                    } else {
                        "failed"
                    },
                ),
            self.osc.progress(if code == 0 {
                Progress::Cleared
            } else {
                Progress::Failed
            }),
            notification,
            self.clear_recovery(),
            self.osc.state(State::Idle),
            // Reduced to the fixed brand prefix rather than restored. Restoring
            // needs the previous title, which is only readable through a query
            // (OSC 21) that half the matrix answers and the other half echoes
            // onto the screen. `Osc::title` owns the invariant that even this
            // empty dynamic title still emits the fixed prefix; the shell
            // overwrites it at its next prompt.
            self.osc.title(""),
            // Last, because it is the mark that says everything above it
            // belongs to this command.
            self.osc.output_end(i32::from(code)),
        ]
        .concat()
    }
}

/// The window title for a run: what it was asked, short enough to read in a
/// tab.
///
/// Measured in cells rather than bytes, like everything else that reaches a
/// terminal — a title cut mid-grapheme is how a tab ends up with a replacement
/// character in it.
pub(super) fn title(prompt: Option<&str>) -> String {
    // `-` is the spelling for "read the prompt from stdin", so it is the one
    // prompt that says nothing about the run.
    excerpt(prompt.filter(|text| text.trim() != "-"), TITLE_CELLS)
        .unwrap_or_else(|| crate::DISPLAY_NAME.to_string())
}

const TITLE_CELLS: usize = 48;

/// The first line of `text`, cut to `cells`; `None` when there is nothing to
/// show.
fn excerpt(text: Option<&str>, cells: usize) -> Option<String> {
    let first = text
        .map(str::trim)
        .filter(|text| !text.is_empty())?
        .lines()
        .next()
        .unwrap_or_default();
    let short = crate::render::Line::plain(first).truncate_to(cells);
    Some(short.text().trim_end().to_string())
}

/// Shared host activity for the event and terminal presentation owners.
pub(crate) fn native_activity(state: &SessionState, turn_running: bool, refused: bool) -> State {
    if refused {
        // A stopped request cannot be revived by owned work or its settlement.
        // The next turn clears the refusal before projecting its activity.
        State::Error
    } else if turn_running || owned_work_running(state) {
        // Owned work still runs after a goal stop; it settles without
        // admitting model work beyond the stop.
        State::Busy
    } else if state.goal.as_ref().is_some_and(|goal| {
        goal.state == ego_core::goal::GoalState::Active && goal.check_stop.is_some()
    }) {
        // A stopped goal resumes only on operator action (resume, cancel or a
        // new request), so the host shows it as waiting on the operator.
        State::Awaiting
    } else {
        State::Idle
    }
}

/// A child remains owned until journal collection, which wakes the driver.
fn owned_work_running(state: &SessionState) -> bool {
    use ego_core::state::SubagentEvent;
    if state.detached_execs.values().any(Option::is_none) {
        return true;
    }
    let mut settled = std::collections::HashSet::new();
    for event in state.subagents.iter().rev() {
        match event {
            SubagentEvent::Settled { invocation, .. } => {
                settled.insert(*invocation);
            }
            SubagentEvent::Spawned { invocation, .. } if !settled.contains(invocation) => {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Publishes to the sink it wraps, then tells the host what the event means
/// for the pane. The events are the same ones the sink already receives, so a
/// permission wait and its answer are observed rather than re-detected.
pub(super) struct Signalling<'a> {
    pub(super) inner: &'a dyn EventSink,
    pub(super) announce: &'a Announce<'a>,
    pub(super) seat: Option<&'a repl::Seat>,
}

impl EventSink for Signalling<'_> {
    fn wants_exec_progress(&self) -> bool {
        self.inner.wants_exec_progress()
    }

    fn exec_progress(
        &self,
        item: ego_core::event::id::ItemId,
        elapsed: std::time::Duration,
        output: &[u8],
    ) {
        self.inner.exec_progress(item, elapsed, output);
    }

    fn cache_observed(
        &self,
        prefix: &ego_core::generator::attempt::CachePrefix,
        usage: Option<ego_core::state::Usage>,
    ) {
        self.inner.cache_observed(prefix, usage);
    }

    fn publish(&self, event: &PublicEvent, state: &SessionState) {
        if let Some(seat) = self.seat {
            seat.observe_native_turn(event, state);
            seat.observe_prompt_cache(state);
        }
        // Ingress acknowledgements cover acceptance/retraction. Consumption
        // and turn settlement happen here, before the next generation ends.
        if matches!(
            event,
            PublicEvent::ItemCompleted {
                kind: ego_core::public::ItemKind::UserMessage,
                ..
            } | PublicEvent::TurnCompleted { .. }
        ) && let Some(seat) = self.seat
        {
            seat.refresh_queue(state);
        }
        self.inner.publish(event, state);
        if !self.announce.quiet
            && let Some(seat) = self.seat
        {
            seat.observe_generation_progress(event);
        }
        self.announce.emit(self.announce.signal(event, state));
    }
}

/// Run `args` to completion, publishing through the sink `destination` builds.
///
/// The destination of the event stream is a *parameter* of a run, not a
/// consequence of `--output`. [`run_with_mcp_registry`] derives one from the flag because that is
/// what the flag is for; `ego acp` supplies one that turns each event into a
/// `session/update` notification, and it is the same run underneath — one
/// implementation of a turn, two places its events go.
///
/// **A function of the resolved model, not a value.** ACP's `UsageUpdate`
/// reports occupancy as a fraction of the context window, and the window is a
/// fact about the model — which is resolved *inside* this run, after the store
/// is chosen and before the first event. A caller that had to supply a ready
/// sink would have to resolve the model itself first, which is the same
/// resolution done twice with two chances to disagree. `destination` is
/// therefore called once, at the point the answer exists. A caller that does
/// not care ignores the argument: `|_| sink`.
#[cfg(test)]
pub(super) async fn run_with_registry<S: EventSink>(
    args: Args,
    destination: impl FnOnce(&ModelCapabilities) -> S,
    cancel: CancelToken,
    evidence: Arc<EvidenceAdmissionService>,
    preflight: Option<ExecutionPreflight>,
) -> Ended {
    run_with_registry_output(args, destination, cancel, evidence, preflight, None).await
}

async fn run_with_registry_output<S: EventSink>(
    args: Args,
    destination: impl FnOnce(&ModelCapabilities) -> S,
    cancel: CancelToken,
    evidence: Arc<EvidenceAdmissionService>,
    preflight: Option<ExecutionPreflight>,
    output: Option<&dyn TextOutput>,
) -> Ended {
    match execute(
        args,
        destination,
        cancel,
        preflight,
        RunHost {
            driver: Driver::Once,
            elicitor: None,
            status: None,
            diagnostics: &Stderr,
            text_output: output,
            evidence,
        },
    )
    .await
    {
        Ok(ended) => ended,
        Err(refusal) => Ended::refused(refusal),
    }
}

#[cfg(test)]
mod held_permission_receipt;

#[cfg(all(test, unix))]
mod image_symptoms;

#[cfg(all(test, unix))]
pub(super) mod modal_finish;

#[cfg(test)]
mod picker_selection_tests {
    use super::*;
    use ego_core::event::time::Timestamp;

    // Catches: source --tools overrides a picked target, or same-root switching loses the active model.
    #[test]
    fn picker_discards_source_tools_and_preserves_workspace_specific_model_precedence() {
        let source_root = tempfile::tempdir().unwrap();
        let target_root = tempfile::tempdir().unwrap();
        let invocation = crate::cli::parse(
            ["ego", "--model", "ollama/source", "--tools", "read"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        )
        .unwrap();
        let crate::cli::Invocation::Interactive(mut args) = invocation else {
            panic!("expected interactive invocation");
        };
        args.directory = Some(source_root.path().to_path_buf());
        let mut meta = ego_core::store::session_store::SessionMeta {
            profiles: Default::default(),
            id: SessionId::new(),
            workspace_root: target_root.path().to_path_buf(),
            model: Some("ollama/target".to_owned()),
            created: Timestamp::from_millis(1000),
            updated: Timestamp::from_millis(1000),
            title: None,
            summary: None,
            summary_failures: 0,
            lineage: None,
        };
        let mut state = SessionState::default();
        state.session_selections = Some(
            RunSelections::empty()
                .with_model_and_thinking(ModelRef("ollama/active".to_owned()), ThinkingLevel::Off)
                .with_tools(Some(vec!["read".to_owned()])),
        );
        prepare_picked_session(&mut args, &meta, &state);
        assert_eq!(args.tools, None);
        assert_eq!(args.model.as_deref(), Some("ollama/source"));

        meta.workspace_root = source_root.path().canonicalize().unwrap();
        args.tools = Some(vec!["read".to_owned()]);
        prepare_picked_session(&mut args, &meta, &state);
        assert_eq!(args.tools, None);
        assert_eq!(args.model.as_deref(), Some("ollama/active"));
        assert_eq!(args.thinking, Some(ThinkingLevel::Off));
    }
}
