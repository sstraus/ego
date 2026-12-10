//! Shared controlled and metered judge generation.

use super::*;

/// Session authority borrowed for one opinion. This cannot mint a tool permit
/// or publish a sandbox grant; callers must recheck their own live policy.
pub struct JudgeGeneration<'a, 'session, 'control> {
    pub journal: &'a SharedJournal<'session>,
    pub cancel: &'a CancelToken,
    pub control: &'a mut Option<&'control mut InteractiveControl>,
    pub gate: &'a SharedBudgetGate,
    pub session_id: SessionId,
    pub cache: Option<crate::generator::types::PromptCache>,
    pub invocation: RunInvocationId,
    pub admission: &'a EvidenceAdmissionService,
    pub evidence: &'a dyn EvidenceStore,
}

pub enum JudgeGenerationResult {
    Unavailable,
    Ended(ExitReason),
    Completed {
        decoder: JudgeDecoder,
        attempt: AttemptRef,
    },
}

impl JudgeGeneration<'_, '_, '_> {
    pub async fn run(
        &mut self,
        turn: TurnId,
        profile: &GenerationProfile,
        input: &JudgeInput,
        context: &crate::permit::judge::JudgeTaskContext,
        main: Option<&ModelRef>,
    ) -> Result<JudgeGenerationResult, StoreError> {
        let config = JudgeConfig {
            identity: profile.identity.clone(),
            request_model: profile.request_model.clone(),
            max_output_tokens: profile.output_ceiling(),
        };
        let mut request = input.request_with_context(&config, context, main);
        request.thinking = profile.thinking;
        request.cache.clone_from(&self.cache);

        if !self.admit_request(turn, profile, &request)? {
            return Ok(JudgeGenerationResult::Unavailable);
        }
        let runner = GenerationRunner {
            journal: self.journal,
            gate: self.gate,
            session_id: self.session_id,
            invocation: self.invocation,
            admission: self.admission,
            evidence: self.evidence,
        };
        runner.select_metering(turn, profile)?;
        let quote = profile.rates.as_ref().map(|rates| &rates.quote);
        let attempt =
            match runner.reserve(profile, &request, AttemptRef::first(GenerationId::new())) {
                Ok(attempt) => attempt,
                Err(error) => return Ok(JudgeGenerationResult::Ended(error.exit_reason())),
            };
        let reference = attempt.attempt();
        runner.start(
            turn,
            profile,
            &request,
            EventKind::GenerationStarted {
                profile: None,
                attempt: reference,
                role: GenerationRole::Judge,
                cache: Some(profile.prompt_cache_request(&request)),
                snapshot: None,
            },
        )?;

        let mut stream = profile.generator.generate(request, attempt);
        let JudgeObservation {
            decoder,
            usage,
            provider_cost,
            interrupted,
            mut failure,
        } = self.observe_stream(turn, &mut stream).await;

        if failure.is_none() && (usage.is_some() || provider_cost.is_some()) {
            let observed = usage.unwrap_or(Usage::IDENTITY);
            let cost_delta = settled_cost(
                &profile.metering,
                quote,
                usage.map_or(UsageReport::Missing, UsageReport::Reported),
                provider_cost,
                self.gate
                    .snapshot()
                    .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))?
                    .currency(),
            );
            if let Err(cause) = self.journal.append(
                turn,
                None,
                None,
                EventKind::UsageUpdated {
                    usage: observed,
                    cost_delta,
                    attempt: reference,
                },
            ) {
                failure = Some(cause.into());
            }
        }

        let settlement = match self.gate.settle(stream) {
            Ok(settlement) => settlement,
            Err(denied) => {
                failure.map_or(Ok(()), Err)?;
                tracing::error!(%denied, "the gate refused to settle its judge attempt");
                return Ok(JudgeGenerationResult::Ended(ExitReason::Internal));
            }
        };
        failure.map_or(Ok(()), Err)?;
        if !settlement.reconciled.exact {
            self.journal.cost_anomaly(
                turn,
                &profile.identity.0,
                settlement.reconciled.charged,
                profile.pricing_unavailable,
            )?;
        }
        self.journal.append(
            turn,
            None,
            None,
            EventKind::AttemptSettled {
                attempt: settlement.attempt,
                outcome: settlement.outcome,
            },
        )?;

        let (raw, truncated) = decoder.response_evidence();
        let record = JudgeInputRecord {
            facts: input.facts(&config, context, main).to_string(),
            instructions: Some(input.instructions().to_owned()),
            instructions_sha256: crate::digest::sha256_hex(input.instructions().as_bytes()),
            model: profile.identity.0.clone(),
            task_bytes: context.task.len(),
            agent_reason_bytes: context.agent_reason.len(),
            recent_calls: context.recent_calls.len(),
            roots: context.roots.len(),
        };
        self.journal.append(
            turn,
            None,
            None,
            EventKind::JudgeResponse {
                attempt: reference,
                text: raw.to_owned(),
                truncated,
                input: Some(record),
            },
        )?;

        if interrupted {
            return Ok(JudgeGenerationResult::Ended(ExitReason::Cancelled(
                self.cancel.cause().unwrap_or(CancelCause::User),
            )));
        }

        Ok(JudgeGenerationResult::Completed {
            decoder,
            attempt: reference,
        })
    }
    async fn observe_stream(
        &mut self,
        turn: TurnId,
        stream: &mut AttemptStream,
    ) -> JudgeObservation {
        let mut decoder = JudgeDecoder::new();
        let mut observation =
            GenerationObservation::new(FilterStateScope::Session(GenerationRole::Judge));
        let mut interrupted = false;
        let mut failure = None;
        loop {
            let event = match observation
                .next(self.journal, self.cancel, self.control, turn, stream, None)
                .await
            {
                Controlled::Completed(Some(event)) => event,
                Controlled::Completed(None) => break,
                Controlled::Interrupted => {
                    interrupted = true;
                    break;
                }
                Controlled::Failed(cause) => {
                    failure = Some(cause);
                    break;
                }
            };
            decoder.observe(&event);
        }
        let GenerationObservation {
            usage,
            provider_cost,
            ..
        } = observation;

        JudgeObservation {
            decoder,
            usage,
            provider_cost,
            interrupted,
            failure,
        }
    }

    fn admit_request(
        &self,
        turn: TurnId,
        profile: &GenerationProfile,
        request: &GenRequest,
    ) -> Result<bool, StoreError> {
        if let Err(error) = GenerationRunner::preflight(profile, request, None) {
            self.journal.append(
                turn,
                None,
                None,
                EventKind::Error {
                    message: error.to_string(),
                    kind: ErrorKind::Unclassified,
                },
            )?;
            return Ok(false);
        }
        Ok(true)
    }
}

struct JudgeObservation {
    decoder: JudgeDecoder,
    usage: Option<Usage>,
    provider_cost: Option<Money>,
    interrupted: bool,
    failure: Option<StoreError>,
}
