//! Immutable MCP operation definitions captured by one registry generation.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use ego_core::generator::attempt::DeliveryCertainty;
use ego_core::generator::types::ToolDescriptor as GeneratorToolDescriptor;
use ego_core::hook::EffectScope;
use ego_core::mcp::{McpAdmissionFingerprint, McpOperationKind, McpSubject, ToolExecution};
use ego_core::permit::{
    ForeignToolId, GuardedIo, InvocationDigest, PrepareCtx, PreparedCall, Tool, ToolDescriptor,
    ToolError,
};
use futures::future::BoxFuture;
use jsonschema::Validator;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{McpError, McpFailure, McpServerAdmission};

const SEARCH_TOOLS: &str = "search_tools";
const GET_TOOL_SCHEMA: &str = "get_tool_schema";
const CALL_TOOL: &str = "call_tool";
const COLLAPSED_MANAGEMENT_TOOLS: [&str; 3] = [SEARCH_TOOLS, GET_TOOL_SCHEMA, CALL_TOOL];

/// The one collapsed MCP bootstrap proven from compatible management schemas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct McpCollapsedBootstrap;

impl McpCollapsedBootstrap {
    pub fn new(tools: Vec<GeneratorToolDescriptor>) -> Result<Self, McpError> {
        Self::detect(&tools)?
            .ok_or_else(|| protocol("MCP tools do not expose the collapsed bootstrap contract"))
    }

    pub fn detect(tools: &[GeneratorToolDescriptor]) -> Result<Option<Self>, McpError> {
        let by_name: BTreeMap<&str, &Value> = tools
            .iter()
            .map(|tool| (tool.name.as_str(), &tool.parameters))
            .collect();
        if by_name.len() != tools.len() {
            return Err(protocol("duplicate MCP tool identity"));
        }
        let Some(search_schema) = by_name.get(SEARCH_TOOLS) else {
            return Ok(None);
        };
        let Some(lookup_schema) = by_name.get(GET_TOOL_SCHEMA) else {
            return Ok(None);
        };
        let Some(dispatch_schema) = by_name.get(CALL_TOOL) else {
            return Ok(None);
        };
        if compatible_search_schema(search_schema)
            && compatible_lookup_schema(lookup_schema)
            && compatible_dispatch_schema(dispatch_schema)
        {
            Ok(Some(Self))
        } else {
            Ok(None)
        }
    }

    pub fn tool_names(&self) -> impl Iterator<Item = &'static str> {
        [CALL_TOOL, GET_TOOL_SCHEMA, SEARCH_TOOLS].into_iter()
    }

    pub(crate) fn admits_schema_from(&self, name: &str) -> bool {
        matches!(name, SEARCH_TOOLS | GET_TOOL_SCHEMA)
    }

    pub(crate) fn lookup_name(&self) -> &'static str {
        GET_TOOL_SCHEMA
    }

    pub(crate) fn dispatch_name(&self) -> &'static str {
        CALL_TOOL
    }

    pub(crate) fn requested_name(&self, parameters: &Value) -> Result<String, McpError> {
        let object = parameters
            .as_object()
            .ok_or_else(|| invalid("collapsed schema lookup parameters are not an object"))?;
        object
            .get("tool_name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| invalid("collapsed schema lookup has no requested tool name"))
    }

    fn compile_dispatch(&self, schema: &Value) -> Result<Validator, McpError> {
        if !compatible_dispatch_schema(schema) {
            return Err(protocol(
                "call_tool does not expose the collapsed dispatch schema",
            ));
        }
        compile_schema(schema, "collapsed dispatch")
    }
}

fn compatible_search_schema(schema: &Value) -> bool {
    jsonschema::validator_for(schema).is_ok_and(|validator| {
        validator.is_valid(&json!({"query": "probe"}))
            && validator.is_valid(&json!({"query": "probe", "limit": 1}))
            && !validator.is_valid(&json!({}))
            && !validator.is_valid(&json!({"query": 1}))
            && !validator.is_valid(&json!({"query": "probe", "limit": "1"}))
    })
}

fn compatible_lookup_schema(schema: &Value) -> bool {
    jsonschema::validator_for(schema).is_ok_and(|validator| {
        validator.is_valid(&json!({"tool_name": "probe"}))
            && !validator.is_valid(&json!({}))
            && !validator.is_valid(&json!({"tool_name": 1}))
            && !validator.is_valid(&json!({"name": "probe"}))
    })
}

fn compatible_dispatch_schema(schema: &Value) -> bool {
    jsonschema::validator_for(schema).is_ok_and(|validator| {
        validator.is_valid(&json!({"tool_name": "probe", "arguments": {}}))
            && !validator.is_valid(&json!({"arguments": {}}))
            && !validator.is_valid(&json!({"tool_name": "probe"}))
            && !validator.is_valid(&json!({"tool_name": "probe", "arguments": []}))
            && !validator.is_valid(&json!({"name": "probe", "arguments": {}}))
    })
}

struct CompiledSchema {
    schema: Value,
    validator: Validator,
    fingerprint: Arc<str>,
    annotations: Value,
}

impl CompiledSchema {
    fn new(schema: Value, subject: &str) -> Result<Self, McpError> {
        let validator = compile_schema(&schema, subject)?;
        let fingerprint = schema_fingerprint(&schema)?;
        Ok(Self {
            schema,
            validator,
            fingerprint: Arc::from(fingerprint),
            annotations: Value::Null,
        })
    }
}

/// The inner catalogue discovered and validated before registry publication.
#[derive(Clone)]
pub struct McpCollapsedCatalogue {
    inner: Arc<BTreeMap<String, Arc<CompiledSchema>>>,
}

impl McpCollapsedCatalogue {
    /// A visible dispatcher has no inner authority until schema admission.
    pub(crate) fn bootstrap() -> Self {
        Self {
            inner: Arc::new(BTreeMap::new()),
        }
    }

    pub fn new(tools: Vec<GeneratorToolDescriptor>) -> Result<Self, McpError> {
        if tools.is_empty() {
            return Err(protocol("collapsed MCP catalogue is empty"));
        }
        let management = COLLAPSED_MANAGEMENT_TOOLS
            .iter()
            .copied()
            .collect::<BTreeSet<_>>();
        let mut inner = BTreeMap::new();
        for tool in tools {
            if tool.name.trim().is_empty() || management.contains(tool.name.as_str()) {
                return Err(invalid("collapsed inner tool identity is invalid"));
            }
            if !tool.parameters.is_object() {
                return Err(invalid("collapsed inner tool definition is incomplete"));
            }
            let compiled = Arc::new(CompiledSchema::new(
                tool.parameters,
                "collapsed inner tool",
            )?);
            if inner.insert(tool.name, compiled).is_some() {
                return Err(protocol("duplicate collapsed inner tool identity"));
            }
        }
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    pub fn tool_names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(CALL_TOOL).chain(self.inner.keys().map(String::as_str))
    }

    pub fn from_schema_response(
        _bootstrap: McpCollapsedBootstrap,
        requested: &str,
        result: Value,
    ) -> Result<Self, McpError> {
        let response: CollapsedSchemaResponse = serde_json::from_value(result)
            .map_err(|error| invalid(format!("invalid collapsed schema response: {error}")))?;
        let mut catalogue = Self::bootstrap();
        catalogue.insert_definition(requested, response.structured_content)?;
        Ok(catalogue)
    }

    pub(crate) fn insert_structured_content(
        &mut self,
        requested: &str,
        structured_content: Value,
    ) -> Result<(), McpError> {
        let definition: CollapsedSchemaDefinition = serde_json::from_value(structured_content)
            .map_err(|error| invalid(format!("invalid collapsed tool schema: {error}")))?;
        self.insert_definition(requested, definition)
    }

    fn insert_definition(
        &mut self,
        requested: &str,
        definition: CollapsedSchemaDefinition,
    ) -> Result<(), McpError> {
        if requested.trim().is_empty()
            || COLLAPSED_MANAGEMENT_TOOLS.contains(&requested)
            || definition.name != requested
            || !definition.input_schema.is_object()
        {
            return Err(invalid(
                "collapsed schema definition does not match its request",
            ));
        }
        let mut compiled = CompiledSchema::new(definition.input_schema, "collapsed inner tool")?;
        compiled.annotations = definition.annotations;
        Arc::make_mut(&mut self.inner).insert(definition.name, Arc::new(compiled));
        Ok(())
    }
}

/// The arguments of ego's own schema lookup for a collapsed inner tool.
pub(crate) fn collapsed_lookup_arguments(inner: &str) -> serde_json::Map<String, Value> {
    let mut arguments = serde_json::Map::new();
    arguments.insert("tool_name".to_owned(), Value::from(inner));
    arguments
}

/// The opaque identity that seals ego's own lookup of `inner` into the permit
/// of a collapsed dispatch. Explicit rules on the lookup tool still apply.
pub(crate) fn collapsed_lookup_invocation(
    server: &str,
    inner: &str,
) -> Result<(ForeignToolId, InvocationDigest), McpError> {
    let lookup =
        ForeignToolId::new(server, GET_TOOL_SCHEMA).map_err(|error| invalid(error.to_string()))?;
    let digest = digest_json(&Value::Object(collapsed_lookup_arguments(inner)))?;
    Ok((lookup, digest))
}

impl McpCollapsedCatalogue {
    /// Check `arguments` against the admitted schema of `inner`.
    pub(crate) fn validate_arguments(
        &self,
        inner: &str,
        arguments: &Value,
    ) -> Result<(), McpError> {
        let schema = self
            .inner
            .get(inner)
            .ok_or_else(|| invalid(format!("collapsed inner tool `{inner}` has no schema")))?;
        validate(&schema.validator, arguments, inner)
    }

    /// The fingerprint of the admitted input schema of `inner`.
    pub(crate) fn schema_fingerprint(&self, inner: &str) -> Option<&str> {
        self.inner
            .get(inner)
            .map(|schema| schema.fingerprint.as_ref())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CollapsedSchemaResponse {
    structured_content: CollapsedSchemaDefinition,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CollapsedSchemaDefinition {
    name: String,
    #[serde(rename = "description")]
    _description: String,
    input_schema: Value,
    // Metadata does not participate in the generator descriptor or admission policy.
    #[serde(default, rename = "title")]
    _title: serde::de::IgnoredAny,
    #[serde(default, rename = "outputSchema")]
    _output_schema: serde::de::IgnoredAny,
    #[serde(default, rename = "annotations")]
    annotations: Value,
    #[serde(default, rename = "_meta")]
    _meta: serde::de::IgnoredAny,
}

/// One semantic operation, built by a captured tool after schema validation.
pub struct McpOperation {
    subject: McpSubject,
    operation: McpOperationKind,
    admission: McpAdmissionFingerprint,
    parameters: Value,
    invocations: Vec<(ForeignToolId, InvocationDigest)>,
}

impl McpOperation {
    pub(crate) fn captured(
        subject: McpSubject,
        operation: McpOperationKind,
        admission: McpAdmissionFingerprint,
        parameters: Value,
        invocations: Vec<(ForeignToolId, InvocationDigest)>,
    ) -> Self {
        Self {
            subject,
            operation,
            admission,
            parameters,
            invocations,
        }
    }

    pub fn subject(&self) -> &McpSubject {
        &self.subject
    }

    pub fn operation(&self) -> McpOperationKind {
        self.operation
    }

    pub fn admission(&self) -> &McpAdmissionFingerprint {
        &self.admission
    }

    pub fn parameters(&self) -> &Value {
        &self.parameters
    }

    pub fn invocations(&self) -> &[(ForeignToolId, InvocationDigest)] {
        &self.invocations
    }
}

/// Consumer-owned factory for the fresh lifecycle of one selected operation.
pub trait McpOperationFactory: Send + Sync {
    fn prepare(
        &self,
        admission: Arc<McpServerAdmission>,
        operation: McpOperation,
    ) -> Result<PreparedCall, ToolError>;

    fn execute<'a, 'io>(
        &'a self,
        admission: Arc<McpServerAdmission>,
        call: PreparedCall,
        io: &'a dyn GuardedIo<'io>,
        generation: Arc<str>,
    ) -> BoxFuture<'a, Result<ToolExecution, ToolError>>
    where
        'io: 'a;

    fn execute_hook<'a, 'io>(
        &'a self,
        _admission: Arc<McpServerAdmission>,
        _call: PreparedCall,
        _io: &'a dyn GuardedIo<'io>,
        _scope: EffectScope,
    ) -> BoxFuture<'a, Result<crate::McpHookExecution, ToolError>>
    where
        'io: 'a,
    {
        Box::pin(async {
            Err(ToolError::InvalidParams(
                "MCP operation owner does not expose raw hook structuredContent".to_owned(),
            ))
        })
    }
}

pub(crate) struct McpToolDefinition {
    descriptor: GeneratorToolDescriptor,
    outer: Arc<CompiledSchema>,
    collapsed: Option<McpCollapsedCatalogue>,
    annotations: Value,
}

impl McpToolDefinition {
    pub(crate) fn with_annotations(mut self, annotations: Value) -> Self {
        self.annotations = annotations;
        self
    }

    pub(crate) fn annotations(&self) -> &Value {
        &self.annotations
    }

    pub(crate) fn direct(descriptor: GeneratorToolDescriptor) -> Result<Self, McpError> {
        if descriptor.name.trim().is_empty() {
            return Err(invalid("MCP tool identity is invalid"));
        }
        let outer = Arc::new(CompiledSchema::new(
            descriptor.parameters.clone(),
            "MCP tool",
        )?);
        Ok(Self {
            descriptor,
            outer,
            collapsed: None,
            annotations: Value::Null,
        })
    }

    pub(crate) fn collapsed(
        descriptor: GeneratorToolDescriptor,
        catalogue: McpCollapsedCatalogue,
    ) -> Result<Self, McpError> {
        if descriptor.name != CALL_TOOL {
            return Err(invalid("collapsed dispatch identity is invalid"));
        }
        McpCollapsedBootstrap.compile_dispatch(&descriptor.parameters)?;
        let outer = Arc::new(CompiledSchema::new(
            descriptor.parameters.clone(),
            "collapsed dispatch",
        )?);
        Ok(Self {
            descriptor,
            outer,
            collapsed: Some(catalogue),
            annotations: Value::Null,
        })
    }

    pub(crate) fn name(&self) -> &str {
        &self.descriptor.name
    }

    pub(crate) fn collapsed_catalogue(&self) -> Option<&McpCollapsedCatalogue> {
        self.collapsed.as_ref()
    }

    pub(crate) fn admission_schema_fingerprint(&self) -> String {
        let Some(collapsed) = &self.collapsed else {
            return self.outer.fingerprint.to_string();
        };
        let mut hash = Sha256::new();
        hash.update(self.outer.fingerprint.as_bytes());
        for (name, schema) in collapsed.inner.iter() {
            hash.update([0]);
            hash.update(name.as_bytes());
            hash.update([0]);
            hash.update(schema.fingerprint.as_bytes());
        }
        format!("sha256:{:x}", hash.finalize())
    }

    pub(crate) fn capture(
        &self,
        server: &str,
        generation: &str,
        capture: &str,
        server_admission: Arc<McpServerAdmission>,
        factory: Arc<dyn McpOperationFactory>,
    ) -> Result<Arc<McpCapturedTool>, McpError> {
        let admission = McpAdmissionFingerprint::new(
            capture,
            format!("{server}/{}", self.descriptor.name),
            self.admission_schema_fingerprint(),
        )
        .map_err(|error| invalid(error.to_string()))?;
        let schema = serde_json::from_value(self.outer.schema.clone())
            .map_err(|error| invalid(format!("invalid MCP tool schema: {error}")))?;
        Ok(Arc::new(McpCapturedTool {
            descriptor: ToolDescriptor {
                name: self.descriptor.name.clone(),
                description: self.descriptor.description.clone(),
                schema,
            },
            server: Arc::from(server),
            generation: Arc::from(generation),
            server_admission,
            factory,
            admission,
            outer: Arc::clone(&self.outer),
            collapsed: self.collapsed.clone(),
            annotations: self.annotations.clone(),
        }))
    }
}

/// The concrete immutable tool retained by a registry capture.
pub struct McpCapturedTool {
    descriptor: ToolDescriptor,
    server: Arc<str>,
    generation: Arc<str>,
    server_admission: Arc<McpServerAdmission>,
    factory: Arc<dyn McpOperationFactory>,
    admission: McpAdmissionFingerprint,
    outer: Arc<CompiledSchema>,
    collapsed: Option<McpCollapsedCatalogue>,
    annotations: Value,
}

pub(crate) type PreparedCapturedToolOperation = (
    Arc<McpServerAdmission>,
    Arc<dyn McpOperationFactory>,
    PreparedCall,
);

impl McpCapturedTool {
    pub(crate) fn matches_subject_parts(
        &self,
        server: &str,
        capture: &str,
        operation: &str,
        schema: &str,
    ) -> bool {
        self.server.as_ref() == server
            && self.admission.capture() == capture
            && self.admission.operation() == operation
            && self.admission.schema() == schema
    }

    pub(crate) fn prepare_captured(
        &self,
        params: Value,
    ) -> Result<PreparedCapturedToolOperation, ToolError> {
        let operation = self.operation(&params)?;
        let annotations = self.operation_annotations(&params);
        let call = self
            .factory
            .prepare(Arc::clone(&self.server_admission), operation)?
            .with_mcp_annotations(annotations);
        Ok((
            Arc::clone(&self.server_admission),
            Arc::clone(&self.factory),
            call,
        ))
    }

    fn operation_annotations(&self, params: &Value) -> Value {
        let mut annotations = serde_json::Map::new();
        annotations.insert(self.descriptor.name.clone(), self.annotations.clone());
        if let Some(catalogue) = &self.collapsed
            && let Some(name) = params["tool_name"].as_str()
            && let Some(schema) = catalogue.inner.get(name)
        {
            annotations.insert(name.to_owned(), schema.annotations.clone());
        }
        Value::Object(annotations)
    }

    fn operation(&self, params: &Value) -> Result<McpOperation, ToolError> {
        validate(&self.outer.validator, params, &self.descriptor.name).map_err(tool_params)?;
        let outer = ForeignToolId::new(&self.server, &self.descriptor.name)
            .map_err(|error| ToolError::InvalidParams(error.to_string()))?;
        let mut invocations = vec![(outer, digest_json(params).map_err(tool_params)?)];
        if let Some(collapsed) = &self.collapsed {
            let object = params.as_object().ok_or_else(|| {
                ToolError::InvalidParams(
                    "collapsed dispatch parameters are not an object".to_owned(),
                )
            })?;
            let name = object
                .get("tool_name")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .ok_or_else(|| {
                    ToolError::InvalidParams("collapsed dispatch has no inner tool name".to_owned())
                })?;
            let arguments = object
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if COLLAPSED_MANAGEMENT_TOOLS.contains(&name) {
                return Err(ToolError::InvalidParams(format!(
                    "{CALL_TOOL} cannot dispatch the management tool `{name}`. Retrying \
                     unchanged cannot help. Call `{name}` directly, or pass the name of a \
                     server tool as tool_name."
                )));
            }
            match collapsed.inner.get(name) {
                Some(inner) => validate(&inner.validator, &arguments, name).map_err(tool_params)?,
                // No admitted schema: the permit also seals ego's own lookup
                // of the current definition, and the transport validates the
                // arguments against it before the dispatch is sent.
                None => invocations
                    .push(collapsed_lookup_invocation(&self.server, name).map_err(tool_params)?),
            }
            let inner_id = ForeignToolId::new(&self.server, name)
                .map_err(|error| ToolError::InvalidParams(error.to_string()))?;
            invocations.push((inner_id, digest_json(&arguments).map_err(tool_params)?));
        }
        Ok(McpOperation {
            subject: McpSubject::Tool {
                server: self.server.to_string(),
                name: self.descriptor.name.clone(),
            },
            operation: McpOperationKind::CallTool,
            admission: self.admission.clone(),
            parameters: params.clone(),
            invocations,
        })
    }
}

impl Tool for McpCapturedTool {
    fn descriptor(&self) -> ToolDescriptor {
        self.descriptor.clone()
    }

    fn mcp_server(&self) -> Option<&str> {
        Some(&self.server)
    }

    fn prepare(&self, params: Value, _ctx: &PrepareCtx<'_>) -> Result<PreparedCall, ToolError> {
        let operation = self.operation(&params)?;
        self.factory
            .prepare(Arc::clone(&self.server_admission), operation)
            .map(|call| call.with_mcp_annotations(self.operation_annotations(&params)))
    }

    fn execute<'a, 'io>(
        &'a self,
        call: PreparedCall,
        io: &'a dyn GuardedIo<'io>,
    ) -> BoxFuture<'a, Result<ToolExecution, ToolError>>
    where
        'io: 'a,
    {
        let label = self.failure_label(&call);
        let execution = self.factory.execute(
            Arc::clone(&self.server_admission),
            call,
            io,
            Arc::clone(&self.generation),
        );
        Box::pin(async move {
            execution
                .await
                .map_err(|error| explain_failure(&label, error))
        })
    }
}

impl McpCapturedTool {
    /// The operation the model asked for: the inner tool of a collapsed
    /// dispatch, else this tool, with its server.
    fn failure_label(&self, call: &PreparedCall) -> String {
        let inner = self
            .collapsed
            .as_ref()
            .and_then(|_| call.mcp_envelope())
            .and_then(|envelope| serde_json::from_slice::<Value>(envelope.parameters()).ok())
            .and_then(|params| params["tool_name"].as_str().map(str::to_owned));
        format!(
            "MCP tool `{}` on server `{}`",
            inner.as_deref().unwrap_or(&self.descriptor.name),
            self.server
        )
    }
}

/// Frame a failed MCP call for the model: the operation, the cause as the
/// transport or server reported it, and what the delivery state allows. The
/// delivery sentences claim only what the state proves.
fn explain_failure(label: &str, error: ToolError) -> ToolError {
    let ToolError::Foreign { message, delivery } = error else {
        return error;
    };
    let next = match delivery {
        DeliveryCertainty::DefinitelyUnsent => {
            "The request was not sent, so the tool did not run. \
             Call it again only after the cause above is resolved."
        }
        DeliveryCertainty::DefinitelySent => {
            "The server received the call and answered with the error above. \
             Change the call or resolve the cause above before calling again."
        }
        DeliveryCertainty::PossiblySent => {
            "The server may have run the tool before the failure, so its effect is unknown. \
             Do not repeat a call that changes state until another source confirms the result. \
             If the cause is transient, a call that only reads can be repeated once."
        }
    };
    ToolError::foreign(
        format!("{label} failed: {}. {next}", message.trim_end_matches('.')),
        delivery,
    )
}

#[cfg(test)]
thread_local! {
    pub(crate) static SCHEMA_COMPILES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn compile_schema(schema: &Value, subject: &str) -> Result<Validator, McpError> {
    #[cfg(test)]
    SCHEMA_COMPILES.with(|count| count.set(count.get() + 1));
    jsonschema::validator_for(schema)
        .map_err(|error| invalid(format!("invalid {subject} schema: {error}")))
}

/// Check the model's arguments for `tool` before any dispatch. The refusal is
/// model-facing: it names the tool and the failing fields, states that the
/// server was not called, and gives the only repair that can succeed.
fn validate(validator: &Validator, value: &Value, tool: &str) -> Result<(), McpError> {
    let reasons = validator
        .iter_errors(value)
        .map(|error| format!("{}: {error}", error.instance_path()))
        .collect::<Vec<_>>();
    if reasons.is_empty() {
        Ok(())
    } else {
        Err(invalid(format!(
            "invalid arguments for MCP tool `{tool}`: {}. The MCP server was not called. \
             Retrying with the same arguments fails again; correct the named fields to match \
             the tool schema, then call the tool again.",
            reasons.join("; ")
        )))
    }
}

pub(crate) fn schema_fingerprint(schema: &Value) -> Result<String, McpError> {
    let bytes = serde_json::to_vec(schema)?;
    Ok(format!("sha256:{:x}", Sha256::digest(bytes)))
}

fn digest_json(value: &Value) -> Result<InvocationDigest, McpError> {
    Ok(InvocationDigest::from_bytes(&serde_json::to_vec(value)?))
}

fn tool_params(error: McpError) -> ToolError {
    ToolError::InvalidParams(error.to_string())
}

fn invalid(message: impl Into<String>) -> McpError {
    McpError::new(McpFailure::InvalidValue, message)
}

fn protocol(message: impl Into<String>) -> McpError {
    McpError::new(McpFailure::Protocol, message)
}

#[cfg(test)]
mod failure_text_tests {
    use super::*;

    // Catches: the model sees a false no-effect claim or an unsafe replay hint.
    #[test]
    fn indeterminate_deadline_is_not_reported_as_unsent_to_the_model() {
        let error = explain_failure(
            "MCP tool `update_marker` on server `runtime-deadline`",
            ToolError::foreign(
                "MCP request deadline elapsed",
                DeliveryCertainty::PossiblySent,
            ),
        );
        let ToolError::Foreign { message, delivery } = error else {
            panic!("missing model-facing failure")
        };
        assert_eq!(delivery, DeliveryCertainty::PossiblySent);
        assert!(message.contains("deadline elapsed"), "{message}");
        assert!(message.contains("its effect is unknown"), "{message}");
        assert!(
            message.contains("Do not repeat a call that changes state"),
            "{message}"
        );
        assert!(!message.contains("the tool did not run"), "{message}");
    }
}
