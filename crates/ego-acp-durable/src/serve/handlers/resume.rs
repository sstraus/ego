//! `session/load` and `session/resume`.

use super::*;

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    pub(super) fn load_session_v1(
        &self,
        request: v1::LoadSessionRequest,
        responder: Responder<v1::LoadSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self {
            controller,
            roots,
            spawner,
            ids,
            bindings_builder,
            mcp_admitter,
            lifecycle,
            controls,
            confinement,
            notices,
            sessions,
            unadmitted,
            client_capabilities,
            prompt_handler,
            ..
        } = self;
        let handler = {
            let lifecycle = lifecycle.clone();
            let sessions = sessions.clone();
            let unadmitted = unadmitted.clone();
            let controller = Arc::clone(controller);
            let roots = Arc::clone(roots);
            let ids = Arc::clone(ids);
            let mcp_admitter = Arc::clone(mcp_admitter);
            let spawner = Arc::clone(spawner);
            let bindings_builder = Arc::clone(bindings_builder);
            let client_capabilities = Arc::clone(client_capabilities);
            let controls = controls.clone();
            let confinement = confinement.clone();
            let notices = notices.clone();
            let prompt_handler = Arc::clone(prompt_handler);
            async move |request: v1::LoadSessionRequest,
                        responder: Responder<v1::LoadSessionResponse>,
                        cx: ConnectionTo<Client>| {
                let lifecycle = lifecycle.clone();
                let sessions = sessions.clone();
                let unadmitted = unadmitted.clone();
                let controller = Arc::clone(&controller);
                let roots = Arc::clone(&roots);
                let ids = Arc::clone(&ids);
                let mcp_admitter = Arc::clone(&mcp_admitter);
                let spawner = Arc::clone(&spawner);
                let bindings_builder = Arc::clone(&bindings_builder);
                let client_capabilities = Arc::clone(&client_capabilities);
                let controls = controls.clone();
                let confinement = confinement.clone();
                let notices = notices.clone();
                let prompt_handler = Arc::clone(&prompt_handler);
                let dispatcher = cx.clone();
                dispatcher.spawn(async move {
                    if !request.additional_directories.is_empty() && confinement.is_none() {
                        return responder.respond_with_error(
                            Error::invalid_params()
                                .data("this agent does not support additionalDirectories"),
                        );
                    }
                    let Some(lifecycle) = &lifecycle else {
                        return responder.respond_with_error(Error::method_not_found());
                    };
                    // An id that is no ego session names a session that does
                    // not exist: the standard `-32002`, not `-32602`.
                    let Ok(id) = parse_session(&request.session_id) else {
                        return responder.respond_with_error(super::session::session_not_found(
                            &request.session_id,
                        ));
                    };
                    if let Err(error) = unadmitted.refuse(id) {
                        return responder.respond_with_error(error);
                    }
                    if sessions.is_busy(&request.session_id) {
                        return responder.respond_with_error(Error::invalid_request().data(
                            format!("session {} already has a turn running", request.session_id),
                        ));
                    }
                    let root = match roots.resolve(&request.cwd) {
                        Ok(root) => root,
                        Err(error) => return responder.respond_with_error(refused_params(error)),
                    };
                    let read_only_dir = match admit_read_directory(
                        confinement.as_ref(),
                        &root,
                        &request.additional_directories,
                    ) {
                        Ok(directory) => directory,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    let attachment = match lifecycle.load(id, root.as_path()).await {
                        Ok(attachment) => attachment,
                        Err(LifecycleError::Deleted) => {
                            return responder.respond_with_error(
                                super::session::session_not_found(&request.session_id),
                            );
                        }
                        Err(error) => return responder.respond_with_error(lifecycle_error(&error)),
                    };
                    let hold = match lifecycle.hold(id) {
                        Ok(hold) => hold,
                        Err(error) => return responder.respond_with_error(lifecycle_error(&error)),
                    };
                    if let Err(error) = restore_session_profiles(
                        controller.as_ref(),
                        lifecycle.as_ref(),
                        confinement.as_ref(),
                        id,
                        id,
                        &root,
                    )
                    .await
                    {
                        return responder.respond_with_error(error);
                    }
                    if let Some(directory) = &read_only_dir
                        && let Some(admission) = &confinement
                        && let Err(error) = admission.configure_read_directory(id, &root, directory)
                    {
                        return responder.respond_with_error(control_error(&error));
                    }

                    if let Err(error) =
                        initialize_confinement(confinement.as_ref(), id, &root).await
                    {
                        return responder.respond_with_error(error);
                    }
                    let mcp = match admit_session_mcp(
                        mcp_admitter.as_ref(),
                        request.mcp_servers,
                        cx.clone(),
                        controls.as_ref(),
                        confinement.as_ref(),
                        id,
                        &root,
                        request.meta.as_ref(),
                    )
                    .await
                    {
                        Ok(mcp) => mcp,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    let client = client_capabilities
                        .lock()
                        .expect("initialize capability lock poisoned")
                        .clone();
                    let session_approval = Arc::new(AtomicBool::new(false));
                    bindings_builder.end_session(&request.session_id);
                    let bindings = session_bindings(
                        bindings_builder.as_ref(),
                        cx.clone(),
                        request.session_id.clone(),
                        &client,
                        &root,
                        mcp.as_ref(),
                        Arc::clone(&session_approval),
                    );
                    let recovered =
                        match recover_current_run(controller.as_ref(), id, bindings).await {
                            Ok(run) => run,
                            Err(error) => {
                                return responder
                                    .respond_with_error(Error::internal_error().data(error));
                            }
                        };
                    let Some(generation) = sessions.open(
                        request.session_id.clone(),
                        root,
                        recovered
                            .run
                            .is_none()
                            .then(|| RequestId::from_uuid(ids.next_uuid())),
                        recovered.run,
                        mcp,
                        session_approval,
                    ) else {
                        return responder.respond_with_error(Error::invalid_request().data(
                            format!("session {} already has a turn running", request.session_id),
                        ));
                    };
                    let pending_execution = if let Some((key, subscription, execution)) =
                        recovered.active
                    {
                        let (run_id, revision) = recovered.run.expect("active recovery has a run");
                        sessions.install_admission(
                            &request.session_id,
                            generation,
                            run_id,
                            revision,
                            key,
                        );
                        Some((execution, subscription))
                    } else {
                        None
                    };
                    // The standard answers a load only once the whole
                    // conversation has been streamed: the client named the
                    // session in its request, so the replay can precede the
                    // response. Everything that can still fail the request is
                    // resolved first, and the snapshot is queued before
                    // execution can publish live updates.
                    let delivered = (|| {
                        let meta = session_meta(
                            hold,
                            attachment.meta.summary.as_deref(),
                            lifecycle
                                .lineage_info(id)
                                .map_err(|error| lifecycle_error(&error))?,
                        );
                        emit_attachment(
                            &cx,
                            &request.session_id,
                            &attachment,
                            client.capabilities.child_activity_available(),
                            Some(lifecycle.as_ref()),
                        )?;
                        responder.respond(
                            v1::LoadSessionResponse::new()
                                .config_options(config_options(
                                    controls.as_ref(),
                                    confinement.as_ref(),
                                    id,
                                ))
                                .meta(meta),
                        )?;
                        notices.register(
                            request.session_id.clone(),
                            cx.clone(),
                            sessions.clone(),
                            Arc::clone(&prompt_handler),
                        );
                        Ok(())
                    })();
                    if let Some((execution, subscription)) = pending_execution {
                        let controller = Arc::clone(&controller);
                        spawner.spawn(Box::pin(async move {
                            if let Err(error) = controller.execute(execution).await {
                                tracing::warn!(%error, "reattached ACP execution failed");
                            }
                        }));
                        let watched = sessions.clone();
                        let watched_id = request.session_id.clone();
                        spawner.spawn(Box::pin(async move {
                            let snapshot = subscription.await;
                            watched.finish(&watched_id, generation, &snapshot, None);
                        }));
                    }
                    delivered
                })
            }
        };
        Box::pin(async move { handler(request, responder, cx).await })
    }

    /// v2 `session/resume`.
    ///
    /// With `replayFrom: start` the retained history is replayed and ended by
    /// exactly one `replay_complete`; without it nothing is replayed. Either
    /// way the current `session_info_update` and `state_update` follow any
    /// replay and precede the response. The session is
    /// registered on this connection only after the replay, so a prompt that
    /// arrives before the response names an unopened session (`-32002`).
    pub(super) fn resume_session_v2_durable(
        &self,
        request: agent_client_protocol_schema::v2::ResumeSessionRequest,
        responder: Responder<agent_client_protocol_schema::v2::ResumeSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        use agent_client_protocol_schema::v2;
        let controller = Arc::clone(&self.controller);
        let roots = Arc::clone(&self.roots);
        let spawner = Arc::clone(&self.spawner);
        let ids = Arc::clone(&self.ids);
        let bindings_builder = Arc::clone(&self.bindings_builder);
        let mcp_admitter = Arc::clone(&self.mcp_admitter);
        let lifecycle = self.lifecycle.clone();
        let controls = self.controls.clone();
        let confinement = self.confinement.clone();
        let sessions = self.sessions.clone();
        let unadmitted = self.unadmitted.clone();
        let client_capabilities = Arc::clone(&self.client_capabilities);
        let turns = self.v2_turns.clone();
        let notices = self.notices.clone();
        Box::pin(async move {
            let dispatcher = cx.clone();
            dispatcher.spawn(async move {
                let Some(lifecycle) = &lifecycle else {
                    return responder.respond_with_error(Error::method_not_found());
                };
                let wire = v1::SessionId::new(request.session_id.0.clone());
                let Ok(named) = parse_session(&wire) else {
                    return responder.respond_with_error(super::session::session_not_found(&wire));
                };
                if let Err(error) = unadmitted.refuse(named) {
                    return responder.respond_with_error(error);
                }
                if let Err(error) = refuse_child_session(controller.as_ref(), named).await {
                    return responder.respond_with_error(error);
                }
                // The wire id names the session the client created; after a
                // compaction the conversation continues in the successor its
                // durable lineage records.
                let id = bound_session(lifecycle.as_ref(), named);
                if sessions.is_busy(&wire) {
                    return responder.respond_with_error(Error::new(
                        SESSION_BUSY,
                        format!("session {wire} already has a turn running on this connection"),
                    ));
                }
                let replay = match &request.replay_from {
                    None => false,
                    Some(v2::ReplayFrom::Start(_)) => true,
                    Some(_) => {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "replayFrom supports only {\"type\":\"start\"}; omit it to resume \
                             without history",
                        ));
                    }
                };
                let session_roots =
                    match session_roots_v2(&request.cwd, &request.additional_directories) {
                        Ok(roots) => roots,
                        Err(error) => return responder.respond_with_error(error),
                    };
                let servers = match mcp_servers_v2(&request.mcp_servers) {
                    Ok(servers) => servers,
                    Err(error) => return responder.respond_with_error(error),
                };
                let prompt = match system_prompt_v2(request.system_prompt.as_ref()) {
                    Ok(prompt) => prompt,
                    Err(error) => return responder.respond_with_error(error),
                };
                if let Some(options) = prompt {
                    let configured = match confinement.as_ref() {
                        Some(admission) => admission
                            .configure_prompt(id, options)
                            .map_err(|error| control_error(&error)),
                        None => Err(Error::invalid_params()
                            .data("systemPrompt is not supported by this agent")),
                    };
                    if let Err(error) = configured {
                        return responder.respond_with_error(error);
                    }
                }
                let root = match roots.resolve(&session_roots[0]) {
                    Ok(root) => root,
                    Err(error) => return responder.respond_with_error(refused_params(error)),
                };
                let read_root =
                    match admit_read_directory(confinement.as_ref(), &root, &session_roots[1..]) {
                        Ok(directory) => directory,
                        Err(error) => return responder.respond_with_error(error),
                    };
                // A session this connection opened has its measurement in
                // flight since `session/new`.
                let held = super::session::holds_session(&sessions, &wire);
                // A registration this connection already holds is replaced;
                // until the replay ends the session is not open here.
                if let Some(mcp) = sessions.close(&wire) {
                    mcp.close().await;
                }
                let attachment = match if replay {
                    lifecycle.load_conversation(id, root.as_path()).await
                } else {
                    lifecycle.resume(id, root.as_path()).await
                } {
                    Ok(attachment) => attachment,
                    Err(LifecycleError::Deleted) => {
                        return responder
                            .respond_with_error(super::session::session_not_found(&wire));
                    }
                    Err(error) => return responder.respond_with_error(lifecycle_error(&error)),
                };
                if let Err(error) = restore_session_profiles(
                    controller.as_ref(),
                    lifecycle.as_ref(),
                    confinement.as_ref(),
                    id,
                    id,
                    &root,
                )
                .await
                {
                    return responder.respond_with_error(error);
                }
                // A changed directory replaces a settled measurement, never a
                // pending one: let the one in flight finish first.
                if held
                    && read_root.is_some()
                    && let Err(error) =
                        initialize_confinement(confinement.as_ref(), id, &root).await
                {
                    return responder.respond_with_error(error);
                }
                if let Some(directory) = &read_root
                    && let Some(admission) = &confinement
                    && let Err(error) = admission.configure_read_directory(id, &root, directory)
                {
                    return responder.respond_with_error(control_error(&error));
                }
                if let Err(error) = initialize_confinement(confinement.as_ref(), id, &root).await {
                    return responder.respond_with_error(error);
                }
                let mcp = match admit_session_mcp(
                    mcp_admitter.as_ref(),
                    servers,
                    cx.clone(),
                    controls.as_ref(),
                    confinement.as_ref(),
                    id,
                    &root,
                    request.meta.as_ref(),
                )
                .await
                {
                    Ok(mcp) => mcp,
                    Err(error) => return responder.respond_with_error(error),
                };
                let client = client_capabilities
                    .lock()
                    .expect("initialize capability lock poisoned")
                    .clone();
                let session_approval = Arc::new(AtomicBool::new(false));
                bindings_builder.end_session(&wire);
                let exit = Arc::new(Mutex::new(None));
                let bindings = v2_turn::bind_v2(
                    session_bindings(
                        bindings_builder.as_ref(),
                        cx.clone(),
                        wire.clone(),
                        &client,
                        &root,
                        mcp.as_ref(),
                        Arc::clone(&session_approval),
                    ),
                    &cx,
                    &wire,
                    &turns,
                    &exit,
                    &root,
                    bindings_builder.rate_limits(),
                    None,
                    Some(Arc::clone(lifecycle)),
                );
                let recovered = match recover_current_run(controller.as_ref(), id, bindings).await {
                    Ok(run) => run,
                    Err(error) => {
                        return responder.respond_with_error(Error::internal_error().data(error));
                    }
                };
                if replay {
                    for update in
                        crate::project::project_replay_v2(&attachment.replay, client.card_replay)
                    {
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
                turns.send_state(
                    &cx,
                    &wire,
                    if recovered.active.is_some() {
                        crate::project::running_v2()
                    } else {
                        v2::StateUpdate::Idle(v2::IdleStateUpdate::new())
                    },
                );
                let Some(generation) = sessions.open(
                    wire.clone(),
                    root,
                    recovered
                        .run
                        .is_none()
                        .then(|| RequestId::from_uuid(ids.next_uuid())),
                    recovered.run,
                    mcp,
                    session_approval,
                ) else {
                    return responder.respond_with_error(Error::new(
                        SESSION_BUSY,
                        format!("session {wire} already has a turn running on this connection"),
                    ));
                };
                if id != named {
                    sessions.bind_durable(&wire, generation, id);
                }
                let pending = recovered.active.map(|(key, subscription, execution)| {
                    let (run_id, revision) = recovered.run.expect("active recovery has a run");
                    sessions.install_admission(&wire, generation, run_id, revision, key);
                    (execution, subscription)
                });
                let options = config_options(controls.as_ref(), confinement.as_ref(), id)
                    .map(super::controls::config_options_v2)
                    .unwrap_or_default();
                let delivered = responder
                    .respond(v2::ResumeSessionResponse::new().config_options(options))
                    .map(|()| notices.register_v2(wire.clone(), cx.clone()));
                if let Some((execution, subscription)) = pending {
                    let controller = Arc::clone(&controller);
                    spawner.spawn(Box::pin(async move {
                        if let Err(error) = controller.execute(execution).await {
                            tracing::warn!(%error, "reattached ACP execution failed");
                        }
                    }));
                    let watched = sessions.clone();
                    let connection = cx.clone();
                    spawner.spawn(Box::pin(async move {
                        let snapshot = subscription.await;
                        let cancelled = watched.finish(&wire, generation, &snapshot, None);
                        let exit = *exit.lock().expect("v2 exit reason lock poisoned");
                        turns.live(&wire, crate::project::V2Live::end_turn);
                        turns.send_state(
                            &connection,
                            &wire,
                            crate::project::idle_v2(snapshot.settlement(), exit, cancelled, ""),
                        );
                    }));
                }
                delivered
            })
        })
    }

    pub(super) fn resume_session_v1(
        &self,
        request: v1::ResumeSessionRequest,
        responder: Responder<v1::ResumeSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self {
            controller,
            roots,
            spawner,
            ids,
            bindings_builder,
            mcp_admitter,
            lifecycle,
            controls,
            confinement,
            notices,
            sessions,
            unadmitted,
            client_capabilities,
            prompt_handler,
            ..
        } = self;
        let handler = {
            let lifecycle = lifecycle.clone();
            let sessions = sessions.clone();
            let unadmitted = unadmitted.clone();
            let controller = Arc::clone(controller);
            let roots = Arc::clone(roots);
            let ids = Arc::clone(ids);
            let mcp_admitter = Arc::clone(mcp_admitter);
            let spawner = Arc::clone(spawner);
            let bindings_builder = Arc::clone(bindings_builder);
            let client_capabilities = Arc::clone(client_capabilities);
            let controls = controls.clone();
            let confinement = confinement.clone();
            let notices = notices.clone();
            let prompt_handler = Arc::clone(prompt_handler);
            async move |request: v1::ResumeSessionRequest,
                        responder: Responder<v1::ResumeSessionResponse>,
                        cx: ConnectionTo<Client>| {
                let lifecycle = lifecycle.clone();
                let sessions = sessions.clone();
                let unadmitted = unadmitted.clone();
                let controller = Arc::clone(&controller);
                let roots = Arc::clone(&roots);
                let ids = Arc::clone(&ids);
                let mcp_admitter = Arc::clone(&mcp_admitter);
                let spawner = Arc::clone(&spawner);
                let bindings_builder = Arc::clone(&bindings_builder);
                let client_capabilities = Arc::clone(&client_capabilities);
                let controls = controls.clone();
                let confinement = confinement.clone();
                let notices = notices.clone();
                let prompt_handler = Arc::clone(&prompt_handler);
                let dispatcher = cx.clone();
                dispatcher.spawn(async move {
                    if !request.additional_directories.is_empty() && confinement.is_none() {
                        return responder.respond_with_error(
                            Error::invalid_params()
                                .data("this agent does not support additionalDirectories"),
                        );
                    }
                    let Some(lifecycle) = &lifecycle else {
                        return responder.respond_with_error(Error::method_not_found());
                    };
                    let Ok(id) = parse_session(&request.session_id) else {
                        return responder.respond_with_error(super::session::session_not_found(
                            &request.session_id,
                        ));
                    };
                    if let Err(error) = unadmitted.refuse(id) {
                        return responder.respond_with_error(error);
                    }
                    if sessions.is_busy(&request.session_id) {
                        return responder.respond_with_error(Error::invalid_request().data(
                            format!("session {} already has a turn running", request.session_id),
                        ));
                    }
                    let root = match roots.resolve(&request.cwd) {
                        Ok(root) => root,
                        Err(error) => return responder.respond_with_error(refused_params(error)),
                    };
                    let read_only_dir = match admit_read_directory(
                        confinement.as_ref(),
                        &root,
                        &request.additional_directories,
                    ) {
                        Ok(directory) => directory,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    let attachment = match lifecycle.resume(id, root.as_path()).await {
                        Ok(attachment) => attachment,
                        Err(LifecycleError::Deleted) => {
                            return responder.respond_with_error(
                                super::session::session_not_found(&request.session_id),
                            );
                        }
                        Err(error) => return responder.respond_with_error(lifecycle_error(&error)),
                    };
                    if let Err(error) = restore_session_profiles(
                        controller.as_ref(),
                        lifecycle.as_ref(),
                        confinement.as_ref(),
                        id,
                        id,
                        &root,
                    )
                    .await
                    {
                        return responder.respond_with_error(error);
                    }
                    if let Some(directory) = &read_only_dir
                        && let Some(admission) = &confinement
                        && let Err(error) = admission.configure_read_directory(id, &root, directory)
                    {
                        return responder.respond_with_error(control_error(&error));
                    }

                    if let Err(error) =
                        initialize_confinement(confinement.as_ref(), id, &root).await
                    {
                        return responder.respond_with_error(error);
                    }
                    let mcp = match admit_session_mcp(
                        mcp_admitter.as_ref(),
                        request.mcp_servers,
                        cx.clone(),
                        controls.as_ref(),
                        confinement.as_ref(),
                        id,
                        &root,
                        request.meta.as_ref(),
                    )
                    .await
                    {
                        Ok(mcp) => mcp,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    let client = client_capabilities
                        .lock()
                        .expect("initialize capability lock poisoned")
                        .clone();
                    let session_approval = Arc::new(AtomicBool::new(false));
                    bindings_builder.end_session(&request.session_id);
                    let bindings = session_bindings(
                        bindings_builder.as_ref(),
                        cx.clone(),
                        request.session_id.clone(),
                        &client,
                        &root,
                        mcp.as_ref(),
                        Arc::clone(&session_approval),
                    );
                    let recovered =
                        match recover_current_run(controller.as_ref(), id, bindings).await {
                            Ok(run) => run,
                            Err(error) => {
                                return responder
                                    .respond_with_error(Error::internal_error().data(error));
                            }
                        };
                    let Some(generation) = sessions.open(
                        request.session_id.clone(),
                        root,
                        recovered
                            .run
                            .is_none()
                            .then(|| RequestId::from_uuid(ids.next_uuid())),
                        recovered.run,
                        mcp,
                        session_approval,
                    ) else {
                        return responder.respond_with_error(Error::invalid_request().data(
                            format!("session {} already has a turn running", request.session_id),
                        ));
                    };
                    let pending_execution = if let Some((key, subscription, execution)) =
                        recovered.active
                    {
                        let (run_id, revision) = recovered.run.expect("active recovery has a run");
                        sessions.install_admission(
                            &request.session_id,
                            generation,
                            run_id,
                            revision,
                            key,
                        );
                        Some((execution, subscription))
                    } else {
                        None
                    };
                    let delivered =
                        responder
                            .respond(v1::ResumeSessionResponse::new().config_options(
                                config_options(controls.as_ref(), confinement.as_ref(), id),
                            ))
                            .and_then(|()| {
                                notices.register(
                                    request.session_id.clone(),
                                    cx.clone(),
                                    sessions.clone(),
                                    Arc::clone(&prompt_handler),
                                );
                                // Queue the snapshot before execution can publish live updates.
                                emit_attachment(
                                    &cx,
                                    &request.session_id,
                                    &attachment,
                                    client.capabilities.child_activity_available(),
                                    Some(lifecycle.as_ref()),
                                )
                            });
                    if let Some((execution, subscription)) = pending_execution {
                        let controller = Arc::clone(&controller);
                        spawner.spawn(Box::pin(async move {
                            if let Err(error) = controller.execute(execution).await {
                                tracing::warn!(%error, "reattached ACP execution failed");
                            }
                        }));
                        let watched = sessions.clone();
                        let watched_id = request.session_id.clone();
                        spawner.spawn(Box::pin(async move {
                            let snapshot = subscription.await;
                            watched.finish(&watched_id, generation, &snapshot, None);
                        }));
                    }
                    delivered
                })
            }
        };
        Box::pin(async move { handler(request, responder, cx).await })
    }
}
