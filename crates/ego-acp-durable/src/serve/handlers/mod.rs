//! The durable backend: ego's sessions, run controller, trust and sandbox
//! behind the kernel's [`AcpBackend`] port. One module per method family.

use super::*;

mod auth;
mod controls;
mod extensions_v2;
mod fork;
mod prompt;
mod resume;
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

impl<S, E, C, I> AcpBackend for DurableBackend<S, E, C, I>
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
        capabilities(
            self.advertises_compaction,
            self.advertises_lifecycle,
            fork,
            audio,
        )
    }

    fn agent_info(&self) -> v1::Implementation {
        v1::Implementation::new("ego", env!("CARGO_PKG_VERSION"))
    }

    fn auth_methods(&self) -> Vec<ego_acp::backend::AuthChoice> {
        self.auth_methods_durable()
    }

    fn authenticate(&self, method_id: String) -> ego_acp::backend::AuthFuture {
        self.authenticate_durable(method_id)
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
            meta.and_then(|meta| meta.get(crate::project::CARD_REPLAY_CAPABILITY))
                .and_then(|card| card.get("version"))
                .and_then(serde_json::Value::as_u64)
                == Some(1)
        };
        client.card_replay =
            declared(request.capabilities.meta.as_ref()) || declared(request.meta.as_ref());
        client.session_fork = fork::session_fork_declared(request.capabilities.meta.as_ref());
    }

    fn close_session_v2(
        &self,
        request: agent_client_protocol_schema::v2::CloseSessionRequest,
        responder: Responder<agent_client_protocol_schema::v2::CloseSessionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.close_session_v2_durable(request, responder, connection)
    }

    fn delete_session_v2(
        &self,
        request: agent_client_protocol_schema::v2::DeleteSessionRequest,
        responder: Responder<agent_client_protocol_schema::v2::DeleteSessionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.delete_session_v2_durable(request, responder, connection)
    }

    fn set_config_option_v2(
        &self,
        request: agent_client_protocol_schema::v2::SetSessionConfigOptionRequest,
        responder: Responder<agent_client_protocol_schema::v2::SetSessionConfigOptionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.set_config_option_v2_durable(request, responder, connection)
    }

    fn fork_session_v2(
        &self,
        request: agent_client_protocol_schema::v2::ForkSessionRequest,
        responder: Responder<agent_client_protocol_schema::v2::ForkSessionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.fork_session_v2_durable(request, responder, connection)
    }

    fn list_sessions_v2(
        &self,
        request: agent_client_protocol_schema::v2::ListSessionsRequest,
        responder: Responder<agent_client_protocol_schema::v2::ListSessionsResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.list_sessions_v2_durable(request, responder, connection)
    }

    fn cancel_tool_call_v2(
        &self,
        request: agent_client_protocol_schema::v2::CancelToolCallRequest,
        responder: Responder<agent_client_protocol_schema::v2::CancelToolCallResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.cancel_tool_call_v2_durable(request, responder, connection)
    }

    fn resume_session_v2(
        &self,
        request: agent_client_protocol_schema::v2::ResumeSessionRequest,
        responder: Responder<agent_client_protocol_schema::v2::ResumeSessionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.resume_session_v2_durable(request, responder, connection)
    }

    fn new_session_v2(
        &self,
        request: agent_client_protocol_schema::v2::NewSessionRequest,
        responder: Responder<agent_client_protocol_schema::v2::NewSessionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.new_session_v2_durable(request, responder, connection)
    }

    fn prompt_v2(
        &self,
        request: agent_client_protocol_schema::v2::PromptRequest,
        responder: Responder<agent_client_protocol_schema::v2::PromptResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.prompt_v2_durable(request, responder, connection)
    }

    fn retry_v2(
        &self,
        request: AcpRetryRequest,
        responder: Responder<serde_json::Value>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        // The same control on both versions: the wire session id names the
        // turn whose provider backoff ends.
        self.retry_v1(request, responder, connection)
    }

    fn compact_v2(
        &self,
        request: AcpCompactRequest,
        responder: Responder<serde_json::Value>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.compact_v2_durable(request, responder, connection)
    }

    fn pause_v2(
        &self,
        request: AcpHoldRequest<false>,
        responder: Responder<serde_json::Value>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.hold_v2(request, responder, connection)
    }

    fn release_v2(
        &self,
        request: AcpHoldRequest<true>,
        responder: Responder<serde_json::Value>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.hold_v2(request, responder, connection)
    }

    fn cancel_v2(
        &self,
        notification: agent_client_protocol_schema::v2::CancelSessionNotification,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        let session = v1::SessionId::new(notification.session_id.0.clone());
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

    fn new_session(
        &self,
        request: v1::NewSessionRequest,
        responder: Responder<v1::NewSessionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.new_session_v1(request, responder, connection)
    }

    fn list_sessions(
        &self,
        request: v1::ListSessionsRequest,
        responder: Responder<v1::ListSessionsResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.list_sessions_v1(request, responder, connection)
    }

    fn load_session(
        &self,
        request: v1::LoadSessionRequest,
        responder: Responder<v1::LoadSessionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.load_session_v1(request, responder, connection)
    }

    fn resume_session(
        &self,
        request: v1::ResumeSessionRequest,
        responder: Responder<v1::ResumeSessionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.resume_session_v1(request, responder, connection)
    }

    fn fork_session(
        &self,
        request: v1::ForkSessionRequest,
        responder: Responder<v1::ForkSessionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.fork_session_v1(request, responder, connection)
    }

    fn delete_session(
        &self,
        request: v1::DeleteSessionRequest,
        responder: Responder<v1::DeleteSessionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.delete_session_v1(request, responder, connection)
    }

    fn close_session(
        &self,
        request: v1::CloseSessionRequest,
        responder: Responder<v1::CloseSessionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.close_session_v1(request, responder, connection)
    }

    fn mcp_message(
        &self,
        notification: v1::MessageMcpNotification,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.mcp_message_v1(notification, connection)
    }

    fn cancel(
        &self,
        notification: v1::CancelNotification,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.cancel_v1(notification, connection)
    }

    fn prompt(
        &self,
        request: v1::PromptRequest,
        responder: Responder<v1::PromptResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.prompt_v1(request, responder, connection)
    }

    fn steer(
        &self,
        request: AcpSteerRequest,
        responder: Responder<serde_json::Value>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.steer_v1(request, responder, connection)
    }

    fn retry(
        &self,
        request: AcpRetryRequest,
        responder: Responder<serde_json::Value>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.retry_v1(request, responder, connection)
    }

    fn compact(
        &self,
        request: AcpCompactRequest,
        responder: Responder<serde_json::Value>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.compact_v1(request, responder, connection)
    }

    fn pause(
        &self,
        request: AcpHoldRequest<false>,
        responder: Responder<serde_json::Value>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.pause_v1(request, responder, connection)
    }

    fn release(
        &self,
        request: AcpHoldRequest<true>,
        responder: Responder<serde_json::Value>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.release_v1(request, responder, connection)
    }

    fn set_config_option(
        &self,
        request: v1::SetSessionConfigOptionRequest,
        responder: Responder<v1::SetSessionConfigOptionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.set_config_option_v1(request, responder, connection)
    }
}
