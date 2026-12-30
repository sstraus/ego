//! Shared request preflight, attempt lifecycle and controlled stream observation.

use super::*;

/// Reviewer filters can capture their own variables, never conversation state.
/// The snapshot lives for one generation and is not written to the session journal.
pub(super) struct IsolatedFilterState {
    session_id: SessionId,
    namespaces: BTreeMap<String, crate::generator::filter_state::FilterVariables>,
}

impl IsolatedFilterState {
    pub(super) fn new() -> Self {
        Self {
            session_id: SessionId::new(),
            namespaces: BTreeMap::new(),
        }
    }

    pub(super) fn exchange(
        &mut self,
        exchange: crate::generator::filter_state::FilterStateExchange,
    ) {
        use crate::generator::filter_state::{FilterStateOperation, FilterStateSnapshot};
        let Some((namespace, operation, reply)) = exchange.take() else {
            return;
        };
        let current = self.namespaces.entry(namespace).or_default();
        let result = match operation {
            FilterStateOperation::Read => Ok(()),
            FilterStateOperation::Save {
                expected_revision,
                writes,
            } => current
                .apply(expected_revision, &writes)
                .map(|next| *current = next),
        };
        let _ = reply.send(result.map(|()| FilterStateSnapshot {
            session_id: self.session_id,
            turn_index: 0,
            state: current.clone(),
        }));
    }
}

pub(super) enum PreflightError {
    Capability(Vec<CapabilityGap>),
    Expressibility(crate::generator::port::RequestExpressibilityError),
}

impl std::fmt::Display for PreflightError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capability(gaps) => f.write_str(
                &gaps
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; "),
            ),
            Self::Expressibility(error) => error.fmt(f),
        }
    }
}

pub(super) enum AttemptError {
    Admission(SharedBudgetError),
    Invalid(crate::budget::BudgetDenied),
}

impl std::fmt::Display for AttemptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Admission(error) => error.fmt(f),
            Self::Invalid(error) => error.fmt(f),
        }
    }
}

impl AttemptError {
    pub(super) fn exit_reason(&self) -> ExitReason {
        match self {
            Self::Admission(SharedBudgetError::Denied(_)) => ExitReason::Budget,
            _ => ExitReason::Internal,
        }
    }
}

/// The session authority used by every generation, irrespective of its decoder.
pub(super) struct GenerationRunner<'a, 'session> {
    pub journal: &'a SharedJournal<'session>,
    pub gate: &'a SharedBudgetGate,
    pub session_id: SessionId,
    pub invocation: RunInvocationId,
    pub admission: &'a EvidenceAdmissionService,
    pub evidence: &'a dyn EvidenceStore,
}

impl GenerationRunner<'_, '_> {
    pub(super) fn preflight(
        profile: &GenerationProfile,
        request: &GenRequest,
        baseline: Option<&crate::generator::capabilities::ModelCapabilities>,
    ) -> Result<(), PreflightError> {
        let gaps = baseline.map_or_else(
            || profile.capabilities.request_gaps(request),
            |baseline| baseline.fallback_gaps(&profile.capabilities, request),
        );
        if !gaps.is_empty() {
            return Err(PreflightError::Capability(gaps));
        }
        profile
            .generator
            .ensure_expressible(request)
            .map_err(PreflightError::Expressibility)
    }

    pub(super) fn select_metering(
        &self,
        turn: TurnId,
        profile: &GenerationProfile,
    ) -> Result<(), StoreError> {
        let budget = self
            .gate
            .snapshot()
            .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))?;
        self.journal.publish(&PublicEvent::metering_selected(
            turn,
            &profile.metering,
            budget.ledger(),
            profile
                .rates
                .as_ref()
                .map_or(&RateSource::None, |rates| &rates.source),
        ))?;
        Ok(())
    }

    pub(super) fn reserve(
        &self,
        profile: &GenerationProfile,
        request: &GenRequest,
        reference: AttemptRef,
    ) -> Result<GenerationAttempt, AttemptError> {
        let quote = profile.rates.as_ref().map(|rates| &rates.quote);
        let admission = self
            .gate
            .admit(&profile.metering, quote, request, &profile.capabilities)
            .map_err(AttemptError::Admission)?;
        GenerationAttempt::from_attempt(
            reference,
            admission,
            &profile.metering,
            quote,
            request,
            &profile.capabilities,
        )
        .map_err(AttemptError::Invalid)
    }

    pub(super) fn start(
        &self,
        turn: TurnId,
        profile: &GenerationProfile,
        request: &GenRequest,
        event: EventKind,
    ) -> Result<EventId, StoreError> {
        let EventKind::GenerationStarted { attempt, role, .. } = &event else {
            unreachable!("generation runner only starts generation events")
        };
        admit_generation_evidence(
            self.session_id,
            self.invocation,
            self.admission,
            self.evidence,
            profile,
            *attempt,
            *role,
            &request.tools,
        )?;
        Ok(self.journal.append(turn, None, None, event)?)
    }
}

impl<'session: 'turn, 'turn> TurnLoop<'session, 'turn> {
    pub(super) fn generation_runner(&self) -> GenerationRunner<'_, 'session> {
        GenerationRunner {
            journal: &self.journal,
            gate: &self.gate,
            session_id: self.session_id,
            invocation: self.invocation,
            admission: self.admission.as_ref(),
            evidence: self.evidence,
        }
    }
}

/// Scope is supplied by the caller, never inferred from its role.
pub(super) enum FilterStateScope {
    Session(GenerationRole),
    Isolated(IsolatedFilterState),
}

pub(super) struct GenerationObservation {
    pub usage: Option<Usage>,
    pub provider_cost: Option<Money>,
    filters: FilterStateScope,
}

impl GenerationObservation {
    pub(super) fn new(filters: FilterStateScope) -> Self {
        Self {
            usage: None,
            provider_cost: None,
            filters,
        }
    }

    /// All consumers share cancellation, deadline, filter exchange and usage
    /// observation. Usage events still reach the decoder at their original
    /// position: drain must book incremental usage before later output events.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn next(
        &mut self,
        journal: &SharedJournal<'_>,
        cancel: &CancelToken,
        control: &mut Option<&mut InteractiveControl>,
        turn: TurnId,
        stream: &mut AttemptStream,
        mut deadline: Option<futures::future::BoxFuture<'static, ()>>,
    ) -> Controlled<Option<AiEvent>> {
        loop {
            let next = async {
                match deadline.as_mut() {
                    Some(deadline) => match select(Box::pin(stream.next()), deadline).await {
                        Either::Left((event, _)) => event,
                        Either::Right(_) => None,
                    },
                    None => stream.next().await,
                }
            };
            let event = match await_controlled(
                journal,
                cancel,
                control,
                turn,
                next,
                InterruptDisposition::Return,
                None,
            )
            .await
            {
                Controlled::Completed(Some(event)) => event,
                other => return other,
            };
            match event {
                AiEvent::FilterState(exchange) => match &mut self.filters {
                    FilterStateScope::Session(role) => {
                        if let Err(error) = journal.filter_state(turn, *role, exchange) {
                            return Controlled::Failed(error);
                        }
                    }
                    FilterStateScope::Isolated(state) => state.exchange(exchange),
                },
                AiEvent::ReasoningDropped { count, reason } => {
                    if let Ok(session) = journal.session_id() {
                        tracing::warn!(%session, count, %reason, "provider removed reasoning blocks");
                    }
                    if let Err(error) = journal.publish(&PublicEvent::ReasoningDropped {
                        turn,
                        count,
                        reason,
                    }) {
                        return Controlled::Failed(error.into());
                    }
                }
                AiEvent::FilterNotice { text } => {
                    if let Err(error) = journal.publish(&PublicEvent::FilterNotice { turn, text }) {
                        return Controlled::Failed(error.into());
                    }
                }
                event => {
                    match &event {
                        AiEvent::Usage(delta) => {
                            let mut total = self.usage.unwrap_or(Usage::IDENTITY);
                            total.add(delta);
                            self.usage = Some(total);
                        }
                        AiEvent::ProviderCost { cost } => self.provider_cost = Some(*cost),
                        _ => {}
                    }
                    return Controlled::Completed(Some(event));
                }
            }
        }
    }
}
