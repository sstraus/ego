use super::*;

impl<'session: 'turn, 'turn> TurnLoop<'session, 'turn> {
    /// Run one command authored by the interactive terminal, without asking
    /// the model to generate. The result is durable user-run context for the
    /// next generation, not a model-origin tool call.
    #[allow(
        clippy::result_large_err,
        reason = "TurnAbandoned retains durable state"
    )]
    pub async fn run_user_shell(
        &mut self,
        args: serde_json::Value,
        tool: Arc<dyn crate::permit::Tool>,
    ) -> Result<TurnOutcome, TurnAbandoned> {
        let turn = TurnId::new();
        let result = self.run_user_shell_inner(turn, args, tool).await;
        result.map_err(|cause| self.abandon(turn, cause))
    }

    async fn run_user_shell_inner(
        &mut self,
        turn: TurnId,
        args: serde_json::Value,
        tool: Arc<dyn crate::permit::Tool>,
    ) -> Result<TurnOutcome, StoreError> {
        self.begin_turn(turn)?;
        let catalogue = self
            .tools
            .capture()
            .map_err(|error| StoreError::Io(std::io::Error::other(error)))?;
        let capture = self
            .policy_source
            .capture()
            .map_err(|error| StoreError::Io(std::io::Error::other(error)))?;
        let item = ItemId::new();
        let args = args.to_string();
        let started = self.journal.append(
            turn,
            Some(item),
            None,
            EventKind::ContextCommandStarted {
                name: "exec".to_owned(),
                args: args.clone(),
            },
        )?;
        let pending = PendingCall {
            timing: Default::default(),
            user_effect: Some(tool),
            user_shell: true,
            item,
            started,
            selected: None,
            args,
            _catalogue_generation: catalogue.generation(),
            capture_authority: catalogue.authority(),
        };
        let driven = self
            .run_pending_batch(
                turn,
                capture.policy().as_ref(),
                &capture.snapshot(),
                vec![pending],
            )
            .await?
            .unwrap_or(DriveOutcome::Ended(ExitReason::Completed, None));
        self.finish_turn(turn, driven).await
    }

    pub(super) async fn run_pending_batch(
        &mut self,
        turn: TurnId,
        policy: &PolicyEngine,
        policy_snapshot: &Arc<GenerationPolicySnapshot>,
        pending: Vec<PendingCall>,
    ) -> Result<Option<DriveOutcome>, StoreError> {
        let mut pending = pending;
        let task_results = self.run_tasks(turn, policy_snapshot, &mut pending).await?;
        for index in 0..pending.len() {
            if task_results.contains(&pending[index].item) {
                continue;
            }
            // A batch is not one effect, and this is the only place that
            // says so. A control that arrived while the generation was
            // streaming reaches the loop with the calls already logged
            // and none of them run; asking here — before `run_tool` and
            // not after it — is what keeps the first call in the batch
            // from being the one effect nobody could stop.
            if let Some(reason) = self.must_stop() {
                self.close_unstarted_siblings(turn, &pending[index..])?;
                return Ok(Some(DriveOutcome::Ended(reason, None)));
            }
            // `CLI.md` §4.4: a run with nobody to ask does not answer a
            // permission question on the model's behalf. The denial is
            // still logged against the call — the model's audience
            // argument holds for the *record*, it just no longer decides
            // whether the run continues.
            //
            // Both endings below are exit 3 and they are not the same
            // fact. "Denied by r1:…" tells an operator which line of their
            // config to go and look at; "no rule covers write /ws/x" tells
            // them there is no line to look at and they have to write one.
            // Collapsing them would leave the commonest case — a run that
            // needed an answer — reading like a refusal somebody
            // configured on purpose. `DeniedBy` is what carries that
            // difference past the prose and into §4.1's object.
            // `run_tool` consumes the selection, so note an exec call first.
            let exec = matches!(
                pending[index].selected.as_ref(),
                Some(Ok(RegisteredTool::Effect(tool))) if tool.descriptor().name == "exec"
            );
            let outcome = self
                .run_tool(policy, policy_snapshot, turn, &mut pending[index])
                .await?;
            let call = &pending[index];
            self.journal.append(
                turn,
                Some(call.item),
                Some(call.started),
                EventKind::ToolCallMeasured {
                    timing: call.timing,
                },
            )?;
            let (denial, result) = match outcome {
                ToolOutcome::RootReadmission { result } => {
                    self.journal.append(
                        turn,
                        Some(call.item),
                        Some(call.started),
                        EventKind::ToolCallCompleted {
                            ok: false,
                            result: self.tools.masked_result(result),
                        },
                    )?;
                    // No old tool, capture or prepared effect crosses admission.
                    // Already completed calls remain complete; the model may reissue
                    // only the calls explicitly answered as not run.
                    self.close_unstarted_siblings(turn, &pending[index + 1..])?;
                    return Ok(Some(DriveOutcome::RootReadmission));
                }
                ToolOutcome::Answered { ok, mut result } => {
                    let call = &pending[index];
                    self.tools
                        .finish_result(&mut result, self.invocation, call.item);
                    self.journal.append(
                        turn,
                        Some(call.item),
                        Some(call.started),
                        EventKind::ToolCallCompleted { ok, result },
                    )?;
                    continue;
                }
                ToolOutcome::Executed {
                    status,
                    mut result,
                    hook_call,
                } => {
                    let ok = status.ok();
                    let call = &pending[index];
                    let waiting_for_user = ok && blocked_progress(&call.args, &result);
                    if exec {
                        self.tools.project_exec(&call.args, &mut result, ok).await;
                    }
                    self.tools
                        .finish_result(&mut result, self.invocation, call.item);
                    self.journal.append(
                        turn,
                        Some(call.item),
                        Some(call.started),
                        EventKind::ToolCallCompleted { ok, result },
                    )?;
                    let lifecycle = if ok {
                        HookLifecycle::PostToolUse
                    } else {
                        HookLifecycle::PostToolUseFailure
                    };
                    let _ = self
                        .dispatch_hook(
                            HookCausality::item(call.item, turn, call.started),
                            HookEvent::tool_call(
                                lifecycle,
                                HookSubject::Item { item: call.item },
                                hook_call,
                            ),
                        )
                        .await;
                    if waiting_for_user {
                        self.close_unstarted_siblings(turn, &pending[index + 1..])?;
                        return Ok(Some(DriveOutcome::WaitingForUser));
                    }
                    continue;
                }
                ToolOutcome::Recorded => {
                    continue;
                }
                ToolOutcome::QuestionRequired => {
                    self.close_unstarted_siblings(turn, &pending[index + 1..])?;
                    return Ok(Some(DriveOutcome::QuestionRequired));
                }
                // Boundary refusals happen before an effect. Return the refusal
                // to the model for reads, writes and exec alike; a user or
                // rule denial still ends the turn below (story 616).
                ToolOutcome::Refused { denial } if denial.authority() == Authority::Boundary => {
                    let call = &pending[index];
                    self.journal.append(
                        turn,
                        Some(call.item),
                        Some(call.started),
                        EventKind::ToolCallCompleted {
                            ok: false,
                            result: self
                                .tools
                                .masked_result(ToolResult::builtin(denial.to_string())),
                        },
                    )?;
                    continue;
                }
                ToolOutcome::Refused { denial } => (Some(refused_tool(&denial)), None),
                ToolOutcome::Unanswerable { pending } => (Some(unanswerable_tool(&pending)), None),
                ToolOutcome::BatchStopped { denial, result } => (denial, Some(result)),
                ToolOutcome::Ended(reason) => {
                    self.close_unstarted_siblings(turn, &pending[index + 1..])?;
                    return Ok(Some(DriveOutcome::Ended(reason, None)));
                }
            };
            let call = &pending[index];
            let result = result.unwrap_or_else(|| {
                ToolResult::builtin(
                    denial
                        .as_ref()
                        .expect("permission stop has a denial")
                        .action
                        .clone(),
                )
            });
            self.journal.append(
                turn,
                Some(call.item),
                Some(call.started),
                EventKind::ToolCallCompleted {
                    ok: false,
                    result: self.tools.masked_result(result),
                },
            )?;
            self.close_unstarted_siblings(turn, &pending[index + 1..])?;
            return Ok(Some(match denial {
                Some(denial) => DriveOutcome::Ended(ExitReason::PermissionRequired, Some(denial)),
                None => DriveOutcome::WaitingForUser,
            }));
        }
        Ok(None)
    }

    pub(super) fn close_unstarted_siblings(
        &mut self,
        turn: TurnId,
        siblings: &[PendingCall],
    ) -> Result<(), StoreError> {
        let state = self.state();
        for call in siblings {
            // Task calls can settle before this batch reaches its first
            // ordinary effect. Never replace their real results with not-run.
            if state
                .items
                .get(&call.item)
                .is_some_and(|item| item.completed)
            {
                continue;
            }
            self.journal.append(
                turn,
                Some(call.item),
                Some(call.started),
                EventKind::ToolCallCompleted {
                    ok: false,
                    result: self
                        .tools
                        .masked_result(ToolResult::builtin("interrupted: not run")),
                },
            )?;
        }
        Ok(())
    }

    pub(super) fn refresh_detached_execs(&mut self, turn: TurnId) -> Result<bool, StoreError> {
        let state = self.state();
        let mut delivered = false;
        for id in state.unsettled_detached_execs() {
            let wakes = !state.stopped_background_execs.contains(&id);
            // Observe the settlement first: once it is known, every monitored
            // line is already queued, so the lines enter context before it.
            let status = self.tools.effect_ports().detached_status(id);
            let mut append = Ok(());
            let committed = self
                .tools
                .effect_ports()
                .process()
                .deliver_background_output(id, &mut |output| {
                    append = self
                        .journal
                        .append(
                            turn,
                            Some(ItemId::new()),
                            None,
                            EventKind::DetachedExecOutput {
                                output: output.clone(),
                            },
                        )
                        .map(|_| ());
                    append.is_ok()
                })
                .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))?;
            append?;
            delivered |= wakes && committed;
            let snapshot = match status {
                Ok(snapshot) if snapshot.outcome.is_some() => {
                    delivered |= wakes;
                    snapshot
                }
                Ok(_) => continue,
                Err(crate::permit::ProcessError::UnknownBackground { .. }) => {
                    crate::permit::DetachedExecSnapshot {
                        id,
                        outcome: Some(crate::permit::DetachedExecOutcome::Interrupted),
                        stdout_tail: Vec::new(),
                        stderr_tail: Vec::new(),
                        stdout_omitted: 0,
                        stderr_omitted: 0,
                    }
                }
                Err(error) => return Err(StoreError::Io(std::io::Error::other(error.to_string()))),
            };
            self.journal.append(
                turn,
                Some(ItemId::new()),
                None,
                EventKind::DetachedExecSettled { snapshot },
            )?;
        }
        Ok(delivered)
    }

    /// Authorise and run one call prepared from its captured catalogue.
    ///
    /// A *failure* comes back as `Answered { ok: false, .. }` and is logged as
    /// a failed tool result rather than raised. The model is the audience: it
    /// asked for something that did not happen, and the only useful thing to
    /// do is tell it why.
    ///
    /// A *refusal by policy* is not that, and this is where the two parted
    /// company. A denial is a question — "may this happen?" — and answering it
    /// on the model's behalf is the thing `CLI.md` §4.4 forbids in a run with
    /// nobody to ask. It comes back typed, and the caller decides.
    pub(super) async fn run_tool(
        &mut self,
        policy: &PolicyEngine,
        policy_snapshot: &Arc<GenerationPolicySnapshot>,
        turn: TurnId,
        call: &mut PendingCall,
    ) -> Result<ToolOutcome, StoreError> {
        let dispatch_started = Instant::now();
        let outcome = self
            .run_tool_inner(policy, policy_snapshot, turn, call)
            .await;
        if call.timing.execution_ms.is_none() {
            let elapsed = u64::try_from(dispatch_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            call.timing.execution_ms = Some(elapsed.saturating_sub(call.timing.approval_wait_ms));
        }
        outcome
    }

    async fn run_tool_inner(
        &mut self,
        policy: &PolicyEngine,
        policy_snapshot: &Arc<GenerationPolicySnapshot>,
        turn: TurnId,
        call: &mut PendingCall,
    ) -> Result<ToolOutcome, StoreError> {
        let answered = |ok, text: String| ToolOutcome::Answered {
            ok,
            result: ToolResult::builtin(text),
        };
        if let Some(tool) = call.user_effect.take() {
            let params = match serde_json::from_str(&call.args) {
                Ok(params) => params,
                Err(error) => return Ok(answered(false, error.to_string())),
            };
            let (prepared, presentation) =
                match self.tools.prepare_amendment(tool.as_ref(), params).await {
                    Ok(prepared) => prepared,
                    Err(error) => return Ok(answered(false, error)),
                };
            return self
                .run_effect_tool(
                    policy,
                    policy_snapshot,
                    turn,
                    call,
                    (tool, prepared, presentation),
                )
                .await;
        }
        let selected = match call
            .selected
            .take()
            .expect("a pending call is settled at most once")
        {
            Ok(selected) => selected,
            // Not a permission event. `prepare` refuses calls that never
            // reached the engine — an unknown tool, unparseable arguments —
            // and appending a decision here would record a fact the policy
            // never established.
            Err(refusal) => return Ok(answered(false, refusal)),
        };
        let preparation_started = Instant::now();
        let prepared = match self.tools.prepare_selected(selected, &call.args).await {
            Ok(prepared) => prepared,
            Err(refusal) => {
                call.timing.execution_ms = Some(
                    u64::try_from(preparation_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                );
                return Ok(answered(false, refusal));
            }
        };
        let (tool, prepared, presentation) = match prepared {
            PreparedToolCall::Context(request) => return self.run_context_request(turn, request),
            PreparedToolCall::McpCatalogue(value) => return Ok(answered(true, value.to_string())),
            PreparedToolCall::Goal(request) => return self.run_model_goal(turn, request),
            PreparedToolCall::ModelCatalogue(request) => {
                let profiles = match &self.task_family_profiles {
                    Some(source) => source(),
                    None => {
                        let mut profiles =
                            crate::model_catalogue::active_foreground_tasks(&self.state());
                        match &self.background_task_port {
                            Some(port) => port.execution_profiles().map(|background| {
                                profiles.extend(background);
                                profiles
                            }),
                            None => Ok(profiles),
                        }
                    }
                };
                return Ok(
                    match profiles.and_then(|mut profiles| {
                        profiles.sort_by(|a, b| a.id.cmp(&b.id));
                        self.source.catalogue().and_then(|catalogue| {
                            request.render(&catalogue, self.execution_profile.as_ref(), &profiles)
                        })
                    }) {
                        Ok(text) => answered(true, text),
                        Err(error) => answered(false, error),
                    },
                );
            }
            PreparedToolCall::Plan(update) => {
                let was_complete = plan_is_complete(&self.state().plan);
                let plan = match self.journal.worklist(turn, update)? {
                    Ok(plan) => plan,
                    Err(error) => {
                        return Ok(ToolOutcome::Answered {
                            ok: false,
                            result: ToolResult::builtin(error),
                        });
                    }
                };
                let plan = &plan;
                let mut text = serde_json::to_string(plan).expect("plan is serializable");
                // The update that finishes the plan is the last thing the model reads
                // about it. Say so, or the plan ends as bare JSON and the thread is lost.
                if !was_complete && plan_is_complete(plan) {
                    text.push_str("\n\n");
                    text.push_str(PLAN_COMPLETE_RECAP);
                }
                return Ok(ToolOutcome::Answered {
                    ok: true,
                    result: ToolResult::builtin(text),
                });
            }
            PreparedToolCall::Task(_) => {
                return Ok(answered(
                    false,
                    "task must be dispatched by its batch owner".into(),
                ));
            }
            PreparedToolCall::Batch(request) => {
                return self
                    .run_batch(policy, policy_snapshot, turn, call, request)
                    .await;
            }
            PreparedToolCall::Effect {
                tool,
                call,
                presentation,
            } => (tool, *call, presentation),
            PreparedToolCall::History {
                source,
                mut request,
            } => {
                if let crate::history::HistoryRequest::Open { session, .. } = &mut request {
                    *session = crate::history::resolve_task_session(&self.state(), *session);
                }
                return Ok(match source.read(request).await {
                    Ok(text) => answered(true, text),
                    Err(error) => answered(false, error.to_string()),
                });
            }
            PreparedToolCall::HumanInput(request) => {
                return self.run_question(turn, call, request).await;
            }
            PreparedToolCall::Memory { store, request } => {
                // A harness tool: the permission engine refuses every write
                // outside the workspace boundary, and this file is user state
                // the user opted into. Plan mode stays read-only for it too.
                if policy.mode() == Mode::Plan {
                    return Ok(answered(false, "plan mode does not change memory".into()));
                }
                return Ok(match crate::memory::change(store.as_ref(), &request) {
                    Ok(text) => answered(true, text),
                    Err(error) => answered(false, error),
                });
            }
            PreparedToolCall::BuildRecipe { store, request } => {
                // A harness tool: it writes only the owner's recipe book and
                // reads only this session's evidence. It runs nothing, so it
                // cannot change what exec may run. Plan mode stays read-only.
                if policy.mode() == Mode::Plan {
                    return Ok(answered(
                        false,
                        "plan mode does not change build recipes".into(),
                    ));
                }
                let evidence = self.tools.evidence_store();
                return Ok(
                    match crate::build_recipe::learn(store.as_ref(), evidence, &request).await {
                        Ok(text) => answered(true, text),
                        Err(error) => answered(false, error),
                    },
                );
            }
            PreparedToolCall::CodeIntel { service, request } => {
                // A harness tool: ego chooses the server command from a fixed
                // table and the owner opted in, as for a configured MCP stdio
                // server. The server starts through the run's guarded duplex
                // spawner, so it runs under the run's confinement. It only
                // reads, so plan mode admits it.
                let spawner = self.tools.effect_ports().duplex();
                return Ok(match service.query(request.clone(), spawner).await {
                    Ok(answer) => answered(true, crate::code_intel::render(&request, &answer)),
                    Err(error) => answered(false, error),
                });
            }
            PreparedToolCall::Skill {
                operation,
                catalogue,
            } => {
                return self
                    .run_skill_tool(policy, turn, call, operation, catalogue)
                    .await;
            }
            PreparedToolCall::RemoteSkill {
                operation,
                catalogue,
            } => {
                return self
                    .run_remote_skill(policy, policy_snapshot, turn, call, operation, catalogue)
                    .await;
            }
        };
        self.run_effect_tool(
            policy,
            policy_snapshot,
            turn,
            call,
            (tool, prepared, presentation),
        )
        .await
    }

    pub(super) async fn run_effect_tool(
        &mut self,
        policy: &PolicyEngine,
        policy_snapshot: &Arc<GenerationPolicySnapshot>,
        turn: TurnId,
        call: &mut PendingCall,
        effect: (
            Arc<dyn crate::permit::Tool>,
            crate::permit::PreparedCall,
            crate::permit::PermissionPresentationInput,
        ),
    ) -> Result<ToolOutcome, StoreError> {
        let (tool, mut prepared, mut presentation) = effect;
        let answered = |ok, text: String| ToolOutcome::Answered {
            ok,
            result: ToolResult::builtin(text),
        };
        let hook_call = HookToolCall::new(prepared.tool(), prepared.ops(), policy.rule_root());
        let allowed = self
            .dispatch_hook(
                HookCausality::item(call.item, turn, call.started),
                HookEvent::tool_call(
                    HookLifecycle::PreToolUse,
                    HookSubject::Item { item: call.item },
                    hook_call.clone(),
                ),
            )
            .await;
        if let Some(cause) = self.cancel.cause() {
            return Ok(ToolOutcome::Ended(ExitReason::Cancelled(cause)));
        }
        if !allowed {
            return Ok(answered(false, "blocked by PreToolUse hook".to_owned()));
        }
        let mut identity_refreshes = 0;
        let authorized = loop {
            let authorized = loop {
                let readonly_grant = policy.readonly_write_may_ask(&prepared);
                let classification = if call.user_shell {
                    self.tools.authorize_user_exec(policy, prepared)
                } else {
                    self.tools
                        .authorize_presented(policy, prepared, presentation.clone())
                };
                match classification {
                    Classification::Settled(Ok(authorized)) => {
                        self.decided(turn, call, &hook_call, true, authorized.by().clone())
                            .await?;
                        break authorized;
                    }
                    Classification::Settled(Err(denial)) => {
                        let denial = match &denial {
                            crate::permit::PolicyDenied::OutsideWorkspace { op, path, .. }
                            | crate::permit::PolicyDenied::ReadOnlyRoot { op, path, .. } => policy
                                .root_offer_floor(*op, path)
                                .map_or(denial.clone(), |class| {
                                    crate::permit::PolicyDenied::HardFloor { class }
                                }),
                            _ => denial,
                        };
                        self.decided(turn, call, &hook_call, false, denial.authority())
                            .await?;
                        let root_offer = match &denial {
                            crate::permit::PolicyDenied::OutsideWorkspace { tool, op, path } => {
                                Some((tool, *op, path))
                            }
                            crate::permit::PolicyDenied::ReadOnlyRoot {
                                tool,
                                op,
                                path,
                                root,
                            } if readonly_grant
                                && policy.root_offer_floor(*op, path).is_none()
                                && root.source() != Some(crate::config::Source::Flags)
                                && root.ceiling_source().is_none() =>
                            {
                                Some((tool, *op, path))
                            }
                            _ => None,
                        };
                        if let Some((tool, op, path)) = root_offer
                            && let Some(outcome) = self
                                .offer_root_grant(policy, turn, call, tool, op, path)
                                .await?
                        {
                            return Ok(outcome);
                        }
                        return Ok(ToolOutcome::Refused { denial });
                    }
                    Classification::Ask(pending) => {
                        if self.root_grants.is_none()
                            && policy.owner_maintenance_required(pending.call())
                        {
                            let denial = crate::permit::PolicyDenied::HardFloor {
                                class: "control floor",
                            };
                            self.decided(turn, call, &hook_call, false, denial.authority())
                                .await?;
                            return Ok(ToolOutcome::Refused { denial });
                        }
                        if pending
                            .request()
                            .presentation()
                            .and_then(|presentation| presentation.remember_plan().ok())
                            .is_some_and(|plan| plan.discloses_values())
                        {
                            let denial = crate::permit::PolicyDenied::ProtectedRead {
                                tool: pending.call().tool().to_owned(),
                                op: pending.request().why().op(),
                                path: match pending.request().why().subject() {
                                    crate::permit::Subject::Path(path) => path,
                                    _ => crate::permit::CanonPath::new("/"),
                                },
                            };
                            self.decided(turn, call, &hook_call, false, denial.authority())
                                .await?;
                            return Ok(ToolOutcome::Refused { denial });
                        }
                        // A seat that can save a root asks for the root, not for
                        // this one write: the answer then covers the exact
                        // path and no restart follows.
                        if self.root_grants.is_some()
                            && let Some((tool, path)) = policy.outside_write_target(pending.call())
                        {
                            let denial = crate::permit::PolicyDenied::OutsideWorkspace {
                                tool,
                                op: crate::permit::OpName::Write,
                                path,
                            };
                            self.decided(turn, call, &hook_call, false, denial.authority())
                                .await?;
                            if let crate::permit::PolicyDenied::OutsideWorkspace { tool, op, path } =
                                &denial
                                && let Some(outcome) = self
                                    .offer_root_grant(policy, turn, call, tool, *op, path)
                                    .await?
                            {
                                return Ok(outcome);
                            }
                            return Ok(ToolOutcome::Refused { denial });
                        }
                        let resolution = await_controlled(
                            &self.journal,
                            &self.cancel,
                            &mut self.control,
                            turn,
                            self.tools.settle(policy, pending),
                            InterruptDisposition::Return,
                            None,
                        )
                        .await;
                        let resolution = match resolution {
                            Controlled::Completed(resolution) => resolution,
                            Controlled::Interrupted => {
                                self.decided(turn, call, &hook_call, false, Authority::Party)
                                    .await?;
                                return Ok(answered(
                                    false,
                                    "interrupted: permission denied".into(),
                                ));
                            }
                            Controlled::Failed(cause) => return Err(cause),
                        };
                        match resolution {
                            Resolution::Settled(Ok(authorized)) => {
                                self.decided(turn, call, &hook_call, true, authorized.by().clone())
                                    .await?;
                                break authorized;
                            }
                            Resolution::Settled(Err(denial)) => {
                                self.decided(turn, call, &hook_call, false, denial.authority())
                                    .await?;
                                return Ok(ToolOutcome::Refused { denial });
                            }
                            Resolution::Ask(pending) => {
                                let allowed = self
                                    .requested(turn, call, pending.request(), policy.rule_root())
                                    .await?;
                                if let Some(cause) = self.cancel.cause() {
                                    return Ok(ToolOutcome::Ended(ExitReason::Cancelled(cause)));
                                }
                                if !allowed {
                                    return Ok(answered(
                                        false,
                                        "blocked by PermissionRequest hook".to_owned(),
                                    ));
                                }
                                let pending = match self
                                    .judge_pending(policy, policy_snapshot, turn, &pending)
                                    .await?
                                {
                                    JudgeRun::Unavailable => pending,
                                    JudgeRun::Ended(ExitReason::Cancelled(_)) => {
                                        self.decided(
                                            turn,
                                            call,
                                            &hook_call,
                                            false,
                                            Authority::Party,
                                        )
                                        .await?;
                                        return Ok(answered(
                                            false,
                                            "interrupted: permission denied".into(),
                                        ));
                                    }
                                    JudgeRun::Ended(reason) => {
                                        return Ok(ToolOutcome::Ended(reason));
                                    }
                                    JudgeRun::Decided { outcome, by } => {
                                        self.judge_decided(
                                            turn,
                                            call,
                                            &hook_call,
                                            &outcome,
                                            by.clone(),
                                        )
                                        .await?;
                                        match self.tools.settle_judge(policy, pending, &outcome, by)
                                        {
                                            Resolution::Settled(Ok(authorized)) => {
                                                break authorized;
                                            }
                                            Resolution::Settled(Err(denial)) => {
                                                return Ok(ToolOutcome::Refused { denial });
                                            }
                                            Resolution::Ask(pending) => pending,
                                            Resolution::HumanSettled { .. }
                                            | Resolution::Reclassify { .. } => {
                                                unreachable!(
                                                    "a judge cannot produce a human resolution"
                                                )
                                            }
                                        }
                                    }
                                };
                                let approval_started = Instant::now();
                                let decision = await_controlled(
                                    &self.journal,
                                    &self.cancel,
                                    &mut self.control,
                                    turn,
                                    self.tools.decide(policy, call.item, pending),
                                    InterruptDisposition::Return,
                                    None,
                                )
                                .await;
                                call.timing.approval_wait_ms =
                                    call.timing.approval_wait_ms.saturating_add(
                                        u64::try_from(approval_started.elapsed().as_millis())
                                            .unwrap_or(u64::MAX),
                                    );
                                let decision = match decision {
                                    Controlled::Completed(decision) => decision,
                                    Controlled::Interrupted => {
                                        self.decided(
                                            turn,
                                            call,
                                            &hook_call,
                                            false,
                                            Authority::Party,
                                        )
                                        .await?;
                                        return Ok(answered(
                                            false,
                                            "interrupted: permission denied".into(),
                                        ));
                                    }
                                    Controlled::Failed(cause) => return Err(cause),
                                };
                                match decision {
                                    Resolution::Ask(pending) => {
                                        return Ok(ToolOutcome::Unanswerable {
                                            pending: Box::new(pending),
                                        });
                                    }
                                    Resolution::HumanSettled { result, .. } => {
                                        match self
                                            .record_human_tool_decision(
                                                turn, call, &hook_call, result,
                                            )
                                            .await?
                                        {
                                            std::ops::ControlFlow::Continue(authorized) => {
                                                break authorized;
                                            }
                                            std::ops::ControlFlow::Break(outcome) => {
                                                return Ok(outcome);
                                            }
                                        }
                                    }
                                    Resolution::Reclassify { request, params } => {
                                        self.permission(
                                            turn,
                                            call,
                                            EventKind::PermissionAmended {
                                                tool: request.tool().to_string(),
                                            },
                                        )?;
                                        (prepared, presentation) = match self
                                            .tools
                                            .prepare_amendment(tool.as_ref(), params)
                                            .await
                                        {
                                            Ok(prepared) => prepared,
                                            Err(refusal) => return Ok(answered(false, refusal)),
                                        };
                                    }
                                    Resolution::Settled(result) => match result {
                                        Ok(authorized) => {
                                            self.decided(
                                                turn,
                                                call,
                                                &hook_call,
                                                true,
                                                authorized.by().clone(),
                                            )
                                            .await?;
                                            break authorized;
                                        }
                                        Err(denial) => {
                                            self.decided(
                                                turn,
                                                call,
                                                &hook_call,
                                                false,
                                                denial.authority(),
                                            )
                                            .await?;
                                            return Ok(ToolOutcome::Refused { denial });
                                        }
                                    },
                                }
                            }
                            Resolution::HumanSettled { result, .. } => {
                                match self
                                    .record_human_tool_decision(turn, call, &hook_call, result)
                                    .await?
                                {
                                    std::ops::ControlFlow::Continue(authorized) => {
                                        break authorized;
                                    }
                                    std::ops::ControlFlow::Break(outcome) => return Ok(outcome),
                                }
                            }
                            Resolution::Reclassify { request, params } => {
                                self.permission(
                                    turn,
                                    call,
                                    EventKind::PermissionAmended {
                                        tool: request.tool().to_string(),
                                    },
                                )?;
                                (prepared, presentation) =
                                    match self.tools.prepare_amendment(tool.as_ref(), params).await
                                    {
                                        Ok(prepared) => prepared,
                                        Err(refusal) => return Ok(answered(false, refusal)),
                                    };
                            }
                        }
                    }
                }
            };
            // `Authority::Party` takes the light file-identity check here. It
            // marks three cases: a person's answer for this call, a session
            // approval reused for an identical call, and a command typed in the
            // terminal shell. Every stored rule or cached judge decision keeps
            // the full content-hash check. The launch hashes the content for
            // every authority.
            let fresh_approval = matches!(authorized.by(), Authority::Party);
            if let Err(error) = self
                .tools
                .revalidate_processes(authorized.call(), fresh_approval)
            {
                // A fresh capture cannot supply a missing program; asking the
                // human again for it would only repeat the refusal.
                if identity_refreshes == 1
                    || matches!(error, crate::permit::ProcessError::Launch { .. })
                {
                    return Ok(answered(false, error.to_string()));
                }
                identity_refreshes += 1;
                let fingerprint = authorized.call().authority_fingerprint();
                prepared = match self.tools.refresh_processes(authorized.into_parts().0) {
                    Ok(refreshed) => refreshed,
                    Err(diagnostic) => return Ok(answered(false, diagnostic)),
                };
                // Reasking cannot repair an unchanged identity. Preserve the
                // revalidation failure instead of replaying an answered prompt.
                if prepared.authority_fingerprint() == fingerprint {
                    return Ok(answered(false, error.to_string()));
                }
                continue;
            }
            break authorized;
        };
        self.execute_authorized_tool(
            policy,
            policy_snapshot,
            turn,
            call,
            (tool, authorized, hook_call),
        )
        .await
    }

    async fn execute_authorized_tool(
        &mut self,
        policy: &PolicyEngine,
        policy_snapshot: &Arc<GenerationPolicySnapshot>,
        turn: TurnId,
        call: &mut PendingCall,
        effect: (
            Arc<dyn crate::permit::Tool>,
            crate::permit::Authorized,
            HookToolCall,
        ),
    ) -> Result<ToolOutcome, StoreError> {
        let (tool, authorized, hook_call) = effect;
        let detached = authorized.call().background();
        if let Some(id) = detached {
            self.journal.append(
                turn,
                None,
                Some(call.started),
                EventKind::DetachedExecStarted { id },
            )?;
        }
        let resume_context = call.capture_authority.resume_context(
            self.hook_runtime.as_ref(),
            HookCausality::item(call.item, turn, call.started),
            policy_snapshot,
        );
        let is_exec = tool.descriptor().name == "exec";
        let desk = is_exec
            .then(|| self.tools.effect_ports().process().residual_desk())
            .flatten();
        // Plain field borrows, not a closure: the server must leave
        // `self.control` free for `await_controlled`.
        let residual = match desk {
            None => None,
            Some(desk) => {
                desk.restore_owner_grants(&self.state().owner_sandbox_grants);
                let context = crate::permit::judge::JudgeTaskContext::from_state(
                    &self.state(),
                    turn,
                    policy.judge_roots(),
                );
                let server = residual::ResidualServer {
                    journal: &self.journal,
                    cancel: &self.cancel,
                    gate: &self.gate,
                    session_id: self.session_id,
                    invocation: self.invocation,
                    admission: self.admission.as_ref(),
                    evidence: self.evidence,
                    source: self.source.as_ref(),
                    retry_pause: self.retry_pause.as_ref(),
                    // Only `auto` delegates to the sentinel; every other
                    // mode keeps the refusal for its human.
                    judge: self.judge.as_ref().filter(|_| policy.mode() == Mode::Auto),
                    root_grants: self.root_grants.as_ref().map(Arc::clone),
                    main: self.main_model_identity.as_ref(),
                    turn,
                    started: call.started,
                    call: authorized.call().clone(),
                    context,
                };
                Some((desk, server))
            }
        };
        // The executor consumes the authorization; an MCP task needs its grant.
        let task_seed = self
            .mcp_task_ledger
            .as_ref()
            .and_then(|_| crate::mcp::McpTaskSeed::of(&authorized));
        // The admitted effect, not a tool name: a read-only look at one session
        // process is not work toward a goal. Recorded on the journaled result so
        // replay reads the same fact.
        let inspection = matches!(
            authorized.call().ops(),
            [crate::permit::Op::SessionProcess {
                action: crate::permit::SessionProcessAction::Inspect,
                ..
            }]
        );
        let mark = move |mut result: ToolResult| {
            // Tool results can be deserialized from foreign data. Never trust a
            // supplied marker: only the effect admitted here owns this fact.
            result.set_session_inspection(inspection);
            result
        };
        let execute = self
            .tools
            .execute(policy, tool.as_ref(), authorized, resume_context);
        let execution_started = Instant::now();
        let progress = is_exec && detached.is_none() && self.journal.wants_exec_progress();
        let ports = self.tools.effect_ports();
        let process = ports.process();
        let journal = self.journal.clone();
        let timer = Arc::clone(&self.retry_pause);
        let item = call.item;
        let user_cancelled = std::sync::atomic::AtomicBool::new(false);
        let execution = await_controlled(
            &self.journal,
            &self.cancel,
            &mut self.control,
            turn,
            async move {
                let work = async move {
                    match residual {
                        Some((desk, server)) => server.serve(&desk, execute).await,
                        None => Ok(execute.await),
                    }
                };
                let mut work = Box::pin(work);
                if !progress {
                    return work.await;
                }
                loop {
                    match select(work.as_mut(), timer.pause(Duration::from_millis(250))).await {
                        Either::Left((result, _)) => return result,
                        Either::Right(_) => {
                            if let Some(output) = process.foreground_output() {
                                journal.exec_progress(item, execution_started.elapsed(), &output);
                            }
                        }
                    }
                }
            },
            InterruptDisposition::AwaitEffect,
            is_exec.then_some(ForegroundExec {
                item,
                process,
                cancelled: &user_cancelled,
            }),
        )
        .await;
        call.timing.execution_ms =
            Some(u64::try_from(execution_started.elapsed().as_millis()).unwrap_or(u64::MAX));
        let execution = match execution {
            Controlled::Completed(execution) => execution?,
            Controlled::Interrupted => unreachable!("effect waits are never dropped"),
            Controlled::Failed(cause) => return Err(cause),
        };
        if let Some(id) = detached
            && let Err(failure) = &execution
        {
            self.journal.append(
                turn,
                Some(ItemId::new()),
                Some(call.started),
                EventKind::DetachedExecSettled {
                    snapshot: crate::permit::DetachedExecSnapshot {
                        id,
                        outcome: Some(crate::permit::DetachedExecOutcome::Failed {
                            reason: failure.to_string(),
                        }),
                        stdout_tail: Vec::new(),
                        stderr_tail: Vec::new(),
                        stdout_omitted: 0,
                        stderr_omitted: 0,
                    },
                },
            )?;
        }
        Ok(match execution {
            Ok(crate::mcp::ToolExecution::Complete(result)) => ToolOutcome::Executed {
                // A server's error result is a failed call: the model sees the
                // error and the turn continues (story 1100-e872).
                status: ExecutionStatus::from_ok(!result.foreign_tool_error()),
                result: mark(result),
                hook_call,
            },
            Ok(crate::mcp::ToolExecution::InputRequired(required)) => {
                return self
                    .run_foreign_question(turn, call.item, call.started, required, None)
                    .await;
            }
            Ok(crate::mcp::ToolExecution::TaskStarted(start)) => {
                let ticket = task_seed.and_then(|seed| seed.into_ticket(&start.task_id).ok());
                match (ticket, &self.mcp_task_ledger) {
                    (Some(ticket), Some(port)) => {
                        port.started(ticket, &start);
                        ToolOutcome::Executed {
                            status: ExecutionStatus::TaskStarted,
                            result: mark(start.result),
                            hook_call,
                        }
                    }
                    _ => ToolOutcome::Executed {
                        status: ExecutionStatus::Failed,
                        result: ToolResult::builtin(
                            "the server started an MCP task that this session cannot track",
                        ),
                        hook_call,
                    },
                }
            }
            Err(failure) => {
                let mut result = failure.into_failed_result();
                if user_cancelled.load(Ordering::SeqCst) {
                    result
                        .content
                        .push(crate::permit::ToolContentBlock::builtin(
                            "The user cancelled this tool call and its process was stopped. \
                         Do not run it again unless the user asks.",
                        ));
                }
                ToolOutcome::Executed {
                    status: ExecutionStatus::Failed,
                    result: mark(result),
                    hook_call,
                }
            }
        })
    }
}

/// What the model is told when an update leaves every step completed.
const PLAN_COMPLETE_RECAP: &str = "Every action of this worklist is completed. Before you continue, write a short recap for the user: what each step did, what you verified, and what stays open.";

/// A plan with at least one step and no step left to do. A blocked step is not done.
fn plan_is_complete(plan: &crate::plan::Plan) -> bool {
    !plan.steps.is_empty()
        && plan
            .steps
            .iter()
            .all(|step| step.status == crate::plan::StepStatus::Completed)
}
