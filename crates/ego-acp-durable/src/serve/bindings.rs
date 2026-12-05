//! Live execution bindings built from the connection that accepted a prompt.

use super::*;

/// Production ACP bindings: live updates plus the existing question adapter.
#[derive(Debug, Default)]
pub struct AcpRunBindingsBuilder {
    pub(crate) rate_limits: Option<Arc<dyn ego_core::quota::RateLimitsReader>>,
    pub(crate) controls: Option<Arc<dyn SessionControls>>,
    pub(crate) model_catalogue: Option<Arc<ego_core::model_catalogue::ModelCatalogue>>,
    pub(crate) permission_rules: Option<Arc<dyn crate::permission::PermissionRuleWriter>>,
    pub(crate) sandbox_store: Option<Arc<dyn crate::sandbox::SandboxGrantStore>>,
    /// One list per session: a session answer outlives the prompt that asked
    /// and ends with the session (`end_session`). Keyed by the wire session id.
    sandbox_sessions:
        std::sync::Mutex<std::collections::HashMap<String, crate::sandbox::SessionSandboxGrants>>,
    /// One sandbox-judge desk per session, beside its human answers.
    pub(crate) residual_sessions: std::sync::Mutex<
        std::collections::HashMap<String, Arc<ego_core::permit::residual::ResidualWriteDesk>>,
    >,
}

impl AcpRunBindingsBuilder {
    /// Bind the connection's operator seat, if it owns one.
    ///
    /// The same seat the router answers `session/set_config_option` from, so
    /// what a host was told it picked is what the next generation reads.
    pub fn with_controls(controls: Option<Arc<dyn SessionControls>>) -> Self {
        Self {
            controls,
            model_catalogue: None,
            rate_limits: None,
            permission_rules: None,
            sandbox_store: None,
            sandbox_sessions: std::sync::Mutex::default(),
            residual_sessions: std::sync::Mutex::default(),
        }
    }

    pub fn with_rate_limits(
        mut self,
        reader: Option<Arc<dyn ego_core::quota::RateLimitsReader>>,
    ) -> Self {
        self.rate_limits = reader;
        self
    }

    pub fn with_model_catalogue(
        mut self,
        catalogue: Option<Arc<ego_core::model_catalogue::ModelCatalogue>>,
    ) -> Self {
        self.model_catalogue = catalogue;
        self
    }

    /// Keep "allow always" sandbox answers for the workspace in `store`.
    pub fn with_sandbox_store(
        mut self,
        store: Option<Arc<dyn crate::sandbox::SandboxGrantStore>>,
    ) -> Self {
        self.sandbox_store = store;
        self
    }

    pub fn with_permission_rules(
        mut self,
        rules: Option<Arc<dyn crate::permission::PermissionRuleWriter>>,
    ) -> Self {
        self.permission_rules = rules;
        self
    }
}

pub(crate) struct AcpSinkFactory {
    pub(crate) rate_limits: Option<Arc<dyn ego_core::quota::RateLimitsReader>>,
    pub(crate) child_activity: bool,
    pub(crate) connection: ConnectionTo<Client>,
    pub(crate) session: v1::SessionId,
    pub(crate) root: RunRoot,
}

impl EventSinkFactory for AcpSinkFactory {
    fn execution_policy_notice(&self, message: &str) -> Result<(), String> {
        self.connection
            .send_notification(v1::SessionNotification::new(
                self.session.clone(),
                crate::project::notice_v1(None, message, None),
            ))
            .map_err(|error| error.to_string())
    }

    fn create(&self, capabilities: &ModelCapabilities) -> Arc<dyn EventSink> {
        Arc::new(
            crate::sink::AcpSink::new(
                self.connection.clone(),
                self.session.clone(),
                capabilities.clone(),
                self.root.as_path().to_path_buf(),
            )
            .with_child_activity(self.child_activity)
            .with_rate_limits(self.rate_limits.clone()),
        )
    }
}

impl RunBindingsBuilder for AcpRunBindingsBuilder {
    fn rate_limits(&self) -> Option<Arc<dyn ego_core::quota::RateLimitsReader>> {
        self.rate_limits.clone()
    }

    fn end_session(&self, session: &v1::SessionId) {
        self.sandbox_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session.0.as_ref());
        self.residual_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session.0.as_ref());
    }

    fn build(
        &self,
        connection: ConnectionTo<Client>,
        session: v1::SessionId,
        capabilities: CapabilityCapture,
        root: &RunRoot,
        session_approval: Arc<AtomicBool>,
    ) -> ego_core::run::RunExecutionBindings {
        let elicitor =
            AcpQuestionAdapter::live(session.clone(), capabilities, connection.clone()).elicitor();
        // The connected client is this turn's only human. Installing the seat
        // here, beside the elicitor, is what stops an escalation from ending
        // as an unanswerable internal error the host cannot act on.
        let human =
            crate::permission::AcpPermissionAdapter::live(session.clone(), connection.clone())
                .with_rule_writer(self.permission_rules.clone())
                .with_session_approval(session_approval)
                .with_protocol(capabilities.protocol())
                .approver();
        let session_grants = Arc::clone(
            self.sandbox_sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(session.0.to_string())
                .or_default(),
        );
        let residual = Arc::clone(
            self.residual_sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(session.0.to_string())
                .or_insert_with(ego_core::permit::residual::ResidualWriteDesk::new),
        );
        let sandbox_grants = crate::sandbox::AcpSandboxGrants::new(
            session.clone(),
            connection.clone(),
            root.as_path().to_path_buf(),
            self.sandbox_store.clone(),
            session_grants,
        )
        .with_rules(self.permission_rules.clone())
        .with_protocol(capabilities.protocol());
        let bindings = ego_core::run::RunExecutionBindings::new(
            Arc::new(AcpSinkFactory {
                rate_limits: self.rate_limits.clone(),
                child_activity: capabilities.child_activity_available(),
                connection,
                session,
                root: root.clone(),
            }),
            Some(elicitor),
        )
        .with_model_catalogue(self.model_catalogue.clone())
        .with_human(human)
        .with_sandbox_grants(Arc::new(sandbox_grants))
        .with_residual_desk(residual);
        match &self.controls {
            Some(controls) => bindings.with_controls(Arc::clone(controls)),
            None => bindings,
        }
    }
}
