//! Shared ACP prompt validation, admission, execution and settlement.
use super::*;
use agent_client_protocol_schema::v2;

#[allow(clippy::too_many_arguments)]
pub(crate) fn prompt_handler<S, E, C, I>(
    sessions: Sessions,
    unadmitted: UnadmittedSessions,
    controller: Arc<RunController<S, E, C, I>>,
    spawner: Arc<dyn ExecutionSpawner>,
    ids: Arc<dyn IdSource>,
    bindings_builder: Arc<dyn RunBindingsBuilder>,
    client_capabilities: Arc<Mutex<ClientInit>>,
    controls: Option<Arc<dyn SessionControls>>,
    confinement: Option<Arc<dyn SessionConfinementAdmission>>,
    trust: Option<Arc<dyn SessionTrustAdmission>>,
    lifecycle: Option<Arc<dyn LifecycleOperations>>,
    follows_transitions: bool,
) -> PromptHandler
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    Arc::new(
        move |request: v1::PromptRequest, responder: PromptReply, cx: ConnectionTo<Client>| {
            let sessions = sessions.clone();
            let unadmitted = unadmitted.clone();
            let controller = Arc::clone(&controller);
            let spawner = Arc::clone(&spawner);
            let ids = Arc::clone(&ids);
            let bindings_builder = Arc::clone(&bindings_builder);
            let client_capabilities = Arc::clone(&client_capabilities);
            let controls = controls.clone();
            let confinement = confinement.clone();
            let trust = trust.clone();
            let lifecycle = lifecycle.clone();
            Box::pin(async move {
                let id = request.session_id.clone();
                let durable_session = match parse_session(&id) {
                    Ok(named) => sessions.durable(&id, named),
                    // An id that is no ego session id names no session: the
                    // standard answer is -32002 with `data.sessionId`.
                    Err(_) if responder.is_v2() => {
                        return responder.respond_with_error(
                            agent_client_protocol_schema::v2::Error::session_not_found(
                                agent_client_protocol_schema::v2::SessionId::new(id.0.clone()),
                            )
                            .into(),
                        );
                    }
                    Err(_) => return responder.respond_with_error(session_not_open(&id)),
                };
                if let Err(error) = unadmitted.refuse(durable_session) {
                    return responder.respond_with_error(error);
                }
                // A v2 retry this connection already answered gets the same
                // `messageId` and inserts nothing.
                if let PromptReply::V2(reply) = &responder
                    && let Some(message) = reply.known()
                {
                    reply.inserted(&message)?;
                    reply.end_repeat(&sessions);
                    return Ok(());
                }
                // Read the durable run even if a failed load left no local
                // attachment. Retrying an uncertain effect cannot recover it.
                match controller.status_by_session(durable_session).await {
                    Ok(snapshot) if snapshot.status() == RunStatus::Uncertain => {
                        let recovery = format!(
                            "run {} has an uncertain effect; close this session with `session/close` and start a new chat with `session/new`",
                            snapshot.run_id(),
                        );
                        let message = match snapshot.settlement() {
                            Some(settlement) => failure_message(&recovery, settlement),
                            None => recovery,
                        };
                        return responder.respond_with_error(custom(
                            EFFECT_UNCERTAIN,
                            KIND_EFFECT_UNCERTAIN,
                            message,
                            None,
                        ));
                    }
                    Ok(_) | Err(RunError::Store(StoreError::NotFound)) => {}
                    Err(error) => {
                        return responder
                            .respond_with_error(Error::internal_error().data(error.to_string()));
                    }
                }
                // Serialized, so a numeric `41` and a string `"41"` stay
                // two different requests exactly as JSON-RPC says they are.
                let command = responder.command();
                // Derived, not copied: this value is written into the
                // durable run transaction, so serializing the request into
                // it would persist the prompt a second time -- and, once a
                // block can carry image bytes, would write those bytes into
                // the event stream that
                // `docs/decisions/2026-08-29-images-are-session-blobs-
                // before-they-are-wire-parts.md` keeps them out of.
                let digest = match responder.digest(&request) {
                    Ok(digest) => digest,
                    Err(error) => {
                        return responder
                            .respond_with_error(Error::invalid_params().data(error.to_string()));
                    }
                };
                // A v2 idempotency key outlives the connection: after a
                // restart the run's retained receipt is what names the
                // command a retry repeats.
                // The in-memory window answers a repeat without reading the
                // run. A store error is not absence: starting the command
                // again could repeat its effect.
                if let PromptReply::V2(reply) = &responder
                    && reply.key().is_some()
                    && !sessions.has_answered(&id, &command, digest.as_str())
                {
                    match controller.retained_request(durable_session, &digest).await {
                        Ok(Some(known)) => sessions.remember(&id, &command, digest.as_str(), known),
                        Ok(None) => {}
                        Err(error) => {
                            return responder.respond_with_error(Error::internal_error().data(
                                format!(
                                    "the run's retained receipts could not be read for a v2 \
                                     idempotency key: {error}"
                                ),
                            ));
                        }
                    }
                }
                let correlation = match sessions
                    .begin_prompt(
                        &id,
                        ids.as_ref(),
                        &command,
                        digest.as_str(),
                        match &responder {
                            PromptReply::V2(reply) => Some(reply.ticket()),
                            _ => None,
                        },
                    )
                    .await
                {
                    BeginPrompt::Ready(correlation) => correlation,
                    BeginPrompt::Cancelled => {
                        return responder.respond_with_error(Error::request_cancelled());
                    }
                    BeginPrompt::Busy => {
                        return responder.respond_with_error(Error::invalid_request().data(
                                format!(
                                    "session {id} already has a turn running, and this agent runs one turn per session: wait for the prompt in flight to answer before sending the next"
                                ),
                            ));
                    }
                    // v2 names an unopened session, including one whose
                    // resume is still replaying, with the standard -32002.
                    BeginPrompt::Unknown if responder.is_v2() => {
                        return responder.respond_with_error(
                            agent_client_protocol_schema::v2::Error::session_not_found(
                                agent_client_protocol_schema::v2::SessionId::new(id.0.clone()),
                            )
                            .into(),
                        );
                    }
                    BeginPrompt::Unknown => {
                        return responder.respond_with_error(session_not_open(&id));
                    }
                };
                // Recheck after FIFO admission: a preceding turn may have
                // consumed the completion, or cancellation may have stopped it.
                let background =
                    matches!(&responder, PromptReply::V2(reply) if reply.is_background());
                if background {
                    let ready = match sessions.tasks(&id) {
                        Some(tasks) => match controller.session_state(durable_session).await {
                            Ok(state) => tasks.ready(&state),
                            Err(error) => Err(error.to_string()),
                        },
                        None => Ok(false),
                    };
                    let ready =
                        match ready {
                            Ok(ready) => ready,
                            Err(error) => {
                                sessions.refuse(&id, correlation.generation);
                                return responder.respond_with_error(Error::internal_error().data(
                                    format!("background completion admission failed: {error}"),
                                ));
                            }
                        };
                    if !ready {
                        sessions.refuse(&id, correlation.generation);
                        return Ok(());
                    }
                }
                if let Some(lifecycle) = &lifecycle {
                    match lifecycle.hold(durable_session) {
                        Ok(HoldState::Paused) => {
                            sessions.refuse(&id, correlation.generation);
                            return responder.respond_with_error(custom(
                                SESSION_HELD,
                                KIND_SESSION_HELD,
                                format!(
                                    "the session is paused; continue it with '{}'",
                                    ego_acp::ns::RESUME
                                ),
                                None,
                            ));
                        }
                        Ok(_) => {}
                        Err(error) => {
                            sessions.refuse(&id, correlation.generation);
                            return responder.respond_with_error(lifecycle_error(&error));
                        }
                    }
                }
                let prompt = match if background {
                    Ok(RunPrompt::default())
                } else {
                    prompt_content(&request.prompt)
                } {
                    Ok(prompt) => prompt,
                    Err(refusal) => {
                        sessions.refuse(&id, correlation.generation);
                        return responder.respond_with_error(Error::invalid_params().data(refusal));
                    }
                };
                if !prompt.audio().is_empty()
                    && let Some(controls) = &controls
                    && let ego_core::control::AudioInput::Unsupported { model } =
                        controls.audio_input(Some(durable_session))
                {
                    sessions.refuse(&id, correlation.generation);
                    return responder.respond_with_error(Error::invalid_params().data(format!(
                        "model {model} cannot accept audio; select an audio-capable model; audio was not sent"
                    )));
                }
                let client = client_capabilities
                    .lock()
                    .expect("initialize capability lock poisoned")
                    .clone();
                let capabilities = client.capabilities;
                let bindings = session_bindings(
                    bindings_builder.as_ref(),
                    cx.clone(),
                    id.clone(),
                    &client,
                    &correlation.root,
                    correlation.mcp.as_ref(),
                    Arc::clone(&correlation.session_approval),
                );
                let mut bindings = bindings;
                if let PromptReply::V2(reply) = &responder {
                    if let Some(tasks) = sessions.tasks(&id) {
                        bindings = bindings.with_session_tasks(tasks);
                    }
                    if background {
                        bindings = bindings.with_owned_wake();
                    }
                    bindings = reply.bind(
                        bindings,
                        &correlation.root,
                        bindings_builder.rate_limits(),
                        lifecycle.clone(),
                    );
                }
                // A v1 client that did not accept the transition update keeps
                // the typed overflow error and explicit
                // `_it.straus.ego/compact` (#878-830f). v2 reports every compaction as a standard
                // `compaction_update` in the same session, so a v2 run always
                // follows it.
                if responder.is_v2() || (follows_transitions && capabilities.compacted_available())
                {
                    bindings.sink_factory = Arc::new(TransitionSinkFactory {
                        inner: Arc::clone(&bindings.sink_factory),
                        sessions: sessions.clone(),
                        id: id.clone(),
                        generation: correlation.generation,
                    });
                }
                // v1 answers a failed turn with the same `data.kind` a v2
                // turn ends with, and some kinds only the exit reason names.
                let exit: Arc<Mutex<crate::project::TurnExit>> = Arc::default();
                if !responder.is_v2() {
                    bindings.sink_factory = Arc::new(ExitSinkFactory {
                        inner: Arc::clone(&bindings.sink_factory),
                        exit: Arc::clone(&exit),
                    });
                }
                let (ingress, control) = ego_core::turn::interactive_control();
                sessions.install_steering(&id, correlation.generation, ingress);
                let bindings = bindings.with_interactive_control(control);
                // Everything below runs off the event loop. `selected_trust`
                // awaits the host, and an ACP handler that awaits a client
                // round-trip stops the connection from processing messages
                // -- including the very answer it is waiting for. `spawn`
                // is the SDK's documented way out, and the permission seat
                // already reaches the host through it.
                let controller = Arc::clone(&controller);
                let spawner = Arc::clone(&spawner);
                let sessions = sessions.clone();
                let trust = trust.clone();
                let lifecycle = lifecycle.clone();
                let controls = controls.clone();
                let confinement = confinement.clone();
                let connection = cx.clone();
                let generation = correlation.generation;
                cx.spawn(async move {
                        let profile_root = correlation.root.clone();
                        let PromptCorrelation {
                            root,
                            request_id,
                            run,
                            mut withdrawn,
                            ..
                        } = correlation;
                        let command_request = request_id;
                        let first_admission = run.is_none();
                        let outcome = match run {
                            None => {
                                // Closing or cancelling a session is effective
                                // even while its first confinement probe is
                                // still pending. The connection's background
                                // task may finish the probe for later sessions.
                                let initialized = if confinement.is_some() {
                                    // v2 reports the accepted turn now, not
                                    // after the probe: `running` grants no
                                    // authority, the run below still waits.
                                    if let PromptReply::V2(reply) = &responder {
                                        reply.accepted();
                                    }
                                    let measurement = std::pin::pin!(initialize_confinement(
                                        confinement.as_ref(),
                                        durable_session,
                                        &root,
                                    ));
                                    match futures::future::select(&mut withdrawn, measurement).await
                                    {
                                        Either::Left(_) => {
                                            sessions.refuse(&id, generation);
                                            return responder.respond(v1::PromptResponse::new(
                                                v1::StopReason::Cancelled,
                                            ));
                                        }
                                        Either::Right((result, _)) => result,
                                    }
                                } else {
                                    // With no probe to wait for, cancellation must reach the
                                    // admitted run instead of withdrawing the prompt early.
                                    Ok(())
                                };
                                if let Err(error) = initialized {
                                    sessions.refuse(&id, generation);
                                    return responder.respond_with_error(error);
                                }
                                let selections = match selected_confinement(
                                    controls.as_ref(),
                                    confinement.as_ref(),
                                    durable_session,
                                ) {
                                    Ok(selections) => selections,
                                    Err(error) => {
                                        sessions.refuse(&id, generation);
                                        return responder.respond_with_error(error);
                                    }
                                };
                                // Between the confinement pick and the start:
                                // preparation derives the config layers, the
                                // instruction file, the project MCP servers,
                                // the skills and the hooks from this answer,
                                // and none of them can be re-decided once a
                                // run exists.
                                //
                                // Raced against a withdrawal, and the
                                // withdrawal is polled first: a host that took
                                // its prompt back while the question was open
                                // gets no run at all. That is not the same act
                                // as refusing the question, which answers it
                                // and runs bare.
                                let selections = match trust_question(
                                    trust.as_ref(),
                                    capabilities,
                                    &root,
                                ) {
                                    // Nothing is asked, so nothing is waited
                                    // on, and this prompt reaches admission
                                    // exactly as a prompt on a router without
                                    // a trust port does -- including where a
                                    // `session/cancel` lands on it.
                                    TrustChoice::None => selections,
                                    TrustChoice::Remembered(decision) => selections.with_trust(decision),
                                    TrustChoice::Question(request, fingerprint) => {
                                        let answered = {
                                            let question = std::pin::pin!(selected_trust(
                                                request,
                                                AcpQuestionAdapter::live(
                                                    id.clone(),
                                                    capabilities,
                                                    connection.clone(),
                                                ),
                                                selections,
                                                trust.as_ref().expect("question needs trust admission").as_ref(),
                                                &root,
                                                &fingerprint,
                                            ));
                                            match futures::future::select(withdrawn, question)
                                                .await
                                            {
                                                Either::Left(_) => None,
                                                Either::Right((selections, _)) => Some(selections),
                                            }
                                        };
                                        let Some(selections) = answered else {
                                            sessions.refuse(&id, generation);
                                            return responder.respond(v1::PromptResponse::new(
                                                v1::StopReason::Cancelled,
                                            ));
                                        };
                                        selections
                                    }
                                };
                                controller
                                    .start(
                                        StartRequest::new(
                                            durable_session,
                                            root,
                                            request_id,
                                            digest,
                                            selections,
                                            prompt,
                                        ),
                                        bindings,
                                    )
                                    .await
                            }
                            Some((run_id, revision)) => {
                                let cancel = bindings.cancel();
                                let admission = std::pin::pin!(controller.continue_run(
                                    ContinueRequest::new(run_id, request_id, digest, revision, prompt),
                                    bindings,
                                ));
                                match futures::future::select(&mut withdrawn, admission).await {
                                    Either::Right((outcome, _)) => outcome,
                                    Either::Left((_, admission)) => {
                                        cancel.cancel(ego_core::event::domain::CancelCause::User);
                                        let outcome = admission.await;
                                        if outcome.is_err() {
                                            sessions.refuse(&id, generation);
                                            return responder.respond(v1::PromptResponse::new(v1::StopReason::Cancelled));
                                        }
                                        outcome
                                    }
                                }
                            }
                        };
                        let (subscription, execution, withdrawn) = match outcome {
                            Ok(RunCommandOutcome::Admitted(admission)) => {
                                let subscription = admission.subscription();
                                let key = admission.cancel_key().clone();
                                // A cancellation that arrived while this
                                // admission was being written had no key to
                                // name, so it left a flag instead, and this is
                                // the one read that cannot miss it. The
                                // admission itself is never raced --
                                // abandoning a half-written transaction would
                                // leave a run nobody manages.
                                let withdrawn = sessions
                                    .install_admission(
                                        &id,
                                        generation,
                                        admission.run_id(),
                                        admission.revision(),
                                        key.clone(),
                                    )
                                    .then_some(key);
                                if let PromptReply::V2(reply) = &responder {
                                    reply.admitted();
                                }
                                (subscription, Some(admission.into_execution()), withdrawn)
                            }
                            Ok(RunCommandOutcome::Replayed(observation)) => {
                                if let PromptReply::V2(reply) = &responder {
                                    let message = match reply.known() {
                                        Some(message) => message,
                                        None => v2_turn::replayed_message(
                                            lifecycle.as_deref(),
                                            durable_session,
                                            command_request,
                                        ),
                                    };
                                    reply.inserted(&message)?;
                                }
                                (observation.subscription(), None, None)
                            }
                            Err(error) => {
                                sessions.refuse(&id, generation);
                                return responder.respond_with_error(
                                    Error::internal_error().data(error.to_string()),
                                );
                            }
                        };
                        // The execution settles the admitted revision before
                        // it returns, so the awaited subscription can only
                        // report *that* the turn failed. The diagnostic that
                        // names *why* travels beside it and is answered to the
                        // same request.
                        let (diagnostic_tx, diagnostic_rx) = oneshot::channel();
                        let admitted = execution.is_some();
                        // Admission binds the session's account. Replace the setup
                        // offer before generation, not after a long first turn.
                        if first_admission && admitted
                            && let Some(update) = configuration_update(
                                controls.as_ref(),
                                confinement.as_ref(),
                                durable_session,
                            )
                        {
                            let sent = if responder.is_v2() {
                                connection.send_notification(v2::UpdateSessionNotification::new(
                                    v2::SessionId::new(id.0.clone()),
                                    v2::SessionUpdate::ConfigOptionUpdate(
                                        super::handlers::config_option_update_v2(update),
                                    ),
                                ))
                            } else {
                                connection.send_notification(v1::SessionNotification::new(
                                    id.clone(),
                                    v1::SessionUpdate::ConfigOptionUpdate(update),
                                ))
                            };
                            if let Err(error) = sent {
                                // An admitted run still needs execution/settlement.
                                tracing::warn!(%error, "the bound session model offer could not be sent");
                            }
                        }
                        match execution {
                            Some(execution) => {
                                let controller = Arc::clone(&controller);
                                spawner.spawn(Box::pin(async move {
                                    let outcome = controller.execute(execution).await;
                                    if let Err(error) = &outcome {
                                        tracing::warn!(%error, "admitted ACP execution failed");
                                    }
                                    let _ = diagnostic_tx
                                        .send(outcome.err().map(|error| error.to_string()));
                                }));
                            }
                            // A replay explains nothing new, so the sender is
                            // dropped rather than held: a receiver still
                            // waiting on a message nobody will send would
                            // never answer the request at all.
                            None => drop(diagnostic_tx),
                        }
                        // After the execution is under way, and deliberately:
                        // the run was admitted, so it cancels the way every
                        // other admitted run does -- asked to stop at its next
                        // boundary. Applying it ahead of the execution would
                        // instead leave an admitted run that never started,
                        // which is a third state neither the controller nor a
                        // host has a word for.
                        if let Some(key) = withdrawn
                            && let Err(error) = controller.cancel_admitted(&key).await
                        {
                            tracing::warn!(
                                %error,
                                "an ACP cancellation received during admission could not be applied"
                            );
                        }
                        let snapshot = subscription.await;
                        // An uncertain run stays on the source, where the next
                        // prompt's guard reads it. The successor inherits the
                        // source's profile seeds before the next prompt can reach it.
                        let mut successor = sessions
                            .take_compaction(&id, generation)
                            .filter(|_| snapshot.status() != RunStatus::Uncertain);
                        if let (Some(target), Some(lifecycle)) = (successor, &lifecycle)
                            && let Err(error) = restore_session_profiles(
                                controller.as_ref(),
                                lifecycle.as_ref(),
                                confinement.as_ref(),
                                durable_session,
                                target,
                                &profile_root,
                            )
                            .await
                        {
                            tracing::warn!(?error, "the compaction successor did not receive the session profiles; the session id stays on the source");
                            successor = None;
                        }
                        let cancel_requested = sessions.finish(&id, generation, &snapshot, successor);
                        let responder = match responder {
                            PromptReply::V2(reply) => {
                            // A replay starts no turn, and the turn it repeats is over.
                            if !admitted {
                                reply.end_repeat(&sessions);
                                return Ok(());
                            }
                            let message = match prompt_result(&snapshot) {
                                Ok(_) => String::new(),
                                Err(message) => match diagnostic_rx.await.ok().flatten() {
                                    Some(diagnostic) => format!("{message}: {diagnostic}"),
                                    None => message,
                                },
                            };
                            // The id the replay derives for a command that
                            // journaled no prompt of its own.
                            let fallback = command_request.uuid().to_string();
                            return reply.settle(&snapshot, &fallback, cancel_requested, &message);
                            }
                            other => other,
                        };
                        if let Some(lifecycle) = &lifecycle {
                            match lifecycle.meta(successor.unwrap_or(durable_session)) {
                                Ok(meta) if meta.summary.is_some() => {
                                    if let Err(error) = emit_info(&connection, &id, &meta, Some(lifecycle.as_ref())) {
                                        tracing::warn!(%error, "ACP session info update could not be delivered");
                                    }
                                }
                                Ok(_) => {}
                                Err(error) => tracing::warn!(%error, "ACP session metadata could not be read after prompt"),
                            }
                        }
                        if cancel_requested && matches!(snapshot.settlement(), Some(RunSettlement::PermissionRequired { .. })) {
                            return responder.respond(v1::PromptResponse::new(v1::StopReason::Cancelled));
                        }
                        match prompt_result(&snapshot) {
                            Ok(stop_reason) => {
                                responder.respond(v1::PromptResponse::new(stop_reason))
                            }
                            Err(message) => {
                                let diagnostic = diagnostic_rx.await.ok().flatten();
                                if matches!(snapshot.settlement(), Some(RunSettlement::Paused)) {
                                    responder.respond_with_error(custom(
                                        SESSION_HELD,
                                        KIND_SESSION_HELD,
                                        message,
                                        diagnostic.map(|diagnostic| diagnostic.to_string()),
                                    ))
                                } else {
                                    let exit = exit.lock().expect("v1 exit reason lock poisoned").clone();
                                    let kind = crate::project::failure_kind(snapshot.settlement(), exit.reason)
                                        .unwrap_or("internal");
                                    responder.respond_with_error(
                                        agent_client_protocol::Error::new(TURN_FAILED, message)
                                            .data(crate::project::failure_data(kind, &exit, diagnostic)),
                                    )
                                }
                            }
                        }
                    })?;
                Ok(())
            })
        },
    )
}

/// Records the last turn's exit reason for a v1 prompt's failure kind.
struct ExitSinkFactory {
    inner: Arc<dyn EventSinkFactory>,
    exit: Arc<Mutex<crate::project::TurnExit>>,
}

impl EventSinkFactory for ExitSinkFactory {
    fn create(&self, capabilities: &ModelCapabilities) -> Arc<dyn EventSink> {
        Arc::new(ExitSink {
            inner: self.inner.create(capabilities),
            exit: Arc::clone(&self.exit),
        })
    }

    fn execution_policy_notice(&self, message: &str) -> Result<(), String> {
        self.inner.execution_policy_notice(message)
    }

    fn follows_session_transitions(&self) -> bool {
        self.inner.follows_session_transitions()
    }
}

struct ExitSink {
    inner: Arc<dyn EventSink>,
    exit: Arc<Mutex<crate::project::TurnExit>>,
}

impl EventSink for ExitSink {
    fn context_commands(
        &self,
        commands: Vec<ego_core::permit::ToolDescriptor>,
        state: &ego_core::state::SessionState,
    ) {
        self.inner.context_commands(commands, state);
    }

    fn publish(
        &self,
        event: &ego_core::public::PublicEvent,
        state: &ego_core::state::SessionState,
    ) {
        self.exit
            .lock()
            .expect("v1 exit reason lock poisoned")
            .observe(event);
        self.inner.publish(event, state);
    }

    fn wants_exec_progress(&self) -> bool {
        self.inner.wants_exec_progress()
    }

    fn exec_progress(&self, item: ItemId, elapsed: std::time::Duration, output: &[u8]) {
        self.inner.exec_progress(item, elapsed, output);
    }

    fn cache_observed(
        &self,
        prefix: &ego_core::generator::attempt::CachePrefix,
        usage: Option<ego_core::state::Usage>,
    ) {
        self.inner.cache_observed(prefix, usage);
    }
}

/// Follows an in-process compaction: the client's session id drives the successor.
struct TransitionSinkFactory {
    inner: Arc<dyn EventSinkFactory>,
    sessions: Sessions,
    id: v1::SessionId,
    generation: RegistrationGeneration,
}

impl EventSinkFactory for TransitionSinkFactory {
    fn create(&self, capabilities: &ModelCapabilities) -> Arc<dyn EventSink> {
        Arc::new(TransitionSink {
            inner: self.inner.create(capabilities),
            sessions: self.sessions.clone(),
            id: self.id.clone(),
            generation: self.generation,
        })
    }

    fn execution_policy_notice(&self, message: &str) -> Result<(), String> {
        self.inner.execution_policy_notice(message)
    }

    fn follows_session_transitions(&self) -> bool {
        true
    }
}

struct TransitionSink {
    inner: Arc<dyn EventSink>,
    sessions: Sessions,
    id: v1::SessionId,
    generation: RegistrationGeneration,
}

impl EventSink for TransitionSink {
    fn context_commands(
        &self,
        commands: Vec<ego_core::permit::ToolDescriptor>,
        state: &ego_core::state::SessionState,
    ) {
        self.inner.context_commands(commands, state);
    }

    fn publish(
        &self,
        event: &ego_core::public::PublicEvent,
        state: &ego_core::state::SessionState,
    ) {
        if let ego_core::public::PublicEvent::SessionCompacted { target, .. } = event {
            self.sessions.compacted(&self.id, self.generation, *target);
        }
        self.inner.publish(event, state);
    }

    fn compaction_progress(&self, target: SessionId, phase: ego_core::sink::CompactionProgress) {
        self.inner.compaction_progress(target, phase);
    }

    fn cache_observed(
        &self,
        prefix: &ego_core::generator::attempt::CachePrefix,
        usage: Option<ego_core::state::Usage>,
    ) {
        self.inner.cache_observed(prefix, usage);
    }
}
