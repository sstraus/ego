//! `session/load` and `session/resume`.

use super::*;

mod input;

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    /// v2 `session/resume`.
    ///
    /// With `replayFrom: start` the retained history is replayed and ended by
    /// exactly one `replay_complete`; without it nothing is replayed. Either
    /// way the current `session_info_update` and `state_update` follow any
    /// replay and precede the response. The session is
    /// registered on this connection only after the replay, so a prompt that
    /// arrives before the response names an unopened session (`-32002`).
    pub(super) fn resume_session_v2(
        self: &Arc<Self>,
        request: agent_client_protocol_schema::v2::ResumeSessionRequest,
        responder: Responder<agent_client_protocol_schema::v2::ResumeSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        use agent_client_protocol_schema::v2;
        let backend = Arc::clone(self);
        Box::pin(async move {
            let dispatcher = cx.clone();
            dispatcher.spawn(async move {
                let Some(lifecycle) = &backend.lifecycle else {
                    return responder.respond_with_error(Error::method_not_found());
                };
                let wire = v1::SessionId::new(request.session_id.0.clone());
                // Keep the native owner through fallible attachment preparation.
                let background_tasks = backend.sessions.tasks(&wire).unwrap_or_default();
                let previous_mcp = backend.sessions.mcp(&wire);
                let (prepared, replay, reservation) = match backend
                    .prepare_resume_v2(request, lifecycle.as_ref(), &cx)
                    .await
                {
                    Ok(prepared) => prepared,
                    Err(error) => return responder.respond_with_error(error),
                };
                let PreparedAttachment {
                    named,
                    id,
                    attachment,
                    opened,
                    prompt,
                    ..
                } = prepared;
                let root = &opened.root;
                let client = backend
                    .client_capabilities
                    .lock()
                    .expect("initialize capability lock poisoned")
                    .clone();
                backend.bindings_builder.end_session(&wire);
                let exit = Arc::new(Mutex::new(crate::project::TurnExit::default()));
                let bindings = v2_turn::bind_v2(
                    session_bindings(
                        backend.bindings_builder.as_ref(),
                        cx.clone(),
                        wire.clone(),
                        &client,
                        root,
                        opened.mcp.as_ref(),
                        Arc::clone(&opened.approval),
                    ),
                    &cx,
                    &wire,
                    &backend.v2_turns,
                    &exit,
                    &Arc::default(),
                    root,
                    backend.bindings_builder.rate_limits(),
                    None,
                    Some(Arc::clone(lifecycle)),
                );
                let bindings = bindings.with_session_tasks(Arc::clone(&background_tasks));
                let recovered = match recover_current_run(backend.controller.as_ref(), id, bindings)
                    .await
                {
                    Ok(run) => run,
                    Err(error) => {
                        return responder.respond_with_error(Error::internal_error().data(error));
                    }
                };
                if replay {
                    for update in crate::project::project_replay_v2(
                        &attachment.replay,
                        root.as_path(),
                        client.card_replay,
                    ) {
                        v2_turn::send_update(&cx, &wire, update);
                    }
                    v2_turn::send_update(
                        &cx,
                        &wire,
                        v2::SessionUpdate::ReplayComplete(v2::ReplayComplete::new()),
                    );
                }
                let info = match info_v2(&attachment.meta, named, id, lifecycle.as_ref()) {
                    Ok(info) => info,
                    Err(error) => return responder.respond_with_error(error),
                };
                // Current session info after any replay and before the
                // response, so the client is synchronized when it is answered.
                // It is current state, not replayed history.
                for update in info {
                    v2_turn::send_update(&cx, &wire, update);
                }
                if let (Some(used), Some(size)) = (
                    attachment.context.used_tokens,
                    attachment.context.window.or(attachment.context_window),
                ) {
                    v2_turn::send_update(
                        &cx,
                        &wire,
                        crate::project::usage_snapshot_v2(
                            used,
                            size,
                            attachment.monetary_cost.as_ref(),
                        ),
                    );
                }
                backend.v2_turns.send_state(
                    &cx,
                    &wire,
                    if recovered.active.is_some() {
                        crate::project::running_v2()
                    } else {
                        v2::StateUpdate::Idle(v2::IdleStateUpdate::new())
                    },
                );
                // Keep the requested override after every fallible admission,
                // recovery and projection, just before publishing the registration.
                if let Err(error) = backend.configure_open_prompt(
                    id,
                    prompt,
                    "systemPrompt is not supported by this agent",
                ) {
                    return responder.respond_with_error(error);
                }
                let Some(generation) = opened.open(
                    &backend.sessions,
                    wire.clone(),
                    recovered
                        .run
                        .is_none()
                        .then(|| RequestId::from_uuid(backend.ids.next_uuid())),
                    recovered.run,
                ) else {
                    return responder.respond_with_error(attachment_busy(&wire, true));
                };
                if let Some(mcp) = previous_mcp {
                    mcp.close().await;
                }
                backend
                    .sessions
                    .install_tasks(&wire, generation, Arc::clone(&background_tasks));
                if id != named {
                    backend.sessions.bind_durable(&wire, generation, id);
                }
                let pending = recovered.active.map(|(key, subscription, execution)| {
                    let completion = backend.v2_turns.open_turn(&wire);
                    let (run_id, revision) = recovered.run.expect("active recovery has a run");
                    backend
                        .sessions
                        .install_admission(&wire, generation, run_id, revision, key);
                    (execution, subscription, completion)
                });
                // Release before responding: a prompt sent immediately after
                // resume must see the published registration, not a reservation.
                drop(reservation);
                let delivered = backend.notices.reattach(&wire, cx.clone(), || {
                    let options =
                        config_options(backend.controls.as_ref(), backend.confinement.as_ref(), id)
                            .map(super::controls::config_options_v2)
                            .unwrap_or_default();
                    responder.respond(v2::ResumeSessionResponse::new().config_options(options))
                });
                backend.start_background_work(&wire, &cx)?;
                // A resumed journal can contain work not yet in the live registry.
                // Fresh sessions wait for real completion callbacks instead.
                background_tasks.notify();
                if let Some((execution, subscription, completion)) = pending {
                    let controller = Arc::clone(&backend.controller);
                    backend.spawner.spawn(Box::pin(async move {
                        if let Err(error) = controller.execute(execution).await {
                            tracing::warn!(%error, "reattached ACP execution failed");
                        }
                    }));
                    let watched = backend.sessions.clone();
                    let turns = backend.v2_turns.clone();
                    let connection = cx.clone();
                    backend.spawner.spawn(Box::pin(async move {
                        let snapshot = subscription.await;
                        let cancelled = watched.finish(&wire, generation, &snapshot, None);
                        let exit = exit.lock().expect("v2 exit reason lock poisoned").clone();
                        turns.live(&wire, crate::project::V2Live::end_turn);
                        turns.send_state(
                            &connection,
                            &wire,
                            crate::project::idle_v2(snapshot.settlement(), exit, cancelled, ""),
                        );
                        completion.send_replace(true);
                    }));
                }
                delivered
            })
        })
    }
}
