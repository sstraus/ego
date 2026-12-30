//! Drive one non-interactive turn from input to durable outcome.

use super::*;

pub(super) struct HeadlessSession<'run, 'store> {
    pub(super) active: &'run mut ActiveSession<'store>,
    pub(super) opening: SessionState,
    pub(super) clock: &'run SystemClock,
    pub(super) sink: &'run dyn EventSink,
    pub(super) cancel: &'run CancelToken,
    pub(super) control: Option<ego_core::turn::InteractiveControl>,
    pub(super) pause: &'run PauseToken,
}

pub(super) struct HeadlessGeneration<'a> {
    pub(super) launch_prompts: Option<&'a executor::LaunchPrompts>,
    pub(super) source: Arc<model::CliGenerationModelSource>,
    pub(super) model_ceiling: Option<ego_core::model_catalogue::ModelSelectionCeiling>,
    pub(super) model_catalogue: Option<Arc<ego_core::model_catalogue::ModelCatalogue>>,
    pub(super) admission: Arc<EvidenceAdmissionService>,
    pub(super) invocation: RunInvocationId,
    pub(super) config: TurnConfig,
    pub(super) provider_recovery: bool,
    pub(super) goal: Option<String>,
    pub(super) goal_turns: Option<u32>,
    pub(super) goal_ceilings: ego_core::ceiling::Ceilings,
    pub(super) child_defaults: ego_core::turn::ChildDefaults,
    pub(super) gate: SharedBudgetGate,
    pub(super) hook_layers: Option<&'a [Sourced<ConfigLayer>]>,
    pub(super) hooks_off: bool,
    pub(super) skill_review: bool,
    pub(super) hook_trust: Trust,
    pub(super) policy_source: Arc<dyn GenerationPolicySource>,
    pub(super) judge_available: bool,
}

pub(super) struct HeadlessChild {
    pub(super) session_tasks: Option<Arc<ego_core::subagent::SessionBackgroundTasks>>,
    pub(super) worker: bool,
    pub(super) parent_run: RunId,
    pub(super) root: RunRoot,
    pub(super) store: Arc<JsonlStore>,
    pub(super) executor: Arc<CliRunExecutor>,
    pub(super) inherited_effect_tools: Option<Arc<BTreeSet<String>>>,
}

pub(super) struct HeadlessEffects<'a> {
    pub(super) mcp_runtime: Option<Arc<dyn McpRuntimeBinding>>,
    pub(super) registry: &'a [RegisteredTool],
    pub(super) admitted_tools: Option<Arc<dyn AdmittedToolSource>>,
    pub(super) root: &'a Path,
    pub(super) cwd: &'a Path,
    pub(super) confinement: &'a RunConfinement,
    pub(super) run_deadline: Option<Instant>,
    pub(super) ports: Arc<RunEffectPorts>,
    pub(super) observation: ExecObservation,
    pub(super) probe_evidence: Option<ego_core::store::evidence::EvidenceRef>,
    pub(super) elicitor: Option<Arc<dyn Elicitor>>,
    pub(super) root_grants: Option<Arc<dyn ego_core::turn::RootGrantPort>>,
}

pub(super) struct HeadlessTurn<'a> {
    pub(super) turns: &'a Turns<'a>,
    pub(super) attachment_specs: &'a [String],
    pub(super) input: HeadlessInput<'a>,
    pub(super) diagnostics: &'a dyn Diagnostics,
    /// The host can activate a compaction successor and continue in it.
    /// Context percent at which it compacts; `None` keeps explicit recovery.
    pub(super) automatic_compaction: Option<ego_core::compact::ContextPercent>,
}

/// A published successor of the driven source session.
pub(super) struct HeadlessCompaction {
    pub(super) request: RequestId,
    pub(super) receipt: CompactionReceipt,
    /// Source turns driven before the compaction, for the run turn limit.
    pub(super) turns_taken: u32,
}

/// What one headless drive produced; a compaction names the session to continue.
pub(super) type HeadlessDriven = (
    RunTermination,
    SessionState,
    Value,
    Option<HeadlessCompaction>,
);

/// Keep the lending segment body in its callers' async futures so their
/// `Send` contracts do not depend on an opaque async callback's future type.
macro_rules! drive_headless_segments {
    ($active:expr, $input:expr, $turns:expr,
     $sink:expr, $map_error:expr,
     |$session:ident, $segment_input:ident, $segment_turns:ident| $segment:block $(,)?) => {{
        let active = $active;
        let mut input = $input;
        let turns = $turns;
        let sink = $sink;
        let map_error = $map_error;
        let mut turns_taken: u32 = 0;
        loop {
            let segment_turns = Turns {
                parent_cancel: turns.parent_cancel.clone(),
                schema: turns.schema,
                retries: turns.retries,
                max_turns: turns.max_turns.map(|max| max.saturating_sub(turns_taken)),
                deadline: turns.deadline,
            };
            let (termination, state, result, compaction) = match async {
                let $session = &mut *active;
                let $segment_input = input;
                let $segment_turns = &segment_turns;
                $segment
            }
            .await
            {
                Ok(outcome) => outcome,
                Err(error) => break Err(error),
            };
            let Some(compaction) = compaction else {
                break Ok((termination, state, result));
            };
            active.replace_state(state);
            let receipt = compaction.receipt;
            if let Err(termination) =
                super::driver_runtime::activate_headless_successor(active, &receipt)
            {
                sink.compaction_progress(
                    receipt.target,
                    ego_core::sink::CompactionProgress::Failed,
                );
                break Err(map_error(termination));
            }
            let opening = active.state();
            sink.publish(
                &PublicEvent::SessionCompacted {
                    source: receipt.source,
                    source_seq: receipt.source_seq,
                    target: active.id(),
                },
                opening,
            );
            turns_taken = turns_taken.saturating_add(compaction.turns_taken);
            input = HeadlessInput::Checkpoint {
                request: compaction.request,
            };
        }
    }};
}
pub(super) use drive_headless_segments;

pub(super) async fn drive_headless_turn(
    session: HeadlessSession<'_, '_>,
    generation: HeadlessGeneration<'_>,
    child: HeadlessChild,
    effects: HeadlessEffects<'_>,
    turn: HeadlessTurn<'_>,
) -> Result<HeadlessDriven, RunTermination> {
    let HeadlessSession {
        active,
        opening,
        clock,
        sink,
        cancel,
        pause,
        mut control,
    } = session;
    let HeadlessGeneration {
        launch_prompts,
        source,
        model_ceiling,
        model_catalogue,
        admission,
        invocation,
        config,
        provider_recovery,
        goal,
        goal_turns,
        goal_ceilings,
        child_defaults,
        gate,
        hook_layers,
        hooks_off,
        skill_review,
        hook_trust,
        policy_source,
        judge_available,
    } = generation;
    let HeadlessChild {
        session_tasks,
        worker,
        parent_run,
        root: child_root,
        store: child_store,
        executor: child_executor,
        inherited_effect_tools,
    } = child;
    let HeadlessEffects {
        mcp_runtime,
        registry,
        admitted_tools,
        root,
        cwd,
        confinement,
        run_deadline,
        ports,
        observation,
        probe_evidence,
        elicitor,
        root_grants,
    } = effects;
    let HeadlessTurn {
        turns,
        attachment_specs,
        input,
        diagnostics,
        automatic_compaction,
    } = turn;
    let opening_turns = opening.turns.len();
    // A changed tool list invalidates the reasoning the provider still holds,
    // so a session that offered `context` keeps it here and a call is refused,
    // even if its first offer came after a headless birth.
    let offered_context = opening
        .prompt_snapshot
        .iter()
        .flat_map(|snapshot| snapshot.tools.iter().flatten())
        .any(|tools| tools.descriptors.iter().any(|tool| tool.name == "context"));
    let registry: &[RegisteredTool] = &registry
        .iter()
        .filter(|tool| offered_context || !matches!(tool, RegisteredTool::Context))
        .cloned()
        .collect::<Vec<_>>();
    let recovered_policy = match &input {
        HeadlessInput::Answered { policy, .. } => Some(Arc::clone(policy)),
        HeadlessInput::Prompt(_)
        | HeadlessInput::OwnedWake
        | HeadlessInput::Resumed(_)
        | HeadlessInput::Checkpoint { .. } => None,
    };
    let images = acquire_attachments(
        Attachments {
            inline: match &input {
                HeadlessInput::Prompt(prompt) => prompt.images(),
                HeadlessInput::OwnedWake
                | HeadlessInput::Resumed(_)
                | HeadlessInput::Answered { .. }
                | HeadlessInput::Checkpoint { .. } => &[],
            },
            specs: attachment_specs,
        },
        &source,
        &ports,
        cancel,
        run_deadline,
        cwd,
        active.evidence().blob_store(),
    )
    .await?;
    let audio = super::port_adapters::acquire_audio(
        match &input {
            HeadlessInput::Prompt(prompt) => prompt.audio(),
            _ => &[],
        },
        &source,
        &ports,
        cancel,
        run_deadline,
        active.evidence().blob_store(),
    )
    .await?;
    let journal = SharedJournal::new(Journal::new(
        active.id(),
        active.store(),
        clock,
        sink,
        Producer::Main,
        opening,
    ));
    let instructions_loaded = config.system.is_some();
    // Fresh instructions and tools of this run seed a compaction successor.
    let target_system = config.system.clone();
    let mut runtime = generation_runtime(
        &source,
        &ports,
        cancel,
        run_deadline,
        GenerationSetup {
            policy_source: Arc::clone(&policy_source),
            gate: gate.clone(),
            config,
            admission: Arc::clone(&admission),
            invocation,
        },
    );
    runtime.source = ego_core::model_catalogue::admit_source(
        runtime.source,
        source
            .selection()
            .snapshot()
            .map_err(generation_refusal)?
            .identity,
        model_catalogue.clone(),
        model_ceiling.clone(),
    );
    let effect_ports = tool_effect_ports(active, &ports, cancel, run_deadline);
    let hook_policy = match recovered_policy.as_ref() {
        Some(policy) => Arc::clone(policy),
        None => policy_source
            .current()
            .map_err(|message| RunTermination::Failed { message })?,
    };
    let hooks = compose_session_hooks(SessionHookInput {
        session: active.id(),
        cwd,
        journal: journal.clone(),
        run_evidence: active.run_evidence(),
        response_evidence: active.evidence(),
        admission,
        invocation,
        gate: gate.clone(),
        layers: hook_layers,
        hooks_off,
        trust: hook_trust,
        source: Arc::clone(&source),
        ports: Arc::clone(&ports),
        policy: hook_policy,
        effects: effect_ports.clone(),
        mcp_runtime: mcp_runtime.as_ref().map(Arc::clone),
        cancel: cancel.clone(),
        deadline: run_deadline,
        instructions_loaded,
    })
    .await?;
    let token_family = child_executor.token_family.unwrap_or(active.id());
    let mut family_executor = (*child_executor).clone();
    family_executor.token_family = Some(token_family);
    let child_executor = Arc::new(family_executor);
    let family_store = Arc::clone(&child_store);
    let session_store = Arc::clone(&child_store);
    let mut child_bindings = RunExecutionBindings::new(
        Arc::new(CliChildSinkFactory),
        elicitor.as_ref().map(Arc::clone),
    )
    .with_budget_gate(gate.clone())
    .with_model_catalogue(model_catalogue);
    if let Some(ceiling) = model_ceiling {
        child_bindings = child_bindings.with_model_selection_ceiling(ceiling);
    }
    if let (Some(admitted), Some(mcp)) = (admitted_tools.as_ref(), mcp_runtime.as_ref()) {
        child_bindings = child_bindings.with_mcp(Arc::clone(admitted), Vec::new(), Arc::clone(mcp));
    }
    // The service outlives this turn, so its CAS handle must not retain the
    // parent writer lease. Result copies run at collection under the next
    // admitted turn's lease; task creation keeps its writer-bound handle.
    let child_blobs = if session_tasks.is_some() {
        child_store
            .probe_evidence_store(active.id(), EVIDENCE_CAP)
            .map_err(|error| RunTermination::Failed {
                message: error.to_string(),
            })?
    } else {
        active.evidence().clone()
    };
    let child_service = compose_child_service(ChildComposition {
        parent_run,
        parent_session: active.id(),
        root: child_root,
        store: child_store,
        executor: child_executor,
        gate: gate.clone(),
        bindings: child_bindings,
        blobs: child_blobs,
    });
    let skill_owner = CliSkillInvocationOwner::new(
        child_service,
        hooks.runtime.clone(),
        cancel.clone(),
        hook_trust,
    )
    .with_token_family(family_store, token_family)
    .with_task_blobs(active.evidence().clone())
    .with_task_policy(
        policy_source
            .capture()
            .map_err(|message| RunTermination::Failed { message })?
            .snapshot()
            .digest(),
    );
    let skill_owner = Arc::new(match session_tasks.as_ref() {
        Some(tasks) => skill_owner.with_session_tasks(tasks),
        None => skill_owner,
    });
    // Headless CLI and ACP prompts are explicit command input adapters. Ordinary
    // interactive/queued prompt data never passes through this selection.
    let actions = repl::actions::ActionRegistry::final_surface();
    if let Some(runtime) = mcp_runtime.as_ref() {
        actions.bind_mcp_view(Arc::clone(runtime));
    }
    let mcp_command = match &input {
        HeadlessInput::Prompt(prompt)
            if prompt.text().starts_with("/mcp__")
                || prompt.text().starts_with("/mcp_resource__") =>
        {
            match actions.classify(actions.submit(prompt.text(), repl::actions::InputOrigin::Typed))
            {
                repl::actions::Dispatch::McpContext(command) => Some(command),
                _ => {
                    return Err(RunTermination::UsageError {
                        message: "MCP context command is unavailable or its arguments are invalid"
                            .to_owned(),
                    });
                }
            }
        }
        _ => None,
    };
    let command = match &input {
        HeadlessInput::Prompt(prompt) => prompt.text().strip_prefix('/').and_then(|named| {
            let end = named.find(char::is_whitespace).unwrap_or(named.len());
            registry.iter().find_map(|tool| {
                let RegisteredTool::Skill(catalogue) = tool else {
                    return None;
                };
                catalogue.user_command(&named[..end], named[end..].trim_start())
            })
        }),
        HeadlessInput::OwnedWake
        | HeadlessInput::Resumed(_)
        | HeadlessInput::Answered { .. }
        | HeadlessInput::Checkpoint { .. } => None,
    };
    if (command.is_some() || mcp_command.is_some()) && (!images.is_empty() || !audio.is_empty()) {
        return Err(RunTermination::UsageError {
            message: "custom commands do not accept image or audio attachments".to_owned(),
        });
    }
    let loop_ = build_turn_loop(
        active,
        TurnLoopBuild {
            journal: journal.clone(),
            cancel,
            runtime,
            effects: effect_ports,
            registry,
            admitted_tools,
            cwd,
            judge: judge_available.then_some(confinement),
            observation,
            probe_evidence,
        },
        TurnHost {
            purpose: TurnPurpose::Live(LiveTurn {
                child_defaults,
                skill_review,
                skill_owner: Arc::clone(&skill_owner),
                goal,
                goal_turns,
                goal_ceilings,
                worker,
                root_grants,
                mcp_task_ledger: None,
                pause: Some(pause.clone()),
                automatic_compaction,
                recovered_policy: recovered_policy.clone(),
                inherited_effect_tools,
            }),
            interactive: None,
            hooks: Some(&hooks),
            skill_workspace: Some(root),
            mcp_runtime: mcp_runtime.as_deref(),
            offer_mcp_batch: !worker,
            provider_recovery,
            elicitor,
            trust: hook_trust,
        },
    )?;
    let loop_ = loop_.with_detached_exec_handover(session_tasks.is_some());
    let loop_ = if launch_prompts.is_some_and(|sessions| {
        opening_turns > 0
            && !sessions
                .lock()
                .expect("launch prompts")
                .contains(&active.id())
    }) {
        loop_.with_prompt_refresh()
    } else {
        loop_
    };
    let has_interactive_input = control.is_some();
    let mut loop_ = match control.as_mut() {
        Some(control) => {
            let source = Arc::clone(&source);
            let ports = Arc::clone(&ports);
            let cancel = cancel.clone();
            let cwd = cwd.to_path_buf();
            let blobs = active.evidence().blob_store().clone();
            control.set_image_stager(move |images| {
                let source = Arc::clone(&source);
                let ports = Arc::clone(&ports);
                let cancel = cancel.clone();
                let cwd = cwd.clone();
                let blobs = blobs.clone();
                Box::pin(async move {
                    acquire_attachments(
                        Attachments {
                            inline: &images,
                            specs: &[],
                        },
                        &source,
                        &ports,
                        &cancel,
                        run_deadline,
                        &cwd,
                        &blobs,
                    )
                    .await
                    .map_err(|termination| match termination {
                        RunTermination::UsageError { message }
                        | RunTermination::Provider { message }
                        | RunTermination::Failed { message } => message,
                        other => {
                            format!("could not admit steering images: {}", other.exit_reason())
                        }
                    })
                })
            });
            loop_.with_interactive_control(control)
        }
        None => loop_,
    };
    loop_.set_owned_work_wakes(session_tasks.is_some());
    let context_descriptors = mcp_runtime
        .as_ref()
        .and_then(|runtime| runtime.context_commands().ok())
        .map(|capture| {
            capture
                .tools()
                .iter()
                .filter_map(|tool| match tool {
                    RegisteredTool::Effect(tool) => Some(tool.descriptor()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    sink.context_commands(context_descriptors, &loop_.state());
    let checkpoint_request = match &input {
        HeadlessInput::Checkpoint { request } => Some(*request),
        _ => None,
    };
    post_compact_on_adoption(&hooks, active.id(), checkpoint_request, diagnostics).await;
    let from_checkpoint = checkpoint_request.is_some();
    let (mut termination, mut result) = match input {
        HeadlessInput::Prompt(_) if mcp_command.is_some() => {
            turns
                .drive_mcp_context(
                    &mut loop_,
                    mcp_command.expect("selected context command"),
                    cancel,
                    diagnostics,
                )
                .await
        }
        HeadlessInput::Prompt(prompt) => match command {
            Some(operation) => {
                turns
                    .drive_admitted_skill(&mut loop_, operation, cancel, diagnostics)
                    .await
            }
            None => {
                turns
                    .drive_with_media(
                        &mut loop_,
                        prompt.text(),
                        images,
                        audio,
                        cancel,
                        diagnostics,
                    )
                    .await
            }
        },
        HeadlessInput::Resumed(turn) => {
            turns
                .drive_resumed(&mut loop_, turn, cancel, diagnostics)
                .await
        }
        HeadlessInput::Answered {
            question, answer, ..
        } => {
            turns
                .drive_answered(&mut loop_, question, answer, cancel, diagnostics)
                .await
        }
        HeadlessInput::OwnedWake => {
            turns
                .drive_owned_work(&mut loop_, cancel, diagnostics)
                .await
        }
        HeadlessInput::Checkpoint { .. } => {
            turns
                .drive_checkpoint(&mut loop_, cancel, diagnostics)
                .await
        }
    };
    // A child with direct human input must not settle while an acknowledged
    // prompt waits at the final-response barrier. Keep the existing executor
    // and receiver; the queue owns those messages, never the parent.
    while has_interactive_input
        && matches!(termination, RunTermination::Done)
        && !loop_.state().unacknowledged_prompts().is_empty()
    {
        let taken = u32::try_from(loop_.state().turns.len().saturating_sub(opening_turns))
            .unwrap_or(u32::MAX);
        let queued_turns = Turns {
            parent_cancel: turns.parent_cancel.clone(),
            schema: turns.schema,
            retries: turns.retries,
            max_turns: turns.max_turns.map(|max| max.saturating_sub(taken)),
            deadline: turns.deadline,
        };
        (termination, result) = queued_turns
            .drive_queued(&mut loop_, cancel, diagnostics)
            .await;
    }
    if loop_.last_generation_request().is_some()
        && let Some(sessions) = launch_prompts
    {
        sessions.lock().expect("launch prompts").insert(active.id());
    }
    // A successor that overflows before any measured reply would compact the
    // same checkpoint again; it keeps the typed overflow instead.
    let compaction = if automatic_compaction.is_some()
        && matches!(termination, RunTermination::ContextOverflow { .. })
        && (!from_checkpoint || loop_.state().context.used_tokens.is_some())
    {
        let turns_taken = u32::try_from(loop_.state().turns.len().saturating_sub(opening_turns))
            .unwrap_or(u32::MAX);
        // The successor does not inherit this receiver. Refuse prompts before
        // advertising compaction, not after the summary is written.
        loop_.close_prompt_ingress();
        let target_tools = registry.iter().map(RegisteredTool::descriptor).collect();
        use ego_core::sink::CompactionProgress;

        let request = RequestId::from_uuid(uuid::Uuid::now_v7());
        let target = active.id();
        let compacting = async {
            sink.compaction_progress(target, CompactionProgress::Started);
            Box::pin(compact_source(
                &mut loop_,
                &hooks,
                (target_system, target_tools),
                (active.id(), session_store.as_ref()),
                request,
                diagnostics,
            ))
            .await
        };
        let receipt = turns.during_compaction(compacting, cancel).await;
        if loop_.state().context_request.is_some() {
            consume_context_request_after_compaction(sink, target, || {
                journal.append(TurnId::new(), None, None, EventKind::ContextRequestConsumed)
            })?;
        }
        if receipt.is_none() {
            let phase = if cancel.is_cancelled() {
                termination = cancelled_termination(cancel);
                CompactionProgress::Cancelled
            } else {
                CompactionProgress::Failed
            };
            sink.compaction_progress(target, phase);
        }
        receipt.map(|receipt| HeadlessCompaction {
            request,
            receipt,
            turns_taken,
        })
    } else {
        None
    };
    drop(loop_);
    let state = finish_source_after_compaction(
        sink,
        compaction
            .as_ref()
            .map(|compaction| compaction.receipt.target),
        async {
            if session_tasks.is_none() {
                skill_owner
                    .drain_tasks()
                    .await
                    .map_err(|error| RunTermination::Failed {
                        message: error.to_string(),
                    })?;
            }
            skill_owner
                .drain()
                .await
                .map_err(|error| RunTermination::Failed {
                    message: error.to_string(),
                })?;
            drop(skill_owner);
            let session_end_runtime = match recovered_policy {
                Some(policy) => hooks.bind_policy(policy),
                None => hooks.bind_current(policy_source.as_ref()),
            };
            let session_end = match session_end_runtime {
                Ok(runtime) => {
                    dispatch_session_hook(
                        &runtime,
                        active.id(),
                        hooks.turn,
                        HookLifecycle::SessionEnd,
                    )
                    .await
                }
                Err(error) => Err(error),
            };
            drop(hooks);
            let state = journal.try_into_state().map_err(hook_journal_termination)?;
            session_end?;
            Ok(state)
        },
    )
    .await?;
    Ok((termination, state, result, compaction))
}

fn consume_context_request_after_compaction<T>(
    sink: &dyn EventSink,
    target: SessionId,
    append: impl FnOnce() -> Result<T, ego_core::turn::SharedJournalError>,
) -> Result<(), RunTermination> {
    append().map(|_| ()).map_err(|error| {
        sink.compaction_progress(target, ego_core::sink::CompactionProgress::Failed);
        hook_journal_termination(error)
    })
}

/// Until finalization succeeds, the source still owns the terminal progress
/// even though the receipt proves that a checkpoint was published.
async fn finish_source_after_compaction(
    sink: &dyn EventSink,
    target: Option<SessionId>,
    finalize: impl std::future::Future<Output = Result<SessionState, RunTermination>>,
) -> Result<SessionState, RunTermination> {
    let result = finalize.await;
    if let (Err(_), Some(target)) = (&result, target) {
        sink.compaction_progress(target, ego_core::sink::CompactionProgress::Failed);
    }
    result
}

/// Run the interactive clean-session compaction on the driven source.
///
/// A failure is reported and returns `None`: the caller keeps the source's
/// typed overflow, so the run still exits non-zero.
async fn compact_source<'session: 'turn, 'turn>(
    loop_: &mut TurnLoop<'session, 'turn>,
    hooks: &SessionHookComposition<'_>,
    target: (Option<SystemPrompt>, Vec<ToolDescriptor>),
    source: (SessionId, &JsonlStore),
    request: RequestId,
    diagnostics: &dyn Diagnostics,
) -> Option<CompactionReceipt> {
    let (target_system, target_tools) = target;
    let (source, store) = source;
    let failed = |message: String| {
        diagnostics.note(&format!(
            "compaction could not be completed: {message}. A checkpoint may already be committed; inspect 'ego export {source}' before retrying."
        ));
        None
    };
    let receipt = publish_compaction(
        store,
        CompactionTransitionRequest {
            request_id: request,
            source,
        },
        // Boxed: the preparation future holds the whole turn loop state and
        // would otherwise inline into this driver's frame.
        Box::pin(prepare_with_pre_compact(
            hooks,
            request,
            loop_.compact_in_place(request, target_system, target_tools),
        )),
    )
    .await;
    match receipt {
        Ok(receipt) => Some(receipt),
        Err(error) => failed(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ego_core::sink::CompactionProgress;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Progress(Mutex<Vec<(SessionId, &'static str)>>);

    impl EventSink for Progress {
        fn publish(&self, _: &PublicEvent, _: &SessionState) {}

        fn compaction_progress(&self, target: SessionId, phase: CompactionProgress) {
            let phase = match phase {
                CompactionProgress::Started => "started",
                CompactionProgress::Failed => "failed",
                CompactionProgress::Cancelled => "cancelled",
            };
            self.0.lock().unwrap().push((target, phase));
        }
    }

    // Catches: a journal error propagates after Started without settling the same target.
    #[test]
    fn context_request_append_failure_settles_compaction_progress() {
        let progress = Progress::default();
        let target = SessionId::new();
        progress.compaction_progress(target, CompactionProgress::Started);
        let result = consume_context_request_after_compaction(&progress, target, || {
            Err::<(), _>(ego_core::turn::SharedJournalError::Synchronization)
        });
        assert!(
            matches!(result, Err(RunTermination::Failed { message }) if message.contains("the shared journal lock is poisoned"))
        );
        assert_eq!(
            *progress.0.lock().unwrap(),
            [(target, "started"), (target, "failed")]
        );
    }

    // Catches: the accepted receipt is lost on a propagated source error
    // without settling the same progress ID before returning to ACP.
    #[tokio::test]
    async fn accepted_compaction_settles_failure_before_returning_source_error() {
        let progress = Progress::default();
        let target = SessionId::new();
        progress.compaction_progress(target, CompactionProgress::Started);
        let result = finish_source_after_compaction(&progress, Some(target), async {
            Err(RunTermination::Failed {
                message: "source finalization failed".to_owned(),
            })
        })
        .await;
        assert!(
            matches!(result, Err(RunTermination::Failed { message }) if message == "source finalization failed")
        );
        assert_eq!(
            *progress.0.lock().unwrap(),
            [(target, "started"), (target, "failed")]
        );
    }
}
