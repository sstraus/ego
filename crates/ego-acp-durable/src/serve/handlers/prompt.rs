//! `session/prompt`, `session/cancel` and the steer and retry extensions.

use super::*;
use agent_client_protocol_schema::v2;

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    pub(super) fn start_background_work(
        &self,
        session: &v1::SessionId,
        cx: &ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let sessions = self.sessions.clone();
        let session = session.clone();
        let turns = self.v2_turns.clone();
        let handler = Arc::clone(&self.prompt_handler);
        let ids = Arc::clone(&self.ids);
        let Some((tasks, wake)) = sessions.start_background_scheduler(&session) else {
            return Ok(());
        };
        let connection = cx.clone();
        cx.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = connection.incoming_closed() => {
                        tasks.close().await.map_err(|error| Error::internal_error().data(error))?;
                        return Ok(());
                    }
                    _ = wake.notified() => {}
                }
                if !sessions.owns_tasks(&session, &wake) || tasks.is_closed() {
                    return Ok(());
                }
                // One coalesced ticket, at the FIFO tail: fresh completions
                // cannot repeatedly overtake already accepted human input.
                let ticket = match sessions.queue_v2_prompt(&session) {
                    Ok(ticket) => ticket,
                    Err(_) => continue,
                };
                let ready = tokio::select! {
                    biased;
                    _ = connection.incoming_closed() => false,
                    ready = ticket.ready() => ready,
                };
                if !ready {
                    tasks.notify();
                    continue;
                }
                if !sessions.owns_tasks(&session, &wake) {
                    continue;
                }
                let updates = {
                    let processes = tasks.processes.lock().expect("session processes");
                    processes
                        .as_ref()
                        .map(|processes| {
                            turns.live(&session, |live| live.refresh_processes(processes.as_ref()))
                        })
                        .unwrap_or_default()
                };
                for update in updates {
                    connection.send_notification(v2::UpdateSessionNotification::new(
                        v2::SessionId::new(session.0.clone()),
                        update,
                    ))?;
                }
                let reply = v2_turn::V2Reply::background(
                    session.clone(),
                    turns.clone(),
                    connection.clone(),
                    ticket,
                    format!("v2-background:{}", ids.next_uuid()),
                );
                handler(
                    v1::PromptRequest::new(session.clone(), Vec::new()),
                    PromptReply::V2(reply),
                    connection.clone(),
                )
                .await?;
                sessions.wait_idle(&session).await;
            }
        })?;
        Ok(())
    }

    pub(super) fn prompt_v1(
        &self,
        request: v1::PromptRequest,
        responder: Responder<v1::PromptResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self { prompt_handler, .. } = self;
        let handler = {
            let handler = Arc::clone(prompt_handler);
            async move |request: v1::PromptRequest,
                        responder: Responder<v1::PromptResponse>,
                        cx: ConnectionTo<Client>| {
                handler(request, PromptReply::Wire(responder), cx).await
            }
        };
        Box::pin(async move { handler(request, responder, cx).await })
    }

    /// v2 `session/prompt`: the shared admission with a reply that answers
    /// `messageId` at insertion and ends the turn on `state_update`.
    pub(super) fn prompt_v2(
        &self,
        request: agent_client_protocol_schema::v2::PromptRequest,
        responder: Responder<agent_client_protocol_schema::v2::PromptResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let handler = Arc::clone(&self.prompt_handler);
        let sessions = self.sessions.clone();
        let turns = self.v2_turns.clone();
        let fresh = format!("v2-prompt:{}", self.ids.next_uuid());
        let audio = self.prompt_audio_advertised();
        let background =
            self.start_background_work(&v1::SessionId::new(request.session_id.0.clone()), &cx);
        Box::pin(async move {
            background?;
            let session = v1::SessionId::new(request.session_id.0.clone());
            if request.prompt.is_empty() {
                return responder.respond_with_error(Error::invalid_params().data(
                    "prompt is empty; send at least one content block, e.g. \
                     [{\"type\":\"text\",\"text\":\"...\"}]",
                ));
            }
            if let Some(block) =
                unadvertised_block_v2(&prompt_capabilities_v2(audio), &request.prompt)
            {
                return responder.respond_with_error(Error::invalid_params().data(format!(
                    "prompt contains a {block:?} content block, which this agent did not \
                     advertise under capabilities.session.prompt; the prompt was not \
                     inserted. Send only advertised block types, or text"
                )));
            }
            let blocks: Vec<v1::ContentBlock> =
                match v2_turn::same_shape(&request.prompt, "prompt content") {
                    Ok(blocks) => blocks,
                    Err(error) => return responder.respond_with_error(error),
                };
            let key = request
                .idempotency_key
                .as_ref()
                .map(|key| key.as_str().to_owned());
            let ticket = match sessions.queue_v2_prompt(&session) {
                Ok(ticket) => ticket,
                Err(super::sessions::QueueRefusal::NoSession) => {
                    return responder
                        .respond_with_error(super::session::session_not_found(&session));
                }
                Err(super::sessions::QueueRefusal::Full) => {
                    return responder.respond_with_error(custom(
                        SESSION_BUSY,
                        KIND_SESSION_BUSY,
                        "too many prompts are queued; retry when an earlier prompt has finished",
                        Some("prompt_queue_full".to_owned()),
                    ));
                }
            };
            let reply = v2_turn::V2Reply::new(
                responder,
                key,
                session.clone(),
                turns,
                cx.clone(),
                ticket,
                fresh,
            );
            let dispatcher = cx.clone();
            dispatcher.spawn(async move {
                let ready = tokio::select! {
                    biased;
                    _ = cx.incoming_closed() => return Ok(()),
                    ready = reply.ticket().ready() => ready,
                };
                if !ready {
                    return reply.refuse(Error::request_cancelled());
                }
                handler(
                    v1::PromptRequest::new(session, blocks),
                    PromptReply::V2(reply),
                    cx,
                )
                .await
            })
        })
    }

    pub(super) fn cancel_v1(
        &self,
        notification: v1::CancelNotification,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self {
            controller,
            sessions,
            ..
        } = self;
        let handler = {
            let sessions = sessions.clone();
            let controller = Arc::clone(controller);
            async move |notification: v1::CancelNotification, _cx: ConnectionTo<Client>| {
                crate::permission::cancel_pending_permissions(&notification.session_id);
                match sessions.cancel(&notification.session_id) {
                    Cancellation::Admitted(key, mcp) => {
                        if let Err(error) = controller.cancel_admitted(&key).await {
                            tracing::warn!(%error, "ACP cancellation could not be applied");
                        }
                        // The run must observe cancellation before a transport
                        // failure can finish its tool and start another generation.
                        if let Some(mcp) = mcp {
                            mcp.cancel_active();
                        }
                    }
                    // Recorded, not applied: there is no run to cancel
                    // yet. The prompt task that is about to admit one
                    // reads it and answers `cancelled` instead.
                    Cancellation::Withdrawn => tracing::info!(
                        "an ACP cancellation arrived before the run it names was admitted"
                    ),
                    Cancellation::Nothing => {}
                }
                Ok(())
            }
        };
        Box::pin(async move { handler(notification, cx).await })
    }

    pub(super) fn steer_v1(
        &self,
        request: AcpSteerRequest,
        responder: Responder<serde_json::Value>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self { sessions, .. } = self;
        let handler = {
            let sessions = sessions.clone();
            move |request: AcpSteerRequest,
                  responder: Responder<serde_json::Value>,
                  cx: ConnectionTo<Client>| {
                let sessions = sessions.clone();
                async move {
                    if request.v != 1 {
                        return responder.respond_with_error(refused_params(format!(
                            "unsupported {} version",
                            ego_acp::ns::STEER
                        )));
                    }
                    let id = v1::SessionId::new(request.session_id.clone());
                    if let Err(error) = parse_session(&id) {
                        return responder.respond_with_error(error);
                    }
                    let prompt = match steering_content(&request.prompt) {
                        Ok(prompt) => prompt,
                        Err(reason) => {
                            return responder.respond(
                                serde_json::json!({"v":1,"state":"rejected","reason":reason}),
                            );
                        }
                    };
                    let ingress = match sessions.steering(&id) {
                        Ok(Some(ingress)) => ingress,
                        Ok(None) => {
                            return responder
                                .respond(serde_json::json!({"v":1,"state":"not-busy"}));
                        }
                        Err(error) => return responder.respond_with_error(error),
                    };
                    // Durable admission awaits the running coordinator. Keep the
                    // connection free to process permissions and cancellation.
                    cx.spawn(async move {
                        let text = prompt.text().to_owned();
                        let submission = if prompt.images().is_empty() {
                            ingress.submit(text, Vec::new()).await
                        } else {
                            ingress.submit_inline(text, prompt.images().to_vec()).await
                        };
                        let response = match submission {
                            Ok(_) => serde_json::json!({"v":1,"state":"accepted"}),
                            Err(ego_core::turn::ControlError::Closed) => serde_json::json!({"v":1,"state":"not-busy"}),
                            Err(error) => serde_json::json!({"v":1,"state":"rejected","reason":error.to_string()}),
                        };
                        responder.respond(response)
                    })?;
                    Ok(())
                }
            }
        };
        Box::pin(async move { handler(request, responder, cx).await })
    }

    pub(super) fn retry_v1(
        &self,
        request: AcpRetryRequest,
        responder: Responder<serde_json::Value>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self { sessions, .. } = self;
        let handler = {
            let sessions = sessions.clone();
            move |request: AcpRetryRequest,
                  responder: Responder<serde_json::Value>,
                  cx: ConnectionTo<Client>| {
                let sessions = sessions.clone();
                async move {
                    if request.v != 1 {
                        return responder.respond_with_error(refused_params(format!(
                            "unsupported {} version",
                            ego_acp::ns::RETRY
                        )));
                    }
                    let id = v1::SessionId::new(request.session_id);
                    if let Err(error) = parse_session(&id) {
                        return responder.respond_with_error(error);
                    }
                    let ingress = match sessions.steering(&id) {
                        Ok(Some(ingress)) => ingress,
                        Ok(None) => {
                            return responder
                                .respond(serde_json::json!({"v":1,"state":"not-waiting"}));
                        }
                        Err(error) => return responder.respond_with_error(error),
                    };
                    cx.spawn(async move {
                        let response = match ingress.retry_now().await {
                            Ok(()) => serde_json::json!({"v":1,"state":"accepted"}),
                            Err(ego_core::turn::ControlError::Closed | ego_core::turn::ControlError::Unavailable(_)) => serde_json::json!({"v":1,"state":"not-waiting"}),
                            Err(error) => serde_json::json!({"v":1,"state":"rejected","reason":error.to_string()}),
                        };
                        responder.respond(response)
                    })?;
                    Ok(())
                }
            }
        };
        Box::pin(async move { handler(request, responder, cx).await })
    }
}
