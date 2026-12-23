use super::*;

impl<'session: 'turn, 'turn> TurnLoop<'session, 'turn> {
    pub(super) fn begin_turn(&mut self, turn: TurnId) -> Result<(), StoreError> {
        if !self.state().turns.contains_key(&turn) {
            self.web_searches.record(turn, 0);
        }
        self.mark_turn_error_start();
        if let Some(objective) = self.initial_goal.take()
            && self
                .state()
                .goal
                .as_ref()
                .is_none_or(|goal| goal.state != crate::goal::GoalState::Active)
        {
            self.journal.append(
                turn,
                None,
                None,
                EventKind::GoalSet {
                    id: crate::event::id::GoalId::new(),
                    objective,
                    owner: crate::goal::GoalOwner::Operator,
                    ceilings: self.goal_ceilings.clone(),
                    derived_from: None,
                },
            )?;
        }
        self.deactivate_skill_hooks(turn)?;
        if let Some((observation, probe_evidence)) = self.execution_observation.take() {
            self.journal.append(
                turn,
                None,
                None,
                EventKind::ExecutionObserved {
                    observation,
                    probe_evidence,
                },
            )?;
        }
        // `turn.started` of `CLI.md` §4.2. Published rather than appended:
        // `EventKind` has no counterpart, because the start of a turn is not
        // something the reducer establishes — it is what the loop knows the
        // instant it mints the id. Before this, nothing in the workspace
        // could emit it at all.
        self.journal.publish(&PublicEvent::TurnStarted { turn })?;
        self.admit_skill_catalogue(turn)
    }

    pub(super) fn admit_skill_catalogue(&mut self, turn: TurnId) -> Result<(), StoreError> {
        let Some(catalogue) = self.tools.skill_catalogue() else {
            return Ok(());
        };
        if self.state().skill_catalogue_generation() == Some(catalogue.generation()) {
            return Ok(());
        }
        self.journal
            .append(
                turn,
                None,
                None,
                EventKind::SkillCatalogueAdmitted {
                    generation: catalogue.generation(),
                    descriptors: catalogue.evidence().clone(),
                },
            )
            .map(|_| ())
            .map_err(Into::into)
    }

    pub(super) async fn admit_turn_prompts(
        &mut self,
        turn: TurnId,
        prompts: &[PendingPrompt],
    ) -> Result<Option<DriveOutcome>, StoreError> {
        for (index, (text, images, audio, queued_prompt)) in prompts.iter().enumerate() {
            let item = ItemId::new();
            let admitted = self.journal.append(
                turn,
                Some(item),
                None,
                EventKind::UserPrompt {
                    audio: audio.clone(),
                    text: text.clone(),
                    images: images.clone(),
                    queued_prompt: *queued_prompt,
                },
            )?;
            if index == 0 && self.hook_binding.is_some() {
                let active = match self.policy_source.current() {
                    Ok(policy) => policy,
                    Err(error) => {
                        tracing::warn!(%error, "the active hook policy could not be read");
                        let Generated::Ended(exit) =
                            self.refuse(turn, error, ExitReason::Internal)?
                        else {
                            unreachable!("a refusal always ends the generation")
                        };
                        return Ok(Some(DriveOutcome::Ended(exit, None)));
                    }
                };
                if let Err(error) = self.bind_hook_policy(active) {
                    tracing::warn!(%error, "the active hook policy could not be bound");
                    let Generated::Ended(exit) = self.refuse(turn, error, ExitReason::Internal)?
                    else {
                        unreachable!("a refusal always ends the generation")
                    };
                    return Ok(Some(DriveOutcome::Ended(exit, None)));
                }
            }
            let hook_result = self
                .dispatch_hook_result(
                    HookCausality::item(item, turn, admitted),
                    HookEvent::turn(HookLifecycle::UserPromptSubmit, HookSubject::Item { item }),
                )
                .await;
            if let Some(cause) = self.cancel.cause() {
                return Ok(Some(DriveOutcome::Ended(
                    ExitReason::Cancelled(cause),
                    None,
                )));
            }
            match hook_result {
                HookGateResult::Continue => {}
                HookGateResult::Veto(feedback) => {
                    return self
                        .refuse_drive(
                            turn,
                            format!("UserPromptSubmit hook rejected the prompt. {feedback}"),
                            ExitReason::Completed,
                        )
                        .map(Some);
                }
                HookGateResult::Failure(feedback) => {
                    return self
                        .refuse_drive(
                            turn,
                            format!(
                                "UserPromptSubmit hook failed; the prompt was not sent. {feedback}"
                            ),
                            ExitReason::Internal,
                        )
                        .map(Some);
                }
            }
            if queued_prompt.is_some() {
                self.refresh_control_status();
            }
        }

        Ok(None)
    }

    /// Collect ready owned evidence and report whether it can buy an idle wake.
    pub(super) async fn refresh_owned_evidence(
        &mut self,
        turn: TurnId,
    ) -> Result<bool, StoreError> {
        let mut delivered = self.refresh_detached_execs(turn)?;
        if let Some(port) = &self.mcp_task_ledger {
            let settled = port
                .refresh(self.tools.effect_ports())
                .await
                .map_err(|error| StoreError::Io(std::io::Error::other(error)))?;
            delivered |= !settled.is_empty();
            for mut settlement in settled {
                let item = ItemId::new();
                // Use exactly the ordinary tool masking/spill boundary before
                // any task result becomes durable or model-visible.
                let mut notice = crate::permit::ToolResult::builtin(settlement.text);
                self.tools.mask_result(&mut notice);
                let mut text = notice.model_text();
                if let Some(result) = &mut settlement.result {
                    self.tools.finish_result(result, self.invocation, item);
                    if result.foreign_model_content().is_none() {
                        text.push_str(":\n");
                        text.push_str(&result.model_text());
                    }
                }
                self.journal.append(
                    turn,
                    Some(item),
                    None,
                    EventKind::McpTaskResultDelivered {
                        text,
                        result: settlement.result,
                    },
                )?;
            }
        }
        if let Some(port) = &self.background_task_port {
            let state = self.state();
            let before = state.last_seq;
            port.refresh_tasks(state)
                .await
                .map_err(|error| StoreError::Io(std::io::Error::other(error)))?;
            delivered |= self.journal.inspect(|state| {
                state.delivered_subagents.iter().any(|(id, item)| {
                    !state.stopped_background_tasks.contains(id)
                        && state.items.get(item).is_some_and(|item| item.seq > before)
                })
            })?;
        }
        Ok(delivered)
    }

    /// The exit a failed resolution ends the turn with. An expired login is
    /// first published live, so a host can name the account to renew.
    pub(super) fn resolution_exit(
        &self,
        turn: TurnId,
        error: &crate::generation_model_source::GenerationModelError,
    ) -> Result<ExitReason, crate::turn::journal::SharedJournalError> {
        if let Some(login) = &error.expired_login {
            self.journal.publish(&PublicEvent::LoginExpired {
                turn,
                login: login.clone(),
            })?;
        }
        Ok(error.exit_reason())
    }

    pub(super) async fn admit_candidate_profile(
        &mut self,
        turn: TurnId,
        candidate_index: usize,
        candidate: Option<&ModelRef>,
        model_request: GenerationModelRequest,
        walk: &mut GenerationWalk,
    ) -> Result<std::ops::ControlFlow<Generated, Option<GenerationProfile>>, StoreError> {
        match self.resolve_candidate_profile(turn, model_request).await {
            Controlled::Completed(Some(Ok(profile))) => {
                if candidate_index == 0 && walk.primary_model.is_none() {
                    walk.primary_model = Some(profile.identity.clone());
                    walk.primary_capabilities = Some(profile.capabilities.clone());
                }
                self.main_model_identity = Some(profile.identity.clone());
                Ok(std::ops::ControlFlow::Continue(Some(profile)))
            }
            Controlled::Completed(Some(Err(error))) => {
                walk.last_preflight_exit = self.resolution_exit(turn, &error)?;
                match candidate {
                    Some(candidate) => {
                        self.journal.append(
                            turn,
                            None,
                            None,
                            EventKind::FallbackDecision {
                                candidate: candidate.clone(),
                                decision: FallbackDecision::ResolutionSkipped {
                                    message: error.message,
                                },
                            },
                        )?;
                    }
                    None => {
                        self.journal.append(
                            turn,
                            None,
                            None,
                            EventKind::Error {
                                message: error.message,
                                kind: ErrorKind::Unclassified,
                            },
                        )?;
                    }
                }
                Ok(std::ops::ControlFlow::Continue(None))
            }
            Controlled::Completed(None) => Ok(std::ops::ControlFlow::Break(Generated::Ended(
                ExitReason::Provider,
            ))),
            Controlled::Interrupted => Ok(std::ops::ControlFlow::Break(Generated::Cancelled {
                cause: self.cancel.cause().unwrap_or(CancelCause::User),
                pending: Vec::new(),
            })),
            Controlled::Failed(cause) => Err(cause),
        }
    }

    pub(super) fn admit_generation_attempt(
        &mut self,
        turn: TurnId,
        profile: &GenerationProfile,
        request: &GenRequest,
        next_attempt: AttemptRef,
    ) -> Result<Result<GenerationAttempt, Generated>, StoreError> {
        match self
            .generation_runner()
            .reserve(profile, request, next_attempt)
        {
            Ok(attempt) => Ok(Ok(attempt)),
            Err(error) => self
                .refuse(turn, error.to_string(), error.exit_reason())
                .map(Err),
        }
    }

    async fn resolve_candidate_profile(
        &mut self,
        turn: TurnId,
        model_request: GenerationModelRequest,
    ) -> Controlled<
        Option<Result<GenerationProfile, crate::generation_model_source::GenerationModelError>>,
    > {
        let source = Arc::clone(&self.source);
        let resolution_deadline = self
            .recovery_deadline
            .map(|deadline| self.retry_pause.deadline(deadline));
        let resolve = async {
            match resolution_deadline {
                Some(deadline) => match select(source.resolve(model_request), deadline).await {
                    Either::Left((profile, _)) => Some(profile),
                    Either::Right(_) => None,
                },
                None => Some(source.resolve(model_request).await),
            }
        };
        await_controlled(
            &self.journal,
            &self.cancel,
            &mut self.control,
            turn,
            resolve,
            InterruptDisposition::Return,
            None,
        )
        .await
    }
}
