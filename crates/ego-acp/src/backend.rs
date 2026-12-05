//! The port between the protocol kernel and whatever runs the sessions.
//!
//! The kernel owns negotiation, wire types and handler registration; an
//! [`AcpBackend`] owns what each request means. ego's durable sessions are one
//! backend (`ego-acp-durable`); a gateway or a test fake is another.
//!
//! Each method receives the decoded request, the responder for its answer and
//! the connection it arrived on, and returns the work to run on that
//! connection. A backend may answer later (after spawning on the connection),
//! which is why the responder is handed over rather than a value returned.
//! Methods with a default answer `method_not_found`, the same answer a router
//! without that handler would give.

use std::future::Future;
use std::pin::Pin;

use agent_client_protocol::{Client, ConnectionTo, Error, Responder};
use agent_client_protocol_schema::{v1, v2};

use crate::wire::{AcpCompactRequest, AcpHoldRequest, AcpRetryRequest, AcpSteerRequest};

/// The work one handler leaves for its connection.
pub type BackendFuture = Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'static>>;

fn unsupported<T: agent_client_protocol::JsonRpcResponse>(
    responder: Responder<T>,
) -> BackendFuture {
    Box::pin(async move { responder.respond_with_error(Error::method_not_found()) })
}

/// How a client can authenticate, in the one vocabulary both protocol
/// versions render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthChoice {
    pub id: String,
    pub name: String,
    pub kind: AuthKind,
}

/// The two standard authentication method types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthKind {
    /// The client runs the agent program with `args` for the user to log in.
    /// It is never passed to `authenticate` or `auth/login`.
    Terminal { args: Vec<String> },
    /// The agent authenticates itself when asked with this id.
    Agent,
}

/// The outcome of one authentication request.
pub type AuthFuture = Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'static>>;

/// What a session backend answers, per ACP method.
pub trait AcpBackend: Send + Sync + 'static {
    /// The capabilities `initialize` advertises.
    fn capabilities(&self) -> v1::AgentCapabilities;

    /// The implementation `initialize` names.
    fn agent_info(&self) -> v1::Implementation;

    /// The capabilities a v2 `initialize` advertises. Empty until the v2
    /// session surface is served.
    fn capabilities_v2(&self) -> v2::AgentCapabilities {
        v2::AgentCapabilities::new()
    }

    /// The authentication methods `initialize` advertises. The kernel renders
    /// them for each version and refuses any id that is not an `Agent` entry
    /// with `-32602` before [`AcpBackend::authenticate`] is reached.
    fn auth_methods(&self) -> Vec<AuthChoice> {
        Vec::new()
    }

    /// Authenticate with the `Agent` method `method_id`.
    fn authenticate(&self, _method_id: String) -> AuthFuture {
        Box::pin(async { Err(Error::method_not_found()) })
    }

    /// End the authenticated state. Idempotent: logging out when nothing is
    /// authenticated succeeds.
    fn logout(&self) -> AuthFuture {
        Box::pin(async { Ok(()) })
    }

    /// A client completed negotiation with `request`; record what it declared.
    fn initialized(&self, _request: &v1::InitializeRequest) {}

    /// A v2 client completed negotiation with `request`; record what it declared.
    fn initialized_v2(&self, _request: &v2::InitializeRequest) {}

    /// v2 `session/new`.
    fn new_session_v2(
        &self,
        _request: v2::NewSessionRequest,
        responder: Responder<v2::NewSessionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    /// v2 `session/prompt`: answers `messageId` once the prompt is inserted;
    /// the turn ends with `state_update idle`, never with this response.
    fn prompt_v2(
        &self,
        _request: v2::PromptRequest,
        responder: Responder<v2::PromptResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    /// v2 `session/resume`: `replayFrom` replays history and ends it with one
    /// `replay_complete` before the response.
    fn resume_session_v2(
        &self,
        _request: v2::ResumeSessionRequest,
        responder: Responder<v2::ResumeSessionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    /// v2 `session/list`.
    fn list_sessions_v2(
        &self,
        _request: v2::ListSessionsRequest,
        responder: Responder<v2::ListSessionsResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    /// v2 `tool_call/cancel`: cancel one tool call that advertised
    /// `capabilities.cancel`.
    fn cancel_tool_call_v2(
        &self,
        _request: v2::CancelToolCallRequest,
        responder: Responder<v2::CancelToolCallResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    /// v2 `session/close`: cancel the session's work as `session/cancel`
    /// would, send its final `idle`, then free the session on this
    /// connection.
    fn close_session_v2(
        &self,
        _request: v2::CloseSessionRequest,
        responder: Responder<v2::CloseSessionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    /// v2 `_it.straus.ego/retry`: release a live provider backoff. Version 2
    /// has no standard retry request; the extension is the v1 one.
    fn retry_v2(
        &self,
        _request: AcpRetryRequest,
        responder: Responder<serde_json::Value>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    /// v2 `session/delete`, advertised by `session.delete`.
    fn delete_session_v2(
        &self,
        _request: v2::DeleteSessionRequest,
        responder: Responder<v2::DeleteSessionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    /// v2 `_it.straus.ego/compact`: compact on request. The session keeps its
    /// id and the compaction is reported as a standard `compaction_update`.
    fn compact_v2(
        &self,
        _request: AcpCompactRequest,
        responder: Responder<serde_json::Value>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    /// v2 `session/set_config_option`.
    fn set_config_option_v2(
        &self,
        _request: v2::SetSessionConfigOptionRequest,
        responder: Responder<v2::SetSessionConfigOptionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    /// v2 `_it.straus.ego/pause`.
    fn pause_v2(
        &self,
        _request: AcpHoldRequest<false>,
        responder: Responder<serde_json::Value>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    /// v2 `session/fork` (unstable), advertised by `session.fork`.
    fn fork_session_v2(
        &self,
        _request: v2::ForkSessionRequest,
        responder: Responder<v2::ForkSessionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    /// v2 `_it.straus.ego/resume`.
    fn release_v2(
        &self,
        _request: AcpHoldRequest<true>,
        responder: Responder<serde_json::Value>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    /// v2 `session/cancel`.
    fn cancel_v2(
        &self,
        _notification: v2::CancelSessionNotification,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        Box::pin(async { Ok(()) })
    }

    fn new_session(
        &self,
        request: v1::NewSessionRequest,
        responder: Responder<v1::NewSessionResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture;

    fn prompt(
        &self,
        request: v1::PromptRequest,
        responder: Responder<v1::PromptResponse>,
        connection: ConnectionTo<Client>,
    ) -> BackendFuture;

    fn cancel(
        &self,
        _notification: v1::CancelNotification,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        Box::pin(async { Ok(()) })
    }

    fn list_sessions(
        &self,
        _request: v1::ListSessionsRequest,
        responder: Responder<v1::ListSessionsResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    fn load_session(
        &self,
        _request: v1::LoadSessionRequest,
        responder: Responder<v1::LoadSessionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    fn resume_session(
        &self,
        _request: v1::ResumeSessionRequest,
        responder: Responder<v1::ResumeSessionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    fn fork_session(
        &self,
        _request: v1::ForkSessionRequest,
        responder: Responder<v1::ForkSessionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    fn delete_session(
        &self,
        _request: v1::DeleteSessionRequest,
        responder: Responder<v1::DeleteSessionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    fn close_session(
        &self,
        _request: v1::CloseSessionRequest,
        responder: Responder<v1::CloseSessionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    fn set_config_option(
        &self,
        _request: v1::SetSessionConfigOptionRequest,
        responder: Responder<v1::SetSessionConfigOptionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    fn mcp_message(
        &self,
        _notification: v1::MessageMcpNotification,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        Box::pin(async { Ok(()) })
    }

    fn steer(
        &self,
        _request: AcpSteerRequest,
        responder: Responder<serde_json::Value>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    fn retry(
        &self,
        _request: AcpRetryRequest,
        responder: Responder<serde_json::Value>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    fn compact(
        &self,
        _request: AcpCompactRequest,
        responder: Responder<serde_json::Value>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    fn pause(
        &self,
        _request: AcpHoldRequest<false>,
        responder: Responder<serde_json::Value>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }

    fn release(
        &self,
        _request: AcpHoldRequest<true>,
        responder: Responder<serde_json::Value>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        unsupported(responder)
    }
}
