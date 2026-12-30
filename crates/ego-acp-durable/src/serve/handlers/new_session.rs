//! Session creation and admission shared by the ACP wire versions.

use super::*;
use agent_client_protocol_schema::v2;
use std::path::PathBuf;

mod render;

struct Target {
    root: RunRoot,
    read_only_dir: Option<PathBuf>,
    start: RequestId,
    session: SessionId,
}

struct Created {
    session: SessionId,
    wire: v1::SessionId,
    root: RunRoot,
    profile_meta: Option<ego_acp::ns::Meta>,
    announcement: Option<SessionMeta>,
    pending: Option<SessionConfinementFuture>,
    options: Option<Vec<v1::SessionConfigOption>>,
}

enum NewSession {
    V1(v1::NewSessionRequest),
    V2(v2::NewSessionRequest),
}

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    pub(super) fn new_session_v1(
        self: &Arc<Self>,
        request: v1::NewSessionRequest,
        responder: Responder<v1::NewSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let backend = Arc::clone(self);
        Box::pin(async move {
            cx.clone().spawn(async move {
                match backend.create_session(NewSession::V1(request), &cx).await {
                    Ok(created) => backend.created_v1(created, responder, cx),
                    Err(error) => responder.respond_with_error(error),
                }
            })
        })
    }

    pub(super) fn new_session_v2(
        self: &Arc<Self>,
        request: v2::NewSessionRequest,
        responder: Responder<v2::NewSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let backend = Arc::clone(self);
        Box::pin(async move {
            cx.clone().spawn(async move {
                match backend.create_session(NewSession::V2(request), &cx).await {
                    Ok(created) => backend.created_v2(created, responder, cx),
                    Err(error) => responder.respond_with_error(error),
                }
            })
        })
    }

    fn validate_target(
        &self,
        cwd: &Path,
        additional: &[PathBuf],
        servers: &[v1::McpServer],
    ) -> Result<Target, Error> {
        let OpenRoot {
            root,
            read_only: read_only_dir,
        } = self.resolve_open_root(cwd, additional)?;
        validate_mcp_servers(servers).map_err(refused_params)?;
        let start = RequestId::from_uuid(self.ids.next_uuid());
        Ok(Target {
            root,
            read_only_dir,
            start,
            session: RequestId::session_id(start),
        })
    }

    async fn create_session(
        &self,
        request: NewSession,
        cx: &ConnectionTo<Client>,
    ) -> Result<Created, Error> {
        // Preserve the wire versions' order of validation and id allocation.
        let (target, mut profiles, prompt, servers, meta, v1) = match request {
            NewSession::V1(request) => {
                if !request.additional_directories.is_empty() && self.confinement.is_none() {
                    return Err(Error::invalid_params()
                        .data("this agent does not support additionalDirectories"));
                }
                let target = self.validate_target(
                    &request.cwd,
                    &request.additional_directories,
                    &request.mcp_servers,
                )?;
                let profiles = session_profiles(request.meta.as_ref())?;
                let prompt = session_prompt(request.meta.as_ref())?;
                (
                    target,
                    profiles,
                    prompt,
                    request.mcp_servers,
                    request.meta,
                    true,
                )
            }
            NewSession::V2(request) => {
                let inputs = session_inputs_v2(&request)?;
                let profiles = session_profiles(request.meta.as_ref())?;
                let target = self.validate_target(
                    inputs.cwd(),
                    inputs.additional_roots(),
                    &inputs.mcp_servers,
                )?;
                (
                    target,
                    profiles,
                    inputs.prompt,
                    inputs.mcp_servers,
                    request.meta,
                    false,
                )
            }
        };
        let Target {
            root,
            read_only_dir,
            start,
            session,
        } = target;
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ScopeInput {
            root: PathBuf,
        }
        let requested = ego_acp::ns::get(meta.as_ref(), "writeScope")
            .map(|value| {
                let scope: ScopeInput = serde_json::from_value(value.clone()).map_err(|error| {
                    Error::invalid_params().data(format!(
                        "writeScope must be {{root: absolute_directory}}: {error}"
                    ))
                })?;
                if !scope.root.is_absolute() {
                    return Err(Error::invalid_params().data("writeScope.root must be absolute"));
                }
                Ok(scope.root)
            })
            .transpose()?;
        let scope = match &self.confinement {
            Some(port) => port
                .configure_write_scope(session, &root, requested.as_deref())
                .map_err(|error| control_error(&error))?,
            None if requested.is_some() => {
                return Err(Error::invalid_params().data("writeScope is not supported"));
            }
            None => None,
        };
        if let Some(scope) = &scope {
            profiles
                .get_or_insert_with(SessionProfiles::default)
                .write_scope = Some(scope.clone());
        }
        let wire = v1::SessionId::new(session.to_string());
        self.configure_open_prompt(
            session,
            prompt.clone(),
            if v1 {
                "session prompt selections are not supported"
            } else {
                "systemPrompt is not supported by this agent"
            },
        )?;
        let mut profile_meta = configure_session_profiles(
            profiles.as_ref(),
            self.confinement.as_ref(),
            session,
            &root,
        )?;
        if let Some(scope) = &scope {
            ego_acp::ns::set(
                profile_meta.get_or_insert_with(serde_json::Map::new),
                "writeScope",
                serde_json::json!({"root": scope}),
            );
        }
        self.configure_open_directory(session, &root, read_only_dir.as_deref())?;
        if let Some(directory) = &read_only_dir
            && v1
        {
            ego_acp::ns::set(
                profile_meta.get_or_insert_with(serde_json::Map::new),
                "readOnlyDirectory",
                serde_json::json!(directory),
            );
        }
        // Keep the new session hidden until admission has succeeded.
        let hidden = self.unadmitted.hold(session);
        if let Some(lifecycle) = &self.lifecycle {
            let profiles = SessionProfiles {
                prompt_options: prompt,
                ..profiles.unwrap_or_default()
            };
            lifecycle
                .create_with_id(session, root.as_path().to_path_buf(), profiles)
                .map_err(|error| lifecycle_error(&error))?;
        }
        let mut prepared = match self
            .prepare_open(
                session,
                OpenRoot {
                    root: root.clone(),
                    read_only: None,
                },
                servers,
                meta.as_ref(),
                true,
                false,
                cx,
            )
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => return Err(hidden.discard(self.lifecycle.as_deref(), error).await),
        };
        let pending = prepared.pending.take();
        let _ = prepared.open(&self.sessions, wire.clone(), Some(start), None);
        let announcement = if let Some(lifecycle) = &self.lifecycle {
            Some(
                lifecycle
                    .resume(session, root.as_path())
                    .await
                    .map_err(|error| lifecycle_error(&error))?
                    .meta,
            )
        } else {
            None
        };
        attest_host_trust(meta.as_ref(), self.trust.as_ref(), &root);
        drop(hidden);
        let options = if pending.is_some() {
            if self.controls.is_some() {
                ego_acp::ns::set(
                    profile_meta.get_or_insert_with(serde_json::Map::new),
                    "configOptions",
                    serde_json::json!({"state": "pending"}),
                );
            }
            None
        } else {
            config_options(self.controls.as_ref(), self.confinement.as_ref(), session)
        };
        Ok(Created {
            session,
            wire,
            root,
            profile_meta,
            announcement,
            pending,
            options,
        })
    }
}
