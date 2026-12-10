use super::*;

impl<'session: 'turn, 'turn> TurnLoop<'session, 'turn> {
    /// Re-present an unsettled foreign round using its durable identity and member outcomes.
    /// The host must restore the captured continuation binding before calling this method.
    #[allow(
        clippy::result_large_err,
        reason = "TurnAbandoned carries the exact durable session state by contract"
    )]
    pub async fn present_foreign_question(
        &mut self,
        question: ItemId,
    ) -> Result<TurnOutcome, TurnAbandoned> {
        let pending = self
            .state()
            .pending_question()
            .filter(|pending| {
                pending.item_id() == question && self.state().settled_question(question).is_none()
            })
            .cloned();
        let Some(pending) = pending else {
            return Err(self.abandon(
                TurnId::new(),
                StoreError::Io(std::io::Error::other("foreign question is not pending")),
            ));
        };
        let turn = pending.turn();
        let QuestionTarget::ForeignContinuation {
            tool_call,
            continuation_id,
        } = pending.target()
        else {
            return Err(self.abandon(
                turn,
                StoreError::Io(std::io::Error::other(
                    "question is not a foreign continuation",
                )),
            ));
        };
        let required = match crate::mcp::ForeignInputRequired::new(
            continuation_id.clone(),
            pending.request().clone(),
        ) {
            Ok(required) => required,
            Err(error) => {
                return Err(self.abandon(turn, StoreError::Io(std::io::Error::other(error))));
            }
        };
        let outcome = match self
            .run_foreign_question(
                turn,
                *tool_call,
                pending.request_event(),
                required,
                Some((question, pending.request_event())),
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(cause) => return Err(self.abandon(turn, cause)),
        };
        let exit_reason = match outcome {
            ToolOutcome::Recorded => return self.resume_turn(turn).await,
            ToolOutcome::QuestionRequired => {
                self.close_control();
                self.refresh_control_status();
                return Ok(TurnOutcome {
                    turn,
                    ok: false,
                    exit_reason: ExitReason::PermissionRequired,
                    denied: None,
                    skill: None,
                    provider_failure: None,
                    guard_failure: None,
                    usage_error: None,
                });
            }
            ToolOutcome::Ended(reason) => {
                if let Err(cause) = self.settle_suspended_batches(Some(turn)) {
                    return Err(self.abandon(turn, cause));
                }
                reason
            }
            _ => unreachable!("foreign presentation records, suspends, or ends"),
        };
        match self
            .finish_turn(turn, DriveOutcome::Ended(exit_reason, None))
            .await
        {
            Ok(outcome) => Ok(outcome),
            Err(cause) => Err(self.abandon(turn, cause)),
        }
    }

    /// Settle one durable pending question and continue its original turn.
    /// No new turn or user prompt is minted.
    #[allow(
        clippy::result_large_err,
        reason = "TurnAbandoned carries the exact durable session state by contract"
    )]
    pub async fn resume_question(
        &mut self,
        question: ItemId,
        answer: QuestionAnswer,
    ) -> Result<TurnOutcome, TurnAbandoned> {
        let pending = self
            .state()
            .pending_question()
            .filter(|pending| pending.item_id() == question)
            .cloned();
        if let Some(pending) = pending {
            let turn = pending.turn();
            let parent = pending.request_event();
            if let QuestionTarget::ForeignContinuation {
                tool_call,
                continuation_id,
            } = pending.target()
            {
                return self
                    .resume_foreign_question(
                        turn,
                        (question, parent),
                        (*tool_call, continuation_id.clone()),
                        pending.request().clone(),
                        answer,
                    )
                    .await;
            }
            let outcome = QuestionOutcome::Answered(answer);
            self.validate_question_outcome(
                turn,
                question,
                parent,
                pending.request(),
                &outcome,
                false,
            )
            .map_err(|cause| self.abandon(turn, cause))?;
            self.settle_question(turn, question, parent, SettlementTarget::ModelTool, outcome)
                .await
                .map_err(|cause| self.abandon(turn, cause))?;
            return self.resume_turn(turn).await;
        }
        let error = self
            .state()
            .resume_question(question, answer)
            .expect_err("no matching pending question");
        let continuation = match error {
            crate::question::QuestionError::AlreadySettled => {
                let continuation = match self.state().complete_settled_question(question) {
                    Ok(continuation) => continuation,
                    Err(error) => {
                        let turn = self
                            .state()
                            .settled_question(question)
                            .map_or_else(TurnId::new, |settled| settled.turn());
                        return Err(self.abandon(
                            turn,
                            StoreError::Io(std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                error,
                            )),
                        ));
                    }
                };
                let parent = self
                    .state()
                    .settled_question(question)
                    .expect("the settlement used for recovery exists")
                    .settlement_event();
                if let Err(cause) = self.complete_model_question(parent, &continuation) {
                    return Err(self.abandon(continuation.turn, cause));
                }
                continuation
            }
            error => {
                return Err(self.abandon(
                    self.state()
                        .pending_question()
                        .map_or_else(TurnId::new, |pending| pending.turn()),
                    StoreError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, error)),
                ));
            }
        };
        self.resume_turn(continuation.turn).await
    }

    #[allow(
        clippy::result_large_err,
        reason = "TurnAbandoned carries the exact durable session state by contract"
    )]
    async fn resume_foreign_question(
        &mut self,
        turn: TurnId,
        (question, parent): (ItemId, EventId),
        (tool_call, continuation_id): (ItemId, String),
        request: crate::question::QuestionRequest,
        answer: QuestionAnswer,
    ) -> Result<TurnOutcome, TurnAbandoned> {
        let outcome = QuestionOutcome::Answered(answer);
        if let Err(cause) =
            self.validate_question_outcome(turn, question, parent, &request, &outcome, false)
        {
            return Err(self.abandon(turn, cause));
        }
        if let Some(settled) = self.state().settled_question(question)
            && settled.outcome() != &outcome
        {
            return Err(self.abandon(
                turn,
                StoreError::Io(std::io::Error::other(
                    "a recorded foreign answer cannot be replaced",
                )),
            ));
        }
        let Some(port) = self.foreign_question_port.as_ref().map(Arc::clone) else {
            let reason = "the captured policy binding for this foreign continuation is unavailable";
            tracing::warn!("foreign question resume has no captured policy binding");
            let driven = match self.refuse_drive(turn, reason.to_owned(), ExitReason::Internal) {
                Ok(driven) => driven,
                Err(cause) => return Err(self.abandon(turn, cause)),
            };
            return match self.finish_turn(turn, driven).await {
                Ok(outcome) => Ok(outcome),
                Err(cause) => Err(self.abandon(turn, cause)),
            };
        };
        let progress = match self
            .settle_question(
                turn,
                question,
                parent,
                SettlementTarget::ForeignContinuation {
                    tool_call,
                    continuation_id,
                    port,
                },
                outcome,
            )
            .await
        {
            Ok(progress) => progress,
            Err(cause) => return Err(self.abandon(turn, cause)),
        };
        match progress {
            QuestionProgress::Declined => unreachable!("an explicit answer cannot be declined"),
            QuestionProgress::Completed => self.resume_turn(turn).await,
            QuestionProgress::Cancelled => {
                let reason =
                    ExitReason::Cancelled(self.cancel.cause().unwrap_or(CancelCause::User));
                self.finish_turn(turn, DriveOutcome::Ended(reason, None))
                    .await
                    .map_err(|cause| self.abandon(turn, cause))
            }
            QuestionProgress::Successor {
                required,
                question,
                request_event,
            } => {
                let outcome = match self
                    .run_foreign_question(
                        turn,
                        tool_call,
                        request_event,
                        *required,
                        Some((question, request_event)),
                    )
                    .await
                {
                    Ok(outcome) => outcome,
                    Err(cause) => return Err(self.abandon(turn, cause)),
                };
                match outcome {
                    ToolOutcome::Recorded => self.resume_turn(turn).await,
                    ToolOutcome::QuestionRequired => {
                        self.close_control();
                        self.refresh_control_status();
                        Ok(TurnOutcome {
                            turn,
                            ok: false,
                            exit_reason: ExitReason::PermissionRequired,
                            denied: None,
                            skill: None,
                            provider_failure: None,
                            guard_failure: None,
                            usage_error: None,
                        })
                    }
                    ToolOutcome::Ended(exit_reason) => {
                        if let Err(cause) = self.settle_suspended_batches(Some(turn)) {
                            return Err(self.abandon(turn, cause));
                        }
                        Ok(TurnOutcome {
                            turn,
                            ok: false,
                            exit_reason,
                            denied: None,
                            skill: None,
                            provider_failure: None,
                            guard_failure: None,
                            usage_error: None,
                        })
                    }
                    ToolOutcome::RootReadmission { .. }
                    | ToolOutcome::Answered { .. }
                    | ToolOutcome::Executed { .. }
                    | ToolOutcome::Refused { .. }
                    | ToolOutcome::Unanswerable { .. }
                    | ToolOutcome::BatchStopped { .. } => unreachable!(
                        "foreign question continuation returns only recorded, pending, or ended"
                    ),
                }
            }
        }
    }

    pub(super) fn release_question_connection(&self) {
        if let Some(generator) = &self.last_generator {
            generator.release_idle_connection(self.session_id);
        }
    }

    pub(super) async fn run_question(
        &mut self,
        turn: TurnId,
        call: &PendingCall,
        request: crate::question::QuestionRequest,
    ) -> Result<ToolOutcome, StoreError> {
        self.release_question_connection();
        let target = QuestionTarget::ModelTool {
            tool_call: call.item,
        };
        let (question, request_event) =
            self.publish_question(turn, call.started, &request, target.clone())?;
        let outcome = match self
            .elicit_question(turn, question, request_event, &request, &target)
            .await?
        {
            Ok(outcome) => outcome,
            Err(reason) => return Ok(ToolOutcome::Ended(reason)),
        };

        if matches!(
            outcome,
            QuestionOutcome::Unavailable | QuestionOutcome::MemberCompleted { .. }
        ) {
            return Ok(ToolOutcome::QuestionRequired);
        }
        if !self.validate_question_outcome(
            turn,
            question,
            request_event,
            &request,
            &outcome,
            true,
        )? {
            return Ok(ToolOutcome::Ended(ExitReason::Internal));
        }
        self.settle_question(
            turn,
            question,
            request_event,
            SettlementTarget::ModelTool,
            outcome,
        )
        .await?;
        Ok(ToolOutcome::Recorded)
    }

    pub(super) async fn run_foreign_question(
        &mut self,
        turn: TurnId,
        tool_call: ItemId,
        parent: EventId,
        required: crate::mcp::ForeignInputRequired,
        mut reopened: Option<(ItemId, EventId)>,
    ) -> Result<ToolOutcome, StoreError> {
        self.release_question_connection();
        let mut parent = parent;
        let mut required = required;
        loop {
            let mut request = required.question_request().clone();
            let continuation_id = required.continuation_id().to_owned();
            let (question, request_event) = if let Some(existing) = reopened.take() {
                existing
            } else {
                self.publish_foreign_question(turn, tool_call, parent, &required)?
            };

            let Some(port) = self.foreign_question_port.as_ref().map(Arc::clone) else {
                return Ok(ToolOutcome::QuestionRequired);
            };
            let target = QuestionTarget::ForeignContinuation {
                tool_call,
                continuation_id: continuation_id.clone(),
            };
            let outcome = loop {
                let outcome = match self
                    .elicit_question(turn, question, request_event, &request, &target)
                    .await?
                {
                    Ok(outcome) => outcome,
                    Err(reason) => return Ok(ToolOutcome::Ended(reason)),
                };
                if let QuestionOutcome::MemberCompleted { key, answer } = outcome {
                    let crate::question::QuestionMode::Round(round) = &mut request.mode else {
                        return Err(StoreError::Io(std::io::Error::other(
                            "member outcome for a non-round question",
                        )));
                    };
                    // Validate before publication; update the host view only after a durable append.
                    let mut updated = round.clone();
                    updated
                        .complete_member(&key, answer.clone())
                        .map_err(|error| StoreError::Io(std::io::Error::other(error)))?;
                    self.journal.append(
                        turn,
                        Some(question),
                        Some(request_event),
                        EventKind::QuestionMemberSettled { key, answer },
                    )?;
                    *round = updated;
                    continue;
                }
                break outcome;
            };
            if outcome == QuestionOutcome::Unavailable {
                return Ok(ToolOutcome::QuestionRequired);
            }
            if !self.validate_question_outcome(
                turn,
                question,
                request_event,
                &request,
                &outcome,
                true,
            )? {
                return Ok(ToolOutcome::Ended(ExitReason::Internal));
            }
            match self
                .settle_question(
                    turn,
                    question,
                    request_event,
                    SettlementTarget::ForeignContinuation {
                        tool_call,
                        continuation_id,
                        port,
                    },
                    outcome,
                )
                .await?
            {
                QuestionProgress::Declined => {
                    return Ok(ToolOutcome::Ended(ExitReason::PermissionRequired));
                }
                QuestionProgress::Completed => return Ok(ToolOutcome::Recorded),
                QuestionProgress::Cancelled => {
                    return Ok(ToolOutcome::Ended(ExitReason::Cancelled(
                        self.cancel.cause().unwrap_or(CancelCause::User),
                    )));
                }
                QuestionProgress::Successor {
                    required: successor,
                    question,
                    request_event,
                } => {
                    required = *successor;
                    parent = request_event;
                    reopened = Some((question, request_event));
                }
            }
        }
    }

    fn publish_foreign_question(
        &mut self,
        turn: TurnId,
        tool_call: ItemId,
        parent: EventId,
        required: &crate::mcp::ForeignInputRequired,
    ) -> Result<(ItemId, EventId), StoreError> {
        self.publish_question(
            turn,
            parent,
            required.question_request(),
            QuestionTarget::ForeignContinuation {
                tool_call,
                continuation_id: required.continuation_id().to_owned(),
            },
        )
    }

    fn publish_question(
        &mut self,
        turn: TurnId,
        parent: EventId,
        request: &crate::question::QuestionRequest,
        target: QuestionTarget,
    ) -> Result<(ItemId, EventId), StoreError> {
        let question = ItemId::new();
        let event = self.journal.append(
            turn,
            Some(question),
            Some(parent),
            EventKind::QuestionRequested {
                request: request.clone(),
                target,
            },
        )?;
        Ok((question, event))
    }

    async fn elicit_question(
        &mut self,
        turn: TurnId,
        question: ItemId,
        request_event: EventId,
        request: &crate::question::QuestionRequest,
        target: &QuestionTarget,
    ) -> Result<Result<QuestionOutcome, ExitReason>, StoreError> {
        let Some(elicitor) = self.elicitor.as_ref().map(Arc::clone) else {
            return Ok(Ok(QuestionOutcome::Unavailable));
        };
        match await_controlled(
            &self.journal,
            &self.cancel,
            &mut self.control,
            turn,
            elicitor.elicit(question, request.clone()),
            InterruptDisposition::Return,
            None,
        )
        .await
        {
            Controlled::Completed(Ok(outcome)) => Ok(Ok(outcome)),
            Controlled::Completed(Err(error)) => {
                self.record_question_error(turn, question, request_event, error)?;
                Ok(Err(ExitReason::Internal))
            }
            Controlled::Interrupted => Ok(match target {
                QuestionTarget::ModelTool { .. } => Err(ExitReason::Cancelled(
                    self.cancel.cause().unwrap_or(CancelCause::User),
                )),
                QuestionTarget::ForeignContinuation { .. } => Ok(QuestionOutcome::Cancelled),
            }),
            Controlled::Failed(cause) => Err(cause),
        }
    }

    fn validate_question_outcome(
        &mut self,
        turn: TurnId,
        question: ItemId,
        request_event: EventId,
        request: &crate::question::QuestionRequest,
        outcome: &QuestionOutcome,
        elicited: bool,
    ) -> Result<bool, StoreError> {
        if let QuestionOutcome::Answered(answer) = outcome
            && let Err(error) = answer.validate_for(request)
        {
            if !elicited {
                return Err(StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    error,
                )));
            }
            self.record_question_error(turn, question, request_event, error)?;
            return Ok(false);
        }
        Ok(true)
    }

    fn record_question_error(
        &mut self,
        turn: TurnId,
        question: ItemId,
        request_event: EventId,
        error: impl std::fmt::Display,
    ) -> Result<(), StoreError> {
        tracing::error!(%error, %question, "question elicitation failed");
        self.journal.append(
            turn,
            None,
            Some(request_event),
            EventKind::Error {
                message: error.to_string(),
                kind: ErrorKind::Unclassified,
            },
        )?;
        Ok(())
    }

    fn record_question_settlement(
        &mut self,
        turn: TurnId,
        question: ItemId,
        request_event: EventId,
        outcome: QuestionOutcome,
    ) -> Result<EventId, StoreError> {
        Ok(self.journal.append(
            turn,
            Some(question),
            Some(request_event),
            EventKind::QuestionSettled { outcome },
        )?)
    }

    fn complete_model_question(
        &mut self,
        parent: EventId,
        continuation: &crate::state::QuestionContinuation,
    ) -> Result<(), StoreError> {
        self.journal.append(
            continuation.turn,
            Some(continuation.tool_call),
            Some(parent),
            EventKind::ToolCallCompleted {
                ok: continuation.ok(),
                result: self.tools.masked_result(continuation.tool_result.clone()),
            },
        )?;
        Ok(())
    }

    async fn settle_question(
        &mut self,
        turn: TurnId,
        question: ItemId,
        request_event: EventId,
        target: SettlementTarget<'turn>,
        outcome: QuestionOutcome,
    ) -> Result<QuestionProgress, StoreError> {
        let SettlementTarget::ForeignContinuation {
            tool_call,
            continuation_id,
            port,
        } = target
        else {
            let settlement =
                self.record_question_settlement(turn, question, request_event, outcome)?;
            let continuation = self
                .state()
                .complete_settled_question(question)
                .expect("a just-persisted valid settlement has a pure continuation");
            self.complete_model_question(settlement, &continuation)?;
            return Ok(QuestionProgress::Completed);
        };
        let QuestionOutcome::Answered(answer) = outcome else {
            port.cancel(&continuation_id)
                .map_err(|error| StoreError::Io(std::io::Error::other(error)))?;
            let cancelled = outcome == QuestionOutcome::Cancelled;
            let settlement =
                self.record_question_settlement(turn, question, request_event, outcome)?;
            self.journal.append(
                turn,
                Some(tool_call),
                Some(settlement),
                EventKind::ToolCallCompleted {
                    ok: false,
                    result: ToolResult::builtin("MCP input request cancelled"),
                },
            )?;
            return Ok(if cancelled {
                QuestionProgress::Cancelled
            } else {
                QuestionProgress::Declined
            });
        };
        let canonical_json = answer.model_text();
        let settlement = if let Some(settled) = self.state().settled_question(question) {
            settled.settlement_event()
        } else {
            self.record_question_settlement(
                turn,
                question,
                request_event,
                QuestionOutcome::Answered(answer),
            )?
        };
        let causality =
            HookCausality::continuation(continuation_id.clone(), turn, tool_call, settlement)
                .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))?;
        let execution = await_controlled(
            &self.journal,
            &self.cancel,
            &mut self.control,
            turn,
            port.resume(&continuation_id, &canonical_json, causality),
            InterruptDisposition::AwaitEffect,
            None,
        )
        .await;
        let execution = match execution {
            Controlled::Completed(Ok(execution)) => execution,
            Controlled::Completed(Err(crate::mcp::ForeignQuestionError::CancelledBeforeClaim)) => {
                return Ok(QuestionProgress::Cancelled);
            }
            Controlled::Completed(Err(crate::mcp::ForeignQuestionError::Failed(error))) => {
                return Err(StoreError::Io(std::io::Error::other(error)));
            }
            Controlled::Interrupted => unreachable!("foreign effect waits are never dropped"),
            Controlled::Failed(cause) => return Err(cause),
        };
        let progress = match execution {
            crate::mcp::ToolExecution::Complete(mut result) => {
                let ok = !result.foreign_tool_error();
                self.tools
                    .finish_result(&mut result, self.invocation, tool_call);
                self.journal.append(
                    turn,
                    Some(tool_call),
                    Some(settlement),
                    EventKind::ToolCallCompleted { ok, result },
                )?;
                QuestionProgress::Completed
            }
            crate::mcp::ToolExecution::InputRequired(required) => {
                let (question, request_event) =
                    self.publish_foreign_question(turn, tool_call, settlement, &required)?;
                QuestionProgress::Successor {
                    required: Box::new(required),
                    question,
                    request_event,
                }
            }
            crate::mcp::ToolExecution::TaskStarted(_) => {
                self.journal.append(
                    turn,
                    Some(tool_call),
                    Some(settlement),
                    EventKind::ToolCallCompleted {
                        ok: false,
                        result: ToolResult::builtin(
                            "an MCP task cannot start from a resumed question in this version",
                        ),
                    },
                )?;
                QuestionProgress::Completed
            }
        };
        port.acknowledge_publication(&continuation_id);
        Ok(progress)
    }
}

enum QuestionProgress {
    Completed,
    Declined,
    Cancelled,
    Successor {
        required: Box<crate::mcp::ForeignInputRequired>,
        question: ItemId,
        request_event: EventId,
    },
}

enum SettlementTarget<'a> {
    ModelTool,
    ForeignContinuation {
        tool_call: ItemId,
        continuation_id: String,
        port: Arc<dyn crate::mcp::ForeignQuestionPort + 'a>,
    },
}
