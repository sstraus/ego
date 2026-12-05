//! `session/new`, `session/list`, `session/delete` and `session/close`.

use super::controls::{config_option_update_v2, config_options_v2};
use super::lifecycle::SESSION_PAGE_SIZE;
use super::*;

/// Opaque marker of a `session/list` cursor: the id of the last row returned.
const LIST_CURSOR_PREFIX: &str = "u1.";

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    pub(super) fn new_session_v1(
        &self,
        request: v1::NewSessionRequest,
        responder: Responder<v1::NewSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self {
            roots,
            ids,
            mcp_admitter,
            lifecycle,
            controls,
            confinement,
            trust,
            notices,
            sessions,
            unadmitted,
            prompt_handler,
            ..
        } = self;
        let handler = {
            let sessions = sessions.clone();
            let unadmitted = unadmitted.clone();
            let roots = Arc::clone(roots);
            let ids = Arc::clone(ids);
            let mcp_admitter = Arc::clone(mcp_admitter);
            let lifecycle = lifecycle.clone();
            let controls = controls.clone();
            let confinement = confinement.clone();
            let notices = notices.clone();
            let prompt_handler = Arc::clone(prompt_handler);
            let trust = trust.clone();
            async move |request: v1::NewSessionRequest,
                        responder: Responder<v1::NewSessionResponse>,
                        cx: ConnectionTo<Client>| {
                let sessions = sessions.clone();
                let unadmitted = unadmitted.clone();
                let roots = Arc::clone(&roots);
                let ids = Arc::clone(&ids);
                let mcp_admitter = Arc::clone(&mcp_admitter);
                let lifecycle = lifecycle.clone();
                let controls = controls.clone();
                let confinement = confinement.clone();
                let notices = notices.clone();
                let prompt_handler = Arc::clone(&prompt_handler);
                let trust = trust.clone();
                let dispatcher = cx.clone();
                dispatcher.spawn(async move {
                if !request.additional_directories.is_empty() && confinement.is_none() {
                    return responder.respond_with_error(Error::invalid_params().data(
                        "this agent does not support additionalDirectories",
                    ));
                }
                let root = match roots.resolve(&request.cwd) {
                    Ok(root) => root,
                    Err(error) => {
                        return responder.respond_with_error(
                            Error::invalid_params().data(error.to_string()),
                        );
                    }
                };
                let read_only_dir = match admit_read_directory(confinement.as_ref(), &root, &request.additional_directories) {
                    Ok(directory) => directory,
                    Err(error) => return responder.respond_with_error(error),
                };
                if let Err(error) = validate_mcp_servers(&request.mcp_servers) {
                    return responder.respond_with_error(refused_params(error));
                }
                let start_request = RequestId::from_uuid(ids.next_uuid());
                let session = RequestId::session_id(start_request);
                let id = v1::SessionId::new(session.to_string());
                let profiles = match session_profiles(request.meta.as_ref()) {
                    Ok(profiles) => profiles,
                    Err(error) => return responder.respond_with_error(error),
                };
                let prompt_options = match session_prompt(request.meta.as_ref()) {
                    Ok(options) => options,
                    Err(error) => return responder.respond_with_error(error),
                };
                if let Some(options) = prompt_options.clone() {
                    match confinement.as_ref() {
                        Some(admission) => {
                            if let Err(error) = admission.configure_prompt(session, options) {
                                return responder.respond_with_error(control_error(&error));
                            }
                        }
                        None => return responder.respond_with_error(Error::invalid_params().data("session prompt selections are not supported")),
                    }
                }
                let mut creation_profiles = profiles.clone().unwrap_or_default();
                creation_profiles.prompt_options = prompt_options;
                let mut profile_meta = match configure_session_profiles(profiles.as_ref(), confinement.as_ref(), session, &root) {
                    Ok(meta) => meta,
                    Err(error) => return responder.respond_with_error(error),
                };
                if let Some(directory) = &read_only_dir
                    && let Some(admission) = &confinement
                    && let Err(error) = admission.configure_read_directory(session, &root, directory)
                {
                    return responder.respond_with_error(control_error(&error));
                }
                if let Some(directory) = &read_only_dir {
                    let meta = profile_meta.get_or_insert_with(serde_json::Map::new);
                    ego_acp::ns::set(meta, "readOnlyDirectory", serde_json::json!(directory));
                }
                // Hidden before it exists so no list or load can see it
                // between creation and admission.
                let hidden = unadmitted.hold(session);
                if let Some(lifecycle) = &lifecycle
                    && let Err(error) =
                        lifecycle.create_with_id(session, root.as_path().to_path_buf(), creation_profiles)
                {
                    return responder.respond_with_error(lifecycle_error(&error));
                }
                // Supplied servers start processes, which start under the
                // session's measured confinement: measure first, admit
                // after, and take the session back if either refuses so a
                // refused request leaves no empty session behind.
                // Only a server that starts a process needs the measurement
                // before admission; the others keep the deferred offer.
                let admits_mcp = !request.mcp_servers.is_empty();
                let measures_first = spawns_process(&request.mcp_servers);
                let mcp = if admits_mcp {
                    let measured = if measures_first {
                        initialize_confinement(confinement.as_ref(), session, &root).await
                    } else {
                        Ok(())
                    };
                    let admitted = match measured {
                        Ok(()) => admit_session_mcp(
                            mcp_admitter.as_ref(),
                            request.mcp_servers,
                            cx.clone(),
                            controls.as_ref(),
                            confinement.as_ref(),
                            session,
                            &root,
                            request.meta.as_ref(),
                        )
                        .await,
                        Err(error) => Err(error),
                    };
                    match admitted {
                        Ok(mcp) => mcp,
                        Err(error) => {
                            let error = hidden.discard(lifecycle.as_deref(), error).await;
                            return responder.respond_with_error(error);
                        }
                    }
                } else {
                    None
                };
                let pending_measurement = (!measures_first)
                    .then(|| {
                        confinement
                            .as_ref()
                            .map(|admission| admission.initialize(session, root.clone()))
                    })
                    .flatten();
                let attachment_root = root.clone();
                let _ = sessions.open(
                    id.clone(),
                    root,
                    Some(start_request),
                    None,
                    mcp,
                    Arc::new(AtomicBool::new(false)),
                );
                let announcement = if let Some(lifecycle) = &lifecycle {
                    match lifecycle.resume(session, attachment_root.as_path()).await {
                        Ok(attachment) => Some(attachment.meta),
                        Err(error) => {
                            return responder.respond_with_error(lifecycle_error(&error));
                        }
                    }
                } else {
                    None
                };
                attest_host_trust(request.meta.as_ref(), trust.as_ref(), &attachment_root);
                drop(hidden);
                // The response first, the announcement after it. A
                // `session_info_update` names a session by an id the client
                // learns from *this* response, so a client that indexes
                // sessions by the response — the ordering `project.rs`
                // already documents — drops any update that precedes it.
                // Measurement now runs after the response. Its complete
                // offer arrives as a later config_option_update, while
                // the first prompt awaits the same admission.
                if pending_measurement.is_some() && controls.is_some() {
                    let meta = profile_meta.get_or_insert_with(serde_json::Map::new);
                    ego_acp::ns::set(meta, "configOptions", serde_json::json!({"state": "pending"}));
                }
                responder.respond(
                    v1::NewSessionResponse::new(id.clone())
                        .meta(profile_meta)
                        .config_options(
                            pending_measurement
                                .is_none()
                                .then(|| config_options(controls.as_ref(), confinement.as_ref(), session))
                                .flatten(),
                        ),
                )?;
                notices.register(id.clone(), cx.clone(), sessions.clone(), Arc::clone(&prompt_handler));
                if let Some(trust) = &trust {
                    let commands = trust.available_commands(&attachment_root).into_iter().map(|descriptor| {
                        let command = v1::AvailableCommand::new(descriptor.name, descriptor.description);
                        match descriptor.argument_hint {
                            Some(hint) => command.input(v1::AvailableCommandInput::Unstructured(v1::UnstructuredCommandInput::new(hint))),
                            None => command,
                        }
                    }).collect();
                    cx.send_notification(v1::SessionNotification::new(id.clone(), v1::SessionUpdate::AvailableCommandsUpdate(v1::AvailableCommandsUpdate::new(commands))))?;
                }
                if let Some(meta) = announcement {
                    emit_info(&cx, &id, &meta, lifecycle.as_deref())?;
                }
                if let Some(pending) = pending_measurement {
                    let connection = cx.clone();
                    let controls = controls.clone();
                    let confinement = confinement.clone();
                    if let Err(error) = cx.spawn(async move {
                        match pending.await {
                            Ok(()) => {
                                if let Err(error) = emit_config_options(
                                    &connection,
                                    &id,
                                    controls.as_ref(),
                                    confinement.as_ref(),
                                    session,
                                ) {
                                    tracing::warn!(%error, "measured ACP config options could not be delivered");
                                }
                            }
                            Err(error) => {
                                tracing::warn!(%error, "ACP confinement measurement failed after session/new");
                                // Creation already answered. Complete the deferred offer
                                // without advertising authority that was not measured.
                                connection.send_notification(v1::SessionNotification::new(
                                    id.clone(),
                                    v1::SessionUpdate::ConfigOptionUpdate(
                                        failed_config_options(&error),
                                    ),
                                ))?;
                            }
                        }
                        Ok(())
                    }) {
                        tracing::warn!(%error, "ACP confinement update task could not start");
                    }
                }
                Ok(())
                })
            }
        };
        Box::pin(async move { handler(request, responder, cx).await })
    }

    /// v2 `session/new`: the session inputs Lane D maps
    /// ([`session_inputs_v2`]), then the shared creation and admission.
    ///
    /// Every input is validated before the session exists; a refused MCP
    /// admission takes the session back. The response carries only the
    /// session id: the v2 update families announce the rest.
    pub(super) fn new_session_v2_durable(
        &self,
        request: agent_client_protocol_schema::v2::NewSessionRequest,
        responder: Responder<agent_client_protocol_schema::v2::NewSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        use agent_client_protocol_schema::v2;
        let sessions = self.sessions.clone();
        let unadmitted = self.unadmitted.clone();
        let roots = Arc::clone(&self.roots);
        let ids = Arc::clone(&self.ids);
        let mcp_admitter = Arc::clone(&self.mcp_admitter);
        let lifecycle = self.lifecycle.clone();
        let controls = self.controls.clone();
        let confinement = self.confinement.clone();
        let trust = self.trust.clone();
        let notices = self.notices.clone();
        Box::pin(async move {
            let dispatcher = cx.clone();
            dispatcher.spawn(async move {
                let inputs = match session_inputs_v2(&request) {
                    Ok(inputs) => inputs,
                    Err(error) => return responder.respond_with_error(error),
                };
                // ego's session authority inputs, as on v1.
                let requested_profiles = match session_profiles(request.meta.as_ref()) {
                    Ok(profiles) => profiles,
                    Err(error) => return responder.respond_with_error(error),
                };
                let root = match roots.resolve(inputs.cwd()) {
                    Ok(root) => root,
                    Err(error) => return responder.respond_with_error(refused_params(error)),
                };
                let read_root = match admit_read_directory(
                    confinement.as_ref(),
                    &root,
                    inputs.additional_roots(),
                ) {
                    Ok(directory) => directory,
                    Err(error) => return responder.respond_with_error(error),
                };
                if let Err(error) = validate_mcp_servers(&inputs.mcp_servers) {
                    return responder.respond_with_error(refused_params(error));
                }
                let start_request = RequestId::from_uuid(ids.next_uuid());
                let session = RequestId::session_id(start_request);
                let id = v1::SessionId::new(session.to_string());
                if let Some(options) = inputs.prompt.clone() {
                    match confinement.as_ref() {
                        Some(admission) => {
                            if let Err(error) = admission.configure_prompt(session, options) {
                                return responder.respond_with_error(control_error(&error));
                            }
                        }
                        None => {
                            return responder.respond_with_error(
                                Error::invalid_params()
                                    .data("systemPrompt is not supported by this agent"),
                            );
                        }
                    }
                }
                let mut profile_meta = match configure_session_profiles(
                    requested_profiles.as_ref(),
                    confinement.as_ref(),
                    session,
                    &root,
                ) {
                    Ok(meta) => meta,
                    Err(error) => return responder.respond_with_error(error),
                };
                if let Some(directory) = &read_root
                    && let Some(admission) = &confinement
                    && let Err(error) =
                        admission.configure_read_directory(session, &root, directory)
                {
                    return responder.respond_with_error(control_error(&error));
                }
                let hidden = unadmitted.hold(session);
                let profiles = SessionProfiles {
                    prompt_options: inputs.prompt.clone(),
                    ..requested_profiles.unwrap_or_default()
                };
                if let Some(lifecycle) = &lifecycle
                    && let Err(error) =
                        lifecycle.create_with_id(session, root.as_path().to_path_buf(), profiles)
                {
                    return responder.respond_with_error(lifecycle_error(&error));
                }
                let measures_first = spawns_process(&inputs.mcp_servers);
                let mcp = if inputs.mcp_servers.is_empty() {
                    None
                } else {
                    let measured = if measures_first {
                        initialize_confinement(confinement.as_ref(), session, &root).await
                    } else {
                        Ok(())
                    };
                    let admitted = match measured {
                        Ok(()) => {
                            admit_session_mcp(
                                mcp_admitter.as_ref(),
                                inputs.mcp_servers,
                                cx.clone(),
                                controls.as_ref(),
                                confinement.as_ref(),
                                session,
                                &root,
                                request.meta.as_ref(),
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    };
                    match admitted {
                        Ok(mcp) => mcp,
                        Err(error) => {
                            let error = hidden.discard(lifecycle.as_deref(), error).await;
                            return responder.respond_with_error(error);
                        }
                    }
                };
                // Started now, so the first prompt rarely waits for the probe;
                // a session whose process servers needed it is measured already.
                let pending_measurement = (!measures_first)
                    .then(|| {
                        confinement
                            .as_ref()
                            .map(|admission| admission.initialize(session, root.clone()))
                    })
                    .flatten();
                let attachment_root = root.clone();
                let _ = sessions.open(
                    id.clone(),
                    root,
                    Some(start_request),
                    None,
                    mcp,
                    Arc::new(AtomicBool::new(false)),
                );
                if let Some(lifecycle) = &lifecycle
                    && let Err(error) = lifecycle.resume(session, attachment_root.as_path()).await
                {
                    return responder.respond_with_error(lifecycle_error(&error));
                }
                attest_host_trust(request.meta.as_ref(), trust.as_ref(), &attachment_root);
                drop(hidden);
                // The offer is answered in the response once it is measured.
                // A measurement still in flight is not awaited: the response
                // says `pending` and one `config_option_update` (the standard
                // replacement of the initial list) carries the offer when the
                // measurement settles, as on v1.
                let options = if pending_measurement.is_some() {
                    if controls.is_some() {
                        let meta = profile_meta.get_or_insert_with(serde_json::Map::new);
                        ego_acp::ns::set(
                            meta,
                            "configOptions",
                            serde_json::json!({"state": "pending"}),
                        );
                    }
                    Vec::new()
                } else {
                    config_options(controls.as_ref(), confinement.as_ref(), session)
                        .map(config_options_v2)
                        .unwrap_or_default()
                };
                responder.respond(
                    v2::NewSessionResponse::new(v2::SessionId::new(id.0.clone()))
                        .config_options(options)
                        .meta(profile_meta),
                )?;
                notices.register_v2(id.clone(), cx.clone());
                if let Some(pending) = pending_measurement {
                    let connection = cx.clone();
                    let sessions = sessions.clone();
                    if let Err(error) = cx.spawn(async move {
                        let update = match pending.await {
                            Ok(()) => configuration_update(controls.as_ref(), confinement.as_ref(), session),
                            Err(error) => {
                                tracing::warn!(%error, "ACP confinement measurement failed after v2 session/new");
                                Some(failed_config_options(&error))
                            }
                        };
                        // Nothing follows a session/close response for the
                        // session (ACP-CLOSE-206): sent only while this
                        // connection holds it, under the registration lock a
                        // close takes before it answers.
                        if let Some(update) = update {
                            let registrations = sessions.lock();
                            if registrations.sessions.contains_key(&id) {
                                v2_turn::send_update(
                                    &connection,
                                    &id,
                                    v2::SessionUpdate::ConfigOptionUpdate(config_option_update_v2(update)),
                                );
                            }
                            drop(registrations);
                        }
                        Ok(())
                    }) {
                        tracing::warn!(%error, "the v2 ACP confinement measurement could not start");
                    }
                }
                Ok(())
            })
        })
    }

    pub(super) fn list_sessions_v1(
        &self,
        request: v1::ListSessionsRequest,
        responder: Responder<v1::ListSessionsResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self {
            roots,
            lifecycle,
            unadmitted,
            ..
        } = self;
        let handler = {
            let lifecycle = lifecycle.clone();
            let roots = Arc::clone(roots);
            let unadmitted = unadmitted.clone();
            async move |request: v1::ListSessionsRequest,
                        responder: Responder<v1::ListSessionsResponse>,
                        _cx: ConnectionTo<Client>| {
                let Some(lifecycle) = &lifecycle else {
                    return responder.respond_with_error(Error::method_not_found());
                };
                let root = match request
                    .cwd
                    .as_deref()
                    .map(|cwd| roots.resolve(cwd))
                    .transpose()
                {
                    Ok(root) => root,
                    Err(error) => return responder.respond_with_error(refused_params(error)),
                };
                // Most recently updated first (the standard asks for recency),
                // after the session the cursor names at its current place. The
                // store orders by `updated` itself, so a page is one query.
                let mut after = match request.cursor.as_deref() {
                    None => None,
                    Some(cursor) => match cursor
                        .strip_prefix(LIST_CURSOR_PREFIX)
                        .and_then(|id| id.parse::<SessionId>().ok())
                    {
                        Some(id) => Some(id),
                        None => {
                            return responder.respond_with_error(lifecycle_error(
                                &LifecycleError::InvalidCursor,
                            ));
                        }
                    },
                };
                // Hidden rows leave their page short, so read on until the
                // response is as full as a page; the cursor names its last row.
                let mut visible = Vec::new();
                let next_cursor = loop {
                    let page = match lifecycle
                        .list_recent(after, root.as_ref().map(RunRoot::as_path))
                    {
                        Ok(page) => page,
                        Err(error) => return responder.respond_with_error(lifecycle_error(&error)),
                    };
                    let mut rows = page.items.into_iter();
                    for meta in rows.by_ref() {
                        after = Some(meta.id);
                        if unadmitted.contains(meta.id) {
                            continue;
                        }
                        visible.push(meta);
                        if visible.len() == SESSION_PAGE_SIZE {
                            break;
                        }
                    }
                    let more = page.has_more || rows.len() > 0;
                    if visible.len() == SESSION_PAGE_SIZE || !page.has_more {
                        break more.then(|| {
                            format!("{LIST_CURSOR_PREFIX}{}", visible[SESSION_PAGE_SIZE - 1].id)
                        });
                    }
                };
                // The catalogue row already says whether a session has lineage,
                // so only a derived session pays for a log replay here.
                let items = visible.into_iter().filter_map(|meta| {
                    let info = lifecycle
                        .listed_row(&meta)
                        .map(|(hold, lineage)| session_info(meta.clone(), hold, lineage));
                    match info {
                        // A session removed after the catalogue read is not a reason
                        // to hide every other session.
                        Err(error @ (LifecycleError::UnknownSession { .. } | LifecycleError::Deleted | LifecycleError::Replay(_) | LifecycleError::Store(_))) => {
                            tracing::warn!(session = %meta.id, %error, "session/list skipped a session that is no longer readable");
                            None
                        }
                        info => Some(info),
                    }
                }).collect::<Result<Vec<_>, _>>();
                match items {
                    Ok(items) => responder
                        .respond(v1::ListSessionsResponse::new(items).next_cursor(next_cursor)),
                    Err(error) => responder.respond_with_error(lifecycle_error(&error)),
                }
            }
        };
        Box::pin(async move { handler(request, responder, cx).await })
    }

    pub(super) fn delete_session_v1(
        &self,
        request: v1::DeleteSessionRequest,
        responder: Responder<v1::DeleteSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self {
            bindings_builder,
            lifecycle,
            notices,
            sessions,
            unadmitted,
            client_capabilities,
            ..
        } = self;
        let handler = {
            let lifecycle = lifecycle.clone();
            let sessions = sessions.clone();
            let bindings_builder = Arc::clone(bindings_builder);
            let unadmitted = unadmitted.clone();
            let notices = notices.clone();
            let client_capabilities = Arc::clone(client_capabilities);
            async move |request: v1::DeleteSessionRequest,
                        responder: Responder<v1::DeleteSessionResponse>,
                        cx: ConnectionTo<Client>| {
                let child_activity = client_capabilities
                    .lock()
                    .expect("initialize capability lock poisoned")
                    .capabilities
                    .child_activity_available();
                let lifecycle = lifecycle.clone();
                let sessions = sessions.clone();
                let bindings_builder = Arc::clone(&bindings_builder);
                let unadmitted = unadmitted.clone();
                let notices = notices.clone();
                let dispatcher = cx.clone();
                dispatcher.spawn(async move {
                let Some(lifecycle) = &lifecycle else {
                    return responder.respond_with_error(Error::method_not_found());
                };
                // An id that is no ego session names nothing to delete.
                let Ok(id) = parse_session(&request.session_id) else {
                    return responder.respond(v1::DeleteSessionResponse::new());
                };
                if let Err(error) = unadmitted.refuse(id) {
                    return responder.respond_with_error(error);
                }
                let force = match delete_force(request.meta.as_ref()) {
                    Ok(force) => force,
                    Err(error) => return responder.respond_with_error(error),
                };
                if sessions.is_busy(&request.session_id) {
                    return responder.respond_with_error(custom(SESSION_BUSY, KIND_SESSION_BUSY, "session has active work", None));
                }
                match lifecycle.delete_with_force(id, force).await {
                    Ok(()) => {
                        release_registration(&sessions, bindings_builder.as_ref(), &notices, &request.session_id).await;
                        if child_activity {
                            cx.send_notification(v1::SessionNotification::new(request.session_id.clone(), crate::project::child_activity_meta(serde_json::json!({"version":1,"kind":"clear","turnId":null}))))?;
                        }
                        responder.respond(v1::DeleteSessionResponse::new())
                    }
                    // Deleting what is already gone, or never existed,
                    // succeeds silently.
                    Err(LifecycleError::UnknownSession { .. } | LifecycleError::Deleted) => {
                        responder.respond(v1::DeleteSessionResponse::new())
                    }
                    Err(error) => responder.respond_with_error(delete_error(&error)),
                }
                })
            }
        };
        Box::pin(async move { handler(request, responder, cx).await })
    }

    pub(super) fn close_session_v1(
        &self,
        request: v1::CloseSessionRequest,
        responder: Responder<v1::CloseSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self {
            bindings_builder,
            lifecycle,
            notices,
            sessions,
            unadmitted,
            client_capabilities,
            ..
        } = self;
        let handler = {
            let lifecycle = lifecycle.clone();
            let sessions = sessions.clone();
            let bindings_builder = Arc::clone(bindings_builder);
            let unadmitted = unadmitted.clone();
            let notices = notices.clone();
            let client_capabilities = Arc::clone(client_capabilities);
            async move |request: v1::CloseSessionRequest,
                        responder: Responder<v1::CloseSessionResponse>,
                        cx: ConnectionTo<Client>| {
                let child_activity = client_capabilities
                    .lock()
                    .expect("initialize capability lock poisoned")
                    .capabilities
                    .child_activity_available();
                let lifecycle = lifecycle.clone();
                let sessions = sessions.clone();
                let bindings_builder = Arc::clone(&bindings_builder);
                let unadmitted = unadmitted.clone();
                let notices = notices.clone();
                let dispatcher = cx.clone();
                dispatcher.spawn(async move {
                let Some(lifecycle) = &lifecycle else {
                    return responder.respond_with_error(Error::method_not_found());
                };
                // Idempotent: an id that is no ego session is closed.
                let Ok(id) = parse_session(&request.session_id) else {
                    return responder.respond(v1::CloseSessionResponse::new());
                };
                if let Err(error) = unadmitted.refuse(id) {
                    return responder.respond_with_error(error);
                }
                match lifecycle.close(id).await {
                    Ok(()) => {
                        release_registration(&sessions, bindings_builder.as_ref(), &notices, &request.session_id).await;
                        if child_activity {
                            cx.send_notification(v1::SessionNotification::new(request.session_id.clone(), crate::project::child_activity_meta(serde_json::json!({"version":1,"kind":"clear","turnId":null}))))?;
                        }
                        responder.respond(v1::CloseSessionResponse::new())
                    }
                    // A session that does not exist is closed already.
                    Err(LifecycleError::UnknownSession { .. } | LifecycleError::Deleted) => {
                        release_registration(&sessions, bindings_builder.as_ref(), &notices, &request.session_id).await;
                        responder.respond(v1::CloseSessionResponse::new())
                    }
                    Err(error) => responder.respond_with_error(lifecycle_error(&error)),
                }
                })
            }
        };
        Box::pin(async move { handler(request, responder, cx).await })
    }

    /// v2 `session/close`: the turn running on this connection is cancelled
    /// as `session/cancel` would, and its final `idle` (`cancelled`) is sent
    /// before the response; then the session's resources here are freed and
    /// its durable run is closed. A session this connection does not hold is
    /// `-32002`, which the standard tells a client to read as closed.
    pub(super) fn close_session_v2_durable(
        &self,
        request: agent_client_protocol_schema::v2::CloseSessionRequest,
        responder: Responder<agent_client_protocol_schema::v2::CloseSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        use agent_client_protocol_schema::v2;
        let wire = v1::SessionId::new(request.session_id.0.clone());
        self.sessions.cancel_queued_v2(&wire, true);
        let cancel = self.cancel_v1(v1::CancelNotification::new(wire.clone()), cx.clone());
        let lifecycle = self.lifecycle.clone();
        let sessions = self.sessions.clone();
        let bindings_builder = Arc::clone(&self.bindings_builder);
        let notices = self.notices.clone();
        let turns = self.v2_turns.clone();
        Box::pin(async move {
            let dispatcher = cx.clone();
            dispatcher.spawn(async move {
                // Idempotent: a session this connection does not hold (closed
                // already, never opened, or no ego id at all) is closed.
                let Ok(named) = parse_session(&wire) else {
                    return responder.respond(v2::CloseSessionResponse::new());
                };
                if !holds_session(&sessions, &wire) {
                    return responder.respond(v2::CloseSessionResponse::new());
                }
                let durable = sessions.durable(&wire, named);
                stop_turn_v2(&sessions, &turns, &wire, cancel).await?;
                // Released first, so no prompt queued behind the cancelled
                // turn can start another one before the run is closed.
                release_registration(&sessions, bindings_builder.as_ref(), &notices, &wire).await;
                turns.forget(&wire);
                if let Some(lifecycle) = &lifecycle
                    && let Err(error) = lifecycle.close(durable).await
                {
                    return responder.respond_with_error(lifecycle_error(&error));
                }
                responder.respond(v2::CloseSessionResponse::new())
            })
        })
    }

    /// v2 `session/delete`. Unlike v1, a session with work running here is
    /// not refused: the standard deletes it as if `session/close` had been
    /// called first. A child task's session cannot be deleted on its own
    /// (`-32602`); `_meta["it.straus.ego/force"]` deletes a session whose
    /// last effect is uncertain, as on v1.
    pub(super) fn delete_session_v2_durable(
        &self,
        request: agent_client_protocol_schema::v2::DeleteSessionRequest,
        responder: Responder<agent_client_protocol_schema::v2::DeleteSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        use agent_client_protocol_schema::v2;
        let wire = v1::SessionId::new(request.session_id.0.clone());
        let cancel = self.cancel_v1(v1::CancelNotification::new(wire.clone()), cx.clone());
        let controller = Arc::clone(&self.controller);
        let lifecycle = self.lifecycle.clone();
        let sessions = self.sessions.clone();
        let unadmitted = self.unadmitted.clone();
        let bindings_builder = Arc::clone(&self.bindings_builder);
        let notices = self.notices.clone();
        let turns = self.v2_turns.clone();
        Box::pin(async move {
            let dispatcher = cx.clone();
            dispatcher.spawn(async move {
                let Some(lifecycle) = &lifecycle else {
                    return responder.respond_with_error(Error::method_not_found());
                };
                // An id that is no ego session names nothing to delete.
                let Ok(id) = parse_session(&wire) else {
                    return responder.respond(v2::DeleteSessionResponse::new());
                };
                if let Err(error) = unadmitted.refuse(id) {
                    return responder.respond_with_error(error);
                }
                if is_child_session(controller.as_ref(), id).await {
                    return responder.respond_with_error(refused_params(format!(
                        "session {id} belongs to a child task and cannot be deleted on its own; \
                         delete its parent session instead"
                    )));
                }
                let force = match delete_force(request.meta.as_ref()) {
                    Ok(force) => force,
                    Err(error) => return responder.respond_with_error(error),
                };
                let held = holds_session(&sessions, &wire);
                if held {
                    sessions.cancel_queued_v2(&wire, true);
                    stop_turn_v2(&sessions, &turns, &wire, cancel).await?;
                }
                match lifecycle.delete_with_force(id, force).await {
                    Ok(())
                    | Err(LifecycleError::UnknownSession { .. } | LifecycleError::Deleted) => {
                        if held {
                            release_registration(
                                &sessions,
                                bindings_builder.as_ref(),
                                &notices,
                                &wire,
                            )
                            .await;
                            turns.forget(&wire);
                        }
                        responder.respond(v2::DeleteSessionResponse::new())
                    }
                    Err(error) => {
                        if held {
                            sessions.reopen_v2_admission(&wire);
                        }
                        responder.respond_with_error(delete_error(&error))
                    }
                }
            })
        })
    }
}

/// Whether this connection holds `wire` open.
pub(super) fn holds_session(sessions: &Sessions, wire: &v1::SessionId) -> bool {
    sessions.lock().sessions.contains_key(wire)
}

/// The standard `-32002` with `data.sessionId` for a session that does not
/// exist or that this connection does not hold. v1 and v2 share the shape.
pub(super) fn session_not_found(wire: &v1::SessionId) -> Error {
    agent_client_protocol_schema::v2::Error::session_not_found(
        agent_client_protocol_schema::v2::SessionId::new(wire.0.clone()),
    )
    .into()
}

/// Cancel the turn `wire` runs on this connection with `cancel` (the
/// connection's `session/cancel`), and return once it is over: for an
/// admitted turn, once its final v2 `idle` has been sent.
async fn stop_turn_v2(
    sessions: &Sessions,
    turns: &V2Turns,
    wire: &v1::SessionId,
    cancel: BackendFuture,
) -> Result<(), Error> {
    // Counted before the admission is read, so a turn that settles between
    // the two reads is not waited for twice.
    let seen = turns.settled(wire);
    // A turn that reported `running` while its sandbox was measured owes its
    // `idle` as well, though no run was admitted yet.
    let admitted = turns.turn_open(wire)
        || sessions
            .lock()
            .sessions
            .get(wire)
            .is_some_and(|session| session.active_cancel.is_some());
    cancel.await?;
    sessions.wait_idle(wire).await;
    // An admitted turn always ends with one `idle`, sent just after the
    // registration goes idle, so the close response cannot overtake it.
    if admitted {
        turns.settled_after(wire, seen).await;
    }
    Ok(())
}

/// Free what this connection holds for `wire`: its MCP servers, run
/// bindings and notice seat.
async fn release_registration(
    sessions: &Sessions,
    bindings_builder: &dyn RunBindingsBuilder,
    notices: &AcpNotices,
    wire: &v1::SessionId,
) {
    if let Some(mcp) = sessions.close(wire) {
        mcp.close().await;
    }
    bindings_builder.end_session(wire);
    notices.unregister(wire);
}

/// `_meta["it.straus.ego/force"]` on `session/delete`: delete a session whose
/// last run may have changed something.
fn delete_force(meta: Option<&serde_json::Map<String, serde_json::Value>>) -> Result<bool, Error> {
    match ego_acp::ns::get(meta, "force") {
        None => Ok(false),
        Some(serde_json::Value::Bool(force)) => Ok(*force),
        Some(_) => {
            Err(Error::invalid_params().data("_meta[it.straus.ego/force] must be a boolean"))
        }
    }
}

/// A refused `session/delete`.
fn delete_error(error: &LifecycleError) -> Error {
    match error {
        LifecycleError::EffectUncertain => custom(
            EFFECT_UNCERTAIN,
            KIND_EFFECT_UNCERTAIN,
            "session has an uncertain effect; deletion requires _meta[it.straus.ego/force]=true",
            None,
        ),
        error => lifecycle_error(error),
    }
}
