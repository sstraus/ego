//! Version-neutral admission and registration of a session on this connection.

use super::*;
use std::path::PathBuf;

pub(super) struct OpenRoot {
    pub root: RunRoot,
    pub read_only: Option<PathBuf>,
}

/// The admitted resources are kept together until the wire adapter is ready
/// to publish the registration (after replay on v2).
pub(super) struct PreparedOpen {
    pub root: RunRoot,
    pub mcp: Option<Arc<dyn SessionMcpAdmission>>,
    pub pending: Option<SessionConfinementFuture>,
    pub approval: Arc<AtomicBool>,
}

impl PreparedOpen {
    pub fn open(
        self,
        sessions: &Sessions,
        wire: v1::SessionId,
        start: Option<RequestId>,
        run: Option<(ego_core::run::RunId, ego_core::run::RunRevision)>,
    ) -> Option<RegistrationGeneration> {
        sessions.open(wire, self.root, start, run, self.mcp, self.approval)
    }
}

pub(super) enum Replay {
    Resume,
    Load,
    Conversation,
}

pub(super) struct AttachmentInput {
    pub wire: v1::SessionId,
    pub cwd: PathBuf,
    pub additional_directories: Vec<PathBuf>,
    pub mcp_servers: Vec<v1::McpServer>,
    pub meta: Option<ego_acp::ns::Meta>,
    pub prompt: Option<ego_core::config::SessionPromptOptions>,
    pub replay: Replay,
    pub bind_successor: bool,
}

pub(super) struct PreparedAttachment {
    pub named: SessionId,
    pub id: SessionId,
    pub attachment: SessionAttachment,
    pub hold: Option<HoldState>,
    pub opened: PreparedOpen,
    pub prompt: Option<ego_core::config::SessionPromptOptions>,
}

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    pub(super) fn resolve_open_root(
        &self,
        cwd: &Path,
        additional: &[PathBuf],
    ) -> Result<OpenRoot, Error> {
        let root = self.roots.resolve(cwd).map_err(refused_params)?;
        let read_only = admit_read_directory(self.confinement.as_ref(), &root, additional)?;
        Ok(OpenRoot { root, read_only })
    }

    pub(super) fn configure_open_prompt(
        &self,
        session: SessionId,
        prompt: Option<ego_core::config::SessionPromptOptions>,
        unsupported: &str,
    ) -> Result<(), Error> {
        if let Some(options) = prompt {
            self.confinement
                .as_ref()
                .ok_or_else(|| Error::invalid_params().data(unsupported.to_owned()))?
                .configure_prompt(session, options)
                .map_err(|error| control_error(&error))?;
        }
        Ok(())
    }

    pub(super) fn configure_open_directory(
        &self,
        session: SessionId,
        root: &RunRoot,
        directory: Option<&Path>,
    ) -> Result<(), Error> {
        if let Some(directory) = directory
            && let Some(admission) = &self.confinement
        {
            admission
                .configure_read_directory(session, root, directory)
                .map_err(|error| control_error(&error))?;
        }
        Ok(())
    }

    /// All four entry points admit directories, measure confinement and start
    /// MCP through this step. Only new sessions may defer measurement, and
    /// never when an MCP server spawns a process.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn prepare_open(
        &self,
        session: SessionId,
        target: OpenRoot,
        servers: Vec<v1::McpServer>,
        meta: Option<&ego_acp::ns::Meta>,
        defer_measurement: bool,
        held_measurement: bool,
        cx: &ConnectionTo<Client>,
    ) -> Result<PreparedOpen, Error> {
        let OpenRoot { root, read_only } = target;
        // A changed directory must wait for an existing measurement before
        // replacing it; a new session has no measurement to wait for.
        if held_measurement && read_only.is_some() {
            initialize_confinement(self.confinement.as_ref(), session, &root).await?;
        }
        self.configure_open_directory(session, &root, read_only.as_deref())?;
        let measure_now = !defer_measurement || spawns_process(&servers);
        if measure_now {
            initialize_confinement(self.confinement.as_ref(), session, &root).await?;
        }
        let mcp = if defer_measurement && servers.is_empty() {
            None
        } else {
            admit_session_mcp(
                self.mcp_admitter.as_ref(),
                servers,
                cx.clone(),
                self.controls.as_ref(),
                self.confinement.as_ref(),
                session,
                &root,
                meta,
            )
            .await?
        };
        let pending = if measure_now {
            None
        } else {
            self.confinement
                .as_ref()
                .map(|admission| admission.initialize(session, root.clone()))
        };
        Ok(PreparedOpen {
            root,
            mcp,
            pending,
            approval: Arc::new(AtomicBool::new(false)),
        })
    }

    pub(super) async fn prepare_attachment(
        &self,
        input: AttachmentInput,
        lifecycle: &dyn LifecycleOperations,
        cx: &ConnectionTo<Client>,
    ) -> Result<PreparedAttachment, Error> {
        let (named, id) = self
            .select_attachment(&input.wire, input.bind_successor, lifecycle)
            .await?;
        self.prepare_selected_attachment(input, lifecycle, named, id, cx)
            .await
    }

    pub(super) async fn select_attachment(
        &self,
        wire: &v1::SessionId,
        bind_successor: bool,
        lifecycle: &dyn LifecycleOperations,
    ) -> Result<(SessionId, SessionId), Error> {
        let named = parse_session(wire).map_err(|_| super::session::session_not_found(wire))?;
        self.unadmitted.refuse(named)?;
        refuse_child_session(self.controller.as_ref(), named).await?;
        let id = if bind_successor {
            bound_session(lifecycle, named)
        } else {
            named
        };
        if self.sessions.is_busy(wire) {
            return Err(attachment_busy(wire, bind_successor));
        }
        Ok((named, id))
    }

    pub(super) async fn prepare_selected_attachment(
        &self,
        input: AttachmentInput,
        lifecycle: &dyn LifecycleOperations,
        named: SessionId,
        id: SessionId,
        cx: &ConnectionTo<Client>,
    ) -> Result<PreparedAttachment, Error> {
        let AttachmentInput {
            wire,
            cwd,
            additional_directories,
            mcp_servers,
            meta,
            prompt,
            replay,
            bind_successor,
            ..
        } = input;
        let target = self.resolve_open_root(&cwd, &additional_directories)?;
        let held = bind_successor && super::session::holds_session(&self.sessions, &wire);
        if bind_successor {
            let mcp = match replay {
                Replay::Resume | Replay::Conversation => None,
                _ => self.sessions.close(&wire),
            };
            if let Some(mcp) = mcp {
                mcp.close().await;
            }
        }
        let attachment = match replay {
            Replay::Load => lifecycle.load(id, target.root.as_path()).await,
            Replay::Conversation => lifecycle.load_conversation(id, target.root.as_path()).await,
            Replay::Resume => lifecycle.resume(id, target.root.as_path()).await,
        }
        .map_err(|error| match error {
            LifecycleError::Deleted => super::session::session_not_found(&wire),
            _ => lifecycle_error(&error),
        })?;
        let hold = matches!(replay, Replay::Load)
            .then(|| lifecycle.hold(id))
            .transpose()
            .map_err(|error| lifecycle_error(&error))?;
        if !held {
            restore_session_profiles(
                self.controller.as_ref(),
                lifecycle,
                self.confinement.as_ref(),
                id,
                id,
                &target.root,
            )
            .await?;
        }
        let opened = self
            .prepare_open(id, target, mcp_servers, meta.as_ref(), false, held, cx)
            .await?;
        Ok(PreparedAttachment {
            named,
            id,
            attachment,
            hold,
            opened,
            prompt,
        })
    }
}

pub(super) fn attachment_busy(wire: &v1::SessionId, v2: bool) -> Error {
    if v2 {
        Error::new(
            SESSION_BUSY,
            format!("session {wire} already has a turn running on this connection"),
        )
    } else {
        Error::invalid_request().data(format!("session {wire} already has a turn running"))
    }
}
