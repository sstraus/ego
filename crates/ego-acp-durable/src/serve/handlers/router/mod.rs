//! Register the supported ACP methods over the durable session handlers.

use super::*;
use agent_client_protocol::{Agent, on_receive_notification, on_receive_request};
use agent_client_protocol_schema::v2;
use ego_acp::negotiate::{negotiate, refusal};
use ego_acp::wire::{
    AcpCompactRequest, AcpHoldRequest, AcpRetryRequest, AcpSteerRequest, McpChecked,
};

macro_rules! v1_request {
    ($backend:ident, $handler:ident, $request:ty) => {{
        let backend = Arc::clone(&$backend);
        async move |request: $request, responder, cx: ConnectionTo<Client>| {
            backend.$handler(request, responder, cx).await
        }
    }};
    ($backend:ident, $handler:ident, checked $request:ty) => {{
        let backend = Arc::clone(&$backend);
        async move |McpChecked(request): McpChecked<$request>,
                    responder,
                    cx: ConnectionTo<Client>| {
            backend.$handler(request, responder, cx).await
        }
    }};
}

macro_rules! v2_request {
    ($backend:ident, $handler:ident, $request:ty, $response:ty) => {{
        let backend = Arc::clone(&$backend);
        async move |request: $request,
                    responder: agent_client_protocol::v2::Responder<$response>,
                    cx: agent_client_protocol::v2::ConnectionTo<Client>| {
            backend
                .$handler(request, responder.into_raw(), cx.into_raw())
                .await
        }
    }};
}

mod extensions;
pub(in crate::serve) use extensions::{ExtensionPorts, extension_capabilities};

/// The protocol router over `backend`: every served version, one connection each.
pub(in crate::serve) fn routes<S, E, C, I>(backend: Arc<DurableBackend<S, E, C, I>>) -> AcpRouter
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    AcpRouter::new(
        Agent
            .protocol_router()
            .with_v1(v1_agent(Arc::clone(&backend)))
            .with_v2(v2_agent(backend)),
    )
}

/// The ACP v2 agent over `backend`.
///
/// The SDK validates a v2 `initialize` before this handler runs, so a request
/// without the required `info` is refused with `invalid_params`. Session
/// methods arrive with the v2 turn model (plan Steps 6 to 11). Provider
/// credentials are managed outside ACP, so v2 exposes neither auth RPC.
fn v2_agent<S, E, C, I>(backend: Arc<DurableBackend<S, E, C, I>>) -> impl ConnectTo<Client>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    let agent = Agent
        .v2()
        .name("ego")
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v2::InitializeRequest,
                            responder: agent_client_protocol::v2::Responder<
                    v2::InitializeResponse,
                >,
                            _cx| {
                    let Ok(answer) = negotiate(request.protocol_version) else {
                        return responder.respond_with_error(refusal(request.protocol_version));
                    };
                    backend.initialized_v2(&request);
                    let info = backend.agent_info();
                    responder.respond(
                        v2::InitializeResponse::new(
                            answer,
                            v2::Implementation::new(info.name, info.version),
                        )
                        .capabilities(backend.capabilities_v2()),
                    )
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            v2_request!(
                backend,
                new_session_v2,
                v2::NewSessionRequest,
                v2::NewSessionResponse
            ),
            on_receive_request!(),
        )
        .on_receive_request(
            v2_request!(backend, prompt_v2, v2::PromptRequest, v2::PromptResponse),
            on_receive_request!(),
        )
        .on_receive_request(
            v2_request!(
                backend,
                resume_session_v2,
                v2::ResumeSessionRequest,
                v2::ResumeSessionResponse
            ),
            on_receive_request!(),
        )
        .on_receive_request(
            v2_request!(
                backend,
                list_sessions_v2,
                v2::ListSessionsRequest,
                v2::ListSessionsResponse
            ),
            on_receive_request!(),
        )
        .on_receive_request(
            v2_request!(
                backend,
                cancel_tool_call_v2,
                v2::CancelToolCallRequest,
                v2::CancelToolCallResponse
            ),
            on_receive_request!(),
        )
        .on_receive_request(
            v2_request!(
                backend,
                close_session_v2,
                v2::CloseSessionRequest,
                v2::CloseSessionResponse
            ),
            on_receive_request!(),
        )
        .on_receive_request(
            v2_request!(
                backend,
                delete_session_v2,
                v2::DeleteSessionRequest,
                v2::DeleteSessionResponse
            ),
            on_receive_request!(),
        )
        .on_receive_request(
            v2_request!(
                backend,
                set_config_option_v2,
                v2::SetSessionConfigOptionRequest,
                v2::SetSessionConfigOptionResponse
            ),
            on_receive_request!(),
        )
        .on_receive_request(
            v2_request!(
                backend,
                fork_session_v2,
                v2::ForkSessionRequest,
                v2::ForkSessionResponse
            ),
            on_receive_request!(),
        )
        .on_receive_notification(
            {
                let backend = Arc::clone(&backend);
                async move |notification: v2::CancelSessionNotification,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend.cancel_v2(notification, cx.into_raw()).await
                }
            },
            on_receive_notification!(),
        );
    agent
        .on_receive_request(
            v2_request!(backend, retry_v1, AcpRetryRequest, serde_json::Value),
            on_receive_request!(),
        )
        .on_receive_request(
            v2_request!(backend, compact_v2, AcpCompactRequest, serde_json::Value),
            on_receive_request!(),
        )
        .on_receive_request(
            v2_request!(backend, hold_v2, AcpHoldRequest<false>, serde_json::Value),
            on_receive_request!(),
        )
        .on_receive_request(
            v2_request!(backend, hold_v2, AcpHoldRequest<true>, serde_json::Value),
            on_receive_request!(),
        )
}

/// The ACP v1 agent over `backend`.
fn v1_agent<S, E, C, I>(backend: Arc<DurableBackend<S, E, C, I>>) -> impl ConnectTo<Client>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    // Raw on purpose: SDK 2.0 applied no protocol-version wire guard, and the
    // upgrade keeps the v1 wire byte-identical. Handlers keep version-neutral
    // handles (`ConnectionTo<Client>`, `Responder<T>`).
    let agent = agent_client_protocol::Builder::new(Agent)
        .name("ego")
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v1::InitializeRequest,
                            responder: Responder<v1::InitializeResponse>,
                            _cx: ConnectionTo<Client>| {
                    let Ok(answer) = negotiate(request.protocol_version) else {
                        return responder.respond_with_error(refusal(request.protocol_version));
                    };
                    let terminal = request.client_capabilities.auth.terminal;
                    backend.initialized(&request);
                    responder.respond(
                        v1::InitializeResponse::new(answer)
                            .agent_capabilities(backend.capabilities())
                            .auth_methods(backend.auth_methods_v1(terminal))
                            .agent_info(Some(backend.agent_info())),
                    )
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v1::AuthenticateRequest,
                            responder: Responder<v1::AuthenticateResponse>,
                            _cx: ConnectionTo<Client>| {
                    match backend.authenticate(request.method_id.to_string()).await {
                        Ok(()) => responder.respond(v1::AuthenticateResponse::new()),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            v1_request!(backend, new_session_v1, checked v1::NewSessionRequest),
            on_receive_request!(),
        )
        .on_receive_request(
            v1_request!(backend, list_sessions_v1, v1::ListSessionsRequest),
            on_receive_request!(),
        )
        .on_receive_request(
            v1_request!(backend, load_session_v1, checked v1::LoadSessionRequest),
            on_receive_request!(),
        )
        .on_receive_request(
            v1_request!(backend, resume_session_v1, checked v1::ResumeSessionRequest),
            on_receive_request!(),
        )
        .on_receive_request(
            v1_request!(backend, fork_session_v1, checked v1::ForkSessionRequest),
            on_receive_request!(),
        )
        .on_receive_request(
            v1_request!(backend, delete_session_v1, v1::DeleteSessionRequest),
            on_receive_request!(),
        )
        .on_receive_request(
            v1_request!(backend, close_session_v1, v1::CloseSessionRequest),
            on_receive_request!(),
        )
        .on_receive_notification(
            {
                let backend = Arc::clone(&backend);
                async move |notification: v1::MessageMcpNotification, cx: ConnectionTo<Client>| {
                    backend.mcp_message_v1(notification, cx).await
                }
            },
            on_receive_notification!(),
        )
        .on_receive_notification(
            {
                let backend = Arc::clone(&backend);
                async move |notification: v1::CancelNotification, cx: ConnectionTo<Client>| {
                    backend.cancel_v1(notification, cx).await
                }
            },
            on_receive_notification!(),
        )
        .on_receive_request(
            v1_request!(backend, prompt_v1, v1::PromptRequest),
            on_receive_request!(),
        )
        .on_receive_request(
            v1_request!(
                backend,
                set_config_option_v1,
                v1::SetSessionConfigOptionRequest
            ),
            on_receive_request!(),
        );
    agent
        .on_receive_request(
            v1_request!(backend, steer_v1, AcpSteerRequest),
            on_receive_request!(),
        )
        .on_receive_request(
            v1_request!(backend, retry_v1, AcpRetryRequest),
            on_receive_request!(),
        )
        .on_receive_request(
            v1_request!(backend, compact_v1, AcpCompactRequest),
            on_receive_request!(),
        )
        .on_receive_request(
            v1_request!(backend, pause_v1, AcpHoldRequest<false>),
            on_receive_request!(),
        )
        .on_receive_request(
            v1_request!(backend, release_v1, AcpHoldRequest<true>),
            on_receive_request!(),
        )
}
