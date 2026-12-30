//! Config options, compaction, hold and MCP-over-ACP notifications.

use super::*;

/// What one `session/set_config_option` left the session's offer at.
pub(super) struct ConfigApplied {
    /// The whole replacement set.
    pub(super) options: Vec<v1::SessionConfigOption>,
    /// Whether a change was staged (an unselected answer stages none).
    pub(super) changed: bool,
}

/// Resolve `request` against the session's offer and stage it: the one
/// config-option rule both protocol versions answer from.
pub(super) fn apply_config_option(
    controls: Option<&Arc<dyn SessionControls>>,
    confinement: Option<&Arc<dyn SessionConfinementAdmission>>,
    sessions: &Sessions,
    unadmitted: &UnadmittedSessions,
    request: &v1::SetSessionConfigOptionRequest,
) -> Result<ConfigApplied, Error> {
    // Absent controls are unavailable, not partially emulated: the same rule
    // that makes an unadvertised lifecycle method answer `method_not_found`
    // rather than pretend.
    let Some(controls) = controls else {
        return Err(Error::method_not_found());
    };
    let session = sessions.durable(&request.session_id, parse_session(&request.session_id)?);
    unadmitted.refuse(session)?;
    // Read the offer, resolve against it, then stage. Reading first is what
    // makes "a value ego never offered" and "a control ego never advertised"
    // the same refusal instead of two rules that can drift apart.
    let state = controls
        .state(session)
        .map_err(|error| control_error(&error))?;
    let change = match crate::controls::change(&state, request) {
        Ok(change) => change,
        Err(error) => {
            if let (Some(admission), Some(candidate)) =
                (confinement, crate::controls::requested_confinement(request))
                && let Err(refusal) = admission.observation(session, candidate)
            {
                return Err(control_error(&refusal));
            }
            return Err(error);
        }
    };
    let Some(change) = change else {
        return Ok(ConfigApplied {
            options: configuration::options(&state, confinement, session),
            changed: false,
        });
    };
    // Refused rather than staged. Staging it would leave the picker showing a
    // confinement the run does not have, and a host reading its own selection
    // back would be told the change landed when nothing downstream had moved.
    let state = if matches!(change, SessionControlChange::Sandbox(_)) {
        sessions.stage_confinement(&request.session_id, session, controls.as_ref(), change)?
    } else {
        controls
            .stage(session, change)
            .map_err(|error| control_error(&error))?
    };
    Ok(ConfigApplied {
        options: configuration::options(&state, confinement, session),
        changed: true,
    })
}

/// v1 config options in their v2 spelling: the same option under `configId`
/// instead of `id`.
pub(super) fn config_options_v2(
    options: Vec<v1::SessionConfigOption>,
) -> Vec<agent_client_protocol_schema::v2::SessionConfigOption> {
    options
        .into_iter()
        .filter_map(|option| {
            let mut value = serde_json::to_value(&option).ok()?;
            let object = value.as_object_mut()?;
            let id = object.remove("id")?;
            object.insert("configId".to_owned(), id);
            serde_json::from_value(value)
                .inspect_err(|error| {
                    tracing::warn!(%error, option = %option.id, "a config option has no v2 spelling");
                })
                .ok()
        })
        .collect()
}

/// A v1 config-option update in its v2 spelling, `_meta` included.
pub(in crate::serve) fn config_option_update_v2(
    update: v1::ConfigOptionUpdate,
) -> agent_client_protocol_schema::v2::ConfigOptionUpdate {
    agent_client_protocol_schema::v2::ConfigOptionUpdate::new(config_options_v2(
        update.config_options,
    ))
    .meta(update.meta)
}

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    pub(super) fn set_config_option_v1(
        &self,
        request: v1::SetSessionConfigOptionRequest,
        responder: Responder<v1::SetSessionConfigOptionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self {
            controls,
            confinement,
            sessions,
            unadmitted,
            ..
        } = self;
        let handler = {
            let controls = controls.clone();
            let sessions = sessions.clone();
            let unadmitted = unadmitted.clone();
            let confinement = confinement.clone();
            async move |request: v1::SetSessionConfigOptionRequest,
                        responder: Responder<v1::SetSessionConfigOptionResponse>,
                        cx: ConnectionTo<Client>| {
                match apply_config_option(
                    controls.as_ref(),
                    confinement.as_ref(),
                    &sessions,
                    &unadmitted,
                    &request,
                ) {
                    Ok(applied) => {
                        responder.respond(v1::SetSessionConfigOptionResponse::new(
                            applied.options.clone(),
                        ))?;
                        if applied.changed {
                            cx.send_notification(v1::SessionNotification::new(
                                request.session_id.clone(),
                                v1::SessionUpdate::ConfigOptionUpdate(v1::ConfigOptionUpdate::new(
                                    applied.options,
                                )),
                            ))?;
                        }
                        Ok(())
                    }
                    Err(error) => responder.respond_with_error(error),
                }
            }
        };
        Box::pin(async move { handler(request, responder, cx).await })
    }

    /// v2 `session/set_config_option`: the same options as v1 (mode, model,
    /// effort, and sandbox under `_it.straus.ego/sandbox`), answered with the
    /// whole replacement set and, after a change, one `config_option_update`.
    /// Only a session this connection holds can be configured (`-32002`).
    pub(super) fn set_config_option_v2(
        &self,
        request: agent_client_protocol_schema::v2::SetSessionConfigOptionRequest,
        responder: Responder<agent_client_protocol_schema::v2::SetSessionConfigOptionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        use agent_client_protocol_schema::v2;
        let controls = self.controls.clone();
        let confinement = self.confinement.clone();
        let sessions = self.sessions.clone();
        let unadmitted = self.unadmitted.clone();
        Box::pin(async move {
            if controls.is_none() {
                return responder.respond_with_error(Error::method_not_found());
            }
            let wire = v1::SessionId::new(request.session_id.0.clone());
            if let Err(error) = parse_session(&wire) {
                return responder.respond_with_error(error);
            }
            if !super::session::holds_session(&sessions, &wire) {
                return responder.respond_with_error(super::session::session_not_found(&wire));
            }
            let value = match &request.value {
                v2::SessionConfigOptionValue::Id { value } => {
                    v1::SessionConfigOptionValue::value_id(value.0.to_string())
                }
                v2::SessionConfigOptionValue::Boolean { value } => {
                    v1::SessionConfigOptionValue::boolean(*value)
                }
                _ => {
                    return responder.respond_with_error(Error::invalid_params().data(format!(
                        "the `{}` option takes {{\"type\":\"id\",\"value\":\"<value id>\"}}",
                        request.config_id.0
                    )));
                }
            };
            let shared = v1::SetSessionConfigOptionRequest::new(
                wire.clone(),
                request.config_id.0.to_string(),
                value,
            );
            // The sandbox offer exists once the session's measurement settled:
            // wait for the one `session/new` started instead of refusing.
            let root = sessions
                .lock()
                .sessions
                .get(&wire)
                .map(|registered| registered.root.clone());
            let dispatcher = cx.clone();
            dispatcher.spawn(async move {
                if let (Some(root), Ok(named)) = (root, parse_session(&wire)) {
                    let session = sessions.durable(&wire, named);
                    if let Err(error) =
                        initialize_confinement(confinement.as_ref(), session, &root).await
                    {
                        return responder.respond_with_error(error);
                    }
                }
                match apply_config_option(
                    controls.as_ref(),
                    confinement.as_ref(),
                    &sessions,
                    &unadmitted,
                    &shared,
                ) {
                    Ok(applied) => {
                        let options = config_options_v2(applied.options);
                        responder
                            .respond(v2::SetSessionConfigOptionResponse::new(options.clone()))?;
                        if applied.changed {
                            v2_turn::send_update(
                                &cx,
                                &wire,
                                v2::SessionUpdate::ConfigOptionUpdate(v2::ConfigOptionUpdate::new(
                                    options,
                                )),
                            );
                        }
                        Ok(())
                    }
                    Err(error) => responder.respond_with_error(error),
                }
            })
        })
    }

    pub(super) fn compact_v1(
        &self,
        request: AcpCompactRequest,
        responder: Responder<serde_json::Value>,
        _cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let compaction = self.compaction(request, false, None);
        Box::pin(async move {
            match compaction.await {
                Ok(receipt) => match serde_json::to_value(AcpCompactResponse::from(receipt)) {
                    Ok(response) => responder.respond(response),
                    Err(error) => responder
                        .respond_with_error(Error::internal_error().data(error.to_string())),
                },
                Err(error) => responder.respond_with_error(error),
            }
        })
    }

    pub(super) fn pause_v1(
        &self,
        request: AcpHoldRequest<false>,
        responder: Responder<serde_json::Value>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self {
            lifecycle,
            sessions,
            unadmitted,
            ..
        } = self;
        let handler = {
            let lifecycle = lifecycle.clone();
            let unadmitted = unadmitted.clone();
            let sessions = sessions.clone();
            move |request: AcpHoldRequest<false>,
                  responder: Responder<serde_json::Value>,
                  _cx: ConnectionTo<Client>| {
                let lifecycle = lifecycle.clone();
                let unadmitted = unadmitted.clone();
                let sessions = sessions.clone();
                async move {
                    hold(
                        lifecycle.as_deref(),
                        &sessions,
                        &unadmitted,
                        &request,
                        responder,
                    )
                    .await
                }
            }
        };
        Box::pin(async move { handler(request, responder, cx).await })
    }

    pub(super) fn release_v1(
        &self,
        request: AcpHoldRequest<true>,
        responder: Responder<serde_json::Value>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self {
            lifecycle,
            sessions,
            unadmitted,
            ..
        } = self;
        let handler = {
            let lifecycle = lifecycle.clone();
            let unadmitted = unadmitted.clone();
            let sessions = sessions.clone();
            move |request: AcpHoldRequest<true>,
                  responder: Responder<serde_json::Value>,
                  _cx: ConnectionTo<Client>| {
                let lifecycle = lifecycle.clone();
                let unadmitted = unadmitted.clone();
                let sessions = sessions.clone();
                async move {
                    hold(
                        lifecycle.as_deref(),
                        &sessions,
                        &unadmitted,
                        &request,
                        responder,
                    )
                    .await
                }
            }
        };
        Box::pin(async move { handler(request, responder, cx).await })
    }

    pub(super) fn mcp_message_v1(
        &self,
        notification: v1::MessageMcpNotification,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self { mcp_admitter, .. } = self;
        let handler = {
            let mcp_admitter = Arc::clone(mcp_admitter);
            async move |notification: v1::MessageMcpNotification, cx: ConnectionTo<Client>| {
                if let Some(refresh) = mcp_admitter.mcp_notification(notification) {
                    cx.spawn(async move {
                        refresh.await;
                        Ok(())
                    })
                } else {
                    Ok(())
                }
            }
        };
        Box::pin(async move { handler(notification, cx).await })
    }
}
