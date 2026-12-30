//! Tool-less generation and response evidence.

use super::*;

/// One tool-less generation owner sharing the enclosing session's journal,
/// evidence admission, invocation, and budget authority.
#[derive(Clone)]
pub struct ToollessGenerationOwner<'session, 'effects> {
    session_id: SessionId,
    journal: SharedJournal<'session>,
    run_evidence: &'session dyn EvidenceStore,
    response_evidence: &'effects dyn crate::store::evidence::EvidenceStore,
    admission: Arc<EvidenceAdmissionService>,
    invocation: RunInvocationId,
    gate: SharedBudgetGate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToollessGenerated {
    raw: Vec<u8>,
    evidence: EvidenceRef,
    delivery: DeliveryCertainty,
    usage: Option<Usage>,
}

impl ToollessGenerated {
    pub fn raw(&self) -> &[u8] {
        &self.raw
    }

    pub fn evidence(&self) -> &EvidenceRef {
        &self.evidence
    }

    pub fn delivery(&self) -> DeliveryCertainty {
        self.delivery
    }

    /// What the provider reported for this generation, when it reported any.
    pub fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToollessGenerationFailure {
    message: String,
    delivery: DeliveryCertainty,
}

impl ToollessGenerationFailure {
    fn new(message: impl Into<String>, delivery: DeliveryCertainty) -> Self {
        Self {
            message: message.into(),
            delivery,
        }
    }

    pub fn delivery(&self) -> DeliveryCertainty {
        self.delivery
    }
}

impl std::fmt::Display for ToollessGenerationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ToollessGenerationFailure {}

impl<'session, 'effects> ToollessGenerationOwner<'session, 'effects> {
    pub fn new(
        session_id: SessionId,
        journal: SharedJournal<'session>,
        run_evidence: &'session dyn EvidenceStore,
        response_evidence: &'effects dyn crate::store::evidence::EvidenceStore,
        admission: Arc<EvidenceAdmissionService>,
        invocation: RunInvocationId,
        gate: SharedBudgetGate,
    ) -> Self {
        Self {
            session_id,
            journal,
            run_evidence,
            response_evidence,
            admission,
            invocation,
            gate,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn generate(
        &self,
        source: Arc<dyn GenerationModelSource>,
        role: GenerationRole,
        turn: TurnId,
        prompt: String,
        input: String,
        model: Option<ModelRef>,
    ) -> Result<ToollessGenerated, ToollessGenerationFailure> {
        self.generate_controlled(
            source,
            role,
            turn,
            prompt,
            input,
            model,
            &CancelToken::new(),
            &mut None,
            None,
            FilterStateScope::Session(role),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn generate_controlled(
        &self,
        source: Arc<dyn GenerationModelSource>,
        role: GenerationRole,
        turn: TurnId,
        prompt: String,
        input: String,
        model: Option<ModelRef>,
        cancel: &CancelToken,
        control: &mut Option<&mut InteractiveControl>,
        output_cap: Option<u64>,
        filters: FilterStateScope,
    ) -> Result<ToollessGenerated, ToollessGenerationFailure> {
        let profile = source
            .resolve(GenerationModelRequest::new(role).with_skill_scope(model, None))
            .await
            .map_err(|error| {
                ToollessGenerationFailure::new(
                    error.to_string(),
                    DeliveryCertainty::DefinitelyUnsent,
                )
            })?;
        let messages = Conversation::new(vec![
            Message::text(Role::System, prompt),
            Message::text(Role::User, input),
        ])
        .map_err(|error| {
            ToollessGenerationFailure::new(error.to_string(), DeliveryCertainty::DefinitelyUnsent)
        })?;
        let request = GenRequest {
            web_search: None,
            cache: None,
            model: profile.request_model.clone(),
            messages,
            tools: Vec::new(),
            thinking: profile.thinking,
            max_output_tokens: output_cap.map_or_else(
                || profile.output_ceiling(),
                |cap| Some(profile.output_ceiling().unwrap_or(cap).min(cap)),
            ),
            parallel_tool_calls: false,
        };
        let (raw, delivery, usage) = self
            .generate_prepared(profile, request, role, turn, cancel, control, filters)
            .await?;
        let mut writer = self
            .response_evidence
            .begin()
            .map_err(|error| ToollessGenerationFailure::new(error.to_string(), delivery))?;
        writer
            .append(&raw)
            .map_err(|error| ToollessGenerationFailure::new(error.to_string(), delivery))?;
        let evidence = writer
            .commit()
            .map_err(|error| ToollessGenerationFailure::new(error.to_string(), delivery))?;
        Ok(ToollessGenerated {
            raw,
            evidence,
            delivery,
            usage,
        })
    }

    /// Admit, run and settle one prepared tool-less request. The caller owns
    /// request construction and any evidence for the text; this owns admission,
    /// journaling and settlement.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn generate_prepared(
        &self,
        profile: GenerationProfile,
        request: GenRequest,
        role: GenerationRole,
        turn: TurnId,
        cancel: &CancelToken,
        control: &mut Option<&mut InteractiveControl>,
        filters: FilterStateScope,
    ) -> Result<(Vec<u8>, DeliveryCertainty, Option<Usage>), ToollessGenerationFailure> {
        let unsent = |error: String| {
            ToollessGenerationFailure::new(error, DeliveryCertainty::DefinitelyUnsent)
        };
        GenerationRunner::preflight(&profile, &request, None)
            .map_err(|error| unsent(error.to_string()))?;
        let runner = GenerationRunner {
            journal: &self.journal,
            gate: &self.gate,
            session_id: self.session_id,
            invocation: self.invocation,
            admission: self.admission.as_ref(),
            evidence: self.run_evidence,
        };
        runner
            .select_metering(turn, &profile)
            .map_err(|error| unsent(error.to_string()))?;
        let quote = profile.rates.as_ref().map(|rates| &rates.quote);
        let attempt = runner
            .reserve(&profile, &request, AttemptRef::first(GenerationId::new()))
            .map_err(|error| unsent(error.to_string()))?;
        let reference = attempt.attempt();
        runner
            .start(
                turn,
                &profile,
                &request,
                EventKind::GenerationStarted {
                    profile: None,
                    attempt: reference,
                    role,
                    cache: Some(profile.prompt_cache_request(&request)),
                    snapshot: None,
                },
            )
            .map_err(|error| unsent(error.to_string()))?;

        let mut stream = profile.generator.generate(request, attempt);
        let mut raw = Vec::new();
        let mut observation = GenerationObservation::new(filters);
        let mut provider_error = None;
        let mut emitted_tool = false;
        loop {
            if cancel.is_cancelled() {
                break;
            }
            let event = match observation
                .next(&self.journal, cancel, control, turn, &mut stream, None)
                .await
            {
                Controlled::Completed(Some(event)) => event,
                Controlled::Completed(None) | Controlled::Interrupted => break,
                Controlled::Failed(error) => {
                    provider_error = Some(error.to_string());
                    break;
                }
            };
            match event {
                AiEvent::ReasoningDropped { .. }
                | AiEvent::FilterNotice { .. }
                | AiEvent::FilterState(_) => {
                    unreachable!("observed by the runner")
                }
                AiEvent::TextDelta { text } => raw.extend_from_slice(text.as_bytes()),
                AiEvent::Usage(_) | AiEvent::ProviderCost { .. } => {}
                AiEvent::ToolCall { .. } | AiEvent::ToolCallRejected { .. } => emitted_tool = true,
                AiEvent::Error { message, .. } => {
                    provider_error.get_or_insert(message);
                }
                AiEvent::ProviderLimits { .. }
                | AiEvent::ProviderContent { .. }
                | AiEvent::ProviderMessage { .. }
                | AiEvent::WebSearch { .. }
                | AiEvent::Citation { .. }
                | AiEvent::TextBlockEnd
                | AiEvent::ReasoningDelta { .. }
                | AiEvent::ReasoningState(_)
                | AiEvent::CacheTransportObserved(_)
                | AiEvent::ExchangeFailed(_)
                | AiEvent::DeliveryObserved(_)
                | AiEvent::ProviderFailure { .. }
                | AiEvent::LocalFailure { .. }
                | AiEvent::Stop(_) => {}
            }
        }
        let GenerationObservation {
            usage,
            provider_cost,
            ..
        } = observation;
        let settlement = self.gate.settle(stream).map_err(|error| {
            ToollessGenerationFailure::new(error.to_string(), DeliveryCertainty::PossiblySent)
        })?;
        let delivery = settlement.outcome.delivery();
        if !settlement.reconciled.exact {
            self.journal
                .cost_anomaly(
                    turn,
                    &profile.identity.0,
                    settlement.reconciled.charged,
                    profile.pricing_unavailable,
                )
                .map_err(|error| ToollessGenerationFailure::new(error.to_string(), delivery))?;
        }
        let observed = usage.unwrap_or(Usage::IDENTITY);
        let cost_delta = settled_cost_for_delivery(
            &profile.metering,
            quote,
            usage.map_or(UsageReport::Missing, UsageReport::Reported),
            provider_cost,
            self.gate
                .snapshot()
                .map_err(|error| ToollessGenerationFailure::new(error.to_string(), delivery))?
                .currency(),
            delivery,
        );
        self.journal
            .append(
                turn,
                None,
                None,
                EventKind::UsageUpdated {
                    usage: observed,
                    cost_delta,
                    attempt: reference,
                },
            )
            .map_err(|error| ToollessGenerationFailure::new(error.to_string(), delivery))?;
        self.journal
            .append(
                turn,
                None,
                None,
                EventKind::AttemptSettled {
                    attempt: settlement.attempt,
                    outcome: settlement.outcome,
                },
            )
            .map_err(|error| ToollessGenerationFailure::new(error.to_string(), delivery))?;
        if cancel.is_cancelled() {
            return Err(ToollessGenerationFailure::new(
                "goal evaluator cancelled",
                delivery,
            ));
        }
        if let Some(error) = provider_error {
            return Err(ToollessGenerationFailure::new(error, delivery));
        }
        if emitted_tool || settlement.outcome.stop() != StopReason::Stop {
            return Err(ToollessGenerationFailure::new(
                "tool-less generation did not settle with a normal stop",
                delivery,
            ));
        }
        Ok((raw, delivery, usage))
    }
}
