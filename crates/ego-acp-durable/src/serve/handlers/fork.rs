//! `session/fork`, on v1 and v2.

use super::controls::config_options_v2;
use super::*;

/// The `_meta` name (under the ego namespace) of the message a fork stops at.
pub(crate) const AT_MESSAGE_ID: &str = "atMessageId";

/// The `_meta` name (under the ego namespace) of the client capability that
/// declares the unstable `session/fork` feature.
pub(crate) const SESSION_FORK: &str = "sessionFork";

/// Whether the client declared the unstable session fork feature: a non-null
/// `_meta["it.straus.ego/sessionFork"]` on its client capabilities. Neither
/// protocol version has a standard client capability for it.
pub(crate) fn session_fork_declared(
    capabilities_meta: Option<&serde_json::Map<String, serde_json::Value>>,
) -> bool {
    capabilities_meta
        .and_then(|meta| meta.get(&ego_acp::ns::key(SESSION_FORK)))
        .is_some_and(|value| !value.is_null())
}

/// What a fork asks for, in the one form both protocol versions map onto.
struct ForkInputs {
    source: v1::SessionId,
    cwd: std::path::PathBuf,
    additional_directories: Vec<std::path::PathBuf>,
    mcp_servers: Vec<v1::McpServer>,
    meta: Option<serde_json::Map<String, serde_json::Value>>,
    /// The v2 client system prompt; v1 carries none.
    prompt: Option<ego_core::config::SessionPromptOptions>,
    /// v2 refuses a child task's session and forks a compacted session from
    /// its latest successor, as v2 `session/resume` does.
    v2: bool,
}

/// A fork that exists and is open on this connection, not yet announced.
struct Forked {
    id: v1::SessionId,
    child: SessionId,
    attachment: SessionAttachment,
}

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    /// Create the fork, admit it and open it on this connection. Every
    /// refusal after the child exists takes the child back.
    async fn fork(&self, inputs: ForkInputs, cx: &ConnectionTo<Client>) -> Result<Forked, Error> {
        if !inputs.additional_directories.is_empty() && self.confinement.is_none() {
            return Err(
                Error::invalid_params().data("this agent does not support additionalDirectories")
            );
        }
        let Some(lifecycle) = &self.lifecycle else {
            return Err(Error::method_not_found());
        };
        let mut source = parse_session(&inputs.source)?;
        self.unadmitted.refuse(source)?;
        if inputs.v2 {
            refuse_child_session(self.controller.as_ref(), source).await?;
            source = bound_session(lifecycle.as_ref(), source);
        }
        if inputs.prompt.is_some() && self.confinement.is_none() {
            return Err(Error::invalid_params().data("systemPrompt is not supported by this agent"));
        }
        let root = self.roots.resolve(&inputs.cwd).map_err(refused_params)?;
        lifecycle
            .resume(source, root.as_path())
            .await
            .map_err(|error| lifecycle_error(&error))?;
        let read_only_dir = admit_read_directory(
            self.confinement.as_ref(),
            &root,
            &inputs.additional_directories,
        )?;
        validate_mcp_servers(&inputs.mcp_servers).map_err(refused_params)?;
        let at_message = match ego_acp::ns::get(inputs.meta.as_ref(), AT_MESSAGE_ID) {
            Some(value) => Some(
                serde_json::from_value::<ItemId>(value.clone()).map_err(|_| {
                    Error::invalid_params().data(format!(
                        "{} must be a message UUID",
                        ego_acp::ns::field(AT_MESSAGE_ID)
                    ))
                })?,
            ),
            None => None,
        };
        // Hidden before the fork publishes it, so no list or load can see the
        // child between publication and admission.
        let child = SessionId::new();
        let hidden = self.unadmitted.hold(child);
        // v2 forks a busy source at its last completed turn rather than
        // refusing it as busy; v1 keeps its frozen refusal.
        let forked = match at_message {
            None if inputs.v2 => lifecycle.fork_settled(source, child),
            message => lifecycle.fork(source, child, message),
        };
        let child = forked.await.map_err(|error| lifecycle_error(&error))?.id;
        let attachment = match lifecycle.resume(child, root.as_path()).await {
            Ok(attachment) => attachment,
            Err(error) => {
                return Err(hidden
                    .discard(Some(lifecycle.as_ref()), lifecycle_error(&error))
                    .await);
            }
        };
        // The child's processes start under the child's measured confinement,
        // so the child exists first. An MCP refusal takes it back rather than
        // leaving an unexplained fork.
        if let Err(error) = restore_session_profiles(
            self.controller.as_ref(),
            lifecycle.as_ref(),
            self.confinement.as_ref(),
            source,
            child,
            &root,
        )
        .await
        {
            return Err(hidden.discard(Some(lifecycle.as_ref()), error).await);
        }
        // The client's system prompt replaces the one the source carried.
        if let Err(error) = self.configure_open_prompt(
            child,
            inputs.prompt,
            "systemPrompt is not supported by this agent",
        ) {
            return Err(hidden.discard(Some(lifecycle.as_ref()), error).await);
        }
        let prepared = match self
            .prepare_open(
                child,
                OpenRoot {
                    root,
                    read_only: read_only_dir,
                },
                inputs.mcp_servers,
                // v2 reads no ego MCP metadata here.
                if inputs.v2 {
                    None
                } else {
                    inputs.meta.as_ref()
                },
                false,
                false,
                cx,
            )
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => return Err(hidden.discard(Some(lifecycle.as_ref()), error).await),
        };
        let id = v1::SessionId::new(child.to_string());
        let _ = prepared.open(
            &self.sessions,
            id.clone(),
            Some(RequestId::from_uuid(self.ids.next_uuid())),
            None,
        );
        drop(hidden);
        Ok(Forked {
            id,
            child,
            attachment,
        })
    }
}

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    /// Fork is unstable, so it is served only to a client that declared the
    /// unstable feature. Our own compiled support proves nothing about the
    /// peer, and an undeclared call is a method this connection lacks.
    fn fork_declared(&self) -> bool {
        self.client_capabilities
            .lock()
            .expect("initialize capability lock poisoned")
            .session_fork
    }

    pub(super) fn fork_session_v1(
        self: &Arc<Self>,
        request: v1::ForkSessionRequest,
        responder: Responder<v1::ForkSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        if !self.fork_declared() {
            return Box::pin(
                async move { responder.respond_with_error(Error::method_not_found()) },
            );
        }
        let backend = Arc::clone(self);
        Box::pin(async move {
            let dispatcher = cx.clone();
            dispatcher.spawn(async move {
                let inputs = ForkInputs {
                    source: request.session_id,
                    cwd: request.cwd,
                    additional_directories: request.additional_directories,
                    mcp_servers: request.mcp_servers,
                    meta: request.meta,
                    prompt: None,
                    v2: false,
                };
                let forked = match backend.fork(inputs, &cx).await {
                    Ok(forked) => forked,
                    Err(error) => return responder.respond_with_error(error),
                };
                // The child's id reaches the client here and nowhere else, so
                // its own announcement cannot precede this. Once the response
                // is out the child is announced, and the only way `emit_info`
                // fails is a connection that can no longer carry either
                // message.
                responder.respond(
                    v1::ForkSessionResponse::new(forked.id.clone()).config_options(config_options(
                        backend.controls.as_ref(),
                        backend.confinement.as_ref(),
                        forked.child,
                    )),
                )?;
                emit_info(
                    &cx,
                    &forked.id,
                    &forked.attachment.meta,
                    backend.lifecycle.as_deref(),
                )
            })
        })
    }

    /// v2 `session/fork`, unstable: served and advertised (`session.fork`)
    /// only to a client that declared `_meta["it.straus.ego/sessionFork"]`,
    /// since v2 has no standard client capability for it. The inputs are
    /// v2 `session/new`'s; `_meta["it.straus.ego/atMessageId"]` stops the
    /// fork at a message, as on v1.
    pub(super) fn fork_session_v2(
        self: &Arc<Self>,
        request: agent_client_protocol_schema::v2::ForkSessionRequest,
        responder: Responder<agent_client_protocol_schema::v2::ForkSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        use agent_client_protocol_schema::v2;
        if !self.fork_declared() {
            return Box::pin(
                async move { responder.respond_with_error(Error::method_not_found()) },
            );
        }
        let backend = Arc::clone(self);
        Box::pin(async move {
            let dispatcher = cx.clone();
            dispatcher.spawn(async move {
                let parsed = session_roots_v2(&request.cwd, &request.additional_directories)
                    .and_then(|roots| {
                        Ok((
                            roots,
                            mcp_servers_v2(&request.mcp_servers)?,
                            system_prompt_v2(request.system_prompt.as_ref())?,
                        ))
                    });
                let (mut roots, mcp_servers, prompt) = match parsed {
                    Ok(parsed) => parsed,
                    Err(error) => return responder.respond_with_error(error),
                };
                let additional_directories = roots.split_off(1);
                let inputs = ForkInputs {
                    source: v1::SessionId::new(request.session_id.0.clone()),
                    cwd: roots.remove(0),
                    additional_directories,
                    mcp_servers,
                    meta: request.meta,
                    prompt,
                    v2: true,
                };
                let forked = match backend.fork(inputs, &cx).await {
                    Ok(forked) => forked,
                    Err(error) => return responder.respond_with_error(error),
                };
                let options = config_options(
                    backend.controls.as_ref(),
                    backend.confinement.as_ref(),
                    forked.child,
                )
                .map(config_options_v2)
                .unwrap_or_default();
                responder.respond(
                    v2::ForkSessionResponse::new(v2::SessionId::new(forked.id.0.clone()))
                        .config_options(options),
                )
            })
        })
    }
}
