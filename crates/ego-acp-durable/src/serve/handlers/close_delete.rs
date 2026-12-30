//! ACP close and delete. V2 settles a connection's turn before releasing
//! its registration. V1 retains its frozen busy/delete and close semantics.

use super::session::holds_session;
use super::*;
use agent_client_protocol_schema::v2;

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    pub(super) fn close_session_v1(
        self: &Arc<Self>,
        request: v1::CloseSessionRequest,
        responder: Responder<v1::CloseSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let backend = Arc::clone(self);
        Box::pin(async move {
            let child_activity = backend.child_activity_available();
            cx.clone().spawn(async move {
                match backend.close_session(&request.session_id, None).await {
                    Ok(closed) => {
                        if closed && child_activity {
                            clear_child_activity(&cx, request.session_id)?;
                        }
                        responder.respond(v1::CloseSessionResponse::new())
                    }
                    Err(error) => responder.respond_with_error(error),
                }
            })
        })
    }

    pub(super) fn close_session_v2(
        self: &Arc<Self>,
        request: v2::CloseSessionRequest,
        responder: Responder<v2::CloseSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let wire = v1::SessionId::new(request.session_id.0.clone());
        self.sessions.cancel_queued_v2(&wire, true);
        let cancel = self.cancel_v1(v1::CancelNotification::new(wire.clone()), cx.clone());
        let backend = Arc::clone(self);
        Box::pin(async move {
            cx.spawn(async move {
                match backend.close_session(&wire, Some(cancel)).await {
                    Ok(_) => responder.respond(v2::CloseSessionResponse::new()),
                    Err(error) => responder.respond_with_error(error),
                }
            })
        })
    }

    async fn close_session(
        &self,
        wire: &v1::SessionId,
        cancel: Option<BackendFuture>,
    ) -> Result<bool, Error> {
        let v2 = cancel.is_some();
        if !v2 && self.lifecycle.is_none() {
            return Err(Error::method_not_found());
        }
        let Ok(named) = parse_session(wire) else {
            return Ok(false);
        };
        let id = if let Some(cancel) = cancel {
            if !holds_session(&self.sessions, wire) {
                return Ok(false);
            }
            let durable = self.sessions.durable(wire, named);
            stop_turn_v2(&self.sessions, &self.v2_turns, wire, cancel).await?;
            // Release before durable close so queued work cannot start.
            self.release_registration(wire).await;
            self.v2_turns.forget(wire);
            durable
        } else {
            self.unadmitted.refuse(named)?;
            named
        };
        let Some(lifecycle) = &self.lifecycle else {
            return Ok(false);
        };
        let closed = match lifecycle.close(id).await {
            Ok(()) => true,
            Err(LifecycleError::UnknownSession { .. } | LifecycleError::Deleted) => false,
            Err(error) => return Err(lifecycle_error(&error)),
        };
        // V2 released the registration before closing its durable run.
        if !v2 {
            self.release_registration(wire).await;
        }
        Ok(closed)
    }

    pub(super) fn delete_session_v1(
        self: &Arc<Self>,
        request: v1::DeleteSessionRequest,
        responder: Responder<v1::DeleteSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let backend = Arc::clone(self);
        Box::pin(async move {
            let child_activity = backend.child_activity_available();
            cx.clone().spawn(async move {
                match backend
                    .delete_session(&request.session_id, request.meta.as_ref(), None)
                    .await
                {
                    Ok(deleted) => {
                        if deleted && child_activity {
                            clear_child_activity(&cx, request.session_id)?;
                        }
                        responder.respond(v1::DeleteSessionResponse::new())
                    }
                    Err(error) => responder.respond_with_error(error),
                }
            })
        })
    }

    pub(super) fn delete_session_v2(
        self: &Arc<Self>,
        request: v2::DeleteSessionRequest,
        responder: Responder<v2::DeleteSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let wire = v1::SessionId::new(request.session_id.0.clone());
        let cancel = self.cancel_v1(v1::CancelNotification::new(wire.clone()), cx.clone());
        let backend = Arc::clone(self);
        Box::pin(async move {
            cx.spawn(async move {
                match backend
                    .delete_session(&wire, request.meta.as_ref(), Some(cancel))
                    .await
                {
                    Ok(_) => responder.respond(v2::DeleteSessionResponse::new()),
                    Err(error) => responder.respond_with_error(error),
                }
            })
        })
    }

    async fn delete_session(
        &self,
        wire: &v1::SessionId,
        meta: Option<&ego_acp::ns::Meta>,
        cancel: Option<BackendFuture>,
    ) -> Result<bool, Error> {
        let Some(lifecycle) = &self.lifecycle else {
            return Err(Error::method_not_found());
        };
        let Ok(id) = parse_session(wire) else {
            return Ok(false);
        };
        self.unadmitted.refuse(id)?;
        refuse_child_delete(self.controller.as_ref(), id).await?;
        let force = delete_force(meta)?;
        let v2 = cancel.is_some();
        let held = if let Some(cancel) = cancel {
            let held = holds_session(&self.sessions, wire);
            if held {
                self.sessions.cancel_queued_v2(wire, true);
                stop_turn_v2(&self.sessions, &self.v2_turns, wire, cancel).await?;
            }
            held
        } else {
            if self.sessions.is_busy(wire) {
                return Err(custom(
                    SESSION_BUSY,
                    KIND_SESSION_BUSY,
                    "session has active work",
                    None,
                ));
            }
            false
        };
        let targets = if v2 {
            match compaction_deletion_order(lifecycle.as_ref(), id) {
                Ok(targets) => targets,
                Err(LifecycleError::UnknownSession { .. } | LifecycleError::Deleted) => vec![id],
                Err(error) => {
                    if held {
                        self.sessions.reopen_v2_admission(wire);
                    }
                    return Err(delete_error(&error));
                }
            }
        } else {
            vec![id]
        };
        let mut deleted = false;
        for target in targets {
            match lifecycle.delete_with_force(target, force).await {
                Ok(()) => deleted = true,
                Err(LifecycleError::UnknownSession { .. } | LifecycleError::Deleted) => {}
                Err(error) => {
                    if held {
                        self.sessions.reopen_v2_admission(wire);
                    }
                    return Err(delete_error(&error));
                }
            }
        }
        self.notices.discard(wire);
        if held || (!v2 && deleted) {
            self.release_registration(wire).await;
        }
        if held {
            self.v2_turns.forget(wire);
        }
        Ok(deleted)
    }

    fn child_activity_available(&self) -> bool {
        self.client_capabilities
            .lock()
            .expect("initialize capability lock poisoned")
            .capabilities
            .child_activity_available()
    }

    async fn release_registration(&self, wire: &v1::SessionId) {
        if let Some(tasks) = self.sessions.tasks(wire)
            && let Err(error) = tasks.close().await
        {
            tracing::warn!(session = %wire, %error, "session background task join failed during release");
        }
        self.notices.detach(wire);
        if let Some(mcp) = self.sessions.close(wire) {
            mcp.close().await;
        }
        self.bindings_builder.end_session(wire);
    }
}

fn clear_child_activity(cx: &ConnectionTo<Client>, wire: v1::SessionId) -> Result<(), Error> {
    cx.send_notification(v1::SessionNotification::new(
        wire,
        crate::project::child_activity_meta(
            serde_json::json!({"version":1,"kind":"clear","turnId":null}),
        ),
    ))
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
    let completion = turns.pending_completion(wire);
    cancel.await?;
    sessions.wait_idle(wire).await;
    // Admission may have been in flight when cancellation began. A turn
    // that reached `running` still owes its final `idle` after going idle
    // in the registration.
    if let Some(mut completion) = completion.or_else(|| turns.pending_completion(wire)) {
        completion.wait_for(|done| *done).await.map_err(|_| {
            Error::internal_error().data("the ACP turn ended without sending its final idle")
        })?;
    }
    Ok(())
}

async fn refuse_child_delete<S, E, C, I>(
    controller: &RunController<S, E, C, I>,
    id: SessionId,
) -> Result<(), Error>
where
    S: SessionStore,
    E: RunExecutor,
    C: Clock,
    I: IdSource,
{
    if is_child_session(controller, id).await {
        return Err(refused_params(format!(
            "session {id} belongs to a child task and cannot be deleted on its own; \
             delete its parent session instead"
        )));
    }
    Ok(())
}

/// `_meta["it.straus.ego/force"]` on `session/delete`: delete a session whose
/// last run may have changed something.
fn delete_force(meta: Option<&serde_json::Map<String, serde_json::Value>>) -> Result<bool, Error> {
    match ego_acp::ns::get(meta, "force") {
        None => Ok(false),
        Some(serde_json::Value::Bool(force)) => Ok(*force),
        Some(_) => Err(Error::invalid_params()
            .data(format!("{} must be a boolean", ego_acp::ns::field("force")))),
    }
}

/// A refused `session/delete`.
fn delete_error(error: &LifecycleError) -> Error {
    match error {
        LifecycleError::EffectUncertain => custom(
            EFFECT_UNCERTAIN,
            KIND_EFFECT_UNCERTAIN,
            format!(
                "session has an uncertain effect; deletion requires {}=true",
                ego_acp::ns::field("force")
            ),
            None,
        ),
        error => lifecycle_error(error),
    }
}
