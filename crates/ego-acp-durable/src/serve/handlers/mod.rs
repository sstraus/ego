//! ACP requests over Ego's durable sessions, run controller, trust and sandbox.

use super::*;

mod attach_v1;
mod auth;
mod close_delete;
mod controls;
pub(in crate::serve) use controls::config_option_update_v2;
mod extensions_v2;
mod fork;
mod new_session;
mod open_session;
use open_session::{AttachmentInput, OpenRoot, PreparedAttachment, Replay, attachment_busy};
mod prompt;
mod resume;
mod router;
pub(super) use router::routes;
pub(in crate::serve) use router::{ExtensionPorts, extension_capabilities};
mod session;
mod sessions_v2;

pub(crate) struct DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    controller: Arc<RunController<S, E, C, I>>,
    roots: Arc<dyn RootResolver>,
    spawner: Arc<dyn ExecutionSpawner>,
    ids: Arc<dyn IdSource>,
    bindings_builder: Arc<dyn RunBindingsBuilder>,
    mcp_admitter: Arc<dyn McpSessionAdmitter>,
    compaction: Option<Arc<dyn CompactionCommand>>,
    lifecycle: Option<Arc<dyn LifecycleOperations>>,
    controls: Option<Arc<dyn SessionControls>>,
    confinement: Option<Arc<dyn SessionConfinementAdmission>>,
    trust: Option<Arc<dyn SessionTrustAdmission>>,
    notices: AcpNotices,
    auth: Option<Arc<dyn crate::auth::AuthPort>>,
    sessions: Sessions,
    unadmitted: UnadmittedSessions,
    client_capabilities: Arc<Mutex<ClientInit>>,
    advertises_compaction: bool,
    advertises_lifecycle: bool,
    prompt_handler: PromptHandler,
    v2_turns: V2Turns,
}

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        controller: Arc<RunController<S, E, C, I>>,
        roots: Arc<dyn RootResolver>,
        spawner: Arc<dyn ExecutionSpawner>,
        ids: Arc<dyn IdSource>,
        bindings_builder: Arc<dyn RunBindingsBuilder>,
        mcp_admitter: Arc<dyn McpSessionAdmitter>,
        compaction: Option<Arc<dyn CompactionCommand>>,
        lifecycle: Option<Arc<dyn LifecycleOperations>>,
        controls: Option<Arc<dyn SessionControls>>,
        confinement: Option<Arc<dyn SessionConfinementAdmission>>,
        trust: Option<Arc<dyn SessionTrustAdmission>>,
        notices: AcpNotices,
        auth: Option<Arc<dyn crate::auth::AuthPort>>,
    ) -> Self {
        let sessions = Sessions::new(controller.retention().completed_receipts());
        let unadmitted = UnadmittedSessions {
            store_root: lifecycle
                .as_ref()
                .and_then(|service| service.storage_root()),
            ..UnadmittedSessions::default()
        };
        let client_capabilities = Arc::new(Mutex::new(ClientInit::default()));
        let advertises_compaction = compaction.is_some();
        let advertises_lifecycle = lifecycle.is_some();
        let prompt_handler = prompt_turn::prompt_handler(
            sessions.clone(),
            unadmitted.clone(),
            Arc::clone(&controller),
            Arc::clone(&spawner),
            Arc::clone(&ids),
            Arc::clone(&bindings_builder),
            Arc::clone(&client_capabilities),
            controls.clone(),
            confinement.clone(),
            trust.clone(),
            lifecycle.clone(),
            advertises_compaction,
        );
        Self {
            controller,
            roots,
            spawner,
            ids,
            bindings_builder,
            mcp_admitter,
            compaction,
            lifecycle,
            controls,
            confinement,
            trust,
            notices,
            auth,
            sessions,
            unadmitted,
            client_capabilities,
            advertises_compaction,
            advertises_lifecycle,
            prompt_handler,
            v2_turns: V2Turns::default(),
        }
    }
}

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    /// Audio is advertised only when every selectable model takes it.
    pub(super) fn prompt_audio_advertised(&self) -> bool {
        self.controls.as_ref().is_some_and(|controls| {
            controls.audio_input(None) == ego_core::control::AudioInput::Supported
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
    fn capabilities(&self) -> v1::AgentCapabilities {
        let fork = self
            .client_capabilities
            .lock()
            .expect("initialize capability lock poisoned")
            .session_fork;
        let audio = self.prompt_audio_advertised();
        let mut caps = capabilities(
            self.advertises_compaction,
            self.advertises_lifecycle,
            fork,
            audio,
        );
        if self
            .confinement
            .as_ref()
            .is_some_and(|port| port.supports_write_scope())
        {
            ego_acp::ns::set(
                caps.meta.get_or_insert_with(Default::default),
                "writeScope",
                serde_json::json!({"version": 1, "acknowledgement": "session/new"}),
            );
        }
        caps
    }

    fn agent_info(&self) -> v1::Implementation {
        v1::Implementation::new("ego", env!("CARGO_PKG_VERSION"))
    }

    fn capabilities_v2(&self) -> agent_client_protocol_schema::v2::AgentCapabilities {
        use agent_client_protocol_schema::v2;
        let fork = self
            .client_capabilities
            .lock()
            .expect("initialize capability lock poisoned")
            .session_fork;
        let session = session_input_capabilities_v2()
            .prompt(prompt_capabilities_v2(self.prompt_audio_advertised()));
        // `session/close` and `session/set_config_option` are baseline;
        // delete and the unstable fork are advertised as the backing
        // lifecycle (and, for fork, the client's declaration) allow.
        let session = if self.advertises_lifecycle {
            session
                .delete(
                    v2::SessionDeleteCapabilities::new()
                        .meta(ego_acp::ns::one("force", serde_json::json!(true))),
                )
                .fork(fork.then(|| {
                    v2::SessionForkCapabilities::new()
                        .meta(ego_acp::ns::one("atMessage", serde_json::json!(true)))
                }))
        } else {
            session
        };
        v2::AgentCapabilities::new()
            .session(session)
            .meta(extensions_v2(V2Ports {
                compaction: self.advertises_compaction,
                lifecycle: self.advertises_lifecycle,
                profiles: self.confinement.is_some(),
                write_scope: self
                    .confinement
                    .as_ref()
                    .is_some_and(|port| port.supports_write_scope()),
                trust: self.trust.is_some(),
                rate_limits: self.bindings_builder.rate_limits().is_some(),
            }))
    }

    fn initialized_v2(&self, request: &agent_client_protocol_schema::v2::InitializeRequest) {
        let mut client = self
            .client_capabilities
            .lock()
            .expect("initialize capability lock poisoned");
        client
            .capabilities
            .capture_initialize_v2(&request.capabilities);
        client.host = Some(HostClient {
            name: request.info.name.clone(),
            version: request.info.version.clone(),
        });
        // A custom capability lives in `_meta`; accepted on the capabilities
        // object and on the request itself.
        let declared = |meta: Option<&serde_json::Map<String, serde_json::Value>>| {
            meta.and_then(|meta| meta.get(ego_acp::ns::CARD_REPLAY))
                .and_then(|card| card.get("version"))
                .and_then(serde_json::Value::as_u64)
                == Some(1)
        };
        client.card_replay =
            declared(request.capabilities.meta.as_ref()) || declared(request.meta.as_ref());
        client.session_fork = fork::session_fork_declared(request.capabilities.meta.as_ref());
    }

    fn cancel_v2(
        &self,
        notification: agent_client_protocol_schema::v2::CancelSessionNotification,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        use agent_client_protocol_schema::v2;
        let session = v1::SessionId::new(notification.session_id.0.clone());
        // Nothing is in flight, so no turn of this cancel will report `idle`. The
        // client can still wait for one, for example after a retried prompt.
        self.sessions.while_v2_idle(&session, None, || {
            self.v2_turns.send_state(
                &connection,
                &session,
                v2::StateUpdate::Idle(v2::IdleStateUpdate::new()),
            );
        });
        self.sessions.cancel_queued_v2(&session, false);
        self.cancel_v1(v1::CancelNotification::new(session), connection)
    }

    fn initialized(&self, request: &v1::InitializeRequest) {
        let mut client = self
            .client_capabilities
            .lock()
            .expect("initialize capability lock poisoned");
        client
            .capabilities
            .capture_initialize(&request.client_capabilities);
        client.session_fork =
            fork::session_fork_declared(request.client_capabilities.meta.as_ref());
        client.host = request.client_info.as_ref().map(|info| HostClient {
            name: info.name.clone(),
            version: info.version.clone(),
        });
    }
}
