use super::*;

impl<'session: 'turn, 'turn> TurnLoop<'session, 'turn> {
    /// Attach the session's sole bounded interactive-intent receiver.
    /// Enable bounded long-outage recovery at the host composition boundary.
    pub fn with_provider_recovery(mut self, horizon: Option<Duration>) -> Self {
        self.provider_recovery = horizon;
        self
    }

    pub fn last_generation_request(&self) -> Option<GenRequest> {
        self.last_request.clone()
    }

    pub fn with_last_generation_request(mut self, request: Option<GenRequest>) -> Self {
        self.last_request = request;
        self
    }

    /// One generation: reserve, stream it into the log, settle.
    pub(super) async fn generate(&mut self, turn: TurnId) -> Result<Generated, StoreError> {
        self.provider_failure = None;
        self.guard_failure = None;
        self.refresh_owned_evidence(turn).await?;
        let rebuilt = self.rebuild_history();
        let (history, repairs) = match rebuilt {
            Ok(rebuilt) => rebuilt,
            // `Provider` is the exit even though the history on disk is what
            // broke and no provider was asked: §4.3's exit 4 is "the run could
            // not get a generation", and this run cannot.
            Err(malformed) => {
                tracing::warn!(%malformed, "the stored history cannot be rebuilt into a request");
                return self.refuse(
                    turn,
                    format!(
                        "this session's log cannot be sent to a provider and \
                         cannot be repaired: {malformed}"
                    ),
                    ExitReason::Provider,
                );
            }
        };
        let conversation = self.with_system(history);
        if !repairs.is_empty() {
            // Not a durable event: whether a repair becomes one is
            // `POTENTIALS.md` P2, and it is waiting on a decision rather than
            // on an implementation.
            tracing::warn!(
                ?repairs,
                "the resumed history was repaired before it could be sent"
            );
        }

        let capture = match self.policy_source.capture().and_then(|capture| {
            match self.tools.mcp_output_root() {
                Some(root) => capture
                    .with_session_read_root(root.clone())
                    .map_err(|error| error.to_string()),
                None => Ok(capture),
            }
        }) {
            Ok(capture) => capture,
            Err(error) => {
                tracing::warn!(%error, "the generation policy could not be captured");
                return self.refuse(turn, error, ExitReason::Internal);
            }
        };
        let policy = capture.policy();
        if let Err(error) = self.bind_hook_policy(Arc::clone(&policy)) {
            tracing::warn!(%error, "the generation hook policy could not be bound");
            return self.refuse(turn, error, ExitReason::Internal);
        }
        let catalogue = match self.capture_tools() {
            Ok(catalogue) => catalogue,
            Err(error) => {
                tracing::warn!(%error, "the admitted tool catalogue refused a generation");
                return self.refuse(turn, error.to_string(), ExitReason::Internal);
            }
        };
        self.generate_candidates(turn, conversation, capture, catalogue)
            .await
    }

    async fn generate_candidates(
        &mut self,
        turn: TurnId,
        conversation: Conversation,
        capture: GenerationPolicyCapture,
        catalogue: GenerationToolCatalogue,
    ) -> Result<Generated, StoreError> {
        let first = AttemptRef::first(GenerationId::new());
        let mut candidates = Vec::with_capacity(1 + self.config.fallbacks.len());
        candidates.push(None);
        candidates.extend(self.config.fallbacks.iter().cloned().map(Some));
        let mut walk = GenerationWalk {
            capture,
            catalogue,
            conversation,
            next_attempt: first,
            last_failure: None,
            last_preflight_exit: ExitReason::Usage,
            primary_model: None,
            primary_capabilities: None,
        };
        self.recovery_deadline = None;
        for (candidate_index, candidate) in candidates.into_iter().enumerate() {
            walk = match self
                .generate_candidate(turn, candidate_index, candidate, walk)
                .await?
            {
                std::ops::ControlFlow::Break(outcome) => return Ok(outcome),
                std::ops::ControlFlow::Continue(walk) => walk,
            };
        }

        match walk.last_failure {
            Some((terminal, reason, pending, error_kind)) => Ok(Generated::Stopped {
                capture: walk.capture,
                generation: first.generation(),
                terminal,
                reason,
                pending,
                error_kind,
            }),
            None => Ok(Generated::Ended(walk.last_preflight_exit)),
        }
    }

    async fn generate_candidate(
        &mut self,
        turn: TurnId,
        candidate_index: usize,
        candidate: Option<ModelRef>,
        mut walk: GenerationWalk,
    ) -> Result<std::ops::ControlFlow<Generated, GenerationWalk>, StoreError> {
        let generation_id = walk.next_attempt.generation();
        if let Some(cause) = self.cancel.cause() {
            return Ok(std::ops::ControlFlow::Break(Generated::Cancelled {
                cause,
                pending: Vec::new(),
            }));
        }
        let mut candidate_conversation = walk.conversation.clone();
        let mut additional_attempts = 0_u32;
        let mut partial_retry_used = false;

        loop {
            let PreparedCandidate {
                profile,
                catalogue,
                request,
                conversation,
            } = match self
                .prepare_candidate_attempt(
                    turn,
                    candidate_index,
                    candidate.as_ref(),
                    &mut walk,
                    candidate_conversation,
                )
                .await?
            {
                std::ops::ControlFlow::Break(ended) => {
                    return Ok(std::ops::ControlFlow::Break(ended));
                }
                std::ops::ControlFlow::Continue(Some(prepared)) => prepared,
                std::ops::ControlFlow::Continue(None) => {
                    return Ok(std::ops::ControlFlow::Continue(walk));
                }
            };
            candidate_conversation = conversation;

            // Resolution and request admission can advance monotonic time.
            // Never reserve or dispatch paid work past this generation's horizon.
            if self.generation_recovery_expired() {
                return Ok(std::ops::ControlFlow::Break(Generated::Ended(
                    ExitReason::Provider,
                )));
            }

            let quote = profile.rates.as_ref().map(|rates| rates.quote.clone());
            let (attempt, generation) = match self.start_candidate_attempt(
                turn,
                &profile,
                &request,
                &mut walk,
                additional_attempts,
            )? {
                std::ops::ControlFlow::Break(ended) => {
                    return Ok(std::ops::ControlFlow::Break(ended));
                }
                std::ops::ControlFlow::Continue(started) => started,
            };
            let reference = attempt.attempt();
            self.last_generator = Some(Arc::clone(&profile.generator));
            let stream = profile.generator.generate(request, attempt);
            let mut drained = self
                .drain(
                    turn,
                    stream,
                    DrainGeneration {
                        event: generation,
                        metering: &profile.metering,
                        quote: quote.as_ref(),
                        visibility: GenerationVisibility::Conversation,
                        catalogue: Some(&catalogue),
                    },
                )
                .await;
            // Partial transient output is not safe to replay from the old input.
            // Continue from its settled history instead, under the same retry owner.
            let continuation = !partial_retry_used
                && drained.error_kind == Some(ErrorKind::Transient)
                && (drained.replay_unsafe || drained.visible_text || drained.unrun_output);
            let retryable = continuation || self.candidate_retryable(&drained, partial_retry_used);
            let cache_prefix = drained.stream.cache_prefix().cloned();
            let settlement = match self.gate.settle(drained.stream) {
                Ok(settlement) => settlement,
                Err(denied) => {
                    tracing::error!(%denied, "the gate refused to settle an attempt it minted");
                    drained.failure.map_or(Ok(()), Err)?;
                    return self
                        .refuse(turn, denied.to_string(), ExitReason::Internal)
                        .map(std::ops::ControlFlow::Break);
                }
            };
            drained.failure.map_or(Ok(()), Err)?;

            let terminal = self.record_generation_settlement(
                turn,
                &profile,
                reference,
                &settlement,
                drained.accounting_booked,
            )?;
            self.observe_candidate_settlement(turn, &profile, &settlement, cache_prefix.as_ref())?;
            if let Some(ended) = self.candidate_interruption(
                drained.cancelled,
                drained.corrupt.is_some(),
                &mut drained.pending,
            ) {
                return Ok(std::ops::ControlFlow::Break(ended));
            }

            let stop = if drained.degenerate {
                StopReason::Error
            } else {
                settlement.outcome.stop()
            };
            let unsent = settlement.outcome.delivery() == DeliveryCertainty::DefinitelyUnsent;
            let (reported, retry_after) = drained.provider_failure.unzip();
            let capacity = drained.capacity;
            let cause =
                self.record_candidate_failure(stop, reported.as_deref(), drained.error_kind);
            let retryable = stop == StopReason::Error && retryable;
            if retryable {
                // Close before publishing/waiting for a retry, including when
                // cancellation or an exhausted allowance prevents dispatch.
                self.close_unstarted_siblings(turn, &drained.pending)?;
                drained.pending.clear();
            }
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
                RetryProgress::Retry => {
                    partial_retry_used |=
                        drained.replay_unsafe || drained.visible_text || drained.unrun_output;
                    self.mark_interrupted_candidate(
                        turn,
                        generation,
                        drained.message,
                        &drained.message_text,
                    )?;
                    if continuation {
                        self.journal.append(
                            turn,
                            Some(ItemId::new()),
                            Some(generation),
                            EventKind::HostContextAppended {
                                instruction: false,
                                text: crate::state::PROVIDER_INTERRUPTION_NOTICE.into(),
                            },
                        )?;
                        let (history, _) = match self.rebuild_history() {
                            Ok(history) => history,
                            Err(error) => {
                                return self
                                    .refuse(turn, error.to_string(), ExitReason::Provider)
                                    .map(std::ops::ControlFlow::Break);
                            }
                        };
                        candidate_conversation = self.with_system(history);
                        walk.conversation = candidate_conversation.clone();
                    }
                    continue;
                }
                RetryProgress::Cancelled => {
                    return Ok(std::ops::ControlFlow::Break(Generated::Cancelled {
                        cause: self.cancel.cause().unwrap_or(CancelCause::User),
                        pending: Vec::new(),
                    }));
                }
                RetryProgress::Finished => {}
            }
            if matches!(
                stop,
                StopReason::Error | StopReason::Aborted | StopReason::Deferred
            ) && reported.is_none()
                && !unsent
            {
                let opaque = self.mark_interrupted_candidate(
                    turn,
                    generation,
                    drained.message,
                    &drained.message_text,
                )?;
                if drained.message.is_none() || opaque {
                    self.journal.append(
                        turn,
                        Some(ItemId::new()),
                        Some(generation),
                        EventKind::HostContextAppended {
                            instruction: false,
                            text: "Runtime notice: The preceding answer was interrupted by a provider or network failure. It is incomplete; no Ego tool call from that answer was executed.".into(),
                        },
                    )?;
                }
            }
            return Ok(Self::finish_candidate(
                walk,
                generation_id,
                (terminal, stop, drained.pending, drained.error_kind),
                unsent,
            ));
        }
    }

    fn candidate_interruption(
        &self,
        cancelled: bool,
        corrupt: bool,
        pending: &mut Vec<PendingCall>,
    ) -> Option<Generated> {
        if cancelled || self.cancel.is_cancelled() {
            return Some(Generated::Cancelled {
                cause: self.cancel.cause().unwrap_or(CancelCause::User),
                pending: std::mem::take(pending),
            });
        }
        if corrupt {
            return Some(self.guard_failure.clone().map_or(
                Generated::Ended(ExitReason::Provider),
                Generated::GuardFailed,
            ));
        }
        None
    }

    fn finish_candidate(
        mut walk: GenerationWalk,
        generation_id: GenerationId,
        stopped: (EventId, StopReason, Vec<PendingCall>, Option<ErrorKind>),
        unsent: bool,
    ) -> std::ops::ControlFlow<Generated, GenerationWalk> {
        if stopped.1 == StopReason::Error
            && unsent
            && !matches!(
                stopped.3,
                Some(ErrorKind::PolicyRejected | ErrorKind::LocalLimit)
            )
        {
            walk.last_failure = Some(stopped);
            return std::ops::ControlFlow::Continue(walk);
        }

        std::ops::ControlFlow::Break(Generated::Stopped {
            capture: walk.capture,
            generation: generation_id,
            terminal: stopped.0,
            reason: stopped.1,
            pending: stopped.2,
            error_kind: stopped.3,
        })
    }

    async fn prepare_candidate_attempt(
        &mut self,
        turn: TurnId,
        candidate_index: usize,
        candidate: Option<&ModelRef>,
        walk: &mut GenerationWalk,
        conversation: Conversation,
    ) -> Result<std::ops::ControlFlow<Generated, Option<PreparedCandidate>>, StoreError> {
        if self.generation_recovery_expired() {
            return Ok(std::ops::ControlFlow::Break(Generated::Ended(
                ExitReason::Provider,
            )));
        }
        let model_request = match candidate {
            Some(model) => self.main_model_request().with_model(model.clone()),
            None => walk.primary_model.as_ref().map_or_else(
                || self.main_model_request(),
                |model| self.main_model_request().with_model(model.clone()),
            ),
        };
        let profile = match self
            .admit_candidate_profile(turn, candidate_index, candidate, model_request, walk)
            .await?
        {
            std::ops::ControlFlow::Break(ended) => {
                return Ok(std::ops::ControlFlow::Break(ended));
            }
            std::ops::ControlFlow::Continue(Some(profile)) => profile,
            std::ops::ControlFlow::Continue(None) => {
                return Ok(std::ops::ControlFlow::Continue(None));
            }
        };

        let catalogue = walk.catalogue.for_provider(
            profile.generator.supports_web_search(),
            profile
                .generator
                .supports_default_web_search(&profile.request_model),
            profile.capabilities.supports_parallel_tool_calls,
            profile.capabilities.max_tools,
            profile.generator.tool_catalogue_precedes_cached_history(),
        );
        let (request, repaired) = match self.prepare_candidate_request(
            turn,
            candidate,
            &profile,
            walk,
            &catalogue,
            conversation,
        )? {
            std::ops::ControlFlow::Break(ended) => {
                return Ok(std::ops::ControlFlow::Break(ended));
            }
            std::ops::ControlFlow::Continue(Some(request)) => request,
            std::ops::ControlFlow::Continue(None) => {
                walk.last_preflight_exit = ExitReason::Usage;
                return Ok(std::ops::ControlFlow::Continue(None));
            }
        };

        Ok(std::ops::ControlFlow::Continue(Some(PreparedCandidate {
            profile,
            catalogue,
            request,
            conversation: repaired,
        })))
    }

    fn generation_recovery_expired(&self) -> bool {
        self.recovery_deadline
            .is_some_and(|deadline| self.retry_pause.now() >= deadline)
    }

    fn mark_interrupted_candidate(
        &self,
        turn: TurnId,
        generation: EventId,
        message: Option<ItemId>,
        text: &str,
    ) -> Result<bool, StoreError> {
        let native = self.journal.inspect(|state| {
            message.and_then(|id| state.items.get(&id)?.provider_content.clone())
        })?;
        if let Some(item) = message {
            // The live chunk reaches append-only ACP clients; the assembled
            // replacement is the only durable copy (story 842).
            let marker = crate::state::INTERRUPTED_RESPONSE_MARKER;
            self.journal.publish(&PublicEvent::ItemDelta {
                turn,
                item,
                kind: crate::public::ItemKind::AgentMessage,
                text: marker.into(),
            })?;
            self.journal.append(
                turn,
                Some(item),
                Some(generation),
                EventKind::AssistantMessage {
                    text: format!("{text}{marker}"),
                },
            )?;
            if let Some(state) = native.as_ref() {
                // A display replacement clears native state. Restore the exact sealed
                // item; its wire replay needs a separate host-context notice.
                self.journal.append(
                    turn,
                    Some(item),
                    None,
                    EventKind::ProviderContent {
                        state: state.clone(),
                        visible: true,
                    },
                )?;
            }
        }
        Ok(native.is_some())
    }

    fn candidate_retryable(&self, drained: &Drained, partial_retry_used: bool) -> bool {
        // Only an output-free request may be replayed unchanged. Parsed but unrun
        // calls on idle timeout share the single partial-output retry allowance
        // with transient stream continuations; visible output never replays.
        matches!(
            drained.error_kind,
            Some(ErrorKind::Transient | ErrorKind::IdleTimeout)
        ) && !drained.replay_unsafe
            && !drained.visible_text
            && (!drained.unrun_output || !partial_retry_used)
    }

    fn record_candidate_failure(
        &mut self,
        stop: StopReason,
        reported: Option<&str>,
        error_kind: Option<ErrorKind>,
    ) -> String {
        let cause = provider_cause(reported, error_kind);
        self.provider_failure = matches!(
            stop,
            StopReason::Error | StopReason::Aborted | StopReason::Deferred
        )
        .then(|| ProviderFailure {
            cause: cause.clone(),
        });
        cause
    }

    fn observe_candidate_settlement(
        &self,
        turn: TurnId,
        profile: &GenerationProfile,
        settlement: &crate::generator::attempt::Settlement,
        cache_prefix: Option<&crate::generator::attempt::CachePrefix>,
    ) -> Result<(), StoreError> {
        if let UsageReport::Reported(usage) = settlement.outcome.usage() {
            self.journal.append(
                turn,
                None,
                None,
                EventKind::ContextWindowUpdated {
                    used_tokens: usage.total_tokens(),
                    provenance: OccupancyProvenance::GenerationBoundary,
                    // This profile and not the one the caller resolved
                    // before the loop: the candidate walk above can end
                    // on a fallback, and the occupancy below is that
                    // model's, so the ceiling it is a fraction of has
                    // to be that model's too.
                    window: profile.capabilities.max_context_tokens,
                },
            )?;
        }
        if let Some(prefix) = cache_prefix {
            let usage = match (settlement.outcome.stop(), settlement.outcome.usage()) {
                (
                    StopReason::Stop
                    | StopReason::Length
                    | StopReason::ToolUse
                    | StopReason::Continue,
                    UsageReport::Reported(usage),
                ) => Some(usage),
                _ => None,
            };
            self.journal.cache_observed(prefix, usage)?;
        }
        Ok(())
    }

    fn start_candidate_attempt(
        &mut self,
        turn: TurnId,
        profile: &GenerationProfile,
        request: &GenRequest,
        walk: &mut GenerationWalk,
        additional_attempts: u32,
    ) -> Result<std::ops::ControlFlow<Generated, (GenerationAttempt, EventId)>, StoreError> {
        // A forked task child resends this attempt's prefix, so seed it from
        // the state this request was composed from, before admission.
        if request.tools.iter().any(|tool| tool.name == "task") {
            self.fork_seed = Some(Arc::new(ForkSeed {
                state: self.state(),
                prompt_snapshot: self.prompt_snapshot.clone(),
                lineage_root: self.lineage_root,
                ancestor: self.ancestor.clone(),
            }));
        }
        self.generation_runner().select_metering(turn, profile)?;

        let attempt =
            match self.admit_generation_attempt(turn, profile, request, walk.next_attempt)? {
                Ok(attempt) => attempt,
                Err(ended) => return Ok(std::ops::ControlFlow::Break(ended)),
            };
        let reference = attempt.attempt();
        walk.next_attempt = reference.retry();
        let execution_profile = crate::model_catalogue::ExecutionProfile {
            model: profile.identity.clone(),
            effort: profile.thinking,
        };
        self.execution_profile = Some(execution_profile.clone());
        let state = self.state();
        let mut cache = profile.prompt_cache_request(request);
        if self.generation_role == GenerationRole::Main && cache.policy.ttl_seconds.is_none() {
            cache.identity = profile
                .generator
                .cache_request_identity(request, state.cache_lifetime.previous_input_items());
        }
        let generation = self.generation_runner().start(
            turn,
            profile,
            request,
            EventKind::GenerationStarted {
                profile: Some(execution_profile),
                attempt: reference,
                role: self.generation_role,
                cache: Some(cache),
                snapshot: (state.prompt_snapshot.as_ref() != Some(&self.prompt_snapshot))
                    .then(|| self.prompt_snapshot.clone()),
            },
        )?;
        self.last_request = Some(request.clone());
        self.live_request
            .set(request, turn, profile.generator.allows_side_questions());
        if additional_attempts > 0 {
            self.journal.publish(&PublicEvent::ProviderRetrying {
                turn,
                attempt: additional_attempts,
            })?;
        }
        Ok(std::ops::ControlFlow::Continue((attempt, generation)))
    }

    pub(super) async fn retry_generation(
        &mut self,
        turn: TurnId,
        retryable: bool,
        retry_after: Option<Duration>,
        capacity: bool,
        additional_attempts: &mut u32,
        cause: String,
    ) -> Result<RetryProgress, StoreError> {
        if retryable && self.recovery_deadline.is_none() {
            self.recovery_deadline = self
                .provider_recovery
                .and_then(|horizon| self.retry_pause.now().checked_add(horizon));
        }
        let recovery_remaining = self
            .recovery_deadline
            .map(|deadline| deadline.saturating_duration_since(self.retry_pause.now()));
        if retryable
            && recovery_remaining.map_or(*additional_attempts < self.config.retry, |remaining| {
                !remaining.is_zero()
            })
            && let Some(delay) = if capacity {
                capacity_retry_delay(
                    additional_attempts.saturating_add(1),
                    retry_after,
                    recovery_remaining.is_none(),
                )
            } else if recovery_remaining.is_some() && retry_after.is_some() {
                retry_after
            } else {
                retry_delay_with_jitter(
                    additional_attempts.saturating_add(1),
                    retry_after,
                    self.retry_pause.jitter_basis_points(),
                )
            }
        {
            let delay = recovery_remaining.map_or(delay, |remaining| delay.min(remaining));
            *additional_attempts = additional_attempts.saturating_add(1);
            self.journal.publish(&PublicEvent::ProviderRetry {
                turn,
                attempt: *additional_attempts,
                limit: self.config.retry,
                delay_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                kind: ErrorKind::Transient,
                capacity,
                cause,
                recovery_remaining_ms: recovery_remaining
                    .map(|remaining| u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX)),
            })?;
            let pause = self.retry_pause.pause(delay);
            match await_controlled(
                &self.journal,
                &self.cancel,
                &mut self.control,
                turn,
                pause,
                InterruptDisposition::RetryWait,
                None,
            )
            .await
            {
                Controlled::Completed(()) | Controlled::Interrupted
                    if !self.cancel.is_cancelled() =>
                {
                    if self
                        .recovery_deadline
                        .is_none_or(|deadline| self.retry_pause.now() < deadline)
                    {
                        return Ok(RetryProgress::Retry);
                    }
                }
                Controlled::Completed(()) | Controlled::Interrupted => {
                    return Ok(RetryProgress::Cancelled);
                }
                Controlled::Failed(cause) => return Err(cause),
            }
        }
        Ok(RetryProgress::Finished)
    }

    pub(super) fn record_generation_settlement(
        &self,
        turn: TurnId,
        profile: &GenerationProfile,
        reference: AttemptRef,
        settlement: &crate::generator::attempt::Settlement,
        accounting_booked: bool,
    ) -> Result<EventId, StoreError> {
        let quote = profile.rates.as_ref().map(|rates| &rates.quote);
        if !accounting_booked {
            self.journal.append(
                turn,
                None,
                None,
                EventKind::UsageUpdated {
                    usage: Usage::IDENTITY,
                    cost_delta: settled_cost_for_delivery(
                        &profile.metering,
                        quote,
                        UsageReport::Missing,
                        None,
                        self.settlement_currency,
                        settlement.outcome.delivery(),
                    ),
                    attempt: reference,
                },
            )?;
        }
        if !settlement.reconciled.exact {
            self.journal.cost_anomaly(
                turn,
                &profile.identity.0,
                settlement.reconciled.charged,
                profile.pricing_unavailable,
            )?;
        }
        let terminal = self.journal.append(
            turn,
            None,
            None,
            EventKind::AttemptSettled {
                attempt: settlement.attempt,
                outcome: settlement.outcome,
            },
        )?;
        Ok(terminal)
    }
}

/// One admitted candidate request and its repaired conversation.
struct PreparedCandidate {
    profile: GenerationProfile,
    catalogue: GenerationToolCatalogue,
    request: GenRequest,
    conversation: Conversation,
}
