#[path = "legacy_sse.rs"]
mod legacy_sse;

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ego_core::config::{McpHttpConfig, McpServerName};
use ego_core::generator::attempt::DeliveryCertainty;
use ego_core::generator::types::ToolDescriptor;
use ego_core::permit::{DuplexSettlement, HttpHeader, HttpRequest};
use futures::StreamExt;
use futures::stream::BoxStream;
use http::{HeaderName, HeaderValue};
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResponse, CallToolResult,
    CancelledNotificationParam, ClientCapabilities, ClientConfig, ClientJsonRpcMessage,
    ClientRequest, ElicitationCapability, FormElicitationCapability, GetPromptRequest,
    GetPromptRequestParams, GetPromptResponse, GetPromptResult, Implementation, ListPromptsRequest,
    ListResourcesRequest, ListToolsRequest, PaginatedRequestParams, Prompt, ProtocolVersion,
    ReadResourceRequest, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
    RequestId, Resource, ServerCapabilities, ServerJsonRpcMessage, ServerResult,
};
use rmcp::service::{PeerRequestOptions, RunningService, ServiceError};
use rmcp::transport::common::client_side_sse::NeverRetry;
use rmcp::transport::streamable_http_client::{
    SseError, StreamableHttpClient, StreamableHttpClientTransport,
    StreamableHttpClientTransportConfig, StreamableHttpError, StreamableHttpPostResponse,
};
use rmcp::{ClientLifecycleMode, RoleClient, serve_client_with_lifecycle};
use sse_stream::SseStream;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::compat::FuturesAsyncReadCompatExt;

use crate::http::{AdmittedMcpHttpProfile, header, path_and_query};
use crate::stdio::SharedDuplex;
use crate::{
    McpAcpEffects, McpDuplexEffects, McpError, McpFailure, McpHttpEffects, McpHttpEnd,
    McpHttpPurpose, McpHttpSettlement, McpManualOutcome, McpRequestId, McpTaskState,
};

pub const MCP_PROTOCOL_REVISION: &str = "2026-07-28";
const MAX_JSON_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Bytes of an HTTP error body that reach the model.
const MAX_STATUS_BODY_BYTES: usize = 512;

/// The capabilities ego declares. `tasks` adds the MCP Tasks extension
/// (`io.modelcontextprotocol/tasks`); it is declared only on an HTTP session
/// whose options ask for it.
pub(crate) fn client_capabilities(tasks: bool) -> ClientCapabilities {
    let builder = ClientCapabilities::builder().enable_elicitation_with(
        ElicitationCapability::new()
            .with_form(FormElicitationCapability::new().with_schema_validation(true)),
    );
    if tasks {
        builder.enable_tasks().build()
    } else {
        builder.build()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct McpClientOptions {
    max_sse_event_size: usize,
    deadline: Instant,
    tasks: bool,
    skills: bool,
}

impl McpClientOptions {
    /// List the server's remote skills (`skills/list`, SEP-2640) during
    /// inventory: the owner's per-server opt-in. Nothing else is fetched.
    #[must_use]
    pub fn with_skills(mut self, skills: bool) -> Self {
        self.skills = skills;
        self
    }

    /// Declare the MCP Tasks extension on an HTTP session. Stdio and ACP
    /// sessions never declare it: each call there spawns and settles its own
    /// server, so a task would be gone before its first poll.
    #[must_use]
    pub fn with_tasks(mut self, tasks: bool) -> Self {
        self.tasks = tasks;
        self
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn new(max_sse_event_size: usize, deadline: Instant) -> Result<Self, McpError> {
        if max_sse_event_size == 0 || deadline <= Instant::now() {
            return Err(McpError::new(
                McpFailure::InvalidValue,
                "invalid MCP client options",
            ));
        }
        Ok(Self {
            max_sse_event_size,
            deadline,
            tasks: false,
            skills: false,
        })
    }
}

struct ActiveHttpRequest {
    request_id: McpRequestId,
}

#[derive(Default)]
struct ClientControl {
    cancelled: AtomicBool,
    operation_claimed: AtomicBool,
    active: Mutex<Option<ActiveHttpRequest>>,
    active_protocol_request: Mutex<Option<RequestId>>,
    settlements: Mutex<Vec<McpHttpSettlement>>,
}

impl ClientControl {
    fn register(
        self: &Arc<Self>,
        request_id: McpRequestId,
        effects: Arc<dyn McpHttpEffects>,
    ) -> Result<ActiveHttpGuard, McpError> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(McpError::new(
                McpFailure::Cancelled,
                "MCP client was cancelled",
            ));
        }
        let mut active = self
            .active
            .lock()
            .map_err(|_| McpError::new(McpFailure::Transport, "MCP request lock poisoned"))?;
        if active.is_some() {
            return Err(McpError::new(
                McpFailure::Protocol,
                "an MCP client operation is already active",
            ));
        }
        *active = Some(ActiveHttpRequest {
            request_id: request_id.clone(),
        });
        Ok(ActiveHttpGuard {
            request_id,
            effects,
            control: Arc::clone(self),
            finished: false,
        })
    }

    fn finish(&self, request_id: &McpRequestId, settlement: McpHttpSettlement) {
        if let Ok(mut active) = self.active.lock()
            && active
                .as_ref()
                .is_some_and(|active| &active.request_id == request_id)
        {
            active.take();
        }
        self.record(settlement);
    }

    fn record(&self, settlement: McpHttpSettlement) {
        if let Ok(mut settlements) = self.settlements.lock()
            && !settlements
                .iter()
                .any(|known| known.request_id() == settlement.request_id())
        {
            settlements.push(settlement);
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    fn settlements(&self) -> Vec<McpHttpSettlement> {
        self.settlements
            .lock()
            .map_or_else(|_| Vec::new(), |settlements| settlements.clone())
    }
}

struct ActiveHttpGuard {
    request_id: McpRequestId,
    effects: Arc<dyn McpHttpEffects>,
    control: Arc<ClientControl>,
    finished: bool,
}

impl ActiveHttpGuard {
    async fn cancel(mut self) -> Result<(), McpError> {
        self.finished = true;
        let settlement = self.effects.cancel(self.request_id.clone()).await?;
        self.control.finish(&self.request_id, settlement);
        Ok(())
    }

    async fn timeout(mut self) -> Result<(), McpError> {
        self.finished = true;
        let settlement = self.effects.timeout(self.request_id.clone()).await?;
        if settlement.request_id() != &self.request_id || settlement.end() != McpHttpEnd::TimedOut {
            return Err(McpError::new(
                McpFailure::InvalidResponse,
                "MCP HTTP timeout returned an invalid settlement",
            ));
        }
        self.control.finish(&self.request_id, settlement);
        Ok(())
    }

    async fn settle(mut self) -> Result<(), McpError> {
        self.finished = true;
        let settlement = self.effects.settle(self.request_id.clone()).await?;
        self.control.finish(&self.request_id, settlement);
        Ok(())
    }
}

struct DiscoverDropGuard {
    control: Arc<ClientControl>,
    armed: bool,
}

impl DiscoverDropGuard {
    fn new(control: Arc<ClientControl>) -> Self {
        Self {
            control,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DiscoverDropGuard {
    fn drop(&mut self) {
        if self.armed {
            self.control.cancel();
        }
    }
}

impl Drop for ActiveHttpGuard {
    fn drop(&mut self) {
        if self.finished || self.control.cancelled.load(Ordering::Acquire) {
            return;
        }
        if let Ok(settlement) =
            futures::executor::block_on(self.effects.settle(self.request_id.clone()))
        {
            self.control.finish(&self.request_id, settlement);
        }
    }
}

#[derive(Clone)]
pub struct McpClientCancellation {
    control: Arc<ClientControl>,
}

impl McpClientCancellation {
    pub fn cancel(&self) {
        self.control.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.control.cancelled.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
struct EgoStreamableHttpClient {
    server: McpServerName,
    url: url::Url,
    profile: AdmittedMcpHttpProfile,
    effects: Arc<dyn McpHttpEffects>,
    options: McpClientOptions,
    control: Arc<ClientControl>,
}

impl StreamableHttpClient for EgoStreamableHttpClient {
    type Error = McpError;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.post_message_with_max_sse_event_size(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            self.options.max_sse_event_size,
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        if session_id.is_some() {
            return Err(unexpected("MCP HTTP sessions are disabled"));
        }
        if uri.as_ref() != self.url.as_str() {
            return Err(unexpected("rmcp requested an unadmitted MCP URI"));
        }
        if max_sse_event_size == 0 || max_sse_event_size != self.options.max_sse_event_size {
            return Err(unexpected("rmcp changed the admitted SSE event bound"));
        }
        if self.control.cancelled.load(Ordering::Acquire) {
            return Err(StreamableHttpError::Client(McpError::new(
                McpFailure::Cancelled,
                "MCP client was cancelled",
            )));
        }

        let body = serde_json::to_vec(&message).map_err(StreamableHttpError::Deserialize)?;
        let mut headers = Vec::with_capacity(custom_headers.len() + 3);
        headers.push(http_header(
            "accept",
            b"application/json, text/event-stream".to_vec(),
        )?);
        headers.push(http_header("content-type", b"application/json".to_vec())?);
        if let Some(token) = auth_header {
            headers.push(http_header(
                "authorization",
                format!("Bearer {token}").into_bytes(),
            )?);
        }
        for (name, value) in custom_headers {
            if name.as_str().eq_ignore_ascii_case("mcp-session-id") {
                return Err(unexpected("MCP HTTP session header is disabled"));
            }
            headers.push(http_header(name.as_str(), value.as_bytes().to_vec())?);
        }
        let request = HttpRequest::new("POST", &path_and_query(&self.url), headers, body).map_err(
            |error| {
                StreamableHttpError::Client(McpError::new(
                    McpFailure::InvalidValue,
                    error.to_string(),
                ))
            },
        )?;
        let call = self
            .profile
            .prepare(
                &self.server,
                McpHttpPurpose::Protocol,
                &self.url,
                request,
                self.options.deadline,
            )
            .map_err(StreamableHttpError::Client)?;
        let request_id = call.request_id().clone();
        let guard = self
            .control
            .register(request_id, Arc::clone(&self.effects))
            .map_err(StreamableHttpError::Client)?;
        let mut execute = self.effects.execute(call);
        let outcome = tokio::select! {
            biased;
            () = wait_cancelled(Arc::clone(&self.control)) => (None, false),
            () = tokio::time::sleep_until(tokio::time::Instant::from_std(self.options.deadline)) => {
                (None, true)
            }
            response = &mut execute => (Some(response), false),
        };
        let response = match outcome.0 {
            Some(response) => response.map_err(StreamableHttpError::Client)?,
            None => {
                drop(execute);
                if outcome.1 {
                    guard.timeout().await.map_err(StreamableHttpError::Client)?;
                } else {
                    guard.cancel().await.map_err(StreamableHttpError::Client)?;
                }
                return Err(StreamableHttpError::Client(McpError::new(
                    if outcome.1 {
                        McpFailure::Transport
                    } else {
                        McpFailure::Cancelled
                    },
                    if outcome.1 {
                        "MCP request deadline elapsed"
                    } else {
                        "MCP client was cancelled"
                    },
                )));
            }
        };
        if response.header_value("mcp-session-id").is_some() {
            return Err(unexpected("MCP server attempted to establish a session"));
        }
        let status = response.status();
        let auth_refusal = match status {
            401 => Some(
                "authentication was refused. Ask the operator to check the credentials configured for this server",
            ),
            403 => Some(
                "access was refused. Ask the operator to check access to this server or operation",
            ),
            _ => None,
        };
        if let Some(reason) = auth_refusal {
            // A refusal body or challenge may echo credentials. Use only the status.
            drop(response);
            guard.settle().await.map_err(StreamableHttpError::Client)?;
            return Err(StreamableHttpError::Client(McpError::with_delivery(
                McpFailure::Transport,
                format!(
                    "the server answered HTTP {status}: {reason}. Retrying unchanged will not help"
                ),
                DeliveryCertainty::PossiblySent,
            )));
        }
        if matches!(status, 202 | 204) {
            guard.settle().await.map_err(StreamableHttpError::Client)?;
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        let content_type = response
            .header_value("content-type")
            .map(|value| String::from_utf8_lossy(value).into_owned());
        let retry_after = response
            .header_value("retry-after")
            .map(|value| plain_text(&String::from_utf8_lossy(value)));
        if content_type
            .as_deref()
            .is_some_and(|value| value.starts_with("text/event-stream"))
        {
            let body = response
                .into_body()
                .ok_or_else(|| unexpected("SSE response omitted its body"))?;
            return Ok(StreamableHttpPostResponse::Sse(
                bounded_sse_stream(body, max_sse_event_size, self.options.deadline, guard),
                None,
            ));
        }
        if !(200..300).contains(&status) {
            // A JSON-RPC error body is the server's own answer and is kept.
            let bytes = response
                .into_bytes(MAX_JSON_RESPONSE_BYTES)
                .await
                .map_err(StreamableHttpError::Client)?;
            let answer = serde_json::from_slice::<ServerJsonRpcMessage>(&bytes);
            guard.settle().await.map_err(StreamableHttpError::Client)?;
            return match answer {
                Ok(message) => Ok(StreamableHttpPostResponse::Json(message, None)),
                Err(_) => Err(StreamableHttpError::Client(http_status_error(
                    status,
                    retry_after.as_deref(),
                    &bytes,
                ))),
            };
        }
        if content_type
            .as_deref()
            .is_some_and(|value| value.starts_with("application/json"))
        {
            let bytes = response
                .into_bytes(MAX_JSON_RESPONSE_BYTES)
                .await
                .map_err(StreamableHttpError::Client)?;
            let message = serde_json::from_slice::<ServerJsonRpcMessage>(&bytes)
                .map_err(StreamableHttpError::Deserialize)?;
            guard.settle().await.map_err(StreamableHttpError::Client)?;
            return Ok(StreamableHttpPostResponse::Json(message, None));
        }
        Err(StreamableHttpError::UnexpectedContentType(content_type))
    }

    async fn delete_session(
        &self,
        _uri: Arc<str>,
        _session_id: Arc<str>,
        _auth_header: Option<String>,
        _custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        Err(StreamableHttpError::ServerDoesNotSupportDeleteSession)
    }

    async fn get_stream(
        &self,
        _uri: Arc<str>,
        _session_id: Option<Arc<str>>,
        _last_event_id: Option<String>,
        _auth_header: Option<String>,
        _custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<
        BoxStream<'static, Result<sse_stream::Sse, SseError>>,
        StreamableHttpError<Self::Error>,
    > {
        Err(StreamableHttpError::ServerDoesNotSupportSse)
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        _uri: Arc<str>,
        _session_id: Option<Arc<str>>,
        _last_event_id: Option<String>,
        _auth_header: Option<String>,
        _custom_headers: HashMap<HeaderName, HeaderValue>,
        _max_sse_event_size: usize,
    ) -> Result<
        BoxStream<'static, Result<sse_stream::Sse, SseError>>,
        StreamableHttpError<Self::Error>,
    > {
        Err(StreamableHttpError::ServerDoesNotSupportSse)
    }
}

fn http_header(name: &str, value: Vec<u8>) -> Result<HttpHeader, StreamableHttpError<McpError>> {
    header(name, value).map_err(StreamableHttpError::Client)
}

/// The server answered an MCP request with a non-success HTTP status and no
/// JSON-RPC body. The answer reached the server, so delivery is uncertain.
fn http_status_error(status: u16, retry_after: Option<&str>, body: &[u8]) -> McpError {
    let mut message = format!("the server answered HTTP {status}");
    if let Some(wait) = retry_after {
        message.push_str(&format!(" (Retry-After: {wait})"));
    }
    let excerpt = plain_text(&String::from_utf8_lossy(
        &body[..body.len().min(MAX_STATUS_BODY_BYTES)],
    ));
    if !excerpt.is_empty() {
        message.push_str(": ");
        message.push_str(&excerpt);
    }
    McpError::with_delivery(
        McpFailure::Transport,
        message,
        DeliveryCertainty::PossiblySent,
    )
}

fn plain_text(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Turn an rmcp request failure into the sentence the model reads. The server's
/// own words stay; rmcp's type names and wrapper text do not.
fn service_error(error: ServiceError) -> McpError {
    match error {
        ServiceError::TransportSend(failure) => {
            match failure.error.downcast::<StreamableHttpError<McpError>>() {
                Ok(inner) => match *inner {
                    StreamableHttpError::Client(error) => error,
                    StreamableHttpError::Deserialize(error) => McpError::with_delivery(
                        McpFailure::InvalidResponse,
                        format!(
                            "the server answered with a body that is not a valid MCP message: {error}"
                        ),
                        DeliveryCertainty::PossiblySent,
                    ),
                    other => McpError::with_delivery(
                        McpFailure::Transport,
                        other.to_string(),
                        DeliveryCertainty::PossiblySent,
                    ),
                },
                Err(other) => McpError::with_delivery(
                    McpFailure::Transport,
                    other.to_string(),
                    DeliveryCertainty::PossiblySent,
                ),
            }
        }
        ServiceError::TransportClosed => McpError::with_delivery(
            McpFailure::Transport,
            "the server closed the connection before it answered",
            DeliveryCertainty::PossiblySent,
        ),
        ServiceError::Timeout { timeout } => McpError::with_delivery(
            McpFailure::Transport,
            format!(
                "the server did not answer within {} seconds",
                timeout.as_secs()
            ),
            DeliveryCertainty::PossiblySent,
        ),
        ServiceError::McpError(data) => McpError::with_delivery(
            McpFailure::Protocol,
            format!(
                "the server refused the call with JSON-RPC error {}: {}",
                data.code.0, data.message
            ),
            DeliveryCertainty::DefinitelySent,
        ),
        other => McpError::new(McpFailure::Protocol, other.to_string()),
    }
}

fn unexpected(message: &'static str) -> StreamableHttpError<McpError> {
    StreamableHttpError::UnexpectedServerResponse(message.into())
}

#[derive(Debug)]
struct SseEventSizeLimiter {
    max_size: usize,
    retained_size: usize,
    line_size: usize,
    line_is_comment: bool,
    previous_was_cr: bool,
}

impl SseEventSizeLimiter {
    fn new(max_size: usize) -> Self {
        Self {
            max_size,
            retained_size: 0,
            line_size: 0,
            line_is_comment: false,
            previous_was_cr: false,
        }
    }

    fn observe(&mut self, chunk: &[u8]) -> Result<(), std::io::Error> {
        for &byte in chunk {
            if self.previous_was_cr {
                self.previous_was_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            match byte {
                b'\r' => {
                    self.finish_line()?;
                    self.previous_was_cr = true;
                }
                b'\n' => self.finish_line()?,
                _ => {
                    if self.line_size == 0 {
                        self.line_is_comment = byte == b':';
                    }
                    self.line_size = self.line_size.saturating_add(1);
                    self.check_limit()?;
                }
            }
        }
        Ok(())
    }

    fn finish_line(&mut self) -> Result<(), std::io::Error> {
        if self.line_size == 0 {
            self.retained_size = 0;
        } else if !self.line_is_comment {
            self.retained_size = self
                .retained_size
                .saturating_add(self.line_size)
                .saturating_add(1);
        }
        self.line_size = 0;
        self.line_is_comment = false;
        self.check_limit()
    }

    fn check_limit(&self) -> Result<(), std::io::Error> {
        if self.retained_size.saturating_add(self.line_size) > self.max_size {
            Err(std::io::Error::other(format!(
                "SSE event exceeded the maximum size of {} bytes",
                self.max_size
            )))
        } else {
            Ok(())
        }
    }
}

fn bounded_sse_stream(
    body: crate::McpHttpBody,
    max_event_size: usize,
    deadline: Instant,
    guard: ActiveHttpGuard,
) -> BoxStream<'static, Result<sse_stream::Sse, SseError>> {
    struct State {
        body: crate::McpHttpBody,
        limiter: SseEventSizeLimiter,
        guard: Option<ActiveHttpGuard>,
    }
    let bytes = futures::stream::unfold(
        Some(State {
            body,
            limiter: SseEventSizeLimiter::new(max_event_size),
            guard: Some(guard),
        }),
        move |state| async move {
            let mut state = state?;
            let control = Arc::clone(&state.guard.as_ref()?.control);
            let outcome = tokio::select! {
                biased;
                () = wait_cancelled(control) => (None, false),
                () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                    (None, true)
                }
                item = state.body.next() => (Some(item), false),
            };
            match outcome.0 {
                None => {
                    drop(state.body);
                    let guard = state.guard.take()?;
                    let termination = if outcome.1 {
                        guard.timeout().await
                    } else {
                        guard.cancel().await
                    };
                    match termination {
                        Ok(()) => None,
                        Err(error) => Some((Err(std::io::Error::other(error)), None)),
                    }
                }
                Some(item) => match item {
                    Some(Ok(chunk)) => match state.limiter.observe(&chunk) {
                        Ok(()) => Some((Ok(Cursor::new(chunk)), Some(state))),
                        Err(error) => {
                            if let Some(guard) = state.guard.take() {
                                let _ = guard.settle().await;
                            }
                            Some((Err(error), None))
                        }
                    },
                    Some(Err(error)) => {
                        if let Some(guard) = state.guard.take() {
                            let _ = guard.settle().await;
                        }
                        Some((Err(std::io::Error::other(error)), None))
                    }
                    None => {
                        let guard = state.guard.take()?;
                        match guard.settle().await {
                            Ok(()) => None,
                            Err(error) => Some((Err(std::io::Error::other(error)), None)),
                        }
                    }
                },
            }
        },
    );
    SseStream::from_bytes_stream(bytes).boxed()
}

enum PendingTransport {
    Http {
        config: McpHttpConfig,
        profile: AdmittedMcpHttpProfile,
        effects: Arc<dyn McpHttpEffects>,
    },
    Stdio {
        effects: Box<dyn McpDuplexEffects>,
    },
    Acp {
        stream: tokio::io::DuplexStream,
    },
}

struct AcpConnection {
    id: String,
    effects: Arc<dyn McpAcpEffects>,
    bridge: tokio::task::JoinHandle<()>,
}

impl Drop for AcpConnection {
    fn drop(&mut self) {
        self.bridge.abort();
        self.effects.disconnect(&self.id);
    }
}

enum ClientState {
    Pending(PendingTransport),
    Running {
        service: RunningService<RoleClient, ClientConfig>,
        duplex: Option<SharedDuplex>,
    },
    Failed {
        duplex: Option<SharedDuplex>,
    },
    Empty,
}

pub struct McpClient {
    server: McpServerName,
    options: McpClientOptions,
    control: Arc<ClientControl>,
    state: ClientState,
    acp: Option<AcpConnection>,
    identity_retry: Arc<tokio::sync::Mutex<bool>>,
}

// This is TUIC's explicit identity contract, not a generic cache of error prose.
// The gate is scoped to an admitted connection, never shared across servers.
fn identity_action(params: &serde_json::Value) -> Option<&str> {
    let (name, args) = if params["name"] == "call_tool" {
        (
            &params["arguments"]["tool_name"],
            &params["arguments"]["arguments"],
        )
    } else {
        (&params["name"], &params["arguments"])
    };
    if name != "agent" {
        return None;
    }
    args["action"]
        .as_str()
        .filter(|action| matches!(*action, "inbox" | "register"))
}

fn identity_context_refused(result: &CallToolResult) -> bool {
    if result.is_error != Some(true) {
        return false;
    }
    let body = result.structured_content.clone().or_else(|| {
        let [block] = result.content.as_slice() else {
            return None;
        };
        serde_json::from_str::<serde_json::Value>(&block.as_text()?.text).ok()
    });
    body.is_some_and(|body| {
        body["code"] == "identity_context_required"
            && body["effect"] == "not_started"
            && (body["retryable"] == false
                || body["repair"]["max_attempts"]
                    .as_u64()
                    .is_some_and(|bound| bound <= 1))
    })
}

pub(crate) struct McpClientInventory {
    pub(crate) capabilities: ServerCapabilities,
    /// What the server said about itself at `initialize`, verbatim.
    pub(crate) instructions: Option<String>,
    pub(crate) tools: Vec<ToolDescriptor>,
    pub(crate) annotations: std::collections::BTreeMap<String, serde_json::Value>,
    pub(crate) resources: Vec<Resource>,
    pub(crate) prompts: Vec<Prompt>,
    /// Entries from `skills/list`, only when the owner opted the server in
    /// and it declared the skills extension. Metadata only: no skill file is
    /// read during inventory.
    pub(crate) skills: Option<Vec<rmcp::model::Skill>>,
    /// Why skills were not listed, or which listed entries were dropped.
    pub(crate) skill_diagnostics: Vec<String>,
    pub(crate) expires_at: Option<Instant>,
}

struct CurrentList<T> {
    items: Vec<T>,
    minimum_ttl_ms: Option<u64>,
}

impl McpClient {
    pub fn connect_http(
        server: McpServerName,
        config: McpHttpConfig,
        options: McpClientOptions,
        effects: Arc<dyn McpHttpEffects>,
    ) -> Result<Self, McpError> {
        config
            .validate()
            .map_err(|error| McpError::new(McpFailure::InvalidValue, error.to_string()))?;
        let profile = AdmittedMcpHttpProfile::initial(&server, config.url.as_url())?;
        Ok(Self {
            server,
            options,
            control: Arc::new(ClientControl::default()),
            state: ClientState::Pending(PendingTransport::Http {
                config,
                profile,
                effects,
            }),
            acp: None,
            identity_retry: Arc::default(),
        })
    }

    pub fn connect_stdio(
        server: McpServerName,
        options: McpClientOptions,
        effects: Box<dyn McpDuplexEffects>,
    ) -> Result<Self, McpError> {
        Ok(Self {
            server,
            options,
            control: Arc::new(ClientControl::default()),
            state: ClientState::Pending(PendingTransport::Stdio { effects }),
            acp: None,
            identity_retry: Arc::default(),
        })
    }

    pub fn connect_acp(
        server: McpServerName,
        options: McpClientOptions,
        connection_id: String,
        effects: Arc<dyn McpAcpEffects>,
    ) -> Result<Self, McpError> {
        if connection_id.is_empty() {
            effects.disconnect(&connection_id);
            return Err(McpError::new(
                McpFailure::InvalidValue,
                "empty ACP MCP connection id",
            ));
        }
        let (stream, host_stream) = tokio::io::duplex(64 * 1024);
        let bridge = tokio::spawn(acp_bridge(
            host_stream,
            connection_id.clone(),
            Arc::clone(&effects),
        ));
        Ok(Self {
            server,
            options,
            control: Arc::new(ClientControl::default()),
            state: ClientState::Pending(PendingTransport::Acp { stream }),
            identity_retry: Arc::default(),
            acp: Some(AcpConnection {
                id: connection_id,
                effects,
                bridge,
            }),
        })
    }

    /// Fresh HTTP/one-shot stdio clients share their admitted server's identity
    /// failure until that context is replaced or an explicit register succeeds.
    pub(crate) fn with_identity_retry(
        mut self,
        identity_retry: Arc<tokio::sync::Mutex<bool>>,
    ) -> Self {
        self.identity_retry = identity_retry;
        self
    }

    pub(crate) fn set_identity_retry(&mut self, identity_retry: Arc<tokio::sync::Mutex<bool>>) {
        self.identity_retry = identity_retry;
    }

    /// Give a retained ACP client fresh authority and a fresh deadline for one call.
    pub fn begin_acp_operation(&mut self, options: McpClientOptions) -> Result<(), McpError> {
        if self.acp.is_none() || !matches!(self.state, ClientState::Running { .. }) {
            return Err(McpError::new(
                McpFailure::Protocol,
                "ACP MCP connection is not running",
            ));
        }
        self.options = options;
        self.control = Arc::new(ClientControl::default());
        Ok(())
    }

    /// Start one request on a retained stdio channel with fresh cancellation and deadline.
    pub(crate) fn begin_stdio_operation(
        &mut self,
        options: McpClientOptions,
    ) -> Result<(), McpError> {
        if !matches!(
            self.state,
            ClientState::Running {
                duplex: Some(_),
                ..
            }
        ) {
            return Err(McpError::new(
                McpFailure::Transport,
                "stdio MCP connection is not running",
            ));
        }
        self.options = options;
        self.control = Arc::new(ClientControl::default());
        Ok(())
    }

    pub fn cancellation(&self) -> McpClientCancellation {
        McpClientCancellation {
            control: Arc::clone(&self.control),
        }
    }

    pub async fn discover(&mut self) -> Result<(), McpError> {
        if self.control.cancelled.load(Ordering::Acquire) {
            return Err(McpError::new(
                McpFailure::Cancelled,
                "MCP client was cancelled",
            ));
        }
        let state = std::mem::replace(&mut self.state, ClientState::Empty);
        let lifecycle = ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        };
        let tasks = self.options.tasks
            && matches!(state, ClientState::Pending(PendingTransport::Http { .. }));
        let client_info = ClientConfig::new(
            client_capabilities(tasks),
            Implementation::new("ego", env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(ProtocolVersion::V_2026_07_28);
        match state {
            ClientState::Pending(PendingTransport::Http {
                config,
                profile,
                effects,
            }) => {
                if config.profile == ego_core::config::McpHttpProfile::LegacySse {
                    let mut drop_guard = DiscoverDropGuard::new(Arc::clone(&self.control));
                    let outcome = async {
                        let transport = legacy_sse::LegacySse::open(
                            self.server.clone(),
                            config,
                            profile,
                            effects,
                            self.options,
                            Arc::clone(&self.control),
                        )
                        .await?;
                        let info = ClientConfig::new(
                            ClientCapabilities::default(),
                            Implementation::new("ego", env!("CARGO_PKG_VERSION")),
                        )
                        .with_protocol_version(ProtocolVersion::V_2024_11_05);
                        serve_client_with_lifecycle(
                            info,
                            transport,
                            ClientLifecycleMode::Initialize,
                        )
                        .await
                        .map_err(|error| McpError::new(McpFailure::Protocol, error.to_string()))
                    }
                    .await;
                    drop_guard.disarm();
                    return match outcome {
                        Ok(service) => {
                            self.state = ClientState::Running {
                                service,
                                duplex: None,
                            };
                            Ok(())
                        }
                        Err(error) => {
                            self.state = ClientState::Failed { duplex: None };
                            Err(error)
                        }
                    };
                }
                let backend = EgoStreamableHttpClient {
                    server: self.server.clone(),
                    url: config.url.as_url().clone(),
                    profile,
                    effects,
                    options: self.options,
                    control: Arc::clone(&self.control),
                };
                let mut transport_config =
                    StreamableHttpClientTransportConfig::with_uri(config.url.as_url().as_str())
                        .max_sse_event_size(self.options.max_sse_event_size)
                        .reinit_on_expired_session(false);
                transport_config.allow_stateless = true;
                transport_config.retry_config = Arc::new(NeverRetry::default());
                let transport =
                    StreamableHttpClientTransport::with_client(backend, transport_config);
                let mut drop_guard = DiscoverDropGuard::new(Arc::clone(&self.control));
                let outcome = serve_client_with_lifecycle(client_info, transport, lifecycle).await;
                drop_guard.disarm();
                match outcome {
                    Ok(service) => {
                        self.state = ClientState::Running {
                            service,
                            duplex: None,
                        };
                        Ok(())
                    }
                    Err(error) => {
                        self.state = ClientState::Failed { duplex: None };
                        Err(discover_error(error))
                    }
                }
            }
            ClientState::Pending(PendingTransport::Stdio { effects }) => {
                let duplex = effects.open(self.server.clone()).await?;
                let shared = SharedDuplex::new(duplex);
                let transport = shared.clone().compat();
                // A dropped/timed-out discovery still owns the child for reap.
                self.state = ClientState::Failed {
                    duplex: Some(shared.clone()),
                };
                // Reconnection can run deep inside a tool request. Poll discovery
                // in its own task so its stack does not add to that request's.
                // Dropping the set aborts discovery if its owner is cancelled.
                let mut task = tokio::task::JoinSet::new();
                task.spawn(serve_client_with_lifecycle(
                    client_info,
                    transport,
                    lifecycle,
                ));
                let outcome = task
                    .join_next()
                    .await
                    .ok_or_else(|| {
                        McpError::new(McpFailure::Protocol, "MCP discovery task was lost")
                    })?
                    .map_err(|error| McpError::new(McpFailure::Protocol, error.to_string()))?;
                match outcome {
                    Ok(service) => {
                        self.state = ClientState::Running {
                            service,
                            duplex: Some(shared),
                        };
                        Ok(())
                    }
                    Err(error) => {
                        self.state = ClientState::Failed {
                            duplex: Some(shared),
                        };
                        Err(discover_error(error))
                    }
                }
            }
            ClientState::Pending(PendingTransport::Acp { stream }) => {
                let (read, write) = tokio::io::split(stream);
                let transport =
                    rmcp::transport::async_rw::AsyncRwTransport::<RoleClient, _, _>::new_client(
                        read, write,
                    );
                match serve_client_with_lifecycle(client_info, transport, lifecycle).await {
                    Ok(service) => {
                        self.state = ClientState::Running {
                            service,
                            duplex: None,
                        };
                        Ok(())
                    }
                    Err(error) => {
                        self.state = ClientState::Failed { duplex: None };
                        Err(discover_error(error))
                    }
                }
            }
            other => {
                self.state = other;
                Err(McpError::new(
                    McpFailure::Protocol,
                    "MCP discovery may run exactly once",
                ))
            }
        }
    }

    pub async fn list_tools(&mut self) -> Result<Vec<ToolDescriptor>, McpError> {
        if self.control.cancelled.load(Ordering::Acquire) {
            return Err(McpError::new(
                McpFailure::Cancelled,
                "MCP client was cancelled",
            ));
        }
        if !matches!(&self.state, ClientState::Running { .. }) {
            return Err(McpError::new(
                McpFailure::Protocol,
                "MCP client has not discovered its server",
            ));
        }
        self.claim_operation()?;
        let options = self.options;
        let control = Arc::clone(&self.control);
        let service = self.running_service_mut()?;
        let tools = Self::list_current_tools(service, options, control).await?;
        Ok(project_tools(tools.items))
    }

    pub(crate) async fn inventory(&mut self) -> Result<McpClientInventory, McpError> {
        if self.control.cancelled.load(Ordering::Acquire) {
            return Err(McpError::new(
                McpFailure::Cancelled,
                "MCP client was cancelled",
            ));
        }
        if !matches!(&self.state, ClientState::Running { .. }) {
            return Err(McpError::new(
                McpFailure::Protocol,
                "MCP client has not discovered its server",
            ));
        }
        self.claim_operation()?;
        let options = self.options;
        let control = Arc::clone(&self.control);
        let service = self.running_service_mut()?;
        let peer = service.peer_info().ok_or_else(|| {
            McpError::new(
                McpFailure::Protocol,
                "MCP discovery returned no server capabilities",
            )
        })?;
        let capabilities = peer.capabilities.clone();
        // A server that describes what it is for and how its tools should be
        // preferred says so here and nowhere else. Dropping it left the tool
        // descriptions as the only thing a model ever learned about a foreign
        // surface.
        let instructions = peer.instructions.clone();
        let tools = if capabilities.tools.is_some() {
            Self::list_current_tools(service, options, Arc::clone(&control)).await?
        } else {
            CurrentList::empty()
        };
        let resources = if capabilities.resources.is_some() {
            Self::list_current_resources(service, options, Arc::clone(&control)).await?
        } else {
            CurrentList::empty()
        };
        let prompts = if capabilities.prompts.is_some() {
            Self::list_current_prompts(service, options, Arc::clone(&control)).await?
        } else {
            CurrentList::empty()
        };
        let mut skill_diagnostics = Vec::new();
        // Clients issue skills/list only after observing the declaration, and
        // a declaring server must also declare resources.
        let skills = if !options.skills {
            None
        } else if !capabilities.supports_skills() {
            skill_diagnostics.push(
                "remote skills are enabled but the server does not declare the io.modelcontextprotocol/skills extension".to_owned(),
            );
            None
        } else if capabilities.resources.is_none() {
            skill_diagnostics.push(
                "the server declares the skills extension without the resources capability, so its skills cannot be read; none are listed".to_owned(),
            );
            None
        } else {
            Some(Self::list_current_skills(service, options, control).await?)
        };
        let minimum_ttl_ms = [
            tools.minimum_ttl_ms,
            resources.minimum_ttl_ms,
            prompts.minimum_ttl_ms,
            skills.as_ref().and_then(|skills| skills.minimum_ttl_ms),
        ]
        .into_iter()
        .flatten()
        .min();
        let expires_at = minimum_ttl_ms
            .map(std::time::Duration::from_millis)
            .map(|ttl| {
                Instant::now().checked_add(ttl).ok_or_else(|| {
                    McpError::new(McpFailure::InvalidValue, "MCP cache expiry overflowed")
                })
            })
            .transpose()?;
        let annotations = tools
            .items
            .iter()
            .filter_map(|tool| {
                tool.annotations.as_ref().map(|annotations| {
                    (
                        tool.name.to_string(),
                        serde_json::to_value(annotations).expect("MCP annotations serialize"),
                    )
                })
            })
            .collect();
        Ok(McpClientInventory {
            capabilities,
            instructions,
            tools: project_tools(tools.items),
            annotations,
            resources: resources.items,
            prompts: prompts.items,
            skills: skills.map(|skills| skills.items),
            skill_diagnostics,
            expires_at,
        })
    }

    /// One `skills/get` round (SEP-2640): the entry of the skill whose
    /// `SKILL.md` is at `uri`, whether or not the server lists it.
    pub async fn get_skill_once(
        &mut self,
        uri: &str,
    ) -> Result<rmcp::model::GetSkillResult, McpError> {
        self.claim_operation()?;
        let options = self.options;
        let control = Arc::clone(&self.control);
        let service = self.running_service_mut()?;
        if !service
            .peer_info()
            .is_some_and(|peer| peer.capabilities.supports_skills())
        {
            return Err(McpError::with_delivery(
                McpFailure::Authority,
                "skills/get: the discovered server does not declare the io.modelcontextprotocol/skills extension",
                DeliveryCertainty::DefinitelyUnsent,
            ));
        }
        let request = ClientRequest::GetSkillRequest(rmcp::model::GetSkillRequest::new(
            rmcp::model::GetSkillRequestParams::new(uri),
        ));
        match Self::send_current_request(service, request, options, control).await? {
            ServerResult::GetSkillResult(result) => Ok(result),
            _ => Err(McpError::new(
                McpFailure::Protocol,
                "MCP server returned an unexpected skills/get response",
            )),
        }
    }

    /// Perform one manual tools/call round. Input-required is returned to the
    /// durable continuation owner and is never fulfilled automatically.
    pub async fn call_tool_once(
        &mut self,
        params: CallToolRequestParams,
        egress: Option<&dyn ego_core::egress::EgressFilter>,
    ) -> Result<McpManualOutcome<CallToolResult>, McpError> {
        self.call_tool_once_for(params, egress, None).await
    }

    /// [`Self::call_tool_once`] for the durable tool item `tool_call`. Over
    /// MCP-over-ACP the bridge sends it as the `mcp/message` `toolCallId`;
    /// no other transport sends it.
    pub async fn call_tool_once_for(
        &mut self,
        params: CallToolRequestParams,
        egress: Option<&dyn ego_core::egress::EgressFilter>,
        tool_call: Option<&str>,
    ) -> Result<McpManualOutcome<CallToolResult>, McpError> {
        self.claim_operation()?;
        let wire = serde_json::to_value(&params)?;
        Self::filter_egress(self.server.as_str(), &wire, egress).await?;
        let action = identity_action(&wire);
        let gate = Arc::clone(&self.identity_retry);
        // Serialize identity reads/repairs so concurrent identical inbox calls
        // cannot all pass the check before the first refusal arrives.
        let mut identity = if action.is_some() {
            Some(gate.lock().await)
        } else {
            None
        };
        if action == Some("inbox") && identity.as_deref().is_some_and(|blocked| *blocked) {
            return Err(McpError::with_delivery(
                McpFailure::Authority,
                "MCP inbox retry blocked: identity_context_required; reconnect with host-issued context or explicitly register an external protocol session before retrying",
                ego_core::generator::attempt::DeliveryCertainty::DefinitelyUnsent,
            ));
        }
        let correlation = wire["_meta"]["tuic/call_id"]
            .as_str()
            .and_then(|id| uuid::Uuid::parse_str(id).ok());
        if let Some(id) = correlation {
            tracing::info!(client_call_id = %id, server = %self.server, "MCP tool call started");
        }
        let params = match tool_call.filter(|_| self.acp.is_some()) {
            Some(id) => with_acp_tool_call(params, id)?,
            None => params,
        };
        let outcome = self.call_tool_round(params).await;
        if let Ok(McpManualOutcome::Complete(result)) = &outcome
            && let Some(blocked) = identity.as_deref_mut()
        {
            if action == Some("register") && result.is_error != Some(true) {
                *blocked = false;
            } else if action == Some("inbox") && identity_context_refused(result) {
                *blocked = true;
            }
        }
        if let Some(id) = correlation {
            let observation = if outcome.is_ok() {
                "reply_observed"
            } else {
                "error_effect_unknown"
            };
            tracing::info!(client_call_id = %id, server = %self.server, observation, "MCP tool call settled");
        }
        outcome
    }

    /// Fetch the current definition of a collapsed inner tool before the
    /// selected dispatch. The selected permit seals this one read; it spends
    /// no operation authority and is refused once the dispatch was claimed.
    pub(crate) async fn lookup_tool_schema_once(
        &mut self,
        lookup: &str,
        arguments: serde_json::Map<String, serde_json::Value>,
        egress: Option<&dyn ego_core::egress::EgressFilter>,
    ) -> Result<CallToolResult, McpError> {
        if self.control.operation_claimed.load(Ordering::Acquire) {
            return Err(McpError::new(
                McpFailure::Authority,
                "collapsed schema lookup must precede the selected dispatch",
            ));
        }
        let params = CallToolRequestParams::new(lookup.to_owned()).with_arguments(arguments);
        Self::filter_egress(
            self.server.as_str(),
            &serde_json::to_value(&params)?,
            egress,
        )
        .await?;
        match self.call_tool_round(params).await? {
            McpManualOutcome::Complete(result) => Ok(result),
            _ => Err(McpError::new(
                McpFailure::Protocol,
                "collapsed schema lookup did not return a complete result",
            )),
        }
    }

    /// The user's egress filter may refuse a tools/call before any byte is sent.
    async fn filter_egress(
        server: &str,
        wire: &serde_json::Value,
        egress: Option<&dyn ego_core::egress::EgressFilter>,
    ) -> Result<(), McpError> {
        let Some(filter) = egress else {
            return Ok(());
        };
        filter
            .filter(ego_core::egress::EgressRequest {
                direction: "mcp_call",
                destination: server,
                payload: wire.clone(),
                turn: None,
                scope: None,
            })
            .await
            .map_err(|message| {
                McpError::with_delivery(
                    McpFailure::Authority,
                    message,
                    ego_core::generator::attempt::DeliveryCertainty::DefinitelyUnsent,
                )
            })
    }

    async fn call_tool_round(
        &mut self,
        params: CallToolRequestParams,
    ) -> Result<McpManualOutcome<CallToolResult>, McpError> {
        if matches!(
            self.state,
            ClientState::Running {
                duplex: Some(_),
                ..
            }
        ) {
            let options = self.options;
            let control = Arc::clone(&self.control);
            let request = ClientRequest::CallToolRequest(CallToolRequest::new(params));
            let result =
                Self::send_current_request(self.running_service_mut()?, request, options, control)
                    .await?;
            let response = match result {
                ServerResult::CallToolResult(result) => CallToolResponse::Complete(result),
                ServerResult::InputRequiredResult(result) => {
                    CallToolResponse::InputRequired(result)
                }
                ServerResult::CreateTaskResult(result) => CallToolResponse::Task(result),
                _ => {
                    return Err(McpError::new(
                        McpFailure::Protocol,
                        "unexpected stdio MCP response",
                    ));
                }
            };
            return McpManualOutcome::from_call(response, false);
        }
        let tasks = self.options.tasks;
        let service = self.running_service_mut()?;
        let response = service
            .call_tool_once(params)
            .await
            .map_err(service_error)?;
        McpManualOutcome::from_call(response, tasks)
    }

    /// One `tasks/get` round for a task this session created. HTTP only.
    pub async fn get_task_once(&mut self, task_id: &str) -> Result<McpTaskState, McpError> {
        self.claim_operation()?;
        if !self.options.tasks {
            return Err(McpError::new(
                McpFailure::Authority,
                "MCP Tasks were not declared for this client",
            ));
        }
        let service = self.running_service_mut()?;
        if !service
            .peer_info()
            .is_some_and(|peer| peer.capabilities.supports_tasks())
        {
            return Err(McpError::new(
                McpFailure::Authority,
                "the discovered server did not advertise MCP Tasks",
            ));
        }
        let result = service
            .get_task(rmcp::model::GetTaskParams::new(task_id))
            .await
            .map_err(|error| McpError::new(McpFailure::Protocol, error.to_string()))?;
        McpTaskState::from_rmcp(task_id, result.task)
    }

    /// Send one form response to a task this session created. The acknowledgement
    /// is not terminal and does not imply that the next poll reflects the update.
    pub async fn update_task_once(
        &mut self,
        params: rmcp::model::UpdateTaskParams,
    ) -> Result<(), McpError> {
        self.claim_operation()?;
        if !self.options.tasks {
            return Err(McpError::new(
                McpFailure::Authority,
                "MCP Tasks were not declared for this client",
            ));
        }
        let service = self.running_service_mut()?;
        if !service
            .peer_info()
            .is_some_and(|peer| peer.capabilities.supports_tasks())
        {
            return Err(McpError::new(
                McpFailure::Authority,
                "the discovered server did not advertise MCP Tasks",
            ));
        }
        service
            .update_task(params)
            .await
            .map_err(|error| McpError::new(McpFailure::Protocol, error.to_string()))
    }

    /// One `tasks/cancel` round for a task this session created. HTTP only.
    /// The acknowledgement does not guarantee that the server stops the task.
    pub async fn cancel_task_once(&mut self, task_id: &str) -> Result<(), McpError> {
        self.claim_operation()?;
        if !self.options.tasks {
            return Err(McpError::new(
                McpFailure::Authority,
                "MCP Tasks were not declared for this client",
            ));
        }
        let service = self.running_service_mut()?;
        service
            .cancel_task(rmcp::model::CancelTaskParams::new(task_id))
            .await
            .map_err(|error| McpError::new(McpFailure::Protocol, error.to_string()))
    }

    /// Perform one manual resources/read round without entering rmcp's MRTR
    /// loop.
    pub async fn read_resource_once(
        &mut self,
        params: ReadResourceRequestParams,
    ) -> Result<McpManualOutcome<ReadResourceResult>, McpError> {
        self.claim_operation()?;
        if matches!(
            self.state,
            ClientState::Running {
                duplex: Some(_),
                ..
            }
        ) {
            let options = self.options;
            let control = Arc::clone(&self.control);
            let request = ClientRequest::ReadResourceRequest(ReadResourceRequest::new(params));
            let result =
                Self::send_current_request(self.running_service_mut()?, request, options, control)
                    .await?;
            let response = match result {
                ServerResult::ReadResourceResult(result) => ReadResourceResponse::Complete(result),
                ServerResult::InputRequiredResult(result) => {
                    ReadResourceResponse::InputRequired(result)
                }
                _ => {
                    return Err(McpError::new(
                        McpFailure::Protocol,
                        "unexpected stdio MCP response",
                    ));
                }
            };
            return McpManualOutcome::from_resource(response);
        }
        let service = self.running_service_mut()?;
        let response = service
            .read_resource_once(params)
            .await
            .map_err(|error| McpError::new(McpFailure::Protocol, error.to_string()))?;
        McpManualOutcome::from_resource(response)
    }

    /// Perform one manual prompts/get round without entering rmcp's MRTR loop.
    pub async fn get_prompt_once(
        &mut self,
        params: GetPromptRequestParams,
    ) -> Result<McpManualOutcome<GetPromptResult>, McpError> {
        self.claim_operation()?;
        if matches!(
            self.state,
            ClientState::Running {
                duplex: Some(_),
                ..
            }
        ) {
            let options = self.options;
            let control = Arc::clone(&self.control);
            let request = ClientRequest::GetPromptRequest(GetPromptRequest::new(params));
            let result =
                Self::send_current_request(self.running_service_mut()?, request, options, control)
                    .await?;
            let response = match result {
                ServerResult::GetPromptResult(result) => GetPromptResponse::Complete(result),
                ServerResult::InputRequiredResult(result) => {
                    GetPromptResponse::InputRequired(result)
                }
                _ => {
                    return Err(McpError::new(
                        McpFailure::Protocol,
                        "unexpected stdio MCP response",
                    ));
                }
            };
            return McpManualOutcome::from_prompt(response);
        }
        let service = self.running_service_mut()?;
        let response = service
            .get_prompt_once(params)
            .await
            .map_err(|error| McpError::new(McpFailure::Protocol, error.to_string()))?;
        McpManualOutcome::from_prompt(response)
    }

    fn running_service_mut(
        &mut self,
    ) -> Result<&mut RunningService<RoleClient, ClientConfig>, McpError> {
        if self.control.cancelled.load(Ordering::Acquire) {
            return Err(McpError::new(
                McpFailure::Cancelled,
                "MCP client was cancelled",
            ));
        }
        let ClientState::Running { service, .. } = &mut self.state else {
            return Err(McpError::new(
                McpFailure::Protocol,
                "MCP client has not discovered its server",
            ));
        };
        Ok(service)
    }

    fn claim_operation(&self) -> Result<(), McpError> {
        self.control
            .operation_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                McpError::new(
                    McpFailure::Authority,
                    "MCP client operation authority was already spent",
                )
            })?;
        Ok(())
    }

    async fn list_current_tools(
        service: &mut RunningService<RoleClient, ClientConfig>,
        options: McpClientOptions,
        control: Arc<ClientControl>,
    ) -> Result<CurrentList<rmcp::model::Tool>, McpError> {
        let mut tools = Vec::new();
        let mut cursor = None;
        let mut minimum_ttl_ms = None;
        let mut cache_scope = None;
        loop {
            let request = ClientRequest::ListToolsRequest(ListToolsRequest {
                method: Default::default(),
                params: Some(PaginatedRequestParams::default().with_cursor(cursor)),
                extensions: Default::default(),
            });
            let response =
                Self::send_current_request(service, request, options, Arc::clone(&control)).await?;
            let ServerResult::ListToolsResult(result) = response else {
                return Err(McpError::new(
                    McpFailure::Protocol,
                    "MCP server returned an unexpected tools/list response",
                ));
            };
            observe_current_list_page(
                result.result_type.as_ref(),
                result.ttl_ms,
                result.cache_scope,
                &mut minimum_ttl_ms,
                &mut cache_scope,
                "tools/list",
            )?;
            tools.extend(result.tools);
            cursor = result.next_cursor;
            if cursor.is_none() {
                return Ok(CurrentList {
                    items: tools,
                    minimum_ttl_ms,
                });
            }
        }
    }

    async fn list_current_resources(
        service: &mut RunningService<RoleClient, ClientConfig>,
        options: McpClientOptions,
        control: Arc<ClientControl>,
    ) -> Result<CurrentList<Resource>, McpError> {
        let mut resources = Vec::new();
        let mut cursor = None;
        let mut minimum_ttl_ms = None;
        let mut cache_scope = None;
        loop {
            let request = ClientRequest::ListResourcesRequest(ListResourcesRequest {
                method: Default::default(),
                params: Some(PaginatedRequestParams::default().with_cursor(cursor)),
                extensions: Default::default(),
            });
            let response =
                Self::send_current_request(service, request, options, Arc::clone(&control)).await?;
            let ServerResult::ListResourcesResult(result) = response else {
                return Err(McpError::new(
                    McpFailure::Protocol,
                    "MCP server returned an unexpected resources/list response",
                ));
            };
            observe_current_list_page(
                result.result_type.as_ref(),
                result.ttl_ms,
                result.cache_scope,
                &mut minimum_ttl_ms,
                &mut cache_scope,
                "resources/list",
            )?;
            resources.extend(result.resources);
            cursor = result.next_cursor;
            if cursor.is_none() {
                return Ok(CurrentList {
                    items: resources,
                    minimum_ttl_ms,
                });
            }
        }
    }

    async fn list_current_prompts(
        service: &mut RunningService<RoleClient, ClientConfig>,
        options: McpClientOptions,
        control: Arc<ClientControl>,
    ) -> Result<CurrentList<Prompt>, McpError> {
        let mut prompts = Vec::new();
        let mut cursor = None;
        let mut minimum_ttl_ms = None;
        let mut cache_scope = None;
        loop {
            let request = ClientRequest::ListPromptsRequest(ListPromptsRequest {
                method: Default::default(),
                params: Some(PaginatedRequestParams::default().with_cursor(cursor)),
                extensions: Default::default(),
            });
            let response =
                Self::send_current_request(service, request, options, Arc::clone(&control)).await?;
            let ServerResult::ListPromptsResult(result) = response else {
                return Err(McpError::new(
                    McpFailure::Protocol,
                    "MCP server returned an unexpected prompts/list response",
                ));
            };
            observe_current_list_page(
                result.result_type.as_ref(),
                result.ttl_ms,
                result.cache_scope,
                &mut minimum_ttl_ms,
                &mut cache_scope,
                "prompts/list",
            )?;
            prompts.extend(result.prompts);
            cursor = result.next_cursor;
            if cursor.is_none() {
                return Ok(CurrentList {
                    items: prompts,
                    minimum_ttl_ms,
                });
            }
        }
    }

    async fn list_current_skills(
        service: &mut RunningService<RoleClient, ClientConfig>,
        options: McpClientOptions,
        control: Arc<ClientControl>,
    ) -> Result<CurrentList<rmcp::model::Skill>, McpError> {
        let mut skills = Vec::new();
        let mut cursor = None;
        let mut minimum_ttl_ms = None;
        let mut cache_scope = None;
        loop {
            let request = ClientRequest::ListSkillsRequest(rmcp::model::ListSkillsRequest {
                method: Default::default(),
                params: Some(PaginatedRequestParams::default().with_cursor(cursor)),
                extensions: Default::default(),
            });
            let response =
                Self::send_current_request(service, request, options, Arc::clone(&control)).await?;
            let ServerResult::ListSkillsResult(result) = response else {
                return Err(McpError::new(
                    McpFailure::Protocol,
                    "MCP server returned an unexpected skills/list response",
                ));
            };
            observe_current_list_page(
                result.result_type.as_ref(),
                result.ttl_ms,
                result.cache_scope,
                &mut minimum_ttl_ms,
                &mut cache_scope,
                "skills/list",
            )?;
            skills.extend(result.skills);
            cursor = result.next_cursor;
            // A listing may be arbitrarily large; ego keeps a bounded prefix
            // and stops paging once it has more than it will show.
            if cursor.is_none()
                || skills.len() > ego_core::remote_skill::MAX_LISTED_SKILLS_PER_SERVER
            {
                return Ok(CurrentList {
                    items: skills,
                    minimum_ttl_ms,
                });
            }
        }
    }

    async fn send_current_request(
        service: &mut RunningService<RoleClient, ClientConfig>,
        request: ClientRequest,
        options: McpClientOptions,
        control: Arc<ClientControl>,
    ) -> Result<ServerResult, McpError> {
        let handle = service
            .send_cancellable_request(
                request,
                PeerRequestOptions::with_timeout(
                    options.deadline.saturating_duration_since(Instant::now()),
                ),
            )
            .await
            .map_err(service_error)?;
        let request_id = handle.id.clone();
        if let Ok(mut active) = control.active_protocol_request.lock() {
            *active = Some(request_id.clone());
        }
        let result = tokio::select! {
            response = handle.await_response() => response.map_err(service_error),
            () = wait_cancelled(Arc::clone(&control)) => {
                let _ = service.notify_cancelled(CancelledNotificationParam::new(
                    Some(request_id),
                    Some("MCP client operation cancelled".to_owned()),
                )).await;
                Err(McpError::new(McpFailure::Cancelled, "MCP client was cancelled"))
            }
        };
        if let Ok(mut active) = control.active_protocol_request.lock() {
            *active = None;
        }
        result
    }

    pub async fn settle(mut self) -> Result<McpClientSettlement, McpError> {
        let state = std::mem::replace(&mut self.state, ClientState::Empty);
        let mut duplex_settlement = None;
        match state {
            ClientState::Running {
                mut service,
                duplex,
                ..
            } => {
                if self.control.cancelled.load(Ordering::Acquire) {
                    let request_id = self
                        .control
                        .active_protocol_request
                        .lock()
                        .ok()
                        .and_then(|mut active| active.take());
                    if let Some(request_id) = request_id {
                        // A dropped request future cannot poll its cancellation branch.
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            service.notify_cancelled(CancelledNotificationParam::new(
                                Some(request_id),
                                Some("MCP client request abandoned".to_owned()),
                            )),
                        )
                        .await;
                    }
                    let _ =
                        tokio::time::timeout(std::time::Duration::from_secs(2), service.close())
                            .await;
                } else {
                    let _ = service.close().await;
                }
                if let Some(duplex) = duplex {
                    duplex_settlement = Some(if self.control.cancelled.load(Ordering::Acquire) {
                        duplex.interrupt().await?
                    } else {
                        duplex.settle().await?
                    });
                }
            }
            ClientState::Failed { duplex } => {
                if let Some(duplex) = duplex {
                    duplex_settlement = Some(if self.control.cancelled.load(Ordering::Acquire) {
                        duplex.interrupt().await?
                    } else {
                        duplex.settle().await?
                    });
                }
            }
            ClientState::Pending(_) => {
                return Err(McpError::new(
                    McpFailure::Protocol,
                    "MCP client was never discovered",
                ));
            }
            ClientState::Empty => {
                return Err(McpError::new(
                    McpFailure::Authority,
                    "MCP client was settled",
                ));
            }
        }
        drop(self.acp.take());
        Ok(McpClientSettlement {
            http: self.control.settlements(),
            duplex: duplex_settlement,
        })
    }
}

/// The in-process `_meta` key that carries a tool item from
/// [`McpClient::call_tool_once_for`] to [`acp_bridge`]. The bridge removes it,
/// so the ACP-hosted server never sees it.
const ACP_TOOL_CALL_META: &str = "it.straus.ego/toolCallId";

fn with_acp_tool_call(
    params: CallToolRequestParams,
    tool_call: &str,
) -> Result<CallToolRequestParams, McpError> {
    let mut wire = serde_json::to_value(params)?;
    if !wire["_meta"].is_object() {
        wire["_meta"] = serde_json::json!({});
    }
    wire["_meta"][ACP_TOOL_CALL_META] = serde_json::Value::from(tool_call);
    Ok(serde_json::from_value(wire)?)
}

/// Removes the carried tool item from one outgoing request's params.
fn take_acp_tool_call(
    params: &mut Option<serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    let meta = params.as_mut()?.get_mut("_meta")?.as_object_mut()?;
    let tool_call = meta.remove(ACP_TOOL_CALL_META)?.as_str().map(str::to_owned);
    if meta.is_empty() {
        params.as_mut()?.remove("_meta");
    }
    tool_call
}

async fn acp_bridge(
    stream: tokio::io::DuplexStream,
    connection_id: String,
    effects: Arc<dyn McpAcpEffects>,
) {
    let (read, write) = tokio::io::split(stream);
    let write = Arc::new(tokio::sync::Mutex::new(write));
    let active = Arc::new(tokio::sync::Mutex::<
        HashMap<String, tokio::task::AbortHandle>,
    >::new(HashMap::new()));
    let mut lines = BufReader::new(read).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(frame) = serde_json::from_str::<serde_json::Value>(&line) else {
            break;
        };
        let Some(method) = frame["method"].as_str() else {
            continue;
        };
        let mut params = frame["params"].as_object().cloned();
        let tool_call = take_acp_tool_call(&mut params);
        let Some(id) = frame.get("id").cloned() else {
            acp_notification(&connection_id, method, params, effects.as_ref(), &active).await;
            continue;
        };
        let effects = Arc::clone(&effects);
        let connection_id = connection_id.clone();
        let method = method.to_owned();
        let write = Arc::clone(&write);
        let key = id.to_string();
        let mut active_requests = active.lock().await;
        let active_for_request = Arc::clone(&active);
        let request_key = key.clone();
        let request = tokio::spawn(async move {
            let frame = match effects
                .request(connection_id, method, params, tool_call)
                .await
            {
                Ok(result) => serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}),
                Err(error) => serde_json::json!({
                    "jsonrpc":"2.0","id":id,
                    "error":{"code":-32603,"message":error.to_string()}
                }),
            };
            let mut write = write.lock().await;
            let _ = write.write_all(frame.to_string().as_bytes()).await;
            let _ = write.write_all(b"\n").await;
            active_for_request.lock().await.remove(&request_key);
        });
        active_requests.insert(key, request.abort_handle());
    }
}

async fn acp_notification(
    connection_id: &str,
    method: &str,
    params: Option<serde_json::Map<String, serde_json::Value>>,
    effects: &dyn McpAcpEffects,
    active: &tokio::sync::Mutex<HashMap<String, tokio::task::AbortHandle>>,
) {
    if method == "notifications/cancelled" {
        if let Some(request_id) = params.as_ref().and_then(|params| params.get("requestId"))
            && let Some(request) = active.lock().await.remove(&request_id.to_string())
        {
            request.abort();
        }
        return;
    }
    let _ = effects.notify(connection_id.to_owned(), method.to_owned(), params);
}

pub struct McpClientSettlement {
    http: Vec<McpHttpSettlement>,
    duplex: Option<DuplexSettlement>,
}

impl<T> CurrentList<T> {
    fn empty() -> Self {
        Self {
            items: Vec::new(),
            minimum_ttl_ms: None,
        }
    }
}

fn observe_current_list_page(
    result_type: Option<&rmcp::model::ResultType>,
    ttl_ms: Option<u64>,
    scope: Option<rmcp::model::CacheScope>,
    minimum_ttl_ms: &mut Option<u64>,
    cache_scope: &mut Option<rmcp::model::CacheScope>,
    operation: &str,
) -> Result<(), McpError> {
    if !result_type.is_some_and(rmcp::model::ResultType::is_complete) {
        return Err(McpError::new(
            McpFailure::Protocol,
            format!("current {operation} result has no complete resultType"),
        ));
    }
    let ttl_ms = ttl_ms.ok_or_else(|| {
        McpError::new(
            McpFailure::Protocol,
            format!("current {operation} result has no ttlMs"),
        )
    })?;
    let scope = scope.ok_or_else(|| {
        McpError::new(
            McpFailure::Protocol,
            format!("current {operation} result has no cacheScope"),
        )
    })?;
    if cache_scope.as_ref().is_some_and(|known| *known != scope) {
        return Err(McpError::new(
            McpFailure::Protocol,
            format!("current {operation} pagination changed cacheScope"),
        ));
    }
    *cache_scope = Some(scope);
    *minimum_ttl_ms = Some((*minimum_ttl_ms).map_or(ttl_ms, |known| known.min(ttl_ms)));
    Ok(())
}

fn project_tools(tools: Vec<rmcp::model::Tool>) -> Vec<ToolDescriptor> {
    tools
        .into_iter()
        .map(|tool| ToolDescriptor {
            name: tool.name.into_owned(),
            description: tool
                .description
                .map_or_else(String::new, |value| value.into_owned()),
            parameters: serde_json::Value::Object((*tool.input_schema).clone()),
        })
        .collect()
}

async fn wait_cancelled(control: Arc<ClientControl>) {
    while !control.cancelled.load(Ordering::Acquire) {
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
}

impl McpClientSettlement {
    pub fn http(&self) -> &[McpHttpSettlement] {
        &self.http
    }

    pub fn request(&self, request_id: &McpRequestId) -> Option<&McpHttpSettlement> {
        self.http
            .iter()
            .find(|settlement| settlement.request_id() == request_id)
    }

    pub fn duplex(&self) -> Option<&DuplexSettlement> {
        self.duplex.as_ref()
    }
}

/// Classify a failed `server/discover` startup. Only "method not found" or no
/// shared protocol version is a version mismatch the user can act on. Any other
/// JSON-RPC error is the server failing the request (for example, a bridge that
/// cannot reach its backend), so it stays a protocol failure with its code. A
/// closed or failed connection is a transport failure, and a malformed answer is
/// an invalid response.
fn discover_error(error: rmcp::service::ClientInitializeError) -> McpError {
    use rmcp::model::ErrorCode;
    use rmcp::service::ClientInitializeError;
    match &error {
        ClientInitializeError::JsonRpcError(data) if data.code != ErrorCode::METHOD_NOT_FOUND => {
            McpError::new(
                McpFailure::Protocol,
                format!(
                    "server failed 'server/discover' with error {}: {}",
                    data.code.0, data.message
                ),
            )
        }
        ClientInitializeError::JsonRpcError(_)
        | ClientInitializeError::NoCompatibleProtocolVersion { .. } => McpError::new(
            McpFailure::ProtocolVersion,
            format!(
                "server does not implement MCP {MCP_PROTOCOL_REVISION} ('server/discover'): {error}"
            ),
        ),
        ClientInitializeError::ConnectionClosed(_)
        | ClientInitializeError::TransportError { .. } => {
            McpError::new(McpFailure::Transport, error.to_string())
        }
        ClientInitializeError::ExpectedInitResponse(_)
        | ClientInitializeError::ExpectedInitResult(_)
        | ClientInitializeError::ConflictInitResponseId(..)
        | ClientInitializeError::UncorrelatedErrorResponse { .. } => {
            McpError::new(McpFailure::InvalidResponse, error.to_string())
        }
        _ => McpError::new(McpFailure::Protocol, error.to_string()),
    }
}
