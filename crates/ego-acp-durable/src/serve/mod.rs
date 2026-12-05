//! The inbound ACP adapter over core's rooted run controller.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::io;
use std::num::NonZeroUsize;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use crate::project::{
    AcpNotice, project_notice_v1, project_objective_v1, project_replay_v1, stop_reason_v1,
};
use crate::question::{AcpQuestionAdapter, CapabilityCapture};
use agent_client_protocol::{
    ByteStreams, Client, ConnectTo, ConnectionTo, Error, ErrorCode, Responder,
};
use agent_client_protocol_http::{AcpHttpServer, CorsOptions, ServerOptions};
use agent_client_protocol_schema::v1;
use axum::extract::{Request as AxumRequest, State};
use axum::http::header::{AUTHORIZATION, CONNECTION, UPGRADE, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response as AxumResponse};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ego_acp::gate::AcpRouter;
use ego_core::compact::{CompactionCommand, CompactionReceipt, CompactionTransitionRequest};
use ego_core::config::Trust;
use ego_core::control::{ControlError, SessionControlChange, SessionControlState, SessionControls};
use ego_core::endpoint::{Admitted, Authentication};
use ego_core::event::id::ItemId;
use ego_core::event::id::SessionId;
use ego_core::event::time::Clock;
use ego_core::generator::capabilities::ModelCapabilities;
use ego_core::generator::types::{Image, ImageMediaType};
use ego_core::mcp::McpRuntimeBinding;
use ego_core::permit::{Confinement, ExecObservation};
use ego_core::question::{
    Elicitor, QuestionAnswer, QuestionMode, QuestionOption, QuestionOutcome, QuestionRequest,
};
use ego_core::run::{
    CancelKey, ContinueRequest, EventSinkFactory, IdSource, RequestDigest, RequestId,
    RunCommandOutcome, RunController, RunError, RunExecution, RunExecutionBindings, RunExecutor,
    RunPrompt, RunRecoveryOutcome, RunRoot, RunSelections, RunSettlement, RunSnapshot, RunStatus,
    RunSubscription, StartRequest,
};
use ego_core::session_lifecycle::{
    HoldState, LifecycleError, RecentPage, SessionAttachment, SessionCursor, SessionLifecycle,
    SessionLifecycleStore, SessionLineageInfo, SessionPage,
};
use ego_core::sink::EventSink;
use ego_core::store::session_store::{SessionMeta, SessionProfiles, SessionStore, StoreError};
use ego_core::turn::{AdmittedToolSource, HostClient};
use ego_listen::{Bound, ConnectionGate, GuardedAccepted, Peer, serve_connections};
use futures::channel::oneshot;
use futures::future::Either;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use serde::Serialize;
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

use ego_acp::backend::{AcpBackend, BackendFuture};
use ego_acp::errors::{
    EFFECT_UNCERTAIN, KIND_EFFECT_UNCERTAIN, KIND_SESSION_BUSY, KIND_SESSION_HELD, SESSION_BUSY,
    SESSION_HELD, TURN_FAILED, custom, refused_params, session_not_open,
};
use ego_acp::wire::{
    AcpCompactRequest, AcpHoldRequest, AcpRetryRequest, AcpSteerRequest, hold_method,
};
use ego_core::event::domain::ExitReason;

mod bindings;
mod capabilities;
mod configuration;
mod confinement;
mod errors;
mod extensions;
mod handlers;
mod lifecycle;
mod mcp;
mod notices;
mod ports;
mod prompt_content;
mod prompt_turn;
mod resume;
mod run;
mod session_info;
mod session_inputs;
mod sessions;
mod transport;
mod trust;
mod unadmitted;
mod v2_sessions;
mod v2_turn;

pub use bindings::*;
pub use capabilities::*;
pub(crate) use confinement::*;
pub(crate) use errors::*;
pub(crate) use extensions::*;
use handlers::DurableBackend;
pub(crate) use lifecycle::*;
pub(crate) use mcp::*;
pub use notices::*;
pub use ports::*;
pub(crate) use prompt_content::*;
use resume::{PromptHandler, PromptReply, ResumeQueue};
pub(crate) use run::*;
pub(crate) use session_info::*;
pub use session_inputs::*;
pub(crate) use sessions::*;
pub use transport::*;
pub(crate) use trust::*;
pub(crate) use unadmitted::*;
pub(crate) use v2_sessions::*;
use v2_turn::V2Turns;

/// Build the ACP router over one concrete core controller.
pub fn agent<S, E, C, I>(
    controller: Arc<RunController<S, E, C, I>>,
    roots: Arc<dyn RootResolver>,
    spawner: Arc<dyn ExecutionSpawner>,
    ids: Arc<dyn IdSource>,
    bindings_builder: Arc<dyn RunBindingsBuilder>,
    mcp_admitter: Arc<dyn McpSessionAdmitter>,
) -> AcpRouter
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    durable_router(
        controller,
        roots,
        spawner,
        ids,
        bindings_builder,
        mcp_admitter,
        None,
        None,
        None,
        None,
        None,
        AcpNotices::default(),
    )
}

/// Build the ACP router composed with the shared durable session lifecycle.
pub fn durable_agent<S, E, C, I>(
    controller: Arc<RunController<S, E, C, I>>,
    lifecycle: Arc<SessionLifecycle<S>>,
    roots: Arc<dyn RootResolver>,
    spawner: Arc<dyn ExecutionSpawner>,
    ids: Arc<dyn IdSource>,
    bindings_builder: Arc<dyn RunBindingsBuilder>,
    mcp_admitter: Arc<dyn McpSessionAdmitter>,
) -> AcpRouter
where
    S: SessionLifecycleStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    durable_router(
        controller,
        roots,
        spawner,
        ids,
        bindings_builder,
        mcp_admitter,
        None,
        Some(lifecycle),
        None,
        None,
        None,
        AcpNotices::default(),
    )
}

/// Build the production ACP router with the versioned compaction extension.
#[allow(clippy::too_many_arguments)]
pub fn agent_with_compaction<S, E, C, I>(
    controller: Arc<RunController<S, E, C, I>>,
    roots: Arc<dyn RootResolver>,
    spawner: Arc<dyn ExecutionSpawner>,
    ids: Arc<dyn IdSource>,
    bindings_builder: Arc<dyn RunBindingsBuilder>,
    mcp_admitter: Arc<dyn McpSessionAdmitter>,
    compaction: Arc<dyn CompactionCommand>,
    controls: Option<Arc<dyn SessionControls>>,
    confinement: Option<Arc<dyn SessionConfinementAdmission>>,
    trust: Option<Arc<dyn SessionTrustAdmission>>,
) -> AcpRouter
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    durable_router(
        controller,
        roots,
        spawner,
        ids,
        bindings_builder,
        mcp_admitter,
        Some(compaction),
        None,
        controls,
        confinement,
        trust,
        AcpNotices::default(),
    )
}

/// Build the durable ACP router with the versioned compaction extension.
#[allow(clippy::too_many_arguments)]
pub fn durable_agent_with_compaction<S, E, C, I>(
    controller: Arc<RunController<S, E, C, I>>,
    lifecycle: Arc<SessionLifecycle<S>>,
    roots: Arc<dyn RootResolver>,
    spawner: Arc<dyn ExecutionSpawner>,
    ids: Arc<dyn IdSource>,
    bindings_builder: Arc<dyn RunBindingsBuilder>,
    mcp_admitter: Arc<dyn McpSessionAdmitter>,
    compaction: Arc<dyn CompactionCommand>,
    controls: Option<Arc<dyn SessionControls>>,
    confinement: Option<Arc<dyn SessionConfinementAdmission>>,
    trust: Option<Arc<dyn SessionTrustAdmission>>,
    notices: AcpNotices,
) -> AcpRouter
where
    S: SessionLifecycleStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    durable_router(
        controller,
        roots,
        spawner,
        ids,
        bindings_builder,
        mcp_admitter,
        Some(compaction),
        Some(lifecycle),
        controls,
        confinement,
        trust,
        notices,
    )
}

#[allow(clippy::too_many_arguments)]
fn durable_router<S, E, C, I>(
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
) -> AcpRouter
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    ego_acp::router::router(Arc::new(DurableBackend::new(
        controller,
        Arc::new(AbsoluteRoots(roots)),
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
    )))
}
