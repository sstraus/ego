use super::*;

impl<'session: 'turn, 'turn> TurnLoop<'session, 'turn> {
    /// Run the one paid, tool-less opinion allowed for this pending call.
    pub(super) async fn judge_pending(
        &mut self,
        policy: &PolicyEngine,
        policy_snapshot: &GenerationPolicySnapshot,
        turn: TurnId,
        pending: &Pending,
    ) -> Result<JudgeRun, StoreError> {
        if policy.mode() != Mode::Auto || pending.request().requires_explicit_answer() {
            return Ok(JudgeRun::Unavailable);
        }
        use crate::permit::analysis::{
            AnalysisOpinion, RiskClass, cache_key_for_context, complete_identity,
        };
        if policy.risk(pending.call()).class == RiskClass::High {
            return Ok(JudgeRun::Unavailable);
        }
        let Some(judge) = self.judge.as_ref() else {
            return Ok(JudgeRun::Unavailable);
        };
        let confinement = judge.confinement.clone();
        let exec_caps = judge.exec_caps;
        let source = Arc::clone(&self.source);
        let profile = match await_controlled(
            &self.journal,
            &self.cancel,
            &mut self.control,
            turn,
            source.resolve(GenerationModelRequest::new(GenerationRole::Judge)),
            InterruptDisposition::Return,
            None,
        )
        .await
        {
            Controlled::Completed(Ok(profile)) => profile,
            Controlled::Completed(Err(error)) => {
                self.journal.append(
                    turn,
                    None,
                    None,
                    EventKind::Error {
                        message: error.message,
                        kind: ErrorKind::Unclassified,
                    },
                )?;
                return Ok(JudgeRun::Unavailable);
            }
            Controlled::Interrupted => {
                return Ok(JudgeRun::Ended(ExitReason::Cancelled(
                    self.cancel.cause().unwrap_or(CancelCause::User),
                )));
            }
            Controlled::Failed(cause) => return Err(cause),
        };
        let config = JudgeConfig {
            identity: profile.identity.clone(),
            request_model: profile.request_model.clone(),
            max_output_tokens: profile.output_ceiling(),
        };
        let context = crate::permit::judge::JudgeTaskContext::from_state(
            &self.state(),
            turn,
            policy.judge_roots(),
        )
        .with_development(policy.judge_workspace(), policy.judge_precedents());
        let cache = self.analysis_cache.clone();
        // Classification already enforced the full policy's roots and denies.
        // Cache only an opinion: the live policy still mints the call-bound permit.
        let analysis_policy =
            match policy_snapshot.analysis_cache_digest(self.tools.mcp_output_root()) {
                Ok(digest) => digest,
                Err(error) => {
                    tracing::warn!(%error, "permission analysis policy could not be encoded");
                    return Ok(JudgeRun::Unavailable);
                }
            };
        let key = cache.as_ref().zip(self.analysis_observation.as_ref()).map(
            |((_, trust), observation)| {
                let mut cache_context = context.clone();
                if let Some(root) = self.tools.mcp_output_root() {
                    // Match analysis_cache_digest: only the session-owned read
                    // pin rotates; keep all execution and disclosure authority.
                    let pin = format!("{} ({:?})", root, crate::permit::RootAccess::Read);
                    cache_context.roots.retain(|root| root != &pin);
                }
                cache_key_for_context(
                    pending.call(),
                    &analysis_policy,
                    observation,
                    *trust,
                    &config,
                    profile.thinking,
                    &cache_context,
                )
            },
        );
        let lease = if let Some(((cache, _), key)) = cache.as_ref().zip(key) {
            match await_controlled(
                &self.journal,
                &self.cancel,
                &mut self.control,
                turn,
                cache.acquire(key),
                InterruptDisposition::Return,
                None,
            )
            .await
            {
                Controlled::Completed(Ok(lease)) => Some(lease),
                Controlled::Completed(Err(message)) => {
                    tracing::warn!(%message, "permission analysis cache unavailable");
                    None
                }
                Controlled::Interrupted => {
                    return Ok(JudgeRun::Ended(ExitReason::Cancelled(
                        self.cancel.cause().unwrap_or(CancelCause::User),
                    )));
                }
                Controlled::Failed(error) => return Err(error),
            }
        } else {
            None
        };
        if let Some(cached) = lease.as_ref().and_then(|lease| {
            Self::cached_judge_opinion(
                lease.as_ref(),
                pending,
                &config,
                key.as_ref().expect("lease has a key"),
            )
        }) {
            return Ok(cached);
        }
        let input = JudgeInput::new(
            pending.call(),
            &confinement,
            exec_caps,
            pending.request().why(),
        );
        let generated = judge::JudgeGeneration {
            cache: crate::generator::types::PromptCache::for_verifier(
                self.session_id,
                profile
                    .capabilities
                    .cache
                    .request_retention(self.config.cache),
                crate::generator::types::VerifierCache::PermissionJudge,
            ),
            journal: &self.journal,
            cancel: &self.cancel,
            control: &mut self.control,
            gate: &self.gate,
            session_id: self.session_id,
            invocation: self.invocation,
            admission: self.admission.as_ref(),
            evidence: self.evidence,
        }
        .run(
            turn,
            &profile,
            &input,
            &context,
            self.main_model_identity.as_ref(),
        )
        .await?;
        let (decoder, reference) = match generated {
            judge::JudgeGenerationResult::Unavailable => return Ok(JudgeRun::Unavailable),
            judge::JudgeGenerationResult::Ended(reason) => return Ok(JudgeRun::Ended(reason)),
            judge::JudgeGenerationResult::Completed { decoder, attempt } => (decoder, attempt),
        };

        let decoded = decoder.finish_valid();
        if let (Ok(outcome), Some(lease)) = (&decoded, &lease) {
            let opinion = match outcome {
                JudgeOutcome::Allow { .. } => AnalysisOpinion::Allow,
                JudgeOutcome::Deny { .. } => AnalysisOpinion::Deny,
                JudgeOutcome::Escalate { .. } => AnalysisOpinion::Escalate,
            };
            if opinion.reusable(complete_identity(pending.call()))
                && let Err(message) = lease.insert(opinion)
            {
                tracing::warn!(%message, "permission analysis cache publication failed");
            }
        }
        let outcome = decoded.unwrap_or_else(|reason| JudgeOutcome::Escalate {
            reason: reason.to_owned(),
        });
        let by = Authority::Judge {
            model: config.identity,
            attempt: reference,
        };
        Ok(JudgeRun::Decided { outcome, by })
    }

    fn cached_judge_opinion(
        lease: &dyn crate::permit::analysis::AnalysisLease,
        pending: &Pending,
        config: &JudgeConfig,
        key: &[u8; 32],
    ) -> Option<JudgeRun> {
        use crate::permit::analysis::{AnalysisOpinion, complete_identity};
        match lease.lookup() {
            Ok(Some(opinion)) if opinion.reusable(complete_identity(pending.call())) => {
                let reason = "reused identity-bound analysis opinion".to_owned();
                let outcome = match opinion {
                    AnalysisOpinion::Allow => JudgeOutcome::Allow { reason },
                    AnalysisOpinion::Deny => JudgeOutcome::Deny { reason },
                    AnalysisOpinion::Escalate => JudgeOutcome::Escalate { reason },
                };
                let analysis = crate::digest::lower_hex(key);
                return Some(JudgeRun::Decided {
                    outcome,
                    by: Authority::CachedJudge {
                        model: config.identity.clone(),
                        analysis,
                    },
                });
            }
            Err(message) => tracing::warn!(%message, "permission analysis cache miss"),
            _ => {}
        }
        None
    }

    /// Offer the owner a Session or Permanent root for a path the boundary
    /// kept the call from. `None` means no seat, no grant, or a denial: the
    /// caller refuses the call as before. A skill maintenance write offers its
    /// whole skills directory; every other path offers itself.
    pub(super) async fn offer_root_grant(
        &mut self,
        policy: &PolicyEngine,
        turn: TurnId,
        call: &PendingCall,
        denial: &crate::permit::PolicyDenied,
    ) -> Result<Option<ToolOutcome>, StoreError> {
        // Only a read-only root refusal explains itself to the owner: the
        // outside-workspace text addresses the model, repeats the path and
        // names remedies the question itself offers.
        let (tool, op, path, reason) = match denial {
            crate::permit::PolicyDenied::OutsideWorkspace { tool, op, path } => {
                (tool, *op, path, None)
            }
            crate::permit::PolicyDenied::ReadOnlyRoot { tool, op, path, .. } => {
                (tool, *op, path, Some(denial.clone()))
            }
            _ => return Ok(None),
        };
        let answered = |ok, text: String| {
            Some(ToolOutcome::Answered {
                ok,
                result: ToolResult::builtin(text),
            })
        };
        let Some(grants) = self.root_grants.as_ref().map(Arc::clone) else {
            return Ok(None);
        };
        if crate::config::Ruleset::is_credential_path(path) {
            return Ok(None);
        }
        let access = match op {
            crate::permit::OpName::Read
            | crate::permit::OpName::List
            | crate::permit::OpName::Search => crate::permit::RootAccess::Read,
            crate::permit::OpName::Write => crate::permit::RootAccess::ReadWrite,
            _ => return Ok(None),
        };
        let offered;
        let path = if op == crate::permit::OpName::Write {
            offered = policy.write_root_offer(path, grants.home().as_ref());
            &offered
        } else {
            path
        };
        let request = RootGrantRequest {
            reason,
            continuation: Some(turn),
            tool: tool.to_owned(),
            operation: op,
            path: path.clone(),
            access,
        };
        self.release_question_connection();
        let choice = await_controlled(
            &self.journal,
            &self.cancel,
            &mut self.control,
            turn,
            grants.ask(self.session_id, call.item, request),
            InterruptDisposition::Return,
            None,
        )
        .await;
        match choice {
            Controlled::Completed(Ok(RootGrantChoice::Session)) => {
                self.permission(
                    turn,
                    call,
                    EventKind::SessionRootGranted {
                        root: crate::permit::ProfileRoot::new(path.clone(), access),
                    },
                )?;
                if self.root_readmission_ready(grants.as_ref()) {
                    return Ok(Some(self.root_readmission_outcome("Session", path, access)));
                }
                return Ok(answered(
                    false,
                    format!(
                        "Session root {} ({}) saved; this turn keeps its current authority. When this turn ends, ego re-admits session {} with the root; retry in the next turn",
                        path,
                        access.as_str(),
                        self.session_id
                    ),
                ));
            }
            Controlled::Completed(Ok(RootGrantChoice::Permanent(receipt))) => {
                let consent = crate::permit::PermanentRootConsent {
                    root: crate::permit::ProfileRoot::new(path.clone(), access),
                    receipt,
                };
                self.permission(
                    turn,
                    call,
                    EventKind::PermanentRootGrantPending {
                        consent: consent.clone(),
                    },
                )?;
                match await_controlled(
                    &self.journal,
                    &self.cancel,
                    &mut self.control,
                    turn,
                    grants.publish(&consent),
                    InterruptDisposition::Return,
                    None,
                )
                .await
                {
                    Controlled::Completed(Ok(())) => {}
                    Controlled::Completed(Err(error)) => {
                        return Ok(answered(
                            false,
                            format!(
                                "Root grant failed: {error}; receipt remains uncommitted; current process is unchanged. {ROOT_DIALOG_UNAVAILABLE}"
                            ),
                        ));
                    }
                    Controlled::Failed(error) => return Err(error),
                    Controlled::Interrupted => {
                        return Ok(answered(
                            false,
                            format!(
                                "Root grant interrupted; receipt remains uncommitted; current process is unchanged. {ROOT_DIALOG_UNAVAILABLE}"
                            ),
                        ));
                    }
                }
                self.permission(turn, call, EventKind::PermanentRootGranted { consent })?;
                if self.root_readmission_ready(grants.as_ref()) {
                    return Ok(Some(self.root_readmission_outcome(
                        "Permanent",
                        path,
                        access,
                    )));
                }
                return Ok(answered(
                    false,
                    format!(
                        "Permanent root {} ({}) saved; this turn keeps its current authority. When this turn ends, ego re-admits session {} with the root; retry in the next turn",
                        path,
                        access.as_str(),
                        self.session_id
                    ),
                ));
            }
            Controlled::Completed(Err(error)) => {
                return Ok(answered(
                    false,
                    format!(
                        "Root grant failed: {error}; current process is unchanged. {ROOT_DIALOG_UNAVAILABLE}"
                    ),
                ));
            }
            Controlled::Failed(error) => return Err(error),
            Controlled::Completed(Ok(RootGrantChoice::Deny)) | Controlled::Interrupted => {}
        }
        Ok(None)
    }

    fn root_readmission_ready(&self, grants: &dyn RootGrantPort) -> bool {
        grants.supports_readmission()
            && self.must_stop().is_none()
            && !self.state().detached_execs.values().any(Option::is_none)
            && self
                .background_task_port
                .as_ref()
                .is_none_or(|port| port.readmission_ready())
    }

    fn root_readmission_outcome(
        &self,
        scope: &str,
        path: &crate::permit::CanonPath,
        access: crate::permit::RootAccess,
    ) -> ToolOutcome {
        ToolOutcome::RootReadmission {
            result: ToolResult::builtin(format!(
                "{scope} root {path} ({}) saved; ego re-admits session {} before the next generation. This call did not run. Issue it again under the refreshed authority; do not repeat completed effects. No new user message is needed.",
                access.as_str(),
                self.session_id,
            ))
            .reissued_after_grant(),
        }
    }

    pub(super) async fn record_human_tool_decision(
        &mut self,
        turn: TurnId,
        call: &PendingCall,
        hook_call: &HookToolCall,
        result: Result<crate::permit::Authorized, PolicyDenied>,
    ) -> Result<std::ops::ControlFlow<ToolOutcome, crate::permit::Authorized>, StoreError> {
        match result {
            Ok(authorized) => {
                self.decided(turn, call, hook_call, true, authorized.by().clone())
                    .await?;
                Ok(std::ops::ControlFlow::Continue(authorized))
            }
            Err(denial) => {
                self.decided(turn, call, hook_call, false, denial.authority())
                    .await?;
                let outcome = match denial {
                    PolicyDenied::Redirected { .. } => ToolOutcome::Answered {
                        ok: false,
                        result: ToolResult::builtin(denial.to_string()),
                    },
                    denial => ToolOutcome::Refused { denial },
                };
                Ok(std::ops::ControlFlow::Break(outcome))
            }
        }
    }

    /// Record the canonical question that was actually presented.
    pub(super) async fn requested(
        &mut self,
        turn: TurnId,
        call: &PendingCall,
        request: &crate::permit::PermissionRequest,
        rule_root: &std::path::Path,
    ) -> Result<bool, StoreError> {
        let request_event = self.permission(
            turn,
            call,
            EventKind::PermissionRequested {
                tool: request.tool().to_string(),
                escalation: request.why().clone(),
            },
        )?;
        Ok(self
            .dispatch_hook(
                HookCausality::event(request_event, turn, None),
                HookEvent::tool_call(
                    HookLifecycle::PermissionRequest,
                    HookSubject::Turn { turn },
                    HookToolCall::new(request.tool(), request.ops(), rule_root),
                ),
            )
            .await)
    }

    /// §7: *every decision is appended, asked or not.*
    ///
    /// So this fires for a call the rules waved through as well as for one
    /// they refused. `PermissionRequested` is appended when mode settlement
    /// raises the canonical question, before either a human answer or the
    /// headless unanswerable result.
    pub(super) async fn decided(
        &mut self,
        turn: TurnId,
        call: &PendingCall,
        hook_call: &HookToolCall,
        allowed: bool,
        by: Authority,
    ) -> Result<(), StoreError> {
        let decision = self.permission(
            turn,
            call,
            EventKind::PermissionDecided {
                allowed: Some(allowed),
                by: Some(by),
                reason: None,
            },
        )?;
        if !allowed {
            let _ = self
                .dispatch_hook(
                    HookCausality::event(decision, turn, None),
                    HookEvent::tool_call(
                        HookLifecycle::PermissionDenied,
                        HookSubject::Turn { turn },
                        hook_call.clone(),
                    ),
                )
                .await;
        }
        Ok(())
    }

    pub(super) async fn judge_decided(
        &mut self,
        turn: TurnId,
        call: &PendingCall,
        hook_call: &HookToolCall,
        outcome: &JudgeOutcome,
        by: Authority,
    ) -> Result<(), StoreError> {
        let allowed = match outcome {
            JudgeOutcome::Allow { .. } => Some(true),
            // A judge deny is advice: the user is asked, so no refusal is
            // recorded and no denial hook fires.
            JudgeOutcome::Deny { .. } | JudgeOutcome::Escalate { .. } => None,
        };
        let reason = outcome.reason().to_owned();
        let decision = self.permission(
            turn,
            call,
            EventKind::PermissionDecided {
                allowed,
                by: Some(by),
                reason: Some(reason),
            },
        )?;
        if allowed == Some(false) {
            let _ = self
                .dispatch_hook(
                    HookCausality::event(decision, turn, None),
                    HookEvent::tool_call(
                        HookLifecycle::PermissionDenied,
                        HookSubject::Turn { turn },
                        hook_call.clone(),
                    ),
                )
                .await;
        }
        Ok(())
    }

    /// One permission event, on an item of its own and caused by the call's
    /// `ToolCallStarted`.
    ///
    /// **Its own item, not the call's.** An item has one kind, and the tool
    /// call already owns `call.item` as `ItemKind::Tool`; projecting a
    /// permission onto it would put two kinds on one id and leave a consumer
    /// unable to say which lifecycle it was watching. The parent link is what
    /// ties the two together, and it is the tie that holds regardless of what
    /// any projection chooses to do with the permission item.
    pub(super) fn permission(
        &mut self,
        turn: TurnId,
        call: &PendingCall,
        kind: EventKind,
    ) -> Result<EventId, StoreError> {
        self.journal
            .append(turn, Some(ItemId::new()), Some(call.started), kind)
            .map_err(Into::into)
    }
}
