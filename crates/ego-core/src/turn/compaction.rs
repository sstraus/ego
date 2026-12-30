use super::*;

impl<'session: 'turn, 'turn> TurnLoop<'session, 'turn> {
    /// Restore the exact source catalogue for a cold compaction request only.
    pub fn with_compaction_source_tools(mut self, tools: Vec<ToolDescriptor>) -> Self {
        self.compaction_source_tools = Some(tools);
        self
    }

    /// Commit one replacement context through the existing session writer.
    /// The checkpoint itself records the request, so retries need neither a
    /// PID index nor a second durable journal.
    pub async fn compact_in_place(
        &mut self,
        request: crate::run::RequestId,
        target_system: Option<SystemPrompt>,
        target_tools: Vec<ToolDescriptor>,
    ) -> Result<PreparedCompaction, CompactionError> {
        let prepared = self.prepare_compaction(target_system, target_tools).await?;
        self.journal.append(
            TurnId::new(),
            Some(crate::event::id::ItemId::new()),
            None,
            EventKind::ContextCompacted {
                request_id: request,
                source_seq: prepared.source_seq,
                prompt_revision: crate::compact::COMPACTION_PROMPT_REVISION,
                checkpoint: prepared.checkpoint.text().to_owned(),
                latest_user_request: prepared.latest_user_request.clone(),
                earlier_user_requests: prepared.earlier_user_requests.clone(),
                cooldown: prepared.context_interval,
            },
        )?;
        Ok(prepared)
    }

    /// Produce and validate one clean-session checkpoint without publishing a target.
    pub async fn prepare_compaction(
        &mut self,
        target_system: Option<SystemPrompt>,
        target_tools: Vec<ToolDescriptor>,
    ) -> Result<PreparedCompaction, CompactionError> {
        self.journal
            .recover_interrupted_attempts(TurnId::new())
            .map_err(|error| CompactionError::Store(error.into()))?;
        self.settle_suspended_batches(None)
            .map_err(CompactionError::Store)?;
        if !self.state().unacknowledged_prompts().is_empty() {
            return Err(CompactionError::NotIdle(CompactionBusy::AcceptedPrompt));
        }
        if self.state().pending_question().is_some() {
            return Err(CompactionError::NotIdle(CompactionBusy::PendingQuestion));
        }
        if !self.state().live_attempts.is_empty() {
            return Err(CompactionError::NotIdle(CompactionBusy::LiveAttempt));
        }
        if !crate::model_catalogue::active_foreground_tasks(&self.state()).is_empty() {
            return Err(CompactionError::NotIdle(CompactionBusy::LiveTask));
        }
        if self.state().context_request.is_some()
            && !self.detached_exec_handover
            && self.state().detached_execs.values().any(Option::is_none)
        {
            self.journal
                .append(TurnId::new(), None, None, EventKind::ContextRequestConsumed)?;
            return Err(CompactionError::Internal(
                "model context transition refused while a detached effect is unsettled".into(),
            ));
        }
        if let Some(cause) = self.cancel.cause() {
            return Err(CompactionError::Cancelled(cause));
        }

        let source_seq = self.state().last_seq;
        let turn = TurnId::new();
        self.journal
            .publish(&PublicEvent::TurnStarted { turn })
            .map_err(|error| CompactionError::Store(error.into()))?;
        let result = self
            .prepare_compaction_inner(turn, source_seq, target_system, target_tools)
            .await;
        // The checkpoint barrier keeps Escape armed for the compaction itself.
        // Settle it like any turn, or a late Escape waits on an idle receiver.
        self.close_and_drain_controls(turn, ControlBoundary::Idle)
            .await?;
        let (ok, exit_reason) = match &result {
            Ok(_) => (true, ExitReason::Completed),
            Err(CompactionError::Cancelled(cause)) => (false, ExitReason::Cancelled(*cause)),
            Err(CompactionError::Budget(_)) => (false, ExitReason::Budget),
            Err(CompactionError::Resolution { error, .. }) => (
                false,
                self.resolution_exit(turn, error)
                    .map_err(|error| CompactionError::Store(error.into()))?,
            ),
            Err(CompactionError::Capability { .. } | CompactionError::Expressibility { .. }) => {
                (false, ExitReason::Usage)
            }
            Err(
                CompactionError::History(_)
                | CompactionError::UnexpectedStop(_)
                | CompactionError::Generation { .. }
                | CompactionError::EmptyCheckpoint
                | CompactionError::InvalidCheckpoint(_),
            ) => (false, ExitReason::Provider),
            Err(CompactionError::Store(_) | CompactionError::Internal(_)) => {
                (false, ExitReason::Internal)
            }
            Err(CompactionError::NotIdle(_)) => {
                unreachable!("idle was checked before the operation")
            }
        };
        self.journal
            .append(
                turn,
                None,
                None,
                EventKind::TurnCompleted { ok, exit_reason },
            )
            .map_err(|error| CompactionError::Store(error.into()))?;
        self.deactivate_skill_hooks(turn)
            .map_err(CompactionError::Store)?;
        result
    }

    async fn prepare_compaction_inner(
        &mut self,
        turn: TurnId,
        source_seq: crate::event::id::Seq,
        target_system: Option<SystemPrompt>,
        target_tools: Vec<ToolDescriptor>,
    ) -> Result<PreparedCompaction, CompactionError> {
        // Compaction cannot accept input after its history snapshot: that work
        // would remain in the source when the checkpoint target is published.
        // Drain the intents already ordered before closure and include them in
        // the checkpoint. Later input stays terminal-owned for the successor.
        self.close_and_drain_controls(turn, ControlBoundary::Checkpoint)
            .await?;
        let delivered = self.deliver_pending(turn).await?;
        if delivered
            && self
                .state()
                .context_request
                .as_ref()
                .is_some_and(|request| request.action == crate::context::ContextAction::Clear)
        {
            return Err(CompactionError::Internal(
                "clear refused because new operator input reached the source boundary".into(),
            ));
        }
        // Keep the receiver attached so checkpoint generation can be cancelled
        // even though prompt admission is closed at the history barrier.
        if let Some(cause) = self.cancel.cause() {
            return Err(CompactionError::Cancelled(cause));
        }
        let source_seq = if delivered {
            self.state().last_seq
        } else {
            source_seq
        };
        let state = self.state();
        let mut latest_user_request = None;
        let mut earlier_user_requests = Vec::new();
        if !state
            .context_request
            .as_ref()
            .is_some_and(|request| request.action == crate::context::ContextAction::Clear)
        {
            const MAX_EARLIER_REQUESTS: usize = 3;
            const REQUEST_BUDGET_BYTES: usize = 16 * 1024;
            let mut requests = state.recent_user_requests();
            if let Some(replayed) = &self.ancestor {
                requests.extend(replayed.recent_user_requests());
            }
            let mut requests = requests.into_iter();
            if let Some(latest) = requests.next() {
                latest_user_request = Some(latest.to_owned());
                let mut remaining = REQUEST_BUDGET_BYTES.saturating_sub(latest.len());
                for request in requests.take(MAX_EARLIER_REQUESTS) {
                    let Some(left) = remaining.checked_sub(request.len()) else {
                        break;
                    };
                    remaining = left;
                    earlier_user_requests.push(request.to_owned());
                }
                earlier_user_requests.reverse();
            }
        }
        let constraints = self.state().constraints.clone();
        constraints.validate().map_err(CompactionError::Internal)?;
        let title = self.state().title.clone();
        let goal = self.state().goal.clone();
        let (history, repairs) = self.rebuild_history().map_err(CompactionError::History)?;
        if !repairs.is_empty() {
            tracing::warn!(?repairs, "source history was repaired for compaction");
        }
        let source_history = self.with_system(history);
        let mut source_messages: Vec<Message> = source_history.clone().into();
        source_messages.extend(
            self.durable_skill_messages()
                .map_err(CompactionError::Store)?,
        );
        source_messages.push(Message::text(Role::User, COMPACTION_PROMPT));
        let source_messages =
            Conversation::new(source_messages).map_err(CompactionError::History)?;

        let source = Arc::clone(&self.source);
        let mut selection = GenerationModelRequest::new(GenerationRole::Compaction);
        if let Some(model) = self.main_model_identity.as_ref() {
            selection = selection.with_model(model.clone());
        }
        let profile =
            source
                .resolve(selection)
                .await
                .map_err(|error| CompactionError::Resolution {
                    role: GenerationRole::Compaction,
                    error,
                })?;
        let tools = self
            .compaction_source_tools
            .clone()
            .unwrap_or_else(|| target_tools.clone());
        let request = self.instruction_request(
            &profile,
            &source_history,
            source_messages,
            COMPACTION_PROMPT,
            tools,
        );
        let checkpoint_text = if let Some(context) = self
            .state()
            .context_request
            .filter(|request| request.action == crate::context::ContextAction::Clear)
        {
            let goal = goal
                .as_ref()
                .filter(|goal| goal.state == crate::goal::GoalState::Active)
                .ok_or_else(|| CompactionError::Internal("clear requires an active goal".into()))?;
            context.clear_checkpoint(goal).into_text()
        } else {
            self.generate_compaction_text(turn, &profile, &request)
                .await?
        };
        if checkpoint_text.trim().is_empty() {
            return Err(CompactionError::EmptyCheckpoint);
        }
        let checkpoint = match Checkpoint::parse(&checkpoint_text) {
            Ok(checkpoint) => checkpoint,
            Err(error) => {
                let mut correction = request;
                let mut messages: Vec<Message> = correction.messages.into();
                messages.push(Message::text(Role::Assistant, checkpoint_text));
                messages.push(Message::text(
                    Role::User,
                    crate::compact::checkpoint_correction(&error),
                ));
                correction.messages =
                    Conversation::new(messages).map_err(CompactionError::History)?;
                let text = self
                    .generate_compaction_text(turn, &profile, &correction)
                    .await?;
                Checkpoint::parse(text).map_err(CompactionError::InvalidCheckpoint)?
            }
        };

        let checkpoint = constraints.checkpoint(checkpoint);

        let main = Arc::clone(&self.source)
            .resolve(GenerationModelRequest::new(GenerationRole::Main))
            .await
            .map_err(|error| CompactionError::Resolution {
                role: GenerationRole::Main,
                error,
            })?;
        let mut target_messages = Vec::new();
        if let Some(system) = target_system {
            target_messages.push(Message::text(Role::System, system.text));
        }
        target_messages.push(Message::text(
            Role::User,
            checkpoint_frame(
                checkpoint.text(),
                &constraints,
                latest_user_request.as_deref(),
                &earlier_user_requests,
            ),
        ));
        let baseline = GenRequest {
            web_search: None,
            cache: None,
            model: main.request_model.clone(),
            messages: Conversation::new(target_messages).map_err(CompactionError::History)?,
            tools: target_tools,
            thinking: main.thinking,
            max_output_tokens: main.output_ceiling(),
            parallel_tool_calls: main.capabilities.supports_parallel_tool_calls,
        };
        let gaps = main.capabilities.request_gaps(&baseline);
        if !gaps.is_empty() {
            return Err(CompactionError::Capability {
                role: GenerationRole::Main,
                gaps,
            });
        }
        main.generator
            .ensure_expressible(&baseline)
            .map_err(|error| CompactionError::Expressibility {
                role: GenerationRole::Main,
                error,
            })?;

        Ok(PreparedCompaction {
            source: self.session_id,
            source_seq,
            checkpoint,
            latest_user_request,
            earlier_user_requests,
            constraints,
            owner_sandbox_grants: self.state().owner_sandbox_grants,
            session_roots: self.state().session_roots.clone(),
            connection: self
                .state()
                .session_selections
                .as_ref()
                .and_then(|selections| selections.connection())
                .map(str::to_owned),
            write_scope: self
                .state()
                .session_selections
                .as_ref()
                .and_then(|s| s.write_scope())
                .map(std::path::Path::to_path_buf),
            baseline,
            title,
            goal,
            plan: self.state().plan,
            detached_execs: if self.detached_exec_handover {
                let state = self.state();
                state
                    .unsettled_detached_execs()
                    .into_iter()
                    .filter(|id| !state.stopped_background_execs.contains(id))
                    .collect()
            } else {
                Vec::new()
            },
            context_interval: Some(if self.state().context_request.is_some() {
                self.context_interval
            } else {
                self.state().context_cooldown
            }),
            context_request: self.state().context_request,
        })
    }

    /// Private checkpoint generation; every retry is independently reserved and settled.
    async fn generate_compaction_text(
        &mut self,
        turn: TurnId,
        profile: &GenerationProfile,
        request: &GenRequest,
    ) -> Result<String, CompactionError> {
        if let Some(cause) = self.cancel.cause() {
            return Err(CompactionError::Cancelled(cause));
        }
        let fitted = compaction_fit::fit(request, profile.capabilities.max_context_tokens)?;
        let request = &fitted;
        GenerationRunner::preflight(profile, request, None).map_err(|error| match error {
            PreflightError::Capability(gaps) => CompactionError::Capability {
                role: GenerationRole::Compaction,
                gaps,
            },
            PreflightError::Expressibility(error) => CompactionError::Expressibility {
                role: GenerationRole::Compaction,
                error,
            },
        })?;

        self.recovery_deadline = None;
        let mut additional_attempts = 0;
        loop {
            if let Some(cause) = self.cancel.cause() {
                return Err(CompactionError::Cancelled(cause));
            }
            if additional_attempts > 0 {
                self.journal.publish(&PublicEvent::ProviderRetrying {
                    turn,
                    attempt: additional_attempts,
                })?;
            }
            self.generation_runner().select_metering(turn, profile)?;
            let quote = profile.rates.as_ref().map(|rates| rates.quote.clone());
            let attempt = self
                .generation_runner()
                .reserve(profile, request, AttemptRef::first(GenerationId::new()))
                .map_err(|error| match error {
                    generation_runner::AttemptError::Admission(SharedBudgetError::Denied(
                        error,
                    ))
                    | generation_runner::AttemptError::Invalid(error) => {
                        CompactionError::Budget(error)
                    }
                    error => CompactionError::Internal(error.to_string()),
                })?;
            let reference = attempt.attempt();
            let generation = self.generation_runner().start(
                turn,
                profile,
                request,
                EventKind::GenerationStarted {
                    profile: None,
                    attempt: reference,
                    role: GenerationRole::Compaction,
                    cache: Some(profile.prompt_cache_request(request)),
                    snapshot: None,
                },
            )?;

            let stream = profile.generator.generate(request.clone(), attempt);
            let drained = self
                .drain(
                    turn,
                    stream,
                    DrainGeneration {
                        event: generation,
                        metering: &profile.metering,
                        quote: quote.as_ref(),
                        visibility: GenerationVisibility::CompactionPrivate,
                        catalogue: None,
                    },
                )
                .await;

            let settlement = self
                .gate
                .settle(drained.stream)
                .map_err(|error| CompactionError::Internal(error.to_string()))?;
            if let Some(error) = drained.failure {
                return Err(CompactionError::Store(error));
            }
            self.record_generation_settlement(
                turn,
                profile,
                reference,
                &settlement,
                drained.accounting_booked,
            )?;
            if drained.cancelled {
                return Err(CompactionError::Cancelled(
                    self.cancel.cause().unwrap_or(CancelCause::User),
                ));
            }
            // Checkpoint text and tool calls stay private and cannot execute
            // effects, so even a partial checkpoint has shown nothing to replay.
            let retryable = settlement.outcome.stop() == StopReason::Error
                && matches!(
                    drained.error_kind,
                    Some(ErrorKind::Transient | ErrorKind::IdleTimeout)
                );
            let (reported, retry_after) = drained.provider_failure.unzip();
            let capacity = drained.capacity;
            let cause = provider_cause(reported.as_deref(), drained.error_kind);
            match self
                .retry_generation(
                    turn,
                    retryable,
                    retry_after.flatten(),
                    capacity,
                    &mut additional_attempts,
                    cause,
                )
                .await?
            {
                RetryProgress::Retry => continue,
                RetryProgress::Cancelled => {
                    return Err(CompactionError::Cancelled(
                        self.cancel.cause().unwrap_or(CancelCause::User),
                    ));
                }
                RetryProgress::Finished => {}
            }
            if let Some(message) = drained.error_message {
                return Err(CompactionError::Generation {
                    message,
                    kind: drained.error_kind.unwrap_or(ErrorKind::Unclassified),
                });
            }
            if drained.private_tool_use
                || drained.error_kind.is_some()
                || settlement.outcome.stop() != StopReason::Stop
            {
                return Err(CompactionError::UnexpectedStop(
                    if drained.private_tool_use {
                        StopReason::ToolUse
                    } else if drained.error_kind.is_some() {
                        StopReason::Error
                    } else {
                        settlement.outcome.stop()
                    },
                ));
            }
            return Ok(drained.private_text);
        }
    }

    /// Enable pressure yielding only when the host owns a durable session transition.
    pub fn with_automatic_compaction(mut self) -> Self {
        self.automatic_compaction = true;
        self
    }

    /// Percent of the measured window at which automatic compaction yields.
    pub fn with_compaction_threshold(mut self, threshold: crate::compact::ContextPercent) -> Self {
        self.compaction_threshold = threshold;
        self
    }

    pub fn with_context_policy(mut self, clear: bool, interval: u32) -> Self {
        self.context_clear = clear;
        self.context_interval = interval.max(1);
        self
    }

    /// Refuse every `context` call: this host has no idle owner to serve one.
    pub fn without_context_changes(mut self) -> Self {
        self.context_changes_refused = true;
        self
    }

    pub(super) fn run_context_request(
        &mut self,
        turn: TurnId,
        request: crate::context::ContextRequest,
    ) -> Result<ToolOutcome, StoreError> {
        let answered = |ok, text: String| ToolOutcome::Answered {
            ok,
            result: ToolResult::builtin(text),
        };

        if self.context_changes_refused {
            return Ok(answered(
                false,
                "context is not available in this run: only an interactive session can compact or clear on request. Nothing changed. Do not retry; continue the task with the current context.".into(),
            ));
        }
        let state = self.state();
        if !self.automatic_compaction
            || state.context_request.is_some()
            || state.context_cooldown > 0
            || state.pending_question().is_some()
            || (!self.detached_exec_handover && state.detached_execs.values().any(Option::is_none))
            || !state.unacknowledged_prompts().is_empty()
        {
            return Ok(answered(
                false,
                "context transition unavailable or cooldown active".into(),
            ));
        }
        if request.action == crate::context::ContextAction::Clear
            && (!self.context_clear
                || state
                    .goal
                    .as_ref()
                    .is_none_or(|goal| goal.state != crate::goal::GoalState::Active))
        {
            return Ok(answered(
                false,
                "clear requires operator opt-in and an active goal".into(),
            ));
        }
        self.journal.append(
            turn,
            None,
            None,
            EventKind::ContextRequested {
                request: request.clone(),
            },
        )?;
        Ok(answered(
            true,
            format!(
                "Model-authored {:?} requested: {}. Runs only at idle after this batch; work then continues in the same conversation.",
                request.action, request.reason
            ),
        ))
    }
}
