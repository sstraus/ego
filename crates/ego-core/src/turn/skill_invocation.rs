use super::*;

impl<'session: 'turn, 'turn> TurnLoop<'session, 'turn> {
    /// Materialize the parent-visible value of one fork result without
    /// consulting child state or re-running settlement.
    pub fn materialize_skill_outcome(
        &self,
        outcome: &crate::skill::SkillInvocationOutcome,
    ) -> Result<(bool, String), crate::skill::SkillError> {
        use crate::skill::SkillInvocationOutcome;
        use crate::subagent::ChildWaitResult;

        match outcome {
            SkillInvocationOutcome::Parent(_) => Err(crate::skill::SkillError::new(
                "a non-fork skill instruction has no child result to materialize",
            )),
            SkillInvocationOutcome::Background(invocation) => Ok((true, invocation.to_string())),
            SkillInvocationOutcome::Foreground(ChildWaitResult::Returned { final_message }) => {
                let bytes = self
                    .tools
                    .blob_store()
                    .read(final_message)
                    .map_err(|error| crate::skill::SkillError::new(error.to_string()))?;
                String::from_utf8(bytes)
                    .map(|text| (true, text))
                    .map_err(|_| crate::skill::SkillError::new("child result is not valid UTF-8"))
            }
            SkillInvocationOutcome::Foreground(ChildWaitResult::Refused { failure }) => {
                Ok((false, format!("child invocation was refused: {failure:?}")))
            }
            SkillInvocationOutcome::Foreground(ChildWaitResult::Failed { settlement }) => {
                Ok((false, format!("child invocation failed: {settlement:?}")))
            }
            SkillInvocationOutcome::Foreground(ChildWaitResult::ReturnBlocked {
                hook_invocation,
                ..
            }) => Ok((
                false,
                format!("child return was blocked by hook invocation {hook_invocation}"),
            )),
        }
    }

    /// Run one user-authorized skill operation as the instruction for a fresh
    /// turn. It is neither a user prompt nor a synthetic model tool call.
    #[allow(
        clippy::result_large_err,
        reason = "TurnAbandoned carries the exact durable session state by contract"
    )]
    pub async fn run_admitted_skill(
        &mut self,
        operation: crate::skill::AdmittedSkillOperation,
    ) -> Result<TurnOutcome, TurnAbandoned> {
        let turn = TurnId::new();
        let result = match self.begin_turn(turn) {
            Ok(()) => self.run_admitted_skill_inner(turn, operation).await,
            Err(cause) => Err(cause),
        };
        result.map_err(|cause| self.abandon(turn, cause))
    }

    async fn run_queued_skill_inner(
        &mut self,
        turn: TurnId,
        id: crate::event::id::QueuedPromptId,
        skill: crate::event::domain::QueuedSkill,
    ) -> Result<TurnOutcome, StoreError> {
        self.begin_turn(turn)?;
        self.journal
            .append(turn, None, None, EventKind::QueuedSkillStarted { id })?;
        self.refresh_control_status();
        let operation = self
            .tools
            .skill_catalogue()
            .and_then(|catalogue| catalogue.user_command(&skill.name, &skill.arguments));
        let Some(operation) = operation else {
            let driven = self.refuse_drive(
                turn,
                format!(
                    "queued skill `{}` is no longer available in the current skill catalogue",
                    skill.name
                ),
                ExitReason::Usage,
            )?;
            return self.finish_turn(turn, driven).await;
        };
        self.run_admitted_skill_inner(turn, operation).await
    }

    /// Start the queued skill at the FIFO head as its own turn. The entry is
    /// consumed first, so a refused or stale skill cannot block the queue.
    #[allow(
        clippy::result_large_err,
        reason = "TurnAbandoned carries the exact durable session state by contract"
    )]
    pub(super) async fn run_queued_skill(
        &mut self,
        id: crate::event::id::QueuedPromptId,
        skill: crate::event::domain::QueuedSkill,
    ) -> Result<TurnOutcome, TurnAbandoned> {
        let turn = TurnId::new();
        let result = self.run_queued_skill_inner(turn, id, skill).await;
        result.map_err(|cause| self.abandon(turn, cause))
    }

    async fn run_admitted_skill_inner(
        &mut self,
        turn: TurnId,
        operation: crate::skill::AdmittedSkillOperation,
    ) -> Result<TurnOutcome, StoreError> {
        let Some(catalogue) = self.tools.skill_catalogue() else {
            let driven = self.refuse_drive(
                turn,
                "no admitted skill catalogue is available".to_owned(),
                ExitReason::Usage,
            )?;
            return self.finish_turn(turn, driven).await;
        };
        let mut next_scope = crate::skill::ActiveSkillScope::new(self.effect_tool_baseline());
        if let Err(error) = crate::skill::SkillInvocation::preflight_user_scope(
            &catalogue,
            &operation,
            &mut next_scope,
        ) {
            let driven = self.refuse_drive(turn, error.to_string(), ExitReason::Usage)?;
            return self.finish_turn(turn, driven).await;
        }
        let selector = operation.name().to_owned();
        let item = ItemId::new();
        let spec = catalogue
            .authorize_user_operation(&operation)
            .map_err(skill_store_error)?;
        if let Some(reason) = self.review_skill_spec(turn, spec).await? {
            let driven = self.refuse_drive(turn, reason, ExitReason::Usage)?;
            return self.finish_turn(turn, driven).await;
        }
        // An instruction receipt is recoverable authority. Resolve parent routes
        // before writing it; forked skills resolve in their own admitted host.
        if spec.fork().is_none()
            && let Err(error) = self.validate_skill_model(&next_scope).await
        {
            let driven = self.refuse_drive(turn, error.to_string(), ExitReason::Usage)?;
            return self.finish_turn(turn, driven).await;
        }
        let template = spec.command_template().map(str::to_owned);
        let (invocation, admitted) = if let Some(template) = template {
            let rendered = match self
                .expand_command(&template, operation.raw_arguments(), turn)
                .await
            {
                Ok(rendered) => rendered,
                Err(message) => {
                    let driven = self.refuse_drive(
                        turn,
                        format!("command expansion failed: {message}"),
                        ExitReason::Usage,
                    )?;
                    return self.finish_turn(turn, driven).await;
                }
            };
            crate::skill::SkillInvocation::admit_command_in_turn(
                &catalogue,
                operation,
                rendered,
                self.tools.blob_store(),
                &self.journal,
                turn,
                item,
            )
        } else {
            crate::skill::SkillInvocation::admit_user_in_turn_with_origin(
                &catalogue,
                operation,
                self.tools.blob_store(),
                &self.journal,
                turn,
                item,
                &self.skill_render_context(),
            )
        }
        .map_err(skill_store_error)?;
        if invocation.fork_wait().is_some() {
            let effect_tools = next_scope
                .effect_tools()
                .into_iter()
                .map(str::to_owned)
                .collect();
            let skill = self
                .invoke_forked_skill(
                    turn,
                    invocation,
                    item,
                    admitted,
                    effect_tools,
                    HookCausality::event(admitted, turn, Some(item)),
                )
                .await;
            if let Some(cause) = self.cancel.cause() {
                return self
                    .finish_turn(
                        turn,
                        DriveOutcome::Ended(ExitReason::Cancelled(cause), None),
                    )
                    .await;
            }
            let skill = skill?;
            let mut outcome = self
                .finish_turn(turn, DriveOutcome::Ended(ExitReason::Completed, None))
                .await?;
            outcome.skill = Some(skill);
            return Ok(outcome);
        }
        let invocation = match self
            .invoke_skill_product(
                invocation,
                turn,
                item,
                admitted,
                next_scope
                    .effect_tools()
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            )
            .await?
        {
            crate::skill::SkillInvocationOutcome::Parent(invocation) => *invocation,
            _ => {
                return Err(skill_store_error(crate::skill::SkillError::new(
                    "the product owner returned a child outcome for a non-fork skill",
                )));
            }
        };
        let continue_generation = self
            .activate_skill_invocation(
                turn,
                &invocation,
                next_scope,
                HookCausality::event(admitted, turn, Some(item)),
                HookSubject::Item { item },
                selector,
            )
            .await?;
        let driven = if let Some(cause) = self.cancel.cause() {
            DriveOutcome::Ended(ExitReason::Cancelled(cause), None)
        } else if continue_generation {
            self.drive(turn, &[]).await?
        } else {
            DriveOutcome::Ended(ExitReason::Completed, None)
        };
        self.finish_turn(turn, driven).await
    }

    pub(super) fn restore_skill_scope(
        &mut self,
        turn: TurnId,
    ) -> Result<Option<(EventId, ItemId, crate::skill::SkillInvocation)>, StoreError> {
        let receipts = self.journal.inspect(|state| {
            state
                .skill_events()
                .iter()
                .filter_map(|event| match event {
                    crate::state::SkillEvent::Instruction(receipt) if receipt.turn == turn => {
                        Some(receipt.as_ref().clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        })?;
        self.deactivate_skill_hooks(turn)?;
        let mut origin = None;
        for receipt in receipts {
            let invocation =
                crate::skill::SkillInvocation::from_receipt(&receipt, self.tools.blob_store())
                    .map_err(skill_store_error)?;
            if invocation.fork_wait().is_some() {
                if receipt.parent.is_none()
                    && let Some(item) = receipt.item
                    && origin.replace((receipt.event, item, invocation)).is_some()
                {
                    return Err(skill_store_error(crate::skill::SkillError::new(
                        "turn has more than one direct forked skill invocation",
                    )));
                }
                continue;
            }
            let baseline = self.effect_tool_baseline();
            let scope = self
                .active_skill_scope
                .get_or_insert_with(|| crate::skill::ActiveSkillScope::new(baseline));
            invocation
                .apply_captured_scope(scope)
                .map_err(skill_store_error)?;
            self.active_skill_invocations
                .insert(receipt.invocation, invocation);
        }
        self.refresh_skill_hook_catalogue(turn)?;
        Ok(origin)
    }

    pub(super) async fn recover_direct_fork(
        &mut self,
        turn: TurnId,
        origin: Option<(EventId, ItemId, crate::skill::SkillInvocation)>,
    ) -> Result<Option<crate::skill::SkillInvocationOutcome>, StoreError> {
        let Some((event, item, invocation)) = origin else {
            return Ok(None);
        };
        let mut scope = crate::skill::ActiveSkillScope::new(self.effect_tool_baseline());
        invocation
            .apply_captured_scope(&mut scope)
            .map_err(skill_store_error)?;
        let effect_tools = scope
            .effect_tools()
            .into_iter()
            .map(str::to_owned)
            .collect();
        self.invoke_forked_skill(
            turn,
            invocation,
            item,
            event,
            effect_tools,
            HookCausality::event(event, turn, Some(item)),
        )
        .await
        .map(Some)
    }

    async fn validate_skill_model(
        &self,
        scope: &crate::skill::ActiveSkillScope,
    ) -> Result<(), crate::skill::SkillError> {
        let Some(model) = scope.model() else {
            return Ok(());
        };
        self.source
            .resolve(GenerationModelRequest::new(self.generation_role).with_skill_scope(
                Some(ModelRef(model.to_owned())),
                scope.thinking(),
            ))
            .await
            .map(|_| ())
            .map_err(|error| {
                crate::skill::SkillError::new(format!(
                    "skill model `{model}` is unavailable: {error}; select a compatible account and model explicitly, or use `inherit`"
                ))
            })
    }

    async fn activate_skill_invocation(
        &mut self,
        turn: TurnId,
        invocation: &crate::skill::SkillInvocation,
        scope: crate::skill::ActiveSkillScope,
        causality: HookCausality,
        subject: HookSubject,
        selector: String,
    ) -> Result<bool, StoreError> {
        self.active_skill_scope = Some(scope);
        self.activate_skill_hooks(turn, invocation, causality, subject, selector)
            .await
    }

    async fn activate_skill_hooks(
        &mut self,
        turn: TurnId,
        invocation: &crate::skill::SkillInvocation,
        causality: HookCausality,
        subject: HookSubject,
        selector: String,
    ) -> Result<bool, StoreError> {
        self.active_skill_invocations
            .insert(invocation.id(), invocation.clone());
        self.refresh_skill_hook_catalogue(turn)?;
        let _ = self
            .dispatch_hook(
                causality.clone(),
                HookEvent::tool(HookLifecycle::InstructionsLoaded, subject, selector.clone()),
            )
            .await;
        if self.cancel.is_cancelled() {
            return Ok(false);
        }
        let allowed = self
            .dispatch_hook(
                causality,
                HookEvent::tool(HookLifecycle::UserPromptExpansion, subject, selector),
            )
            .await;
        Ok(allowed && !self.cancel.is_cancelled())
    }

    async fn invoke_forked_skill(
        &mut self,
        turn: TurnId,
        invocation: crate::skill::SkillInvocation,
        item: ItemId,
        admitted: EventId,
        effect_tools: BTreeSet<String>,
        causality: HookCausality,
    ) -> Result<crate::skill::SkillInvocationOutcome, StoreError> {
        let continue_invocation = self
            .activate_skill_hooks(
                turn,
                &invocation,
                causality,
                HookSubject::Item { item },
                invocation.name().to_owned(),
            )
            .await?;
        if !continue_invocation {
            self.active_skill_invocations.remove(&invocation.id());
            self.refresh_skill_hook_catalogue(turn)?;
            return Err(skill_store_error(crate::skill::SkillError::new(
                "blocked by UserPromptExpansion hook",
            )));
        }
        let result = self
            .invoke_skill_product(invocation.clone(), turn, item, admitted, effect_tools)
            .await;
        self.active_skill_invocations.remove(&invocation.id());
        self.refresh_skill_hook_catalogue(turn)?;
        result
    }

    async fn invoke_skill_product(
        &self,
        invocation: crate::skill::SkillInvocation,
        turn: TurnId,
        item: ItemId,
        admitted: EventId,
        effect_tools: BTreeSet<String>,
    ) -> Result<crate::skill::SkillInvocationOutcome, StoreError> {
        self.skill_invocation_port
            .as_ref()
            .ok_or_else(|| {
                skill_store_error(crate::skill::SkillError::new(
                    "skill invocation has no product runtime owner",
                ))
            })?
            .invoke(invocation, turn, item, admitted, effect_tools)
            .await
            .map_err(skill_store_error)
    }

    fn refresh_skill_hook_catalogue(&self, turn: TurnId) -> Result<(), StoreError> {
        let mut sources = Vec::new();
        for invocation in self
            .state()
            .skill_events()
            .iter()
            .filter_map(|event| match event {
                crate::state::SkillEvent::Instruction(admitted) if admitted.turn == turn => {
                    Some(&admitted.invocation)
                }
                _ => None,
            })
        {
            let Some(active) = self.active_skill_invocations.get(invocation) else {
                continue;
            };
            sources.push(active.hook_source().map_err(skill_store_error)?);
        }
        match self.hook_binding.as_ref() {
            Some(binding) => binding
                .state
                .replace_skill_sources(turn, &sources)
                .map_err(hook_store_error),
            None if sources.iter().any(|source| {
                matches!(source, crate::hook::HookSource::Skill { entries, .. } if !entries.is_empty())
            }) => Err(StoreError::Io(std::io::Error::other(
                "skill hooks require the session hook state",
            ))),
            None => Ok(()),
        }
    }

    /// The `${CLAUDE_*}` values this turn can name: the reasoning effort of the
    /// latest generation and the workspace root. The session id comes from the
    /// journal at admission.
    fn skill_render_context(&self) -> crate::skill::SkillRenderContext {
        let mut context = crate::skill::SkillRenderContext::default();
        if let Some(profile) = &self.execution_profile {
            context = context.with_effort(profile.effort.as_str());
        }
        if let Some(directory) = self.tools.skill_project_dir() {
            context = context.with_project_dir(directory.to_string_lossy());
        }
        context
    }

    fn effect_tool_baseline(&self) -> Vec<String> {
        let mut tools = self.tools.effect_names();
        if let Some(inherited) = self.inherited_effect_tools.as_ref() {
            tools.retain(|tool| inherited.contains(tool));
        }
        tools
    }

    pub(super) fn deactivate_skill_hooks(&mut self, turn: TurnId) -> Result<(), StoreError> {
        let had_active = !self.active_skill_invocations.is_empty();
        self.active_skill_invocations.clear();
        self.active_skill_scope = None;
        // Activation already refuses non-empty skill hook sources when no
        // session hook state exists. In that case only the in-memory skill
        // instruction and scope need clearing here.
        if had_active && let Some(binding) = self.hook_binding.as_ref() {
            binding
                .state
                .replace_skill_sources(turn, &[])
                .map_err(hook_store_error)?;
        }
        Ok(())
    }

    async fn run_skill_resource(
        &mut self,
        policy: &PolicyEngine,
        turn: TurnId,
        call: &mut PendingCall,
        invocation: &crate::event::skill::SkillInvocationId,
        path: &str,
    ) -> Result<ToolOutcome, StoreError> {
        let answered = |ok, text: String| ToolOutcome::Answered {
            ok,
            result: ToolResult::builtin(text),
        };

        let admitted = match self.active_skill_invocations.get(invocation).cloned() {
            Some(admitted) => admitted,
            None => {
                return Ok(answered(
                    false,
                    "skill resource invocation is not live in this turn".to_owned(),
                ));
            }
        };
        let (logical, target, prepared) = match self.tools.prepare_skill_resource(&admitted, path) {
            Ok(prepared) => prepared,
            Err(error) => return Ok(answered(false, error)),
        };
        let hook_call = HookToolCall::new(prepared.tool(), prepared.ops(), policy.rule_root());
        let authorized = match self.tools.authorize(policy, prepared) {
            Classification::Settled(Ok(authorized)) => {
                self.decided(turn, call, &hook_call, true, authorized.by().clone())
                    .await?;
                authorized
            }
            Classification::Settled(Err(denial)) => {
                self.decided(turn, call, &hook_call, false, denial.authority())
                    .await?;
                return Ok(ToolOutcome::Refused { denial });
            }
            Classification::Ask(pending) => match self.tools.settle(policy, pending).await {
                Resolution::Settled(Ok(authorized)) => {
                    self.decided(turn, call, &hook_call, true, authorized.by().clone())
                        .await?;
                    authorized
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
                    return Ok(ToolOutcome::Unanswerable {
                        pending: Box::new(pending),
                    });
                }
                Resolution::HumanSettled { .. } | Resolution::Reclassify { .. } => {
                    unreachable!("mode settlement cannot produce a human resolution")
                }
            },
        };
        let bytes = match self.tools.read_skill_resource(authorized, &target) {
            Ok(bytes) => bytes,
            Err(error) => return Ok(answered(false, error)),
        };
        if self.skill_review_enabled {
            let input = (bytes.len() <= skill_review::MAX_INPUT)
                .then(|| std::str::from_utf8(&bytes).ok().map(str::to_owned))
                .flatten();
            if let Some(reason) = self
                .review_skill_material(turn, &target.to_string(), input)
                .await?
            {
                return Ok(answered(false, reason));
            }
        }
        if let Err(error) = admitted.record_resource(
            logical,
            &bytes,
            self.tools.blob_store(),
            &self.journal,
            turn,
        ) {
            return Ok(answered(false, error.to_string()));
        }
        Ok(answered(true, String::from_utf8_lossy(&bytes).into_owned()))
    }

    pub(super) async fn run_skill_tool(
        &mut self,
        policy: &PolicyEngine,
        turn: TurnId,
        call: &mut PendingCall,
        operation: crate::skill::SkillOperation,
        catalogue: Arc<crate::skill::SkillCatalogue>,
    ) -> Result<ToolOutcome, StoreError> {
        let answered = |ok, text: String| ToolOutcome::Answered {
            ok,
            result: ToolResult::builtin(text),
        };

        if let crate::skill::SkillOperation::ReadResource { invocation, path } = &operation {
            return self
                .run_skill_resource(policy, turn, call, invocation, path)
                .await;
        }
        let mut next_scope = self
            .active_skill_scope
            .clone()
            .unwrap_or_else(|| crate::skill::ActiveSkillScope::new(self.effect_tool_baseline()));
        let requested_selector = operation.name().to_owned();
        let durable = self.journal.inspect(|state| {
            state.skill_events().iter().find_map(|event| match event {
                crate::state::SkillEvent::Instruction(receipt)
                    if receipt.turn == turn
                        && receipt.item == Some(call.item)
                        && receipt.parent == Some(call.started) =>
                {
                    Some(receipt.as_ref().clone())
                }
                _ => None,
            })
        })?;
        let invocation = match durable {
            Some(receipt) => {
                crate::skill::SkillInvocation::from_receipt(&receipt, self.tools.blob_store())
                    .and_then(|invocation| {
                        if invocation.name() != requested_selector {
                            return Err(crate::skill::SkillError::new(
                                "durable skill invocation does not match its tool call",
                            ));
                        }
                        invocation.apply_captured_scope(&mut next_scope)?;
                        Ok((invocation, receipt.event))
                    })
            }
            None => {
                if let Err(error) = crate::skill::SkillInvocation::preflight_scope(
                    &catalogue,
                    &operation,
                    &mut next_scope,
                ) {
                    return Ok(answered(false, error.to_string()));
                }
                match catalogue.authorize_model(operation.name()) {
                    Ok(spec) => {
                        if let Some(reason) = self.review_skill_spec(turn, spec).await? {
                            return Ok(answered(false, reason));
                        }
                        // Recovery restores every instruction receipt, including
                        // one written just before a crash. Refuse routes before
                        // committing that authority, not during activation.
                        if spec.fork().is_none()
                            && let Err(error) = self.validate_skill_model(&next_scope).await
                        {
                            return Ok(answered(false, error.to_string()));
                        }
                    }
                    Err(error) => return Ok(answered(false, error.to_string())),
                }
                crate::skill::SkillInvocation::admit_in_turn_with_origin(
                    &catalogue,
                    operation,
                    self.tools.blob_store(),
                    &self.journal,
                    crate::skill::SkillAdmissionOrigin::model(turn, call.item, call.started),
                    &self.skill_render_context(),
                )
            }
        };
        let (invocation, admitted) = match invocation {
            Ok(invocation) => invocation,
            Err(error) => return Ok(answered(false, error.to_string())),
        };
        let causality = HookCausality::item(call.item, turn, call.started);
        if invocation.fork_wait().is_some() {
            let effect_tools = next_scope
                .effect_tools()
                .into_iter()
                .map(str::to_owned)
                .collect();
            let outcome = self
                .invoke_forked_skill(
                    turn,
                    invocation,
                    call.item,
                    admitted,
                    effect_tools,
                    causality,
                )
                .await;
            if let Some(cause) = self.cancel.cause() {
                return Ok(ToolOutcome::Ended(ExitReason::Cancelled(cause)));
            }
            return Ok(match outcome {
                Ok(outcome) => match self.materialize_skill_outcome(&outcome) {
                    Ok((ok, text)) => answered(ok, text),
                    Err(error) => answered(false, error.to_string()),
                },
                Err(error) => answered(false, error.to_string()),
            });
        }
        let invocation = match self
            .invoke_skill_product(
                invocation,
                turn,
                call.item,
                admitted,
                next_scope
                    .effect_tools()
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            )
            .await
        {
            Ok(crate::skill::SkillInvocationOutcome::Parent(invocation)) => *invocation,
            Ok(_) => {
                return Ok(answered(
                    false,
                    "the product owner returned a child outcome for a non-fork skill".to_owned(),
                ));
            }
            Err(error) => return Ok(answered(false, error.to_string())),
        };
        let skill_selector = invocation.name().to_owned();
        let continue_generation = self
            .activate_skill_invocation(
                turn,
                &invocation,
                next_scope,
                causality,
                HookSubject::Item { item: call.item },
                skill_selector,
            )
            .await;
        if let Some(cause) = self.cancel.cause() {
            return Ok(ToolOutcome::Ended(ExitReason::Cancelled(cause)));
        }
        let continue_generation = match continue_generation {
            Ok(continue_generation) => continue_generation,
            Err(error) => return Ok(answered(false, error.to_string())),
        };
        if !continue_generation {
            return Ok(answered(
                false,
                "blocked by UserPromptExpansion hook".to_owned(),
            ));
        }
        Ok(match invocation.rendered(self.tools.blob_store()) {
            Ok(bytes) => answered(true, String::from_utf8_lossy(&bytes).into_owned()),
            Err(error) => answered(false, error.to_string()),
        })
    }
}

fn hook_store_error(error: crate::hook::HookRunError) -> StoreError {
    StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        error.to_string(),
    ))
}
