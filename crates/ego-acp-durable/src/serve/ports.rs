//! The consumer-owned ports the durable backend is composed from.

use super::*;

/// Failure to turn an untrusted protocol path into a canonical run root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootResolveError(String);

impl RootResolveError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for RootResolveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for RootResolveError {}

/// Consumer-owned authority for resolving a raw ACP working directory.
pub trait RootResolver: Send + Sync {
    fn resolve(&self, cwd: &Path) -> Result<RunRoot, RootResolveError>;
}

/// Refuses a relative `cwd` before the consumer's resolver sees it: ACP
/// requires an absolute path, and resolving a relative one against the
/// agent's own working directory would silently pick the wrong tree.
pub(crate) struct AbsoluteRoots(pub(crate) Arc<dyn RootResolver>);

impl RootResolver for AbsoluteRoots {
    fn resolve(&self, cwd: &Path) -> Result<RunRoot, RootResolveError> {
        if !cwd.is_absolute() {
            return Err(RootResolveError::new(format!(
                "cwd must be an absolute path, got {}",
                cwd.display()
            )));
        }
        self.0.resolve(cwd)
    }
}

/// Runtime owner for execution that must outlive the ACP connection.
pub trait ExecutionSpawner: Send + Sync {
    fn spawn(&self, execution: Pin<Box<dyn Future<Output = ()> + Send + 'static>>);
}

/// A sanitized failure from the session-scoped MCP admission boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSessionAdmissionError(String);

impl McpSessionAdmissionError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for McpSessionAdmissionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for McpSessionAdmissionError {}

/// Live MCP authority retained for exactly one ACP connection session.
pub trait SessionMcpAdmission: Send + Sync {
    fn admitted_tools(&self) -> Arc<dyn AdmittedToolSource>;
    fn mcp_errors(&self) -> &[String];
    fn mcp_runtime(&self) -> Arc<dyn McpRuntimeBinding>;
    /// The confinement this session's MCP processes were started under, when
    /// the admission owns any. A later pick of another sandbox is refused: a
    /// server admitted under one confinement cannot be moved into another.
    fn pinned_confinement(&self) -> Option<Confinement> {
        None
    }
    fn cancel_active(&self) {}
    fn close(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

pub type McpSessionAdmissionFuture = Pin<
    Box<
        dyn Future<Output = Result<Option<Arc<dyn SessionMcpAdmission>>, McpSessionAdmissionError>>
            + Send
            + 'static,
    >,
>;

/// The sandbox pick a session's MCP servers are admitted under, with the
/// observation measured for it. The observation is absent only where the
/// connection has no confinement admission to measure it.
#[derive(Clone)]
pub struct McpConfinement {
    pub level: Confinement,
    pub observation: Option<ExecObservation>,
}

/// What a session's MCP admission may rely on. Servers are admitted after the
/// session exists and its confinement is measured, never before: admission
/// starts their processes.
#[derive(Clone)]
pub struct McpAdmissionContext {
    /// Explicit owner retry of this admission; never inferred from a repeated request.
    pub explicit_retry: bool,
    pub session: SessionId,
    pub root: RunRoot,
    /// Absent where the connection has no session controls.
    pub confinement: Option<McpConfinement>,
}

/// Consumer-owned boundary that atomically admits one ACP session's servers.
pub trait McpSessionAdmitter: Send + Sync {
    fn admit(
        &self,
        servers: Vec<v1::McpServer>,
        connection: Option<ConnectionTo<Client>>,
        context: McpAdmissionContext,
    ) -> McpSessionAdmissionFuture;

    fn mcp_notification(
        &self,
        _notification: v1::MessageMcpNotification,
    ) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        None
    }
}

/// Completion of one session's confinement measurement and evidence write.
pub type SessionConfinementFuture =
    Pin<Box<dyn Future<Output = Result<(), ControlError>> + Send + 'static>>;

/// Consumer-owned boundary for measuring and pinning one ACP session's sandbox.
///
/// Initialization is asynchronous because the outer adapter probes a process
/// backend and commits evidence. Observation lookup reads the immutable
/// snapshot installed before this session's options were published.
pub trait SessionConfinementAdmission: Send + Sync {
    fn supports_write_scope(&self) -> bool {
        false
    }

    /// Validate launch read authority before lifecycle or process effects.
    fn admit_read_directory(
        &self,
        _root: &RunRoot,
        directories: &[std::path::PathBuf],
    ) -> Result<Option<std::path::PathBuf>, ControlError> {
        if directories.is_empty() {
            Ok(None)
        } else {
            Err(ControlError::Refused {
                control: "additionalDirectories",
                why: "read-only launch directories are not supported".into(),
            })
        }
    }

    /// Pin validated read authority to one session before its first effect.
    fn configure_read_directory(
        &self,
        _session: SessionId,
        _root: &RunRoot,
        _directory: &std::path::Path,
    ) -> Result<(), ControlError> {
        Err(ControlError::Refused {
            control: "additionalDirectories",
            why: "read-only launch directories are not supported".into(),
        })
    }

    /// Admit and acknowledge the effective immutable source-write ceiling.
    fn configure_write_scope(
        &self,
        _session: SessionId,
        _root: &RunRoot,
        scope: Option<&std::path::Path>,
    ) -> Result<Option<std::path::PathBuf>, ControlError> {
        if scope.is_some() {
            Err(ControlError::Refused {
                control: "writeScope",
                why: "folder write scopes are not supported".into(),
            })
        } else {
            Ok(None)
        }
    }

    /// Resolve optional host profiles before the session starts any effects.
    fn configure_profiles(
        &self,
        _session: SessionId,
        _root: &RunRoot,
        _profile: Option<&str>,
        _ceiling: Option<&str>,
    ) -> Result<serde_json::Value, ControlError> {
        Err(ControlError::Refused {
            control: "profile",
            why: "session profiles are not supported".into(),
        })
    }

    /// Validate and pin per-session prompt selections before creation.
    fn configure_prompt(
        &self,
        _session: SessionId,
        _options: ego_core::config::SessionPromptOptions,
    ) -> Result<(), ControlError> {
        Err(ControlError::Refused {
            control: "systemPrompt",
            why: "session prompt selections are not supported".into(),
        })
    }

    /// Carry admitted profile authority through the durable run boundary.
    fn profile_selections(
        &self,
        _session: SessionId,
        selections: RunSelections,
    ) -> Result<RunSelections, ControlError> {
        Ok(selections)
    }

    fn initialize(&self, session: SessionId, root: RunRoot) -> SessionConfinementFuture;

    fn observation(
        &self,
        session: SessionId,
        confinement: Confinement,
    ) -> Result<ExecObservation, ControlError>;
}

/// The CLI owns the ledger and the executable surface; ACP owns elicitation.
pub enum SessionTrustStatus {
    Empty,
    Remembered(Trust),
    Question {
        content: String,
        fingerprint: String,
    },
}

pub trait SessionTrustAdmission: Send + Sync {
    /// The admitted user catalogue after this session's trust answer.
    fn available_commands(
        &self,
        _root: &RunRoot,
    ) -> Vec<ego_core::event::skill::SkillDescriptorEvidence> {
        Vec::new()
    }
    /// The adapter decides whether the process has a host-selected profile.
    /// Default ports never accept client self-attestation.
    fn attest_trusted(&self, _root: &RunRoot) {}

    fn status(&self, root: &RunRoot) -> SessionTrustStatus;
    /// False means executable authority changed while the question was open.
    fn record_answer(&self, root: &RunRoot, fingerprint: &str, decision: Trust) -> bool;
}

/// Builds live execution bindings from the connection that accepted a prompt.
pub trait RunBindingsBuilder: Send + Sync {
    fn build(
        &self,
        connection: ConnectionTo<Client>,
        session: v1::SessionId,
        capabilities: CapabilityCapture,
        root: &RunRoot,
        session_approval: Arc<AtomicBool>,
    ) -> ego_core::run::RunExecutionBindings;

    /// The session was closed, deleted, loaded or resumed: whatever a person
    /// allowed for "this session" ends with it, like the exec session approval.
    fn end_session(&self, _session: &v1::SessionId) {}

    /// The shared subscription quota the live updates report, if any.
    fn rate_limits(&self) -> Option<Arc<dyn ego_core::quota::RateLimitsReader>> {
        None
    }
}
