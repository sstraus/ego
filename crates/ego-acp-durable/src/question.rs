//! ACP v1 form elicitation adapter for core-owned human-input questions.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use agent_client_protocol::{Client, ConnectionTo};
use agent_client_protocol_schema::v1::{
    ClientCapabilities, CreateElicitationRequest, CreateElicitationResponse, ElicitationAction,
    ElicitationContentValue, ElicitationFormMode, ElicitationPropertySchema, ElicitationSchema,
    ElicitationSessionScope, MultiSelectPropertySchema, StringPropertySchema,
};
use agent_client_protocol_schema::{ProtocolVersion, v1, v2};
use ego_core::event::id::ItemId;
use ego_core::question::{
    Elicitor, ElicitorError, QuestionAnswer, QuestionError, QuestionMode, QuestionOutcome,
};

pub use ego_core::question::QuestionRequest;

const INTERVENTION: &str = "it.straus.tuicommander/intervention";

/// The elicitation capability observed on the client's initialize request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityCapture {
    form: bool,
    child_activity: bool,
    compacted: bool,
    intervention: bool,
    /// The protocol version the connection negotiated, so every question,
    /// permission and sandbox adapter built from this capture asks on it.
    protocol: ProtocolVersion,
}

impl Default for CapabilityCapture {
    fn default() -> Self {
        Self {
            form: false,
            child_activity: false,
            compacted: false,
            intervention: false,
            protocol: ProtocolVersion::V1,
        }
    }
}

impl CapabilityCapture {
    pub fn form() -> Self {
        Self {
            form: true,
            ..Self::default()
        }
    }

    pub fn capture_initialize(&mut self, capabilities: &ClientCapabilities) {
        self.child_activity = ego_acp::negotiate::child_activity_requested(capabilities);
        self.compacted = ego_acp::negotiate::compacted_requested(capabilities);
        self.form = capabilities
            .elicitation
            .as_ref()
            .and_then(|elicitation| elicitation.form.as_ref())
            .is_some();
    }

    /// Record what a v2 client declared on `initialize`.
    pub fn capture_initialize_v2(&mut self, capabilities: &v2::ClientCapabilities) {
        self.protocol = ProtocolVersion::V2;
        self.intervention = capabilities
            .meta
            .as_ref()
            .and_then(|meta| meta.get(INTERVENTION))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        self.form = capabilities
            .elicitation
            .as_ref()
            .and_then(|elicitation| elicitation.form.as_ref())
            .is_some();
    }

    pub fn child_activity_available(&self) -> bool {
        self.child_activity
    }

    pub fn compacted_available(&self) -> bool {
        self.compacted
    }

    pub fn form_available(&self) -> bool {
        self.form
    }

    /// The protocol version the connection negotiated.
    pub fn protocol(&self) -> ProtocolVersion {
        self.protocol
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionMappingError {
    InvalidRequest { id: ItemId, reason: String },
    InvalidAnswer { id: ItemId, reason: String },
}

impl std::fmt::Display for QuestionMappingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest { id, reason } => {
                write!(f, "question {id} cannot be elicited: {reason}")
            }
            Self::InvalidAnswer { id, reason } => {
                write!(f, "answer for question {id} is invalid: {reason}")
            }
        }
    }
}

impl std::error::Error for QuestionMappingError {}

/// One session's ACP elicitation boundary. Durable pending state and
/// cancellation remain core-owned.
///
/// Per session and not per connection, for the same reason
/// [`AcpPermissionAdapter`](crate::permission::AcpPermissionAdapter) is: one
/// connection can have several sessions attached, and a question that does not
/// name the session that asked it is one a host cannot route, cancel with its
/// session, or attribute at all.
#[derive(Clone)]
pub struct AcpQuestionAdapter {
    session: v1::SessionId,
    capabilities: CapabilityCapture,
    connection: Option<ConnectionTo<Client>>,
    protocol: ProtocolVersion,
}

impl std::fmt::Debug for AcpQuestionAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpQuestionAdapter")
            .field("session", &self.session)
            .field("capabilities", &self.capabilities)
            .field("connected", &self.connection.is_some())
            .finish()
    }
}

impl AcpQuestionAdapter {
    pub fn new(session: v1::SessionId, capabilities: CapabilityCapture) -> Self {
        Self {
            session,
            protocol: capabilities.protocol,
            capabilities,
            connection: None,
        }
    }

    pub fn live(
        session: v1::SessionId,
        capabilities: CapabilityCapture,
        connection: ConnectionTo<Client>,
    ) -> Self {
        Self {
            session,
            protocol: capabilities.protocol,
            capabilities,
            connection: Some(connection),
        }
    }

    /// Ask on the wire version the connection negotiated.
    pub fn with_protocol(mut self, protocol: ProtocolVersion) -> Self {
        self.protocol = protocol;
        self
    }

    /// The v2 root confirmation: a form elicitation with one required
    /// `answer` chosen from the offered options, not a permission request on
    /// an invented tool call.
    pub fn root_confirmation_v2(
        session: &v2::SessionId,
        request: &QuestionRequest,
    ) -> v2::CreateElicitationRequest {
        let choices = request
            .options
            .iter()
            .map(|option| v2::EnumOption::new(option.id.clone(), option.label.clone()))
            .collect::<Vec<_>>();
        let schema = v2::ElicitationSchema::new().property(
            "answer",
            v2::StringPropertySchema::new().one_of(choices),
            true,
        );
        v2::CreateElicitationRequest::new(
            v2::ElicitationFormMode::new(v2::ElicitationSessionScope::new(session.clone()), schema),
            request.prompt.clone(),
        )
    }

    /// What the host answered to [`Self::root_confirmation_v2`].
    pub fn root_confirmation_outcome_v2(
        request: &QuestionRequest,
        response: &v2::CreateElicitationResponse,
    ) -> Result<QuestionOutcome, ElicitorError> {
        match &response.action {
            v2::ElicitationAction::Accept(accepted) => {
                let answer = match accepted
                    .content
                    .as_ref()
                    .and_then(|content| content.get("answer"))
                {
                    Some(v2::ElicitationContentValue::String(answer)) => answer.clone(),
                    _ => {
                        return Err(ElicitorError::new(
                            "ACP root confirmation was accepted without a string `answer`",
                        ));
                    }
                };
                if !request.options.iter().any(|option| option.id == answer) {
                    return Err(ElicitorError::new(
                        "ACP returned an unknown root confirmation option",
                    ));
                }
                Ok(QuestionOutcome::Answered(QuestionAnswer::Single(answer)))
            }
            v2::ElicitationAction::Decline => Ok(QuestionOutcome::Declined),
            _ => Ok(QuestionOutcome::Cancelled),
        }
    }

    /// Preserve the host's distinct hands-on completion actions.
    pub fn intervention_outcome_v2(
        response: &v2::CreateElicitationResponse,
    ) -> Result<QuestionOutcome, ElicitorError> {
        match &response.action {
            v2::ElicitationAction::Accept(_) => Ok(QuestionOutcome::Answered(
                QuestionAnswer::Form(serde_json::Map::new()),
            )),
            v2::ElicitationAction::Decline => Ok(QuestionOutcome::Declined),
            v2::ElicitationAction::Cancel => Ok(QuestionOutcome::Cancelled),
            _ => Err(ElicitorError::new("Unknown ACP intervention outcome")),
        }
    }

    pub fn elicitor(&self) -> Arc<dyn Elicitor> {
        Arc::new(self.clone())
    }

    /// Build the request that asks one question of the connected host.
    ///
    /// The session is passed rather than read from `self` so the mapping can
    /// be exercised without a connection, and so a caller cannot build a
    /// request that names no session at all.
    ///
    /// `question` stays in the signature because it names the durable item
    /// every mapping error and every settlement reports against. It is
    /// deliberately not the ACP scope: the answer comes back as the response
    /// to this request, so ego correlates without the host ever holding an
    /// internal id.
    pub fn form_request(
        session: &v1::SessionId,
        question: ItemId,
        request: &QuestionRequest,
    ) -> Result<CreateElicitationRequest, QuestionMappingError> {
        request
            .validate()
            .map_err(|error| invalid_request(question, error))?;
        let schema = match &request.mode {
            QuestionMode::Single => ElicitationSchema::new().property(
                "answer",
                StringPropertySchema::new().enum_values(
                    request
                        .options
                        .iter()
                        .map(|option| option.id.clone())
                        .collect::<Vec<_>>(),
                ),
                true,
            ),
            QuestionMode::Multiple => ElicitationSchema::new().property(
                "answers",
                MultiSelectPropertySchema::new(
                    request
                        .options
                        .iter()
                        .map(|option| option.id.clone())
                        .collect(),
                ),
                true,
            ),
            QuestionMode::FreeText => ElicitationSchema::new().string("answer", true),
            QuestionMode::Form { schema } => map_form_schema(question, schema)?,
            QuestionMode::Round(_) => {
                return Err(invalid_request_reason(
                    question,
                    "a round must be presented member by member",
                ));
            }
        };
        let scope = ElicitationSessionScope::new(session.clone());
        Ok(CreateElicitationRequest::new(
            ElicitationFormMode::new(scope, schema),
            request.prompt.clone(),
        ))
    }

    pub fn validate_response(
        question: ItemId,
        request: &QuestionRequest,
        response: &CreateElicitationResponse,
    ) -> Result<QuestionOutcome, QuestionMappingError> {
        let outcome = match &response.action {
            ElicitationAction::Accept(accepted) => {
                let content = accepted.content.as_ref().ok_or_else(|| {
                    invalid_answer(question, "accepted elicitation has no content")
                })?;
                let answer = match &request.mode {
                    QuestionMode::Round(_) => {
                        return Err(invalid_answer(
                            question,
                            "a round requires correlated member answers",
                        ));
                    }
                    QuestionMode::Single => match content.get("answer") {
                        Some(ElicitationContentValue::String(value)) => {
                            QuestionAnswer::single(value.clone())
                        }
                        _ => return Err(invalid_answer(question, "`answer` must be a string")),
                    },
                    QuestionMode::Multiple => match content.get("answers") {
                        Some(ElicitationContentValue::StringArray(values)) => {
                            QuestionAnswer::multiple(values.clone())
                        }
                        _ => {
                            return Err(invalid_answer(
                                question,
                                "`answers` must be an array of strings",
                            ));
                        }
                    },
                    QuestionMode::FreeText => match content.get("answer") {
                        Some(ElicitationContentValue::String(value)) => {
                            QuestionAnswer::free_text(value.clone())
                        }
                        _ => return Err(invalid_answer(question, "`answer` must be a string")),
                    },
                    QuestionMode::Form { .. } => {
                        let mut answer = serde_json::Map::new();
                        for (name, value) in content {
                            let value = match value {
                                ElicitationContentValue::String(value) => {
                                    serde_json::Value::String(value.clone())
                                }
                                ElicitationContentValue::Integer(value) => {
                                    serde_json::Value::Number((*value).into())
                                }
                                ElicitationContentValue::Number(value) => {
                                    let number =
                                        serde_json::Number::from_f64(*value).ok_or_else(|| {
                                            invalid_answer(question, "form number is not finite")
                                        })?;
                                    serde_json::Value::Number(number)
                                }
                                ElicitationContentValue::Boolean(value) => {
                                    serde_json::Value::Bool(*value)
                                }
                                ElicitationContentValue::StringArray(values) => {
                                    serde_json::Value::Array(
                                        values
                                            .iter()
                                            .cloned()
                                            .map(serde_json::Value::String)
                                            .collect(),
                                    )
                                }
                                _ => {
                                    return Err(invalid_answer(
                                        question,
                                        "form content contains an unsupported ACP value",
                                    ));
                                }
                            };
                            answer.insert(name.clone(), value);
                        }
                        QuestionAnswer::form(answer)
                    }
                };
                answer
                    .validate_for(request)
                    .map_err(|error| invalid_answer(question, error.to_string()))?;
                QuestionOutcome::Answered(answer)
            }
            ElicitationAction::Decline => QuestionOutcome::Declined,
            ElicitationAction::Cancel => QuestionOutcome::Cancelled,
            ElicitationAction::Other(_) => {
                return Err(invalid_answer(question, "unsupported elicitation action"));
            }
            _ => {
                return Err(invalid_answer(
                    question,
                    "elicitation action is not supported by the pinned ACP contract",
                ));
            }
        };
        Ok(outcome)
    }

    pub fn intervention_request(
        &self,
        question: ItemId,
        request: &QuestionRequest,
    ) -> Result<Option<v2::CreateElicitationRequest>, QuestionMappingError> {
        let Some(target) = &request.intervention else {
            return Ok(None);
        };
        if self.protocol != ProtocolVersion::V2
            || !self.capabilities.form
            || !self.capabilities.intervention
        {
            return Ok(None);
        }
        request
            .validate()
            .map_err(|error| invalid_request(question, error))?;
        let meta = serde_json::Map::from_iter([(
            INTERVENTION.to_owned(),
            serde_json::to_value(target).expect("intervention serializes"),
        )]);
        Ok(Some(
            v2::CreateElicitationRequest::new(
                v2::ElicitationFormMode::new(
                    v2::ElicitationSessionScope::new(v2::SessionId::new(self.session.0.clone())),
                    v2::ElicitationSchema::new(),
                ),
                request.prompt.clone(),
            )
            .meta(meta),
        ))
    }

    async fn elicit_live(
        &self,
        question: ItemId,
        request: QuestionRequest,
    ) -> Result<QuestionOutcome, ElicitorError> {
        if let QuestionMode::Round(round) = &request.mode {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(u64::MAX, |duration| {
                    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
                });
            if round.expired_at(now_ms) {
                return Ok(QuestionOutcome::Unavailable);
            }
            request
                .validate()
                .map_err(|_| ElicitorError::new("invalid elicitation round"))?;
            if let Some((key, member)) = round.next_member() {
                let ego_core::question::ElicitationKind::Form { schema } = &member.kind else {
                    // The pinned ACP form capability does not grant a browser-launch effect.
                    tracing::warn!(
                        "ACP host has no admitted URL elicitation capability; round remains pending"
                    );
                    return Ok(QuestionOutcome::Unavailable);
                };
                let outcome =
                    Box::pin(self.elicit_live(question, member.form_request(schema))).await?;
                return Ok(match outcome {
                    QuestionOutcome::Answered(QuestionAnswer::Form(value)) => {
                        QuestionOutcome::MemberCompleted {
                            key: key.to_owned(),
                            answer: serde_json::Value::Object(value),
                        }
                    }
                    outcome => outcome,
                });
            }
            let confirmation = QuestionRequest::new(
                "Retry the original MCP operation with these completed inputs?",
                QuestionMode::Single,
                vec![ego_core::question::QuestionOption::new(
                    "retry",
                    "Retry the original operation",
                )],
                false,
            );
            return Ok(
                match Box::pin(self.elicit_live(question, confirmation)).await? {
                    QuestionOutcome::Answered(QuestionAnswer::Single(value))
                        if value == "retry" =>
                    {
                        QuestionOutcome::Answered(QuestionAnswer::Round(
                            ego_core::question::ElicitationAnswers {
                                confirmed: true,
                                responses: round.completed.clone(),
                            },
                        ))
                    }
                    outcome => outcome,
                },
            );
        }
        if request.intervention.is_some() {
            let Some(wire) = self
                .intervention_request(question, &request)
                .map_err(|error| ElicitorError::new(error.to_string()))?
            else {
                return Ok(QuestionOutcome::Unavailable);
            };
            let connection = self
                .connection
                .as_ref()
                .ok_or_else(|| ElicitorError::new("ACP intervention has no connection"))?;
            let response = connection
                .send_request(wire)
                .block_task()
                .await
                .map_err(|error| ElicitorError::new(error.to_string()))?;
            return Self::intervention_outcome_v2(&response);
        }
        if !self.capabilities.form_available() {
            return Ok(QuestionOutcome::Unavailable);
        }
        let connection = self.connection.as_ref().ok_or_else(|| {
            ElicitorError::new(format!(
                "question {question} advertised ACP form elicitation without a live connection"
            ))
        })?;
        let wire = Self::form_request(&self.session, question, &request)
            .map_err(|error| ElicitorError::new(error.to_string()))?;
        let response = connection
            .send_request(wire)
            .block_task()
            .await
            .map_err(|error| ElicitorError::new(error.to_string()))?;
        Self::validate_response(question, &request, &response)
            .map_err(|error| ElicitorError::new(error.to_string()))
    }
}

fn map_form_schema(
    question: ItemId,
    schema: &serde_json::Value,
) -> Result<ElicitationSchema, QuestionMappingError> {
    let mapped: ElicitationSchema = serde_json::from_value(schema.clone())
        .map_err(|error| invalid_request_reason(question, error.to_string()))?;
    if mapped
        .properties
        .values()
        .any(|property| matches!(property, ElicitationPropertySchema::Other(_)))
    {
        return Err(invalid_request_reason(
            question,
            "form schema contains a property type unsupported by ACP v1.5",
        ));
    }
    let projected = serde_json::to_value(&mapped)
        .map_err(|error| invalid_request_reason(question, error.to_string()))?;
    if projected != *schema {
        return Err(invalid_request_reason(
            question,
            "form schema cannot be represented exactly by ACP v1.5",
        ));
    }
    Ok(mapped)
}

impl Elicitor for AcpQuestionAdapter {
    fn intervention_available(&self) -> bool {
        self.protocol == ProtocolVersion::V2
            && self.capabilities.form
            && self.capabilities.intervention
    }

    fn elicit<'a>(
        &'a self,
        question: ItemId,
        request: QuestionRequest,
    ) -> Pin<Box<dyn Future<Output = Result<QuestionOutcome, ElicitorError>> + Send + 'a>> {
        Box::pin(self.elicit_live(question, request))
    }

    fn confirm_root<'a>(
        &'a self,
        question: ItemId,
        request: QuestionRequest,
    ) -> Pin<Box<dyn Future<Output = Result<QuestionOutcome, ElicitorError>> + Send + 'a>> {
        Box::pin(async move {
            request
                .validate()
                .map_err(|error| ElicitorError::new(error.to_string()))?;
            let connection = self
                .connection
                .as_ref()
                .ok_or_else(|| ElicitorError::new("ACP root confirmation has no connection"))?;
            if self.protocol >= ProtocolVersion::V2 {
                // v2 forbids an elicitation the client did not declare.
                if !self.capabilities.form_available() {
                    return Ok(QuestionOutcome::Unavailable);
                }
                let wire = Self::root_confirmation_v2(
                    &v2::SessionId::new(self.session.0.clone()),
                    &request,
                );
                let response = connection
                    .send_request(wire)
                    .block_task()
                    .await
                    .map_err(|error| ElicitorError::new(error.to_string()))?;
                return Self::root_confirmation_outcome_v2(&request, &response);
            }
            let call = v1::ToolCallUpdate::new(
                v1::ToolCallId::new(format!("root-{question}")),
                v1::ToolCallUpdateFields::new().title(request.prompt.clone()),
            );
            let options = request
                .options
                .iter()
                .map(|option| {
                    let kind = match option.id.as_str() {
                        "permanent" => v1::PermissionOptionKind::AllowAlways,
                        "session" => v1::PermissionOptionKind::AllowOnce,
                        _ => v1::PermissionOptionKind::RejectOnce,
                    };
                    v1::PermissionOption::new(
                        v1::PermissionOptionId::new(option.id.clone()),
                        option.label.clone(),
                        kind,
                    )
                })
                .collect();
            let response = connection
                .send_request(v1::RequestPermissionRequest::new(
                    self.session.clone(),
                    call,
                    options,
                ))
                .block_task()
                .await
                .map_err(|error| ElicitorError::new(error.to_string()))?;
            let v1::RequestPermissionOutcome::Selected(selected) = response.outcome else {
                return Ok(QuestionOutcome::Cancelled);
            };
            let answer = selected.option_id.0.to_string();
            if !request.options.iter().any(|option| option.id == answer) {
                return Err(ElicitorError::new(
                    "ACP returned an unknown root confirmation option",
                ));
            }
            Ok(QuestionOutcome::Answered(QuestionAnswer::Single(answer)))
        })
    }
}

fn invalid_request(question: ItemId, error: QuestionError) -> QuestionMappingError {
    invalid_request_reason(question, error.to_string())
}

fn invalid_request_reason(question: ItemId, reason: impl Into<String>) -> QuestionMappingError {
    QuestionMappingError::InvalidRequest {
        id: question,
        reason: reason.into(),
    }
}

fn invalid_answer(question: ItemId, reason: impl Into<String>) -> QuestionMappingError {
    QuestionMappingError::InvalidAnswer {
        id: question,
        reason: reason.into(),
    }
}
