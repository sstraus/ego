use ego_core::generator::attempt::DeliveryCertainty;
use ego_core::permit::{ExecutableDenial, TransportError, TransportFailure};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpFailure {
    Absent,
    InvalidValue,
    InvalidResponse,
    Authority,
    Transport,
    Protocol,
    /// The server does not speak the protocol version ego requires.
    ProtocolVersion,
    Authorization,
    Credential,
    Cancelled,
    /// The server did not finish admission before its deadline.
    Timeout,
}

#[derive(Debug)]
pub struct McpError {
    failure: McpFailure,
    message: Option<String>,
    delivery: Option<DeliveryCertainty>,
    denied_executable: Option<ExecutableDenial>,
}

impl McpError {
    pub fn new(failure: McpFailure, message: impl Into<String>) -> Self {
        Self {
            message: Some(message.into()),
            ..Self::without_detail(failure)
        }
    }

    /// Record a known failure class when no backend detail is available.
    pub fn without_detail(failure: McpFailure) -> Self {
        Self {
            failure,
            message: None,
            delivery: None,
            denied_executable: None,
        }
    }

    pub fn with_delivery(
        failure: McpFailure,
        message: impl Into<String>,
        delivery: DeliveryCertainty,
    ) -> Self {
        Self {
            delivery: Some(delivery),
            ..Self::new(failure, message)
        }
    }

    pub(crate) fn denied_executable(&self) -> Option<&ExecutableDenial> {
        self.denied_executable.as_ref()
    }

    pub(crate) fn with_failure(mut self, failure: McpFailure) -> Self {
        self.failure = failure;
        self
    }

    pub(crate) fn private_admission_detail(&self) -> Option<&str> {
        if self.denied_executable.is_some() {
            return None;
        }
        self.message.as_deref()
    }

    pub fn failure(&self) -> McpFailure {
        self.failure
    }

    pub fn delivery(&self) -> Option<DeliveryCertainty> {
        self.delivery
    }
}

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.message {
            Some(message) => f.write_str(message),
            None => write!(f, "MCP request failed ({:?})", self.failure),
        }
    }
}

impl std::error::Error for McpError {}

impl From<TransportError> for McpError {
    fn from(error: TransportError) -> Self {
        let delivery = error.delivery();
        let message = transport_sentence(&error);
        if let TransportFailure::ExecutableDenied(denial) = error.failure() {
            return Self {
                denied_executable: Some(denial.clone()),
                ..Self::with_delivery(McpFailure::Authority, message, delivery)
            };
        }
        Self::with_delivery(McpFailure::Transport, message, delivery)
    }
}

impl From<serde_json::Error> for McpError {
    fn from(error: serde_json::Error) -> Self {
        Self::new(McpFailure::InvalidResponse, error.to_string())
    }
}

/// The transport failure in words the model can act on. `TransportError`'s own
/// text is a `Debug` dump, which the native web tools pin in their tests.
fn transport_sentence(error: &TransportError) -> String {
    match error.failure() {
        TransportFailure::AuthoritySpent => {
            "the permission for this request was already used".to_owned()
        }
        TransportFailure::AuthorityMismatch => {
            "the request does not match the permission that was granted".to_owned()
        }
        TransportFailure::ExecutableDenied(denial) => denial.to_string(),
        TransportFailure::Offline => "HTTP is unavailable under offline confinement".to_owned(),
        TransportFailure::Resolution(detail) => {
            format!("the server name could not be resolved: {detail}")
        }
        TransportFailure::InvalidRequest(detail) => {
            format!("the request could not be built: {detail}")
        }
        TransportFailure::Connect(detail) => {
            format!("the connection to the server failed: {detail}")
        }
        TransportFailure::Exchange(detail) => format!("the HTTP exchange failed: {detail}"),
        TransportFailure::ResponseBody(detail) => {
            format!("the response body could not be read: {detail}")
        }
        TransportFailure::IdleTimeout => "the server stopped sending data for too long".to_owned(),
        TransportFailure::Cancelled => "the request was cancelled".to_owned(),
        TransportFailure::TimedOut => "the request timed out".to_owned(),
    }
}
