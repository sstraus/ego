//! Handler registration: every ACP method a connection can call, routed to an
//! [`AcpBackend`].
//!
//! The kernel answers `initialize` itself, because the negotiated version is a
//! protocol decision and not a backend one; everything else is the backend's.

use std::sync::Arc;

use agent_client_protocol::{
    Agent, Client, ConnectTo, ConnectionTo, Responder, on_receive_notification, on_receive_request,
};
use agent_client_protocol_schema::{v1, v2};

use crate::backend::{AcpBackend, AuthChoice, AuthKind};
use crate::gate::AcpRouter;
use crate::negotiate::{negotiate, refusal};
use crate::wire::{
    AcpCompactRequest, AcpHoldRequest, AcpRetryRequest, AcpSteerRequest, McpChecked,
};

/// The protocol router over `backend`: every served version, one connection each.
pub fn router<B: AcpBackend>(backend: Arc<B>) -> AcpRouter {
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
/// methods arrive with the v2 turn model (plan Steps 6 to 11).
pub fn v2_agent<B: AcpBackend>(backend: Arc<B>) -> impl ConnectTo<Client> {
    Agent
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
                    let terminal = request
                        .capabilities
                        .auth
                        .as_ref()
                        .is_some_and(|auth| auth.terminal.is_some());
                    backend.initialized_v2(&request);
                    let info = backend.agent_info();
                    responder.respond(
                        v2::InitializeResponse::new(
                            answer,
                            v2::Implementation::new(info.name, info.version),
                        )
                        .capabilities(backend.capabilities_v2())
                        .auth_methods(auth_methods_v2(backend.auth_methods(), terminal)),
                    )
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v2::LoginAuthRequest,
                            responder: agent_client_protocol::v2::Responder<
                    v2::LoginAuthResponse,
                >,
                            _cx| {
                    match login(backend.as_ref(), request.method_id.to_string()).await {
                        Ok(()) => responder.respond(v2::LoginAuthResponse::new()),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |_request: v2::LogoutAuthRequest,
                            responder: agent_client_protocol::v2::Responder<
                    v2::LogoutAuthResponse,
                >,
                            _cx| {
                    match backend.logout().await {
                        Ok(()) => responder.respond(v2::LogoutAuthResponse::new()),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            on_receive_request!(),
        )
        // Session methods hand the backend version-neutral handles, as the v1
        // arm does.
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v2::NewSessionRequest,
                            responder: agent_client_protocol::v2::Responder<
                    v2::NewSessionResponse,
                >,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend
                        .new_session_v2(request, responder.into_raw(), cx.into_raw())
                        .await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v2::PromptRequest,
                            responder: agent_client_protocol::v2::Responder<v2::PromptResponse>,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend
                        .prompt_v2(request, responder.into_raw(), cx.into_raw())
                        .await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v2::ResumeSessionRequest,
                            responder: agent_client_protocol::v2::Responder<
                    v2::ResumeSessionResponse,
                >,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend
                        .resume_session_v2(request, responder.into_raw(), cx.into_raw())
                        .await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v2::ListSessionsRequest,
                            responder: agent_client_protocol::v2::Responder<
                    v2::ListSessionsResponse,
                >,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend
                        .list_sessions_v2(request, responder.into_raw(), cx.into_raw())
                        .await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v2::CancelToolCallRequest,
                            responder: agent_client_protocol::v2::Responder<
                    v2::CancelToolCallResponse,
                >,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend
                        .cancel_tool_call_v2(request, responder.into_raw(), cx.into_raw())
                        .await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v2::CloseSessionRequest,
                            responder: agent_client_protocol::v2::Responder<
                    v2::CloseSessionResponse,
                >,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend
                        .close_session_v2(request, responder.into_raw(), cx.into_raw())
                        .await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v2::DeleteSessionRequest,
                            responder: agent_client_protocol::v2::Responder<
                    v2::DeleteSessionResponse,
                >,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend
                        .delete_session_v2(request, responder.into_raw(), cx.into_raw())
                        .await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v2::SetSessionConfigOptionRequest,
                            responder: agent_client_protocol::v2::Responder<
                    v2::SetSessionConfigOptionResponse,
                >,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend
                        .set_config_option_v2(request, responder.into_raw(), cx.into_raw())
                        .await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v2::ForkSessionRequest,
                            responder: agent_client_protocol::v2::Responder<
                    v2::ForkSessionResponse,
                >,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend
                        .fork_session_v2(request, responder.into_raw(), cx.into_raw())
                        .await
                }
            },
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
        )
        // ego's extension methods. `_it.straus.ego/steer` is not among them:
        // a v2 prompt during work is queued by the standard.
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: AcpRetryRequest,
                            responder: agent_client_protocol::v2::Responder<serde_json::Value>,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend
                        .retry_v2(request, responder.into_raw(), cx.into_raw())
                        .await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: AcpCompactRequest,
                            responder: agent_client_protocol::v2::Responder<serde_json::Value>,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend
                        .compact_v2(request, responder.into_raw(), cx.into_raw())
                        .await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: AcpHoldRequest<false>,
                            responder: agent_client_protocol::v2::Responder<serde_json::Value>,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend
                        .pause_v2(request, responder.into_raw(), cx.into_raw())
                        .await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: AcpHoldRequest<true>,
                            responder: agent_client_protocol::v2::Responder<serde_json::Value>,
                            cx: agent_client_protocol::v2::ConnectionTo<Client>| {
                    backend
                        .release_v2(request, responder.into_raw(), cx.into_raw())
                        .await
                }
            },
            on_receive_request!(),
        )
}

/// Authenticate with `method_id`, refusing an id the backend did not
/// advertise as an agent method. A terminal method is never passed here.
async fn login<B: AcpBackend>(
    backend: &B,
    method_id: String,
) -> Result<(), agent_client_protocol::Error> {
    let known = backend
        .auth_methods()
        .iter()
        .any(|choice| choice.id == method_id && choice.kind == AuthKind::Agent);
    if !known {
        return Err(agent_client_protocol::Error::invalid_params()
            .data(format!("unknown authentication method {method_id}")));
    }
    backend.authenticate(method_id).await
}

fn auth_methods_v2(choices: Vec<AuthChoice>, terminal: bool) -> Vec<v2::AuthMethod> {
    choices
        .into_iter()
        .filter_map(|choice| match choice.kind {
            AuthKind::Terminal { args } if terminal => Some(v2::AuthMethod::Terminal(
                v2::AuthMethodTerminal::new(choice.id, choice.name).args(args),
            )),
            AuthKind::Terminal { .. } => None,
            AuthKind::Agent => Some(v2::AuthMethod::Agent(v2::AuthMethodAgent::new(
                choice.id,
                choice.name,
            ))),
        })
        .collect()
}

/// The v1 methods: like v2, a terminal method only for a client that enabled
/// terminal authentication (`clientCapabilities.auth.terminal`).
fn auth_methods_v1(choices: Vec<AuthChoice>, terminal: bool) -> Vec<v1::AuthMethod> {
    choices
        .into_iter()
        .filter_map(|choice| match choice.kind {
            AuthKind::Terminal { args } if terminal => Some(v1::AuthMethod::Terminal(
                v1::AuthMethodTerminal::new(choice.id, choice.name).args(args),
            )),
            AuthKind::Terminal { .. } => None,
            AuthKind::Agent => Some(v1::AuthMethod::Agent(v1::AuthMethodAgent::new(
                choice.id,
                choice.name,
            ))),
        })
        .collect()
}

/// The ACP v1 agent over `backend`.
pub fn v1_agent<B: AcpBackend>(backend: Arc<B>) -> impl ConnectTo<Client> {
    // Raw on purpose: SDK 2.0 applied no protocol-version wire guard, and the
    // upgrade keeps the v1 wire byte-identical. Handlers keep version-neutral
    // handles (`ConnectionTo<Client>`, `Responder<T>`).
    agent_client_protocol::Builder::new(Agent)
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
                            .auth_methods(auth_methods_v1(backend.auth_methods(), terminal))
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
                    match login(backend.as_ref(), request.method_id.to_string()).await {
                        Ok(()) => responder.respond(v1::AuthenticateResponse::new()),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |McpChecked(request): McpChecked<v1::NewSessionRequest>,
                            responder,
                            cx: ConnectionTo<Client>| {
                    backend.new_session(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v1::ListSessionsRequest,
                            responder,
                            cx: ConnectionTo<Client>| {
                    backend.list_sessions(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |McpChecked(request): McpChecked<v1::LoadSessionRequest>,
                            responder,
                            cx: ConnectionTo<Client>| {
                    backend.load_session(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |McpChecked(request): McpChecked<v1::ResumeSessionRequest>,
                            responder,
                            cx: ConnectionTo<Client>| {
                    backend.resume_session(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |McpChecked(request): McpChecked<v1::ForkSessionRequest>,
                            responder,
                            cx: ConnectionTo<Client>| {
                    backend.fork_session(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v1::DeleteSessionRequest,
                            responder,
                            cx: ConnectionTo<Client>| {
                    backend.delete_session(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v1::CloseSessionRequest,
                            responder,
                            cx: ConnectionTo<Client>| {
                    backend.close_session(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
        .on_receive_notification(
            {
                let backend = Arc::clone(&backend);
                async move |notification: v1::MessageMcpNotification, cx: ConnectionTo<Client>| {
                    backend.mcp_message(notification, cx).await
                }
            },
            on_receive_notification!(),
        )
        .on_receive_notification(
            {
                let backend = Arc::clone(&backend);
                async move |notification: v1::CancelNotification, cx: ConnectionTo<Client>| {
                    backend.cancel(notification, cx).await
                }
            },
            on_receive_notification!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v1::PromptRequest, responder, cx: ConnectionTo<Client>| {
                    backend.prompt(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: AcpSteerRequest,
                            responder: Responder<serde_json::Value>,
                            cx: ConnectionTo<Client>| {
                    backend.steer(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: AcpRetryRequest,
                            responder: Responder<serde_json::Value>,
                            cx: ConnectionTo<Client>| {
                    backend.retry(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: AcpCompactRequest,
                            responder: Responder<serde_json::Value>,
                            cx: ConnectionTo<Client>| {
                    backend.compact(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: AcpHoldRequest<false>,
                            responder: Responder<serde_json::Value>,
                            cx: ConnectionTo<Client>| {
                    backend.pause(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: AcpHoldRequest<true>,
                            responder: Responder<serde_json::Value>,
                            cx: ConnectionTo<Client>| {
                    backend.release(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let backend = Arc::clone(&backend);
                async move |request: v1::SetSessionConfigOptionRequest,
                            responder,
                            cx: ConnectionTo<Client>| {
                    backend.set_config_option(request, responder, cx).await
                }
            },
            on_receive_request!(),
        )
}
