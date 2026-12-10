//! Shared ACP v1 attachment. Load streams history before its reply, while
//! resume replies before streaming the same snapshot.

use super::*;
enum AttachmentReply {
    Load(Responder<v1::LoadSessionResponse>),
    Resume(Responder<v1::ResumeSessionResponse>),
}

impl AttachmentReply {
    fn refuse(self, error: Error) -> Result<(), Error> {
        match self {
            Self::Load(responder) => responder.respond_with_error(error),
            Self::Resume(responder) => responder.respond_with_error(error),
        }
    }
}

struct Attached {
    id: SessionId,
    attachment: SessionAttachment,
    hold: Option<HoldState>,
    child_activity: bool,
    generation: RegistrationGeneration,
    pending: Option<(RunExecution, RunSubscription)>,
}

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    pub(super) fn load_session_v1(
        self: &Arc<Self>,
        request: v1::LoadSessionRequest,
        responder: Responder<v1::LoadSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.attach_v1(
            AttachmentInput {
                wire: request.session_id,
                cwd: request.cwd,
                additional_directories: request.additional_directories,
                mcp_servers: request.mcp_servers,
                meta: request.meta,
                prompt: None,
                replay: Replay::Load,
                bind_successor: false,
            },
            AttachmentReply::Load(responder),
            cx,
        )
    }

    pub(super) fn resume_session_v1(
        self: &Arc<Self>,
        request: v1::ResumeSessionRequest,
        responder: Responder<v1::ResumeSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.attach_v1(
            AttachmentInput {
                wire: request.session_id,
                cwd: request.cwd,
                additional_directories: request.additional_directories,
                mcp_servers: request.mcp_servers,
                meta: request.meta,
                prompt: None,
                replay: Replay::Resume,
                bind_successor: false,
            },
            AttachmentReply::Resume(responder),
            cx,
        )
    }

    fn attach_v1(
        self: &Arc<Self>,
        input: AttachmentInput,
        reply: AttachmentReply,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let backend = Arc::clone(self);
        Box::pin(async move {
            cx.clone().spawn(async move {
                if !input.additional_directories.is_empty() && backend.confinement.is_none() {
                    return reply.refuse(
                        Error::invalid_params()
                            .data("this agent does not support additionalDirectories"),
                    );
                }
                let Some(lifecycle) = &backend.lifecycle else {
                    return reply.refuse(Error::method_not_found());
                };
                let wire = input.wire.clone();
                let attached = match backend
                    .attach_existing(input, lifecycle.as_ref(), &cx)
                    .await
                {
                    Ok(attached) => attached,
                    Err(error) => return reply.refuse(error),
                };
                let delivered =
                    backend.reply_to_attachment(reply, &wire, lifecycle.as_ref(), &attached, &cx);
                if let Some((execution, subscription)) = attached.pending {
                    let controller = Arc::clone(&backend.controller);
                    backend.spawner.spawn(Box::pin(async move {
                        if let Err(error) = controller.execute(execution).await {
                            tracing::warn!(%error, "reattached ACP execution failed");
                        }
                    }));
                    let watched = backend.sessions.clone();
                    let generation = attached.generation;
                    backend.spawner.spawn(Box::pin(async move {
                        let snapshot = subscription.await;
                        watched.finish(&wire, generation, &snapshot, None);
                    }));
                }
                delivered
            })
        })
    }

    async fn attach_existing(
        &self,
        input: AttachmentInput,
        lifecycle: &dyn LifecycleOperations,
        cx: &ConnectionTo<Client>,
    ) -> Result<Attached, Error> {
        let wire = input.wire.clone();
        let PreparedAttachment {
            id,
            attachment,
            hold,
            opened,
            ..
        } = self.prepare_attachment(input, lifecycle, cx).await?;
        let client = self
            .client_capabilities
            .lock()
            .expect("initialize capability lock poisoned")
            .clone();
        self.bindings_builder.end_session(&wire);
        let bindings = session_bindings(
            self.bindings_builder.as_ref(),
            cx.clone(),
            wire.clone(),
            &client,
            &opened.root,
            opened.mcp.as_ref(),
            Arc::clone(&opened.approval),
        );
        let recovered = recover_current_run(self.controller.as_ref(), id, bindings)
            .await
            .map_err(|error| Error::internal_error().data(error))?;
        let generation = opened
            .open(
                &self.sessions,
                wire.clone(),
                recovered
                    .run
                    .is_none()
                    .then(|| RequestId::from_uuid(self.ids.next_uuid())),
                recovered.run,
            )
            .ok_or_else(|| attachment_busy(&wire, false))?;
        let pending = recovered.active.map(|(key, subscription, execution)| {
            let (run_id, revision) = recovered.run.expect("active recovery has a run");
            self.sessions
                .install_admission(&wire, generation, run_id, revision, key);
            (execution, subscription)
        });
        Ok(Attached {
            id,
            attachment,
            hold,
            child_activity: client.capabilities.child_activity_available(),
            generation,
            pending,
        })
    }

    fn reply_to_attachment(
        &self,
        reply: AttachmentReply,
        wire: &v1::SessionId,
        lifecycle: &dyn LifecycleOperations,
        attached: &Attached,
        cx: &ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let replay = || {
            emit_attachment(
                cx,
                wire,
                &attached.attachment,
                attached.child_activity,
                Some(lifecycle),
            )
        };
        let options = || {
            config_options(
                self.controls.as_ref(),
                self.confinement.as_ref(),
                attached.id,
            )
        };
        match reply {
            AttachmentReply::Load(responder) => {
                let meta = session_meta(
                    attached.hold.expect("load reads the session hold"),
                    attached.attachment.meta.summary.as_deref(),
                    lifecycle
                        .lineage_info(attached.id)
                        .map_err(|error| lifecycle_error(&error))?,
                );
                replay()?;
                responder.respond(
                    v1::LoadSessionResponse::new()
                        .config_options(options())
                        .meta(meta),
                )?;
                Ok(())
            }
            AttachmentReply::Resume(responder) => {
                responder.respond(v1::ResumeSessionResponse::new().config_options(options()))?;
                replay()
            }
        }
    }
}
