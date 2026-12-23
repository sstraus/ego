//! Fresh per-operation MCP lifecycles bound to guarded transport authority.

/// The answer owner must distinguish cancellation before its durable claim.
#[derive(Debug)]
pub enum McpAnswerError {
    CancelledBeforeClaim(McpError),
    Failed(McpError),
}

impl From<McpError> for McpAnswerError {
    fn from(error: McpError) -> Self {
        Self::Failed(error)
    }
}

impl std::fmt::Display for McpAnswerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CancelledBeforeClaim(error) | Self::Failed(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for McpAnswerError {}

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ego_core::config::{McpHttpConfig, McpServerConfig, McpServerName, McpStdioConfig};
use ego_core::event::hook::{HookLifecycle, HookOccurrenceKey, HookSubject};
use ego_core::event::id::Producer;
use ego_core::event::time::{Clock, Timestamp};
use ego_core::generator::attempt::DeliveryCertainty;
use ego_core::hook::{EffectScope, HookCausality, HookEvent, HookOccurrence, SessionHookRuntime};
use ego_core::mcp::{
    CacheScope as CoreCacheScope, CancellationClassification, ForeignContent, ForeignInputRequired,
    ForeignQuestionPort, ForeignResult, McpAdmissionFingerprint, McpOperationKind, McpSubject,
    ToolExecution,
};
use ego_core::permit::{
    Authorized, CanonPath, DuplexEnd, DuplexHandle, EnvPolicy, ForeignTransportTarget, GuardedIo,
    HttpHeader, HttpRoute, InvocationDigest, McpHttpClaim, OneHopResponse, PreparedCall, SpawnSpec,
    ToolError, ToolResult,
};
use ego_core::suspension::{
    ClaimedContinuation, ContinuationError, ContinuationJournal, ContinuationRecord,
    ContinuationState, GuardedMcpResume, McpResumeContext, OpenedContinuation, PreparedResume,
    ResumeFloor, ResumeKeySource,
};
use ego_core::turn::{
    GenerationPolicyCaptureStore, GenerationPolicyDigest, GenerationPolicySnapshot, ToolEffectPorts,
};
use futures::future;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResult, ContentBlock, GetPromptRequestParams,
    GetPromptResult, ReadResourceRequestParams, ReadResourceResult,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::client::{MCP_PROTOCOL_REVISION, client_capabilities};
use crate::dynamic::{McpCollapsedBootstrap, McpOperation, McpOperationFactory};
use crate::http::AdmittedMcpHttpProfile;
use crate::registry::{
    McpRegistryCapture, McpRegistryError, McpToolSchemaAdmission, McpToolSchemaCommand,
};
use crate::state::{compile_schema, validate_answer};
use crate::{
    McpClient, McpClientOptions, McpDuplexEffects, McpError, McpFailure, McpFuture,
    McpHookExecution, McpHttpEffects, McpHttpEnd, McpHttpPurpose, McpHttpResponse,
    McpHttpSettlement, McpManualOutcome, McpPreparedHttpParts, McpRequestId, McpServerAdmission,
    PreparedMcpHttpCall,
};

#[path = "image_projection.rs"]
mod image_projection;
#[cfg(test)]
#[path = "image_projection_tests.rs"]
mod image_projection_tests;
#[path = "session_stdio_operation.rs"]
mod session_stdio_operation;
#[path = "task_operation.rs"]
mod task_operation;

#[derive(Clone, Copy)]
struct OperationLimits {
    max_sse_event_size: usize,
    timeout: Duration,
}

#[derive(Clone)]
struct CollapsedSchemaAdmission {
    bootstrap: McpCollapsedBootstrap,
    admission: Arc<dyn McpToolSchemaAdmission>,
}

impl OperationLimits {
    fn new(max_sse_event_size: usize, timeout: Duration) -> Result<Self, McpError> {
        if max_sse_event_size == 0 || timeout.is_zero() {
            return Err(McpError::new(
                McpFailure::InvalidValue,
                "invalid MCP operation limits",
            ));
        }
        Ok(Self {
            max_sse_event_size,
            timeout,
        })
    }

    fn options(self) -> Result<McpClientOptions, McpError> {
        let deadline = Instant::now().checked_add(self.timeout).ok_or_else(|| {
            McpError::new(
                McpFailure::InvalidValue,
                "MCP operation deadline overflowed",
            )
        })?;
        McpClientOptions::new(self.max_sse_event_size, deadline)
    }

    fn hook_options(self, scope: &EffectScope) -> Result<McpClientOptions, McpError> {
        McpClientOptions::new(self.max_sse_event_size, scope.deadline())
    }
}

/// An effect-free recipe for a fresh HTTP lifecycle.
pub struct McpHttpOperationFactory {
    identity_retry: Arc<tokio::sync::Mutex<bool>>,
    continuations: Arc<McpContinuationOwner>,
    limits: OperationLimits,
    collapsed: Option<CollapsedSchemaAdmission>,
    /// Declare MCP Tasks to this server (an HTTP session only).
    tasks: bool,
}

/// Exact immutable registry capture lookup owned by continuation recovery.
pub trait McpCaptureResolver: Send + Sync {
    fn resolve_capture(
        &self,
        stable_fingerprint: &str,
    ) -> Result<McpRegistryCapture, McpRegistryError>;
}

/// The sole owner of durable MCP input-required and accepted-answer rounds.
pub struct McpContinuationOwner {
    journal: Arc<dyn ContinuationJournal>,
    policy_captures: Arc<dyn GenerationPolicyCaptureStore>,
    captures: Arc<dyn McpCaptureResolver>,
    keys: Arc<dyn ResumeKeySource>,
    clock: Arc<dyn Clock>,
    pinned: Mutex<BTreeMap<String, PinnedContinuation>>,
    acknowledged: Mutex<HashSet<String>>,
    /// The fingerprint of the inner schema a suspended collapsed dispatch was
    /// checked against, by durable tool item and server request state. This is
    /// process-local; a resume without its binding is refused.
    inner_schemas: Mutex<HashMap<(String, Vec<u8>), String>>,
}

#[derive(Clone)]
struct PinnedContinuation {
    capture: McpRegistryCapture,
    policy_snapshot: Arc<GenerationPolicySnapshot>,
}

impl McpContinuationOwner {
    pub fn new(
        journal: Arc<dyn ContinuationJournal>,
        policy_captures: Arc<dyn GenerationPolicyCaptureStore>,
        captures: Arc<dyn McpCaptureResolver>,
        keys: Arc<dyn ResumeKeySource>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            journal,
            policy_captures,
            captures,
            keys,
            clock,
            pinned: Mutex::new(BTreeMap::new()),
            acknowledged: Mutex::new(HashSet::new()),
            inner_schemas: Mutex::new(HashMap::new()),
        }
    }

    fn bind_inner_schema(
        &self,
        tool_item: &str,
        request_state: &[u8],
        fingerprint: String,
    ) -> Result<(), McpError> {
        self.inner_schemas
            .lock()
            .map_err(|_| authority("MCP inner schema binding lock poisoned"))?
            .insert((tool_item.to_owned(), request_state.to_vec()), fingerprint);
        Ok(())
    }

    fn inner_schema(&self, tool_item: &str, request_state: &[u8]) -> Option<String> {
        self.inner_schemas
            .lock()
            .ok()?
            .get(&(tool_item.to_owned(), request_state.to_vec()))
            .cloned()
    }

    pub fn load_pending_foreign_policy(
        &self,
        id: &str,
    ) -> Result<Arc<GenerationPolicySnapshot>, McpError> {
        let pending = self.load_pending_record(id)?;
        let digest = pending.generation_policy_digest().clone();
        let capture = pending.capture().to_owned();
        let snapshot = self
            .policy_captures
            .load(id, &digest)
            .map_err(|error| authority(error.diagnostic()))?;
        if snapshot.digest() != digest {
            return Err(authority(
                "MCP generation policy capture does not match its durable record",
            ));
        }
        self.revalidate_pending_authority(id, &digest, &capture)?;
        Ok(snapshot)
    }

    pub fn bind_pending_foreign_continuation(
        &self,
        id: &str,
        policy_snapshot: Arc<GenerationPolicySnapshot>,
    ) -> Result<(), McpError> {
        let pending = self.load_pending_record(id)?;
        let digest = pending.generation_policy_digest().clone();
        let capture_identity = pending.capture().to_owned();
        if policy_snapshot.digest() != digest {
            return Err(authority(
                "MCP generation policy capture does not match its durable record",
            ));
        }
        let capture = self
            .captures
            .resolve_capture(&capture_identity)
            .map_err(|_| authority("MCP registry capture is unavailable"))?;
        if capture.stable_fingerprint() != capture_identity {
            return Err(authority(
                "MCP capture resolver returned the wrong identity",
            ));
        }
        self.revalidate_pending_authority(id, &digest, &capture_identity)?;
        self.insert_pin(id.to_owned(), capture, policy_snapshot)
    }

    pub async fn record_input_required(
        &self,
        envelope: ego_core::permit::McpPreparedEnvelope,
        mut required: crate::McpMappedInput,
        guarded: GuardedMcpResume<'_>,
    ) -> Result<ForeignInputRequired, McpError> {
        let (resume, context) = guarded.into_parts().map_err(continuation)?;
        let context =
            context.ok_or_else(|| authority("MCP input required has no session context"))?;
        if context.capture() != envelope.admission().capture() {
            return Err(authority(
                "MCP resume context capture does not match its operation",
            ));
        }
        required.bind_deadline(resume.expires_at().as_millis());
        let policy_snapshot = context.policy_snapshot();
        let policy_digest = policy_snapshot.digest();
        let binding = match &required.question_request().mode {
            ego_core::question::QuestionMode::Round(round) => serde_json::to_value(round)?,
            _ => required.schema().clone(),
        };
        let schema = serde_json::to_vec(&binding)
            .map_err(|_| continuation(ContinuationError::InvalidRecord))?;
        let session = context
            .runtime()
            .hook_state()
            .journal()
            .session_id()
            .map_err(|error| authority(error.to_string()))?;
        let item = context
            .causality()
            .item_id()
            .ok_or_else(|| authority("MCP input request has no owning tool item"))?;
        let id = continuation_id(
            session,
            item,
            &envelope,
            &required,
            &schema,
            resume.used_rounds().map_err(continuation)?,
        );
        let mut record = resume
            .into_record(
                id.clone(),
                policy_digest.clone(),
                required.request_state().to_vec(),
                required.correlation_key(),
                schema,
                envelope.transport_fingerprint(),
            )
            .map_err(continuation)?;
        if let ego_core::question::QuestionMode::Round(round) = &required.question_request().mode {
            record = record.with_round(round.clone()).map_err(continuation)?;
        }
        if record.capture() != context.capture()
            || record.fingerprints().capture() != context.capture()
            || record.subject().server() != envelope.subject().server()
            || record.subject().operation() != envelope.operation().method()
            || record.fingerprints().tool() != envelope.admission().operation()
            || record.fingerprints().schema() != envelope.admission().schema()
        {
            return Err(authority(
                "MCP resume authority does not match its session context",
            ));
        }
        let capture = self
            .captures
            .resolve_capture(context.capture())
            .map_err(|error| authority(error.to_string()))?;
        if capture.stable_fingerprint() != context.capture() {
            return Err(authority(
                "MCP capture resolver returned the wrong identity",
            ));
        }
        self.insert_pin(id.clone(), capture, Arc::clone(&policy_snapshot))?;
        if let Err(error) = self
            .policy_captures
            .store(&id, Arc::clone(&policy_snapshot))
        {
            let _ = self.remove_pin(&id);
            return Err(authority(error.diagnostic()));
        }
        if let Err(error) = self.journal.record(record) {
            let _ = self.remove_pin(&id);
            return Err(continuation(error));
        }
        if let Err(primary) = Self::dispatch(
            &context.runtime(),
            context.causality().clone(),
            HookLifecycle::Elicitation,
            &id,
        )
        .await
        {
            return Err(self.terminalize_pending_failure(&id, &policy_digest, primary));
        }
        let mut question = required.question_request().clone();
        question.prompt = format!(
            "MCP server {} requires input before retrying the original operation",
            envelope.subject().server()
        );
        ForeignInputRequired::new(id.clone(), question).map_err(|_| {
            self.terminalize_pending_failure(
                &id,
                &policy_digest,
                continuation(ContinuationError::InvalidId),
            )
        })
    }

    pub async fn accept_answer<'session, 'turn>(
        &self,
        id: &str,
        raw_answer: &[u8],
        runtime: SessionHookRuntime<'session>,
        causality: HookCausality,
        floor: ResumeFloor,
        effects: ToolEffectPorts<'turn>,
    ) -> Result<ToolExecution, McpAnswerError> {
        let pending = self.journal.load(id).map_err(continuation)?;
        if pending.state() == ContinuationState::Claimed {
            return Err(unpublished_claim().into());
        }
        validate_recorded_answer(&pending, raw_answer)?;
        let policy_digest = pending.generation_policy_digest().clone();
        let pinned = self.capture_for(id, pending.capture())?;
        if pinned.policy_snapshot.digest() != policy_digest {
            return Err(authority(
                "MCP continuation generation policy does not match its durable record",
            )
            .into());
        }
        let capture = &pinned.capture;
        let now = self.clock.now();
        match pending.state() {
            ContinuationState::Pending => self
                .journal
                .accept_answer(id, raw_answer, now)
                .map_err(continuation)?,
            ContinuationState::Accepted
                if pending.round().is_some() && pending.accepted_answer() == Some(raw_answer) => {}
            _ => return Err(continuation(ContinuationError::InvalidTransition).into()),
        }
        let accepted = self
            .journal
            .load(id)
            .map_err(continuation)?
            .into_accepted()
            .map_err(continuation)?;
        let (server, factory, call, current_fingerprints) = capture.prepare_resume(
            accepted.subject(),
            accepted.fingerprints(),
            accepted.original_parameters(),
        )?;
        // Initial admission observed the spawn before sealing its authority.
        // Reobserve it through the current run's process port before matching
        // the grant, so changed executables still fail closed.
        let call = effects.observe_processes(call).map_err(|error| {
            authority(format!(
                "MCP continuation could not observe the executable: {error}"
            ))
        })?;
        let opened = accepted
            .open(call, &current_fingerprints, &floor, now, self.keys.as_ref())
            .map_err(continuation)?;
        let admission = McpResumeAdmission::validate(opened)?;
        Self::dispatch(
            &runtime,
            causality.clone(),
            HookLifecycle::ElicitationResult,
            id,
        )
        .await
        .map_err(|error| {
            if error.failure() == McpFailure::Cancelled {
                McpAnswerError::CancelledBeforeClaim(error)
            } else {
                McpAnswerError::Failed(error)
            }
        })?;
        let original_causality = original_tool_causality(&runtime, &causality)?;
        let claim_time = self.clock.now();
        let (authorized, successor) = admission.into_retry_authorized_with_successor(
            floor,
            claim_time,
            self.keys.as_ref(),
        )?;
        let claimed = self.journal.claim(id, claim_time).map_err(continuation)?;
        let successor_context = McpResumeContext::new(
            runtime,
            capture.clone(),
            original_causality,
            Arc::clone(&pinned.policy_snapshot),
        );
        let (call, guarded) =
            effects.bind_mcp_resume(authorized, successor, Some(successor_context));
        let generation: Arc<str> = Arc::from(capture.generation());
        match factory.execute(server, call, &guarded, generation).await {
            // The session owns the masked result or successor question. Keep
            // this claim fenced until the session durably publishes it.
            Ok(execution) => Ok(execution),
            Err(error) => {
                let message = error.to_string();
                let delivery = error.delivery().unwrap_or(DeliveryCertainty::PossiblySent);
                let state = if delivery == DeliveryCertainty::DefinitelyUnsent {
                    ContinuationState::Failed
                } else {
                    ContinuationState::Uncertain
                };
                self.journal
                    .settle(claimed, state)
                    .map_err(|_| settlement_failure(delivery))?;
                self.cleanup_terminal(id, &policy_digest);
                Err(McpError::with_delivery(McpFailure::Transport, message, delivery).into())
            }
        }
    }

    fn terminalize_pending_failure(
        &self,
        id: &str,
        digest: &GenerationPolicyDigest,
        primary: McpError,
    ) -> McpError {
        if self.journal.fail_pending(id).is_err() {
            return authority("MCP continuation pending failure could not be durably recorded");
        }
        self.cleanup_terminal(id, digest);
        primary
    }

    fn cleanup_terminal(&self, id: &str, digest: &GenerationPolicyDigest) {
        let _ = self.remove_pin(id);
        let _ = self.policy_captures.delete(id, digest);
    }

    fn acknowledge_publication(
        &self,
        publication: &ego_core::state::ForeignQuestionPublication,
    ) -> Result<(), ContinuationError> {
        let id = publication.continuation_id();
        let mut acknowledged = self.acknowledged.lock().map_err(|_| {
            ContinuationError::Unavailable("MCP publication lock is unavailable".into())
        })?;
        if acknowledged.contains(id) {
            return Ok(());
        }
        let record = self.journal.load(id)?;
        let digest = record.generation_policy_digest().clone();
        match record.state() {
            ContinuationState::Claimed => {
                let claim = ClaimedContinuation::recover_published(record, publication)?;
                self.journal.settle(claim, ContinuationState::Completed)?;
            }
            ContinuationState::Completed => {}
            _ => return Err(ContinuationError::InvalidTransition),
        }
        self.cleanup_terminal(id, &digest);
        acknowledged.insert(id.to_owned());
        Ok(())
    }

    fn load_pending_record(&self, id: &str) -> Result<ContinuationRecord, McpError> {
        let record = self
            .journal
            .load(id)
            .map_err(|_| authority("MCP pending continuation record is unavailable"))?;
        if record.state() == ContinuationState::Claimed {
            return Err(unpublished_claim());
        }
        if !matches!(
            record.state(),
            ContinuationState::Pending | ContinuationState::Accepted
        ) {
            return Err(authority("MCP continuation is not pending"));
        }
        Ok(record)
    }

    fn revalidate_pending_authority(
        &self,
        id: &str,
        digest: &GenerationPolicyDigest,
        capture: &str,
    ) -> Result<(), McpError> {
        let current = self.load_pending_record(id)?;
        if current.generation_policy_digest() != digest || current.capture() != capture {
            return Err(authority(
                "MCP pending continuation authority changed during recovery",
            ));
        }
        Ok(())
    }

    fn insert_pin(
        &self,
        id: String,
        capture: McpRegistryCapture,
        policy_snapshot: Arc<GenerationPolicySnapshot>,
    ) -> Result<(), McpError> {
        let mut pinned = self
            .pinned
            .lock()
            .map_err(|_| authority("MCP continuation capture lock is unavailable"))?;
        if pinned.contains_key(&id) {
            return Err(authority("MCP continuation capture is already pinned"));
        }
        pinned.insert(
            id,
            PinnedContinuation {
                capture,
                policy_snapshot,
            },
        );
        Ok(())
    }

    fn remove_pin(&self, id: &str) -> Result<(), McpError> {
        self.pinned
            .lock()
            .map_err(|_| authority("MCP continuation capture lock is unavailable"))?
            .remove(id);
        Ok(())
    }

    fn capture_for(
        &self,
        id: &str,
        stable_fingerprint: &str,
    ) -> Result<PinnedContinuation, McpError> {
        let pinned = self
            .pinned
            .lock()
            .map_err(|_| authority("MCP continuation capture lock is unavailable"))?
            .get(id)
            .cloned()
            .ok_or_else(|| authority("MCP continuation generation policy is unavailable"))?;
        if pinned.capture.stable_fingerprint() != stable_fingerprint {
            return Err(authority(
                "pinned MCP capture does not match the continuation",
            ));
        }
        Ok(pinned)
    }

    async fn dispatch(
        runtime: &SessionHookRuntime<'_>,
        causality: HookCausality,
        lifecycle: HookLifecycle,
        id: &str,
    ) -> Result<(), McpError> {
        let item = causality
            .item_id()
            .ok_or_else(|| hook_failure("MCP continuation has no tool item causality"))?;
        let causality = match causality.owner() {
            ego_core::event::hook::HookOccurrenceOwner::Continuation { id: owner }
                if owner == id =>
            {
                causality
            }
            ego_core::event::hook::HookOccurrenceOwner::Continuation { .. } => {
                return Err(hook_failure(
                    "MCP continuation causality has the wrong owner",
                ));
            }
            _ => {
                let parent = causality.parent().ok_or_else(|| {
                    hook_failure("MCP continuation has no parent event causality")
                })?;
                HookCausality::continuation(id, causality.turn(), item, parent)
                    .map_err(|error| hook_failure(error.to_string()))?
            }
        };
        let key = HookOccurrenceKey::continuation(lifecycle, id)
            .map_err(|error| hook_failure(error.to_string()))?;
        let occurrence = HookOccurrence::new(
            key,
            HookEvent::turn(lifecycle, HookSubject::Item { item }),
            causality,
        )
        .map_err(|error| hook_failure(error.to_string()))?;
        let result = runtime
            .dispatch(Producer::Main, occurrence)
            .await
            .map_err(|error| hook_failure(error.to_string()))?;
        if runtime.hook_state().cancel_token().is_cancelled() {
            return Err(McpError::new(
                McpFailure::Cancelled,
                "run cancelled during MCP hook",
            ));
        }
        if !result.decision().is_continue() || !result.is_durable() {
            return Err(hook_failure(format!(
                "{} hook blocked or settled uncertain",
                lifecycle.as_str()
            )));
        }
        Ok(())
    }
}

/// Session-bound adapter from the core question consumer to the captured MCP
/// continuation owner and its original raw effect authority.
pub struct McpForeignQuestionPort<'session, 'turn> {
    owner: Arc<McpContinuationOwner>,
    runtime: SessionHookRuntime<'session>,
    floor: ResumeFloor,
    effects: ToolEffectPorts<'turn>,
}

impl<'session, 'turn> McpForeignQuestionPort<'session, 'turn> {
    pub fn new(
        owner: Arc<McpContinuationOwner>,
        runtime: SessionHookRuntime<'session>,
        floor: ResumeFloor,
        effects: ToolEffectPorts<'turn>,
    ) -> Self {
        let port = Self {
            owner,
            runtime,
            floor,
            effects,
        };
        port.reconcile_publications(None);
        port
    }

    fn reconcile_publications(&self, only: Option<&str>) {
        let publications = self.runtime.hook_state().inspect(|state| {
            state
                .foreign_question_publications()
                .filter(|publication| only.is_none_or(|id| publication.continuation_id() == id))
                .collect::<Vec<_>>()
        });
        match publications {
            Ok(publications) => {
                for publication in &publications {
                    if let Err(error) = self.owner.acknowledge_publication(publication) {
                        tracing::warn!(%error, "could not settle an already published MCP continuation");
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "could not read durable MCP publications"),
        }
    }
}

impl ForeignQuestionPort for McpForeignQuestionPort<'_, '_> {
    fn acknowledge_publication(&self, continuation_id: &str) {
        self.reconcile_publications(Some(continuation_id));
    }

    fn cancel(&self, continuation_id: &str) -> Result<(), String> {
        let record = self
            .owner
            .journal
            .load(continuation_id)
            .map_err(|error| error.to_string())?;
        self.owner
            .journal
            .fail_pending(continuation_id)
            .map_err(|error| error.to_string())?;
        self.owner
            .cleanup_terminal(continuation_id, record.generation_policy_digest());
        Ok(())
    }

    fn resume<'a>(
        &'a self,
        continuation_id: &'a str,
        canonical_json: &'a str,
        causality: HookCausality,
    ) -> futures::future::BoxFuture<'a, Result<ToolExecution, ego_core::mcp::ForeignQuestionError>>
    {
        let owner = Arc::clone(&self.owner);
        let runtime = self.runtime.clone();
        let floor = self.floor.clone();
        let effects = self.effects.clone();
        Box::pin(async move {
            owner
                .accept_answer(
                    continuation_id,
                    canonical_json.as_bytes(),
                    runtime,
                    causality,
                    floor,
                    effects,
                )
                .await
                .map_err(|error| match error {
                    McpAnswerError::CancelledBeforeClaim(_) => {
                        ego_core::mcp::ForeignQuestionError::CancelledBeforeClaim
                    }
                    McpAnswerError::Failed(error) => {
                        ego_core::mcp::ForeignQuestionError::Failed(error.to_string())
                    }
                })
        })
    }
}

fn original_tool_causality(
    runtime: &SessionHookRuntime<'_>,
    result: &HookCausality,
) -> Result<HookCausality, McpError> {
    let item = result
        .item_id()
        .ok_or_else(|| hook_failure("MCP continuation has no tool item causality"))?;
    runtime
        .hook_state()
        .inspect(|state| {
            state.items.get(&item).and_then(|tool| {
                tool.tool_call_started
                    .map(|parent| HookCausality::item(item, tool.turn, parent))
            })
        })
        .map_err(|error| hook_failure(error.to_string()))?
        .ok_or_else(|| hook_failure("MCP continuation lost its original tool causality"))
}

fn validate_recorded_answer(
    record: &ContinuationRecord,
    raw_answer: &[u8],
) -> Result<(), McpError> {
    if let Some(round) = record.round() {
        let answers = serde_json::from_slice(raw_answer)?;
        return round
            .validate_answers(&answers)
            .map_err(|_| authority("invalid complete elicitation answer map"));
    }
    let legacy_round = record.question_round().map_err(continuation)?;
    let Some(member) = legacy_round.requests.values().next() else {
        return Err(continuation(ContinuationError::InvalidRecord));
    };
    let ego_core::question::ElicitationKind::Form { schema } = &member.kind else {
        return Err(continuation(ContinuationError::InvalidRecord));
    };
    let answer: Value = serde_json::from_slice(raw_answer)?;
    let validator = compile_schema(schema)?;
    validate_answer(&validator, &answer)
}

/// Protocol-validated continuation ready to reconstruct one exact MRTR retry.
pub struct McpResumeAdmission {
    opened: OpenedContinuation,
}

impl McpResumeAdmission {
    pub fn validate(opened: OpenedContinuation) -> Result<Self, McpError> {
        if let Some(round) = opened.round() {
            let answers = serde_json::from_slice(opened.accepted_answer())?;
            round
                .validate_answers(&answers)
                .map_err(|_| authority("invalid complete elicitation answer map"))?;
            return Ok(Self { opened });
        }
        let schema: Value = serde_json::from_slice(opened.correlation_schema())?;
        let answer: Value = serde_json::from_slice(opened.accepted_answer())?;
        let validator = compile_schema(&schema)?;
        validate_answer(&validator, &answer)?;
        Ok(Self { opened })
    }

    pub fn into_retry_authorized_with_successor(
        self,
        floor: ResumeFloor,
        now: Timestamp,
        keys: &dyn ResumeKeySource,
    ) -> Result<(Authorized, PreparedResume), McpError> {
        self.opened
            .into_retry_authorized_with_successor(floor, now, keys)
            .map_err(|error| {
                McpError::new(
                    McpFailure::Authority,
                    format!("invalid MRTR continuation: {error}"),
                )
            })
    }
}

fn continuation_id(
    session: ego_core::event::id::SessionId,
    item: ego_core::event::id::ItemId,
    envelope: &ego_core::permit::McpPreparedEnvelope,
    required: &crate::McpMappedInput,
    schema: &[u8],
    used_rounds: u8,
) -> String {
    let mut digest = Sha256::new();
    digest.update(b"ego:mcp:continuation:v3\0");
    digest.update(session.to_string().as_bytes());
    digest.update(item.to_string().as_bytes());
    digest.update([used_rounds]);
    digest.update(envelope.subject().server().as_bytes());
    digest.update([0]);
    digest.update(envelope.operation().method().as_bytes());
    digest.update([0]);
    digest.update(envelope.admission().capture().as_bytes());
    digest.update([0]);
    digest.update(envelope.admission().operation().as_bytes());
    digest.update([0]);
    digest.update(envelope.admission().schema().as_bytes());
    digest.update([0]);
    digest.update(envelope.transport_fingerprint().as_bytes());
    digest.update([0]);
    digest.update(envelope.parameters());
    digest.update([0]);
    digest.update(required.correlation_key().as_bytes());
    digest.update([0]);
    digest.update(required.request_state());
    digest.update([0]);
    digest.update(schema);
    format!("mcp-{:x}", digest.finalize())
}

impl McpHttpOperationFactory {
    pub fn new(
        continuations: Arc<McpContinuationOwner>,
        max_sse_event_size: usize,
        timeout: Duration,
    ) -> Result<Self, McpError> {
        Ok(Self {
            identity_retry: Arc::default(),
            continuations,
            limits: OperationLimits::new(max_sse_event_size, timeout)?,
            collapsed: None,
            tasks: false,
        })
    }

    /// Declare the MCP Tasks extension to this server and track the tasks it starts.
    #[must_use]
    pub fn with_tasks(mut self, tasks: bool) -> Self {
        self.tasks = tasks;
        self
    }

    pub(crate) fn runtime(
        continuations: Arc<McpContinuationOwner>,
        max_sse_event_size: usize,
        timeout: Duration,
        bootstrap: Option<McpCollapsedBootstrap>,
        admission: Arc<dyn McpToolSchemaAdmission>,
    ) -> Result<Self, McpError> {
        Ok(Self {
            identity_retry: Arc::default(),
            continuations,
            limits: OperationLimits::new(max_sse_event_size, timeout)?,
            collapsed: bootstrap.map(|bootstrap| CollapsedSchemaAdmission {
                bootstrap,
                admission,
            }),
            tasks: false,
        })
    }
}

impl McpOperationFactory for McpHttpOperationFactory {
    fn prepare(
        &self,
        admission: Arc<McpServerAdmission>,
        operation: McpOperation,
    ) -> Result<PreparedCall, ToolError> {
        let McpServerConfig::Http(config) = admission.config() else {
            return Err(prepare_error("HTTP MCP factory received stdio config"));
        };
        prepare_http(config, operation).map_err(mcp_prepare_error)
    }

    fn execute<'a, 'io>(
        &'a self,
        admission: Arc<McpServerAdmission>,
        call: PreparedCall,
        io: &'a dyn GuardedIo<'io>,
        generation: Arc<str>,
    ) -> futures::future::BoxFuture<'a, Result<ToolExecution, ToolError>>
    where
        'io: 'a,
    {
        Box::pin(async move {
            let McpServerConfig::Http(config) = admission.config() else {
                return Err(execution_error("HTTP MCP factory received stdio config"));
            };
            let config = config.clone();
            execute_http(&config, call, io, self, admission, generation)
                .await
                .map_err(mcp_execution_error)
        })
    }

    fn execute_hook<'a, 'io>(
        &'a self,
        admission: Arc<McpServerAdmission>,
        call: PreparedCall,
        io: &'a dyn GuardedIo<'io>,
        scope: EffectScope,
    ) -> futures::future::BoxFuture<'a, Result<McpHookExecution, ToolError>>
    where
        'io: 'a,
    {
        Box::pin(async move {
            let McpServerConfig::Http(config) = admission.config() else {
                return Err(execution_error("HTTP MCP factory received stdio config"));
            };
            let config = config.clone();
            execute_http_hook(&config, call, io, self.limits, admission, scope)
                .await
                .map_err(mcp_execution_error)
        })
    }
}

/// A fresh stdio lifecycle consuming one guarded owned duplex.
type SessionStdioBinding = (
    Arc<crate::McpStdioSession>,
    Arc<tokio::sync::Mutex<crate::session_stdio::SessionChild>>,
);

pub struct McpStdioOperationFactory {
    identity_retry: Arc<tokio::sync::Mutex<bool>>,
    continuations: Arc<McpContinuationOwner>,
    limits: OperationLimits,
    collapsed: Option<CollapsedSchemaAdmission>,
    session: Option<SessionStdioBinding>,
}

impl McpStdioOperationFactory {
    pub fn new(
        continuations: Arc<McpContinuationOwner>,
        max_sse_event_size: usize,
        timeout: Duration,
    ) -> Result<Self, McpError> {
        Ok(Self {
            identity_retry: Arc::default(),
            continuations,
            limits: OperationLimits::new(max_sse_event_size, timeout)?,
            collapsed: None,
            session: None,
        })
    }

    pub(crate) fn runtime(
        continuations: Arc<McpContinuationOwner>,
        max_sse_event_size: usize,
        timeout: Duration,
        bootstrap: Option<McpCollapsedBootstrap>,
        admission: Arc<dyn McpToolSchemaAdmission>,
    ) -> Result<Self, McpError> {
        Ok(Self {
            identity_retry: Arc::default(),
            continuations,
            limits: OperationLimits::new(max_sse_event_size, timeout)?,
            session: None,
            collapsed: bootstrap.map(|bootstrap| CollapsedSchemaAdmission {
                bootstrap,
                admission,
            }),
        })
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn runtime_session(
        continuations: Arc<McpContinuationOwner>,
        max_sse_event_size: usize,
        timeout: Duration,
        bootstrap: Option<McpCollapsedBootstrap>,
        admission: Arc<dyn McpToolSchemaAdmission>,
        session: Arc<crate::McpStdioSession>,
        child: Arc<tokio::sync::Mutex<crate::session_stdio::SessionChild>>,
    ) -> Result<Self, McpError> {
        let mut factory = Self::runtime(
            continuations,
            max_sse_event_size,
            timeout,
            bootstrap,
            admission,
        )?;
        factory.session = Some((session, child));
        Ok(factory)
    }
}

impl McpOperationFactory for McpStdioOperationFactory {
    fn prepare(
        &self,
        admission: Arc<McpServerAdmission>,
        operation: McpOperation,
    ) -> Result<PreparedCall, ToolError> {
        let McpServerConfig::Stdio(config) = admission.config() else {
            return Err(prepare_error("stdio MCP factory received HTTP config"));
        };
        prepare_stdio(admission.as_ref(), config, operation, self.limits.timeout)
            .map_err(mcp_prepare_error)
    }

    fn execute<'a, 'io>(
        &'a self,
        admission: Arc<McpServerAdmission>,
        call: PreparedCall,
        io: &'a dyn GuardedIo<'io>,
        generation: Arc<str>,
    ) -> futures::future::BoxFuture<'a, Result<ToolExecution, ToolError>>
    where
        'io: 'a,
    {
        Box::pin(async move {
            let McpServerConfig::Stdio(config) = admission.config() else {
                return Err(execution_error("stdio MCP factory received HTTP config"));
            };
            let config = config.clone();
            if self.session.is_some() {
                return session_stdio_operation::execute(
                    &config, call, io, self, admission, generation,
                )
                .await
                .map_err(mcp_execution_error);
            }
            execute_stdio(&config, call, io, self, admission, generation)
                .await
                .map_err(mcp_execution_error)
        })
    }

    fn execute_hook<'a, 'io>(
        &'a self,
        admission: Arc<McpServerAdmission>,
        call: PreparedCall,
        io: &'a dyn GuardedIo<'io>,
        scope: EffectScope,
    ) -> futures::future::BoxFuture<'a, Result<McpHookExecution, ToolError>>
    where
        'io: 'a,
    {
        Box::pin(async move {
            let McpServerConfig::Stdio(config) = admission.config() else {
                return Err(execution_error("stdio MCP factory received HTTP config"));
            };
            let config = config.clone();
            if self.session.is_some() {
                return session_stdio_operation::execute_hook(&config, call, io, self, scope)
                    .await
                    .map_err(mcp_execution_error);
            }
            execute_stdio_hook(&config, call, io, self.limits, scope)
                .await
                .map_err(mcp_execution_error)
        })
    }
}

/// One retained MCP client for a server supplied on the owning ACP session.
pub(crate) struct McpAcpOperationFactory {
    continuations: Arc<McpContinuationOwner>,
    limits: OperationLimits,
    collapsed: Option<CollapsedSchemaAdmission>,
    client: Arc<tokio::sync::Mutex<McpClient>>,
}

impl McpAcpOperationFactory {
    pub(crate) fn runtime(
        continuations: Arc<McpContinuationOwner>,
        max_sse_event_size: usize,
        timeout: Duration,
        bootstrap: Option<McpCollapsedBootstrap>,
        admission: Arc<dyn McpToolSchemaAdmission>,
        client: Arc<tokio::sync::Mutex<McpClient>>,
    ) -> Result<Self, McpError> {
        Ok(Self {
            continuations,
            limits: OperationLimits::new(max_sse_event_size, timeout)?,
            collapsed: bootstrap.map(|bootstrap| CollapsedSchemaAdmission {
                bootstrap,
                admission,
            }),
            client,
        })
    }
}

impl McpOperationFactory for McpAcpOperationFactory {
    fn prepare(
        &self,
        admission: Arc<McpServerAdmission>,
        operation: McpOperation,
    ) -> Result<PreparedCall, ToolError> {
        let McpServerConfig::Acp { server_id } = admission.config() else {
            return Err(prepare_error("ACP MCP factory received another transport"));
        };
        let fingerprint = acp_transport_fingerprint(server_id, operation.admission());
        PreparedCall::mcp_acp(
            operation.subject().clone(),
            operation.operation(),
            operation.invocations().to_vec(),
            operation.admission().clone(),
            fingerprint,
            operation.subject().server(),
            operation.parameters(),
        )
        .map_err(|error| prepare_error(error.to_string()))
    }

    fn execute<'a, 'io>(
        &'a self,
        admission: Arc<McpServerAdmission>,
        call: PreparedCall,
        io: &'a dyn GuardedIo<'io>,
        generation: Arc<str>,
    ) -> future::BoxFuture<'a, Result<ToolExecution, ToolError>>
    where
        'io: 'a,
    {
        Box::pin(async move {
            let McpServerConfig::Acp { server_id } = admission.config() else {
                return Err(execution_error(
                    "ACP MCP factory received another transport",
                ));
            };
            let envelope = call.mcp_envelope().cloned().ok_or_else(|| {
                mcp_execution_error(authority("selected ACP MCP call has no envelope"))
            })?;
            let transport = ForeignTransportTarget::acp(envelope.subject().server())
                .map_err(|error| execution_error(error.to_string()))?;
            if envelope.transport() != &transport
                || envelope.transport_fingerprint()
                    != acp_transport_fingerprint(server_id, envelope.admission())
            {
                return Err(mcp_execution_error(authority(
                    "selected ACP MCP transport changed",
                )));
            }
            let request = operation_request(
                &envelope,
                call.ops(),
                io.tool_call_correlation_id(),
                io.tool_call_item_id(),
            )
            .map_err(mcp_execution_error)?;
            let claim = io
                .claim_mcp_acp(call)
                .map_err(|error| mcp_execution_error(error.into()))?;
            if claim.envelope() != &envelope {
                return Err(mcp_execution_error(authority(
                    "guarded ACP claim changed its envelope",
                )));
            }
            let mut client = self.client.lock().await;
            client
                .begin_acp_operation(self.limits.options().map_err(mcp_execution_error)?)
                .map_err(mcp_execution_error)?;
            let cancellation = client.cancellation();
            let deadline = Instant::now()
                .checked_add(self.limits.timeout)
                .ok_or_else(|| execution_error("ACP MCP operation deadline overflowed"))?;
            let mut invoke =
                Box::pin(request.invoke(&mut client, None, Some(self.continuations.as_ref())));
            let outcome = loop {
                if io.is_cancelled() {
                    cancellation.cancel();
                    let _ = tokio::time::timeout(Duration::from_secs(2), &mut invoke).await;
                    return Err(mcp_execution_error(McpError::new(
                        McpFailure::Cancelled,
                        "ACP MCP operation was cancelled",
                    )));
                }
                tokio::select! {
                    outcome = &mut invoke => break outcome,
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                        cancellation.cancel();
                        let _ = tokio::time::timeout(Duration::from_secs(2), &mut invoke).await;
                        return Err(mcp_execution_error(McpError::new(McpFailure::Transport, "ACP MCP operation timed out")));
                    }
                    _ = tokio::time::sleep(Duration::from_millis(2)) => {}
                }
            };
            drop(invoke);
            let outcome = outcome.map_err(mcp_execution_error)?;
            let schema = tool_schema_command(
                &outcome,
                &envelope,
                admission,
                &generation,
                self.collapsed.as_ref(),
            )
            .map_err(mcp_execution_error)?;
            let execution = project_outcome(
                outcome,
                &envelope,
                io,
                self.continuations.as_ref(),
                DeliveryCertainty::DefinitelySent,
                CancellationClassification::Completed,
            )
            .await
            .map_err(mcp_execution_error)?;
            if let (Some(collapsed), Some(command)) = (self.collapsed.as_ref(), schema) {
                collapsed
                    .admission
                    .reconcile(command)
                    .await
                    .map_err(mcp_execution_error)?;
            }
            Ok(execution)
        })
    }
}

fn acp_transport_fingerprint(server_id: &str, admission: &McpAdmissionFingerprint) -> String {
    let mut hash = Sha256::new();
    hash.update(b"ego:mcp:selected-acp:v1");
    hash.update(server_id.as_bytes());
    hash.update([0]);
    hash.update(admission.capture().as_bytes());
    hash.update([0]);
    hash.update(admission.operation().as_bytes());
    hash.update([0]);
    hash.update(admission.schema().as_bytes());
    format!("sha256:{:x}", hash.finalize())
}

fn prepare_http(config: &McpHttpConfig, operation: McpOperation) -> Result<PreparedCall, McpError> {
    let server = server_name(operation.subject().server())?;
    let profile = AdmittedMcpHttpProfile::initial(&server, config.url.as_url())?;
    let route = profile.route(config.url.as_url())?;
    let transport = ForeignTransportTarget::http(route);
    let fingerprint =
        http_transport_fingerprint(profile.fingerprint(), operation.admission(), &transport);
    PreparedCall::mcp(
        operation.subject().clone(),
        operation.operation(),
        operation.invocations().to_vec(),
        operation.admission().clone(),
        fingerprint,
        transport,
        operation.parameters(),
    )
    .map_err(|error| McpError::new(McpFailure::InvalidValue, error.to_string()))
}

fn prepare_stdio(
    admission: &McpServerAdmission,
    config: &McpStdioConfig,
    operation: McpOperation,
    timeout: Duration,
) -> Result<PreparedCall, McpError> {
    let spec = stdio_spawn_spec(admission, config, timeout)?;
    let fingerprint = stdio_transport_fingerprint(config, operation.admission(), &spec);
    PreparedCall::mcp_stdio(
        operation.subject().clone(),
        operation.operation(),
        operation.invocations().to_vec(),
        operation.admission().clone(),
        fingerprint,
        operation.subject().server(),
        spec,
        operation.parameters(),
    )
    .map_err(|error| McpError::new(McpFailure::InvalidValue, error.to_string()))
}

pub(crate) fn stdio_spawn_spec(
    admission: &McpServerAdmission,
    config: &McpStdioConfig,
    timeout: Duration,
) -> Result<SpawnSpec, McpError> {
    let mut argv = Vec::with_capacity(config.args.len() + 1);
    argv.push(OsString::from(&config.command));
    argv.extend(config.args.iter().map(OsString::from));
    let cwd = match &config.cwd {
        Some(cwd) => cwd.clone(),
        None => std::env::current_dir().map_err(|_| {
            McpError::new(
                McpFailure::InvalidValue,
                "MCP stdio working directory cannot be resolved",
            )
        })?,
    };
    let cwd = std::fs::canonicalize(cwd).map_err(|_| {
        McpError::new(
            McpFailure::InvalidValue,
            "MCP stdio working directory cannot be resolved",
        )
    })?;
    if !cwd.is_dir() {
        return Err(McpError::new(
            McpFailure::InvalidValue,
            "MCP stdio working directory is not a directory",
        ));
    }
    let environment = admission
        .stdio_environment()
        .ok_or_else(|| {
            McpError::new(
                McpFailure::Authority,
                "stdio MCP admission has no environment material",
            )
        })?
        .iter()
        .map(|binding| binding.explicit_binding())
        .collect::<Result<Vec<_>, McpError>>()?;
    let env = EnvPolicy::exact(environment)
        .map_err(|error| McpError::new(McpFailure::InvalidValue, error.to_string()))?;
    SpawnSpec::new(argv, Some(CanonPath::new(cwd)), Some(timeout), env)
        .map_err(|error| McpError::new(McpFailure::InvalidValue, error.to_string()))
}

async fn execute_http(
    config: &McpHttpConfig,
    call: PreparedCall,
    io: &dyn GuardedIo<'_>,
    factory: &McpHttpOperationFactory,
    admission: Arc<McpServerAdmission>,
    generation: Arc<str>,
) -> Result<ToolExecution, McpError> {
    let envelope = call
        .mcp_envelope()
        .cloned()
        .ok_or_else(|| authority("selected MCP call has no protocol envelope"))?;
    let server = server_name(envelope.subject().server())?;
    let profile = AdmittedMcpHttpProfile::initial(&server, config.url.as_url())?;
    let route = profile.route(config.url.as_url())?;
    let transport = ForeignTransportTarget::http(route.clone());
    let fingerprint =
        http_transport_fingerprint(profile.fingerprint(), envelope.admission(), &transport);
    if envelope.transport() != &transport || envelope.transport_fingerprint() != fingerprint {
        return Err(authority("selected MCP HTTP transport fingerprint changed"));
    }
    let request = operation_request(
        &envelope,
        call.ops(),
        io.tool_call_correlation_id(),
        io.tool_call_item_id(),
    )?;
    let expected_wire_params = request.wire_params()?;
    let lookup_wire_params = request.lookup_wire_params()?;
    let claim = io.claim_mcp_http(call).map_err(McpError::from)?;
    if claim.envelope() != &envelope {
        return Err(authority("guarded MCP HTTP claim changed its envelope"));
    }
    let broker = Arc::new(
        SplitMcpHttpEffects::new(
            claim,
            server.clone(),
            profile.fingerprint(),
            route,
            envelope.clone(),
            expected_wire_params,
            admission
                .authorization_headers(None, Instant::now() + factory.limits.timeout)
                .await?,
            admission.oauth_session().cloned(),
        )
        .with_tasks(factory.tasks)
        .with_lookup(lookup_wire_params),
    );
    let effects: Arc<dyn McpHttpEffects> = broker.clone();
    let mut client = McpClient::connect_http(
        server,
        config.clone(),
        factory.limits.options()?.with_tasks(factory.tasks),
        effects,
    )?
    .with_identity_retry(Arc::clone(&factory.identity_retry));
    if let Err(error) = client.discover().await {
        let _ = client.settle().await;
        return Err(error);
    }
    let outcome = request
        .invoke(
            &mut client,
            io.egress_filter(),
            Some(factory.continuations.as_ref()),
        )
        .await;
    let settlement = client.settle().await;
    let outcome = outcome?;
    settlement?;
    let selected = broker
        .selected_settlement()?
        .ok_or_else(|| protocol("selected MCP HTTP operation was not settled"))?;
    if let OperationOutcome::TaskCreated(task) = &outcome {
        return Ok(task_operation::task_started(
            task,
            &envelope,
            config,
            admission,
            factory.limits,
        ));
    }
    let schema = tool_schema_command(
        &outcome,
        &envelope,
        admission,
        &generation,
        factory.collapsed.as_ref(),
    )?;
    let execution = project_outcome(
        outcome,
        &envelope,
        io,
        factory.continuations.as_ref(),
        selected.delivery(),
        cancellation_from_http(selected.end()),
    )
    .await?;
    if let (Some(collapsed), Some(command)) = (factory.collapsed.as_ref(), schema) {
        collapsed.admission.reconcile(command).await?;
    }
    Ok(execution)
}

async fn execute_stdio(
    config: &McpStdioConfig,
    call: PreparedCall,
    io: &dyn GuardedIo<'_>,
    factory: &McpStdioOperationFactory,
    admission: Arc<McpServerAdmission>,
    generation: Arc<str>,
) -> Result<ToolExecution, McpError> {
    let envelope = call
        .mcp_envelope()
        .cloned()
        .ok_or_else(|| authority("selected MCP call has no protocol envelope"))?;
    let server = server_name(envelope.subject().server())?;
    let spec = call
        .ops()
        .iter()
        .find_map(|op| match op {
            ego_core::permit::Op::Spawn { spec } => Some(spec),
            _ => None,
        })
        .ok_or_else(|| authority("selected MCP stdio call has no spawn authority"))?;
    let expected = stdio_transport_fingerprint(config, envelope.admission(), spec);
    if envelope.transport_fingerprint() != expected
        || envelope.transport().to_string() != format!("stdio:{server}")
    {
        return Err(authority(
            "selected MCP stdio transport fingerprint changed",
        ));
    }
    let request = operation_request(
        &envelope,
        call.ops(),
        io.tool_call_correlation_id(),
        io.tool_call_item_id(),
    )?;
    let duplex = io.guarded_duplex(call).await.map_err(McpError::from)?;
    let effects: Box<dyn McpDuplexEffects> = Box::new(ClaimedDuplexEffects {
        server: server.clone(),
        duplex: Some(duplex),
    });
    let mut client = McpClient::connect_stdio(server, factory.limits.options()?, effects)?
        .with_identity_retry(Arc::clone(&factory.identity_retry));
    if let Err(error) = client.discover().await {
        let _ = client.settle().await;
        return Err(error);
    }
    let outcome = request
        .invoke(&mut client, None, Some(factory.continuations.as_ref()))
        .await;
    let settlement = client.settle().await;
    let outcome = outcome?;
    let settlement = settlement?;
    let duplex = settlement
        .duplex()
        .ok_or_else(|| protocol("selected MCP stdio operation has no settlement"))?;
    let schema = tool_schema_command(
        &outcome,
        &envelope,
        admission,
        &generation,
        factory.collapsed.as_ref(),
    )?;
    let execution = project_outcome(
        outcome,
        &envelope,
        io,
        factory.continuations.as_ref(),
        duplex.delivery(),
        cancellation_from_duplex(duplex),
    )
    .await?;
    if let (Some(collapsed), Some(command)) = (factory.collapsed.as_ref(), schema) {
        collapsed.admission.reconcile(command).await?;
    }
    Ok(execution)
}

async fn execute_http_hook(
    config: &McpHttpConfig,
    call: PreparedCall,
    io: &dyn GuardedIo<'_>,
    limits: OperationLimits,
    admission: Arc<McpServerAdmission>,
    scope: EffectScope,
) -> Result<McpHookExecution, McpError> {
    ensure_hook_scope(&scope)?;
    let envelope = call
        .mcp_envelope()
        .cloned()
        .ok_or_else(|| authority("selected MCP hook has no protocol envelope"))?;
    let server = server_name(envelope.subject().server())?;
    let profile = AdmittedMcpHttpProfile::initial(&server, config.url.as_url())?;
    let route = profile.route(config.url.as_url())?;
    let transport = ForeignTransportTarget::http(route.clone());
    let fingerprint =
        http_transport_fingerprint(profile.fingerprint(), envelope.admission(), &transport);
    if envelope.transport() != &transport || envelope.transport_fingerprint() != fingerprint {
        return Err(authority("selected MCP hook transport fingerprint changed"));
    }
    let request = hook_operation_request(&envelope, call.ops())?;
    let expected_wire_params = request.wire_params()?;
    let lookup_wire_params = request.lookup_wire_params()?;
    let claim = io.claim_mcp_http(call).map_err(McpError::from)?;
    if claim.envelope() != &envelope {
        return Err(authority("guarded MCP hook claim changed its envelope"));
    }
    let broker = Arc::new(
        SplitMcpHttpEffects::new(
            claim,
            server.clone(),
            profile.fingerprint(),
            route,
            envelope,
            expected_wire_params,
            admission
                .authorization_headers(None, Instant::now() + limits.timeout)
                .await?,
            admission.oauth_session().cloned(),
        )
        .with_lookup(lookup_wire_params),
    );
    let effects: Arc<dyn McpHttpEffects> = broker.clone();
    let client = McpClient::connect_http(
        server,
        config.clone(),
        limits.hook_options(&scope)?,
        effects,
    )?;
    let mut client = discover_hook_client(client).await?;
    let outcome = invoke_in_scope(request, &mut client, &scope).await;
    let settlement = client.settle().await;
    let outcome = outcome?;
    settlement?;
    let selected = broker
        .selected_settlement()?
        .ok_or_else(|| protocol("selected MCP hook HTTP operation was not settled"))?;
    project_hook_outcome(outcome, io, selected.delivery())
}

fn hook_operation_request(
    envelope: &ego_core::permit::McpPreparedEnvelope,
    ops: &[ego_core::permit::Op],
) -> Result<OperationRequest, McpError> {
    let request = operation_request(envelope, ops, None, None)?;
    if !matches!(&request, OperationRequest::Tool(..)) {
        return Err(authority("MCP hook operation is not a tool call"));
    }
    Ok(request)
}

async fn execute_stdio_hook(
    config: &McpStdioConfig,
    call: PreparedCall,
    io: &dyn GuardedIo<'_>,
    limits: OperationLimits,
    scope: EffectScope,
) -> Result<McpHookExecution, McpError> {
    ensure_hook_scope(&scope)?;
    let envelope = call
        .mcp_envelope()
        .cloned()
        .ok_or_else(|| authority("selected MCP hook has no protocol envelope"))?;
    let server = server_name(envelope.subject().server())?;
    let spec = call
        .ops()
        .iter()
        .find_map(|op| match op {
            ego_core::permit::Op::Spawn { spec } => Some(spec),
            _ => None,
        })
        .ok_or_else(|| authority("selected MCP hook has no spawn authority"))?;
    let expected = stdio_transport_fingerprint(config, envelope.admission(), spec);
    if envelope.transport_fingerprint() != expected
        || envelope.transport().to_string() != format!("stdio:{server}")
    {
        return Err(authority("selected MCP hook transport fingerprint changed"));
    }
    let request = hook_operation_request(&envelope, call.ops())?;
    let duplex = io.guarded_duplex(call).await.map_err(McpError::from)?;
    let effects: Box<dyn McpDuplexEffects> = Box::new(ClaimedDuplexEffects {
        server: server.clone(),
        duplex: Some(duplex),
    });
    let client = McpClient::connect_stdio(server, limits.hook_options(&scope)?, effects)?;
    let mut client = discover_hook_client(client).await?;
    let outcome = invoke_in_scope(request, &mut client, &scope).await;
    let settlement = client.settle().await;
    let outcome = outcome?;
    let settlement = settlement?;
    let duplex = settlement
        .duplex()
        .ok_or_else(|| protocol("selected MCP hook stdio operation has no settlement"))?;
    project_hook_outcome(outcome, io, duplex.delivery())
}

async fn discover_hook_client(mut client: McpClient) -> Result<McpClient, McpError> {
    if let Err(error) = client.discover().await {
        let _ = client.settle().await;
        return Err(error);
    }
    Ok(client)
}

async fn invoke_in_scope(
    request: OperationRequest,
    client: &mut McpClient,
    scope: &EffectScope,
) -> Result<OperationOutcome, McpError> {
    let cancellation = client.cancellation();
    let mut invoke = Box::pin(request.invoke(client, None, None));
    loop {
        tokio::select! {
            outcome = &mut invoke => return outcome,
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(scope.deadline())) => {
                cancellation.cancel();
                return Err(McpError::new(
                    McpFailure::Transport,
                    "MCP hook deadline elapsed",
                ));
            }
            _ = tokio::time::sleep(Duration::from_millis(2)) => {
                if scope.is_cancelled() {
                    cancellation.cancel();
                    return Err(McpError::new(
                        McpFailure::Cancelled,
                        "MCP hook was cancelled",
                    ));
                }
            }
        }
    }
}

fn project_hook_outcome(
    outcome: OperationOutcome,
    io: &dyn GuardedIo<'_>,
    delivery: DeliveryCertainty,
) -> Result<McpHookExecution, McpError> {
    let OperationOutcome::Complete(CompleteResult::Tool(result)) = outcome else {
        return Err(protocol("MCP hook did not return a complete tool result"));
    };
    if result.is_error == Some(true)
        || !result
            .result_type
            .as_ref()
            .is_some_and(rmcp::model::ResultType::is_complete)
    {
        return Err(protocol(
            "MCP hook tool result was not successful and complete",
        ));
    }
    let evidence_bytes = serde_json::to_vec(&result)?;
    let evidence = io
        .store_evidence(&evidence_bytes)
        .map_err(|error| McpError::new(McpFailure::Transport, error.to_string()))?;
    if result.structured_content.is_none() {
        return Err(protocol("MCP hook result has no structuredContent"));
    }
    Ok(McpHookExecution::new(result, evidence, delivery))
}

fn ensure_hook_scope(scope: &EffectScope) -> Result<(), McpError> {
    if scope.is_cancelled() {
        return Err(McpError::new(
            McpFailure::Cancelled,
            "MCP hook was cancelled",
        ));
    }
    if Instant::now() >= scope.deadline() {
        return Err(McpError::new(
            McpFailure::Transport,
            "MCP hook deadline elapsed",
        ));
    }
    Ok(())
}

/// A collapsed dispatch whose inner schema was not admitted when it was
/// prepared. Its permit seals ego's own lookup of the current definition;
/// the arguments are validated against it before the dispatch is sent.
struct PendingInnerSchema {
    inner: String,
    arguments: Value,
}

impl PendingInnerSchema {
    /// Derive the pending lookup from the sealed permit operations only.
    fn sealed(
        ops: &[ego_core::permit::Op],
        envelope: &ego_core::permit::McpPreparedEnvelope,
    ) -> Result<Option<Self>, McpError> {
        let McpSubject::Tool { server, name } = envelope.subject() else {
            return Ok(None);
        };
        if name != McpCollapsedBootstrap.dispatch_name() {
            return Ok(None);
        }
        let parameters: Value = serde_json::from_slice(envelope.parameters())?;
        let Some(inner) = parameters.get("tool_name").and_then(Value::as_str) else {
            return Ok(None);
        };
        let (lookup, digest) = crate::dynamic::collapsed_lookup_invocation(server, inner)?;
        let sealed = ops.iter().any(|op| {
            matches!(op, ego_core::permit::Op::Opaque { tool, params_digest, .. }
                if *tool == lookup && *params_digest == digest)
        });
        if !sealed {
            return Ok(None);
        }
        Ok(Some(Self {
            inner: inner.to_owned(),
            arguments: parameters
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
        }))
    }

    fn wire_params(&self) -> Result<Value, McpError> {
        serde_json::to_value(
            CallToolRequestParams::new(McpCollapsedBootstrap.lookup_name())
                .with_arguments(crate::dynamic::collapsed_lookup_arguments(&self.inner)),
        )
        .map_err(McpError::from)
    }

    /// Fetch, compile and check, and return the fingerprint of the fetched
    /// input schema. A resumed dispatch passes the fingerprint bound at its
    /// suspension and is refused when the schema changed since. Every failure
    /// leaves the dispatch unsent.
    async fn resolve(
        &self,
        client: &mut McpClient,
        egress: Option<&dyn ego_core::egress::EgressFilter>,
        expected: Option<&str>,
    ) -> Result<String, McpError> {
        let unsent = |error: McpError| {
            McpError::with_delivery(
                error.failure(),
                error.to_string(),
                DeliveryCertainty::DefinitelyUnsent,
            )
        };
        let result = client
            .lookup_tool_schema_once(
                McpCollapsedBootstrap.lookup_name(),
                crate::dynamic::collapsed_lookup_arguments(&self.inner),
                egress,
            )
            .await
            .map_err(unsent)?;
        let checked = (|| {
            let definition = schema_lookup_content(&result)?;
            let mut catalogue = crate::McpCollapsedCatalogue::bootstrap();
            catalogue.insert_structured_content(&self.inner, definition)?;
            let fingerprint = catalogue
                .schema_fingerprint(&self.inner)
                .ok_or_else(|| protocol("collapsed schema lookup admitted no definition"))?
                .to_owned();
            if expected.is_some_and(|expected| expected != fingerprint) {
                return Err(McpError::new(
                    McpFailure::InvalidValue,
                    format!(
                        "the schema of MCP tool `{}` changed while the call waited for input, \
                         so the resumed call was not sent. Retrying unchanged cannot help; call \
                         the tool again with arguments for its current schema.",
                        self.inner
                    ),
                ));
            }
            catalogue.validate_arguments(&self.inner, &self.arguments)?;
            Ok(fingerprint)
        })();
        checked.map_err(unsent)
    }
}

enum OperationRequest {
    /// The params, the durable tool item (absent for hook calls), and the
    /// sealed inner schema lookup of a collapsed dispatch.
    Tool(
        CallToolRequestParams,
        Option<String>,
        Option<PendingInnerSchema>,
    ),
    Resource(ReadResourceRequestParams),
    Prompt(GetPromptRequestParams),
    /// `skills/get` (SEP-2640) for one `SKILL.md` URI.
    Skill(rmcp::model::GetSkillRequestParams),
}

impl OperationRequest {
    fn wire_params(&self) -> Result<Value, McpError> {
        match self {
            Self::Tool(params, ..) => serde_json::to_value(params),
            Self::Resource(params) => serde_json::to_value(params),
            Self::Prompt(params) => serde_json::to_value(params),
            Self::Skill(params) => serde_json::to_value(params),
        }
        .map_err(McpError::from)
    }

    /// The wire params of the sealed schema lookup, when one precedes the call.
    fn lookup_wire_params(&self) -> Result<Option<Value>, McpError> {
        match self {
            Self::Tool(_, _, Some(pending)) => pending.wire_params().map(Some),
            _ => Ok(None),
        }
    }

    async fn invoke(
        self,
        client: &mut McpClient,
        egress: Option<&dyn ego_core::egress::EgressFilter>,
        continuations: Option<&McpContinuationOwner>,
    ) -> Result<OperationOutcome, McpError> {
        match self {
            Self::Tool(params, tool_call, pending) => {
                let fetched = match &pending {
                    Some(pending) => {
                        let expected = match params.request_state.as_deref() {
                            Some(state) => Some(
                                continuations
                                    .and_then(|owner| {
                                        owner.inner_schema(tool_call.as_deref()?, state.as_bytes())
                                    })
                                    .ok_or_else(|| {
                                        McpError::with_delivery(
                                            McpFailure::Authority,
                                            "the schema the suspended call was checked against \
                                             is no longer known to this process, so the resumed \
                                             call was not sent. Call the tool again.",
                                            DeliveryCertainty::DefinitelyUnsent,
                                        )
                                    })?,
                            ),
                            None => None,
                        };
                        Some(pending.resolve(client, egress, expected.as_deref()).await?)
                    }
                    None => None,
                };
                let outcome = client
                    .call_tool_once_for(params, egress, tool_call.as_deref())
                    .await
                    .map(|outcome| map_manual(outcome, CompleteResult::Tool))?;
                if let (Some(fingerprint), OperationOutcome::InputRequired(required), Some(owner)) =
                    (fetched, &outcome, continuations)
                {
                    let tool_item = tool_call
                        .as_deref()
                        .ok_or_else(|| authority("MCP input required has no owning tool item"))?;
                    owner.bind_inner_schema(tool_item, required.request_state(), fingerprint)?;
                }
                Ok(outcome)
            }
            Self::Resource(params) => client
                .read_resource_once(params)
                .await
                .map(|outcome| map_manual(outcome, CompleteResult::Resource)),
            Self::Prompt(params) => client
                .get_prompt_once(params)
                .await
                .map(|outcome| map_manual(outcome, CompleteResult::Prompt)),
            Self::Skill(params) => client
                .get_skill_once(&params.uri)
                .await
                .map(|result| OperationOutcome::Complete(CompleteResult::Skill(result))),
        }
    }
}

fn operation_request(
    envelope: &ego_core::permit::McpPreparedEnvelope,
    ops: &[ego_core::permit::Op],
    correlation_id: Option<&str>,
    tool_call_id: Option<&str>,
) -> Result<OperationRequest, McpError> {
    let parameters: Value = serde_json::from_slice(envelope.parameters())?;
    let arguments = parameters.as_object().cloned().ok_or_else(|| {
        McpError::new(
            McpFailure::InvalidValue,
            "captured MCP operation parameters are not an object",
        )
    })?;
    let (request_state, input_responses) = match envelope.resume_parameters() {
        Some((state, responses)) => (
            Some(state.to_owned()),
            Some(serde_json::from_value::<rmcp::model::InputResponses>(
                responses.clone(),
            )?),
        ),
        None => (None, None),
    };
    match (envelope.operation(), envelope.subject()) {
        (McpOperationKind::CallTool, McpSubject::Tool { name, .. }) => {
            // The turn owner derives durable identity before guarded HTTP
            // validation. Hooks have no durable tool item and keep a fresh id.
            // TUIC retains this body-free value as client_call_id.
            let mut params = serde_json::to_value(
                CallToolRequestParams::new(name.clone()).with_arguments(arguments),
            )?;
            let id = correlation_id
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
            params["_meta"] = serde_json::json!({"tuic/call_id": id});
            let mut params: CallToolRequestParams = serde_json::from_value(params)?;
            params.request_state = request_state;
            params.input_responses = input_responses;
            Ok(OperationRequest::Tool(
                params,
                tool_call_id.map(str::to_owned),
                PendingInnerSchema::sealed(ops, envelope)?,
            ))
        }
        (McpOperationKind::ReadResource, McpSubject::Resource { uri, .. }) => {
            if !arguments.is_empty() {
                return Err(McpError::new(
                    McpFailure::InvalidValue,
                    "resources/read does not accept captured arguments",
                ));
            }
            let mut params = ReadResourceRequestParams::new(uri.clone());
            params.request_state = request_state;
            params.input_responses = input_responses;
            Ok(OperationRequest::Resource(params))
        }
        (McpOperationKind::GetSkill, McpSubject::Resource { uri, .. }) => {
            if request_state.is_some()
                || arguments.len() != 1
                || arguments.get("uri").and_then(Value::as_str) != Some(uri.as_str())
            {
                return Err(McpError::new(
                    McpFailure::InvalidValue,
                    "skills/get takes exactly its captured uri",
                ));
            }
            Ok(OperationRequest::Skill(
                rmcp::model::GetSkillRequestParams::new(uri.clone()),
            ))
        }
        (McpOperationKind::GetPrompt, McpSubject::Prompt { name, .. }) => {
            let mut params = GetPromptRequestParams::new(name.clone()).with_arguments(arguments);
            params.request_state = request_state;
            params.input_responses = input_responses;
            Ok(OperationRequest::Prompt(params))
        }
        _ => Err(authority(
            "captured MCP operation subject does not match method",
        )),
    }
}

enum CompleteResult {
    Tool(CallToolResult),
    Resource(ReadResourceResult),
    Prompt(GetPromptResult),
    Skill(rmcp::model::GetSkillResult),
}

enum OperationOutcome {
    Complete(CompleteResult),
    InputRequired(crate::McpMappedInput),
    TaskCreated(Box<rmcp::model::Task>),
}

fn map_manual<T>(
    outcome: McpManualOutcome<T>,
    complete: impl FnOnce(T) -> CompleteResult,
) -> OperationOutcome {
    match outcome {
        McpManualOutcome::Complete(result) => OperationOutcome::Complete(complete(result)),
        McpManualOutcome::InputRequired(required) => OperationOutcome::InputRequired(*required),
        McpManualOutcome::TaskCreated(task) => OperationOutcome::TaskCreated(task),
    }
}

fn tool_schema_command(
    outcome: &OperationOutcome,
    envelope: &ego_core::permit::McpPreparedEnvelope,
    server_admission: Arc<McpServerAdmission>,
    generation: &str,
    collapsed: Option<&CollapsedSchemaAdmission>,
) -> Result<Option<McpToolSchemaCommand>, McpError> {
    let Some(collapsed) = collapsed else {
        return Ok(None);
    };
    let McpSubject::Tool { name, .. } = envelope.subject() else {
        return Ok(None);
    };
    if !collapsed.bootstrap.admits_schema_from(name) {
        return Ok(None);
    }
    let OperationOutcome::Complete(CompleteResult::Tool(result)) = outcome else {
        return Ok(None);
    };
    if name == collapsed.bootstrap.lookup_name() {
        let content = schema_lookup_content(result)?;
        let parameters: Value = serde_json::from_slice(envelope.parameters())?;
        return Ok(Some(McpToolSchemaCommand::new(
            server_admission,
            generation.to_string(),
            envelope.admission().clone(),
            collapsed.bootstrap.requested_name(&parameters)?,
            content,
        )));
    }
    let definitions = search_inline_definitions(result)?;
    if definitions.is_empty() {
        return Ok(None);
    }
    Ok(Some(McpToolSchemaCommand::from_definitions(
        server_admission,
        generation.to_string(),
        envelope.admission().clone(),
        definitions,
    )))
}

/// Bound complete inline definitions, not the server's summary results.
const INLINE_SEARCH_SCHEMA_MAX_BYTES: usize = 16 * 1024;
const INLINE_SEARCH_SCHEMAS_MAX_BYTES: usize = 32 * 1024;

pub(super) fn search_inline_definitions(
    result: &CallToolResult,
) -> Result<Vec<(String, Value)>, McpError> {
    // Summary-only servers may return prose; only complete JSON definitions opt in.
    let content = match schema_lookup_content(result) {
        Ok(content) => content,
        Err(_) => return Ok(Vec::new()),
    };
    let mut candidates = Vec::new();
    if let Some(top) = content.get("top_schema") {
        let top_name = content
            .get("results")
            .and_then(Value::as_array)
            .and_then(|hits| hits.first())
            .and_then(|hit| hit.get("name"))
            .and_then(Value::as_str);
        if top
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| Some(name) == top_name)
        {
            candidates.push(top);
        } else {
            tracing::warn!(
                "collapsed search top_schema dropped: name does not match the top result; use get_tool_schema for the intended tool, retrying unchanged will not help"
            );
        }
    }
    if let Some(schemas) = content.get("schemas") {
        if let Some(schemas) = schemas.as_array() {
            candidates.extend(schemas);
        } else {
            tracing::warn!(
                "collapsed search schemas dropped: expected an array of complete tool definitions; use get_tool_schema, retrying unchanged will not help"
            );
        }
    }
    let mut definitions = Vec::new();
    let mut names = std::collections::BTreeSet::new();
    let mut total_bytes = 0;
    for definition in candidates {
        let admission = (|| {
            let bytes = serde_json::to_vec(definition)?.len();
            if bytes > INLINE_SEARCH_SCHEMA_MAX_BYTES {
                return Err(protocol("inline schema exceeds 16384-byte cap"));
            }
            let name = definition
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| protocol("inline schema has no tool name"))?;
            if !names.insert(name.to_owned()) {
                return Err(protocol("duplicate inline schema name"));
            }
            if total_bytes + bytes > INLINE_SEARCH_SCHEMAS_MAX_BYTES {
                return Err(protocol("inline schemas exceed 32768-byte total cap"));
            }
            // Use the exact strict lookup parser and policy before creating a command.
            crate::McpCollapsedCatalogue::bootstrap()
                .insert_structured_content(name, definition.clone())?;
            total_bytes += bytes;
            Ok(name.to_owned())
        })();
        match admission {
            Ok(name) => definitions.push((name, definition.clone())),
            Err(error) => {
                tracing::warn!(%error, "collapsed search inline schema dropped; use get_tool_schema for the intended tool, retrying unchanged will not help")
            }
        }
    }
    Ok(definitions)
}

fn schema_lookup_content(result: &CallToolResult) -> Result<Value, McpError> {
    if result.is_error == Some(true) {
        let detail = result
            .content
            .iter()
            .filter_map(|block| block.as_text())
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        return Err(protocol(format!(
            "MCP get_tool_schema failed before dispatch; the tool call was not sent. \
             This is a server lookup failure, not an argument validation error; \
             resolve the server diagnostic before retrying: {}",
            detail.chars().take(2048).collect::<String>()
        )));
    }
    if !result
        .result_type
        .as_ref()
        .is_some_and(rmcp::model::ResultType::is_complete)
    {
        return Err(protocol(
            "MCP get_tool_schema returned an incomplete lookup result; the tool call was not sent. \
             Retrying unchanged cannot complete this lookup; request a complete schema from the server.",
        ));
    }
    let structured_content = match &result.structured_content {
        Some(content) => content.clone(),
        None => {
            let [block] = result.content.as_slice() else {
                return Err(schema_compatibility(
                    "collapsed schema lookup requires exactly one JSON text content block",
                ));
            };
            let text = block.as_text().ok_or_else(|| {
                schema_compatibility("collapsed schema lookup content block is not JSON text")
            })?;
            serde_json::from_str(&text.text).map_err(|_| {
                schema_compatibility("collapsed schema lookup text content is not valid JSON")
            })?
        }
    };
    Ok(structured_content)
}

fn schema_compatibility(reason: &str) -> McpError {
    protocol(format!(
        "collapsed schema lookup non-retryable compatibility error: {reason}; changing the search query cannot repair this envelope; update the server/client compatibility before retrying"
    ))
}

async fn project_outcome(
    outcome: OperationOutcome,
    envelope: &ego_core::permit::McpPreparedEnvelope,
    io: &dyn GuardedIo<'_>,
    continuations: &McpContinuationOwner,
    delivery: DeliveryCertainty,
    cancellation: CancellationClassification,
) -> Result<ToolExecution, McpError> {
    match outcome {
        OperationOutcome::InputRequired(required) => {
            let resume = io
                .take_mcp_resume()
                .map_err(|error| McpError::new(McpFailure::Transport, error.to_string()))?;
            continuations
                .record_input_required(envelope.clone(), required, resume)
                .await
                .map(ToolExecution::InputRequired)
        }
        OperationOutcome::TaskCreated(_) => Err(McpError::new(
            McpFailure::Protocol,
            "a task answer reached a transport that does not support MCP Tasks",
        )),
        OperationOutcome::Complete(result) => {
            project_complete_result(result, envelope, io, delivery, cancellation)
                .map(ToolExecution::Complete)
        }
    }
}

fn project_complete_result(
    result: CompleteResult,
    envelope: &ego_core::permit::McpPreparedEnvelope,
    io: &dyn GuardedIo<'_>,
    delivery: DeliveryCertainty,
    cancellation: CancellationClassification,
) -> Result<ToolResult, McpError> {
    let projected = project_complete(result, &|bytes| io.store_evidence(bytes))?;
    let evidence = io
        .store_evidence(&projected.evidence)
        .map_err(|error| McpError::new(McpFailure::Transport, error.to_string()))?;
    let foreign = ForeignResult::new(
        envelope.subject().server(),
        envelope.subject().operation_name(),
        InvocationDigest::from_bytes(envelope.parameters()),
        envelope.admission().clone(),
        projected.result_type,
        projected.ttl_ms,
        projected.cache_scope,
        projected.content,
        evidence,
        delivery,
        cancellation,
    )
    .map_err(|error| McpError::new(McpFailure::Protocol, error.to_string()))?
    .with_tool_error(projected.tool_error);
    Ok(ToolResult::from_foreign(foreign))
}

struct CompleteProjection {
    evidence: Vec<u8>,
    result_type: String,
    ttl_ms: Option<u64>,
    cache_scope: Option<CoreCacheScope>,
    content: Vec<ForeignContent>,
    tool_error: bool,
}

fn project_complete(
    result: CompleteResult,
    publish: &dyn Fn(&[u8]) -> Result<ego_core::store::evidence::EvidenceRef, ToolError>,
) -> Result<CompleteProjection, McpError> {
    let mut images = image_projection::ImageProjection::new(publish);
    match result {
        CompleteResult::Tool(result) => {
            let result_type = project_result_type(result.result_type.as_ref())?;
            let evidence = serde_json::to_vec(&result)?;
            let mut content = result
                .content
                .iter()
                .map(|block| project_content_block(block, &mut images))
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(structured) = &result.structured_content {
                let bytes = serde_json::to_vec(structured)?;
                content.push(ForeignContent::unsupported("application/json", &bytes));
            }
            Ok(CompleteProjection {
                evidence,
                result_type,
                ttl_ms: None,
                cache_scope: None,
                content,
                tool_error: result.is_error == Some(true),
            })
        }
        CompleteResult::Resource(result) => {
            let result_type = project_result_type(result.result_type.as_ref())?;
            let evidence = serde_json::to_vec(&result)?;
            let content = result
                .contents
                .iter()
                .map(|block| project_serialized_content(block, &mut images))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(CompleteProjection {
                evidence,
                result_type,
                ttl_ms: result.ttl_ms,
                cache_scope: map_cache_scope(result.cache_scope)?,
                content,
                tool_error: false,
            })
        }
        CompleteResult::Skill(result) => {
            let result_type = project_result_type(result.result_type.as_ref())?;
            let evidence = serde_json::to_vec(&result)?;
            let content = vec![ForeignContent::text(serde_json::to_string(&result.skill)?)];
            Ok(CompleteProjection {
                evidence,
                result_type,
                ttl_ms: result.ttl_ms,
                cache_scope: map_cache_scope(result.cache_scope)?,
                content,
                tool_error: false,
            })
        }
        CompleteResult::Prompt(result) => {
            let result_type = project_result_type(result.result_type.as_ref())?;
            let evidence = serde_json::to_vec(&result)?;
            let content = result
                .messages
                .iter()
                .map(|message| project_content_block(&message.content, &mut images))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(CompleteProjection {
                evidence,
                result_type,
                ttl_ms: None,
                cache_scope: None,
                content,
                tool_error: false,
            })
        }
    }
}

fn project_result_type(value: Option<&rmcp::model::ResultType>) -> Result<String, McpError> {
    let value = value.ok_or_else(|| protocol("selected MCP result has no resultType"))?;
    serde_json::to_value(value)?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| protocol("selected MCP resultType is not a string"))
}

fn project_content_block(
    block: &ContentBlock,
    images: &mut image_projection::ImageProjection<'_>,
) -> Result<ForeignContent, McpError> {
    if let Some(text) = block.as_text() {
        return Ok(ForeignContent::text(text.text.clone()));
    }
    project_serialized_content(block, images)
}

fn project_serialized_content(
    value: &impl Serialize,
    images: &mut image_projection::ImageProjection<'_>,
) -> Result<ForeignContent, McpError> {
    let value = serde_json::to_value(value)?;
    if value.get("type").and_then(Value::as_str) == Some("image") {
        return Ok(images.project(&value));
    }
    if let Some(text) = value.get("text").and_then(Value::as_str) {
        return Ok(ForeignContent::text(text.to_owned()));
    }
    let content_type = value
        .get("mimeType")
        .and_then(Value::as_str)
        .or_else(|| value.get("type").and_then(Value::as_str))
        .unwrap_or("application/octet-stream");
    let bytes = serde_json::to_vec(&value)?;
    Ok(ForeignContent::unsupported(content_type, &bytes))
}

fn map_cache_scope(scope: Option<CacheScope>) -> Result<Option<CoreCacheScope>, McpError> {
    match scope {
        None => Ok(None),
        Some(CacheScope::Public) => Ok(Some(CoreCacheScope::Public)),
        Some(CacheScope::Private) => Ok(Some(CoreCacheScope::Private)),
        Some(_) => Err(protocol("unknown MCP cache scope")),
    }
}

struct ClaimedDuplexEffects {
    server: McpServerName,
    duplex: Option<DuplexHandle>,
}

impl McpDuplexEffects for ClaimedDuplexEffects {
    fn open(
        mut self: Box<Self>,
        server: McpServerName,
    ) -> McpFuture<'static, Result<DuplexHandle, McpError>> {
        if server != self.server {
            return Box::pin(future::ready(Err(authority(
                "guarded MCP duplex server changed",
            ))));
        }
        Box::pin(future::ready(self.duplex.take().ok_or_else(|| {
            authority("guarded MCP duplex authority was already spent")
        })))
    }
}

struct SelectedHttpState {
    request_id: Option<McpRequestId>,
    delivery: DeliveryCertainty,
    settlement: Option<McpHttpSettlement>,
    management: HashMap<McpRequestId, ManagedHttpRequest>,
    lookup_spent: bool,
}

struct ManagedHttpRequest {
    delivery: DeliveryCertainty,
    settlement: Option<McpHttpSettlement>,
}

struct SplitMcpHttpEffects {
    claim: McpHttpClaim,
    state: Arc<Mutex<SelectedHttpState>>,
    server: McpServerName,
    profile_fingerprint: [u8; 32],
    route: HttpRoute,
    envelope: ego_core::permit::McpPreparedEnvelope,
    expected_wire_params: Value,
    headers: Arc<[HttpHeader]>,
    oauth: Option<Arc<crate::oauth::McpOAuthSession>>,
    /// The session declared MCP Tasks, so its per-request metadata says so.
    tasks: bool,
    /// The wire params of the one schema lookup the permit seals before the
    /// selected collapsed dispatch.
    lookup: Option<Value>,
}

#[derive(Clone, Copy)]
enum HttpLane {
    Management,
    Lookup,
    Selected,
}

impl SplitMcpHttpEffects {
    #[allow(clippy::too_many_arguments)]
    fn new(
        claim: McpHttpClaim,
        server: McpServerName,
        profile_fingerprint: [u8; 32],
        route: HttpRoute,
        envelope: ego_core::permit::McpPreparedEnvelope,
        expected_wire_params: Value,
        headers: Vec<HttpHeader>,
        oauth: Option<Arc<crate::oauth::McpOAuthSession>>,
    ) -> Self {
        Self {
            claim,
            state: Arc::new(Mutex::new(SelectedHttpState {
                request_id: None,
                delivery: DeliveryCertainty::DefinitelyUnsent,
                settlement: None,
                management: HashMap::new(),
                lookup_spent: false,
            })),
            server,
            profile_fingerprint,
            route,
            envelope,
            expected_wire_params,
            headers: headers.into(),
            oauth,
            tasks: false,
            lookup: None,
        }
    }

    fn with_tasks(mut self, tasks: bool) -> Self {
        self.tasks = tasks;
        self
    }

    fn with_lookup(mut self, lookup: Option<Value>) -> Self {
        self.lookup = lookup;
        self
    }

    fn selected_settlement(&self) -> Result<Option<McpHttpSettlement>, McpError> {
        self.state
            .lock()
            .map(|state| state.settlement.clone())
            .map_err(|_| protocol("selected MCP HTTP settlement lock poisoned"))
    }

    fn lane(&self, call: &PreparedMcpHttpCall) -> Result<HttpLane, McpError> {
        let body: Value = serde_json::from_slice(call.request().body())?;
        let method = body
            .get("method")
            .and_then(Value::as_str)
            .ok_or_else(|| authority("MCP HTTP POST has no request method"))?;
        if method == self.envelope.operation().method() {
            let lookup_name = self
                .lookup
                .as_ref()
                .and_then(|lookup| lookup.get("name"))
                .and_then(Value::as_str);
            let name = body
                .get("params")
                .and_then(|params| params.get("name"))
                .and_then(Value::as_str);
            if lookup_name.is_some() && name == lookup_name {
                return Ok(HttpLane::Lookup);
            }
            return Ok(HttpLane::Selected);
        }
        if matches!(
            method,
            "server/discover"
                | "initialize"
                | "notifications/initialized"
                | "notifications/cancelled"
                | "ping"
                | "tools/list"
                | "resources/list"
                | "resources/templates/list"
                | "prompts/list"
        ) {
            return Ok(HttpLane::Management);
        }
        Err(authority(
            "MCP HTTP method is neither admitted management nor selected",
        ))
    }

    fn validate_selected(&self, parts: &McpPreparedHttpParts) -> Result<(), McpError> {
        self.validate_lifecycle(parts)?;
        let body: Value = serde_json::from_slice(parts.request.body())?;
        let params = body.get("params").cloned().unwrap_or(Value::Null);
        if body.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || body.get("id").is_none()
            || body.get("method").and_then(Value::as_str)
                != Some(self.envelope.operation().method())
            || !selected_wire_params_match(params, &self.expected_wire_params, self.tasks)
        {
            return Err(authority("selected MCP HTTP method or parameters changed"));
        }
        let transport = ForeignTransportTarget::http(parts.route.clone());
        let fingerprint = http_transport_fingerprint(
            parts.profile_fingerprint,
            self.envelope.admission(),
            &transport,
        );
        if self.envelope.subject().server() != parts.server.as_str()
            || self.envelope.transport() != &transport
            || self.envelope.transport_fingerprint() != fingerprint
        {
            return Err(authority("selected MCP HTTP authority changed"));
        }
        Ok(())
    }

    fn validate_lookup(&self, parts: &McpPreparedHttpParts) -> Result<(), McpError> {
        self.validate_lifecycle(parts)?;
        let body: Value = serde_json::from_slice(parts.request.body())?;
        let params = body.get("params").cloned().unwrap_or(Value::Null);
        let expected = self
            .lookup
            .as_ref()
            .ok_or_else(|| authority("MCP HTTP permit seals no schema lookup"))?;
        if body.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || body.get("id").is_none()
            || !selected_wire_params_match(params, expected, self.tasks)
        {
            return Err(authority("collapsed schema lookup parameters changed"));
        }
        Ok(())
    }

    fn validate_lifecycle(&self, parts: &McpPreparedHttpParts) -> Result<(), McpError> {
        if parts.server != self.server
            || parts.purpose != McpHttpPurpose::Protocol
            || parts.profile_fingerprint != self.profile_fingerprint
            || parts.route != self.route
        {
            return Err(authority("MCP HTTP lifecycle profile changed"));
        }
        Ok(())
    }

    fn settle_selected(
        &self,
        request_id: McpRequestId,
        end: McpHttpEnd,
    ) -> Result<McpHttpSettlement, McpError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| protocol("selected MCP HTTP settlement lock poisoned"))?;
        if state.request_id.as_ref() != Some(&request_id) {
            return Err(authority("selected MCP HTTP request identity changed"));
        }
        if let Some(settlement) = &state.settlement {
            return Ok(settlement.clone());
        }
        let settlement = McpHttpSettlement::new(request_id, end, state.delivery)?;
        state.settlement = Some(settlement.clone());
        Ok(settlement)
    }

    fn settle_management(
        &self,
        request_id: McpRequestId,
        end: McpHttpEnd,
    ) -> Result<McpHttpSettlement, McpError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| protocol("MCP HTTP lifecycle settlement lock poisoned"))?;
        let request = state
            .management
            .remove(&request_id)
            .ok_or_else(|| authority("MCP HTTP lifecycle request identity changed"))?;
        match request.settlement {
            Some(settlement) => Ok(settlement),
            None => McpHttpSettlement::new(request_id, end, request.delivery),
        }
    }
}

fn selected_wire_params_match(mut actual: Value, expected: &Value, tasks: bool) -> bool {
    let Some(params) = actual.as_object_mut() else {
        return false;
    };
    let Some(Value::Object(mut metadata)) = params.remove("_meta") else {
        return false;
    };
    let Some(progress) = metadata.remove("progressToken") else {
        return false;
    };
    if !progress.is_u64() && !progress.as_str().is_some_and(|value| !value.is_empty()) {
        return false;
    }
    let Ok(capabilities) = serde_json::to_value(client_capabilities(tasks)) else {
        return false;
    };
    let mut expected_metadata = serde_json::json!({
        "io.modelcontextprotocol/protocolVersion": MCP_PROTOCOL_REVISION,
        "io.modelcontextprotocol/clientInfo": {
            "name": "ego",
            "version": env!("CARGO_PKG_VERSION")
        },
        "io.modelcontextprotocol/clientCapabilities": capabilities
    });
    let mut expected_params = expected.clone();
    let Some(expected_object) = expected_params.as_object_mut() else {
        return false;
    };
    if let Some(correlation) = expected_object.remove("_meta") {
        let Some(correlation) = correlation.as_object() else {
            return false;
        };
        expected_metadata
            .as_object_mut()
            .expect("metadata object")
            .extend(correlation.clone());
    }
    Value::Object(metadata) == expected_metadata && actual == expected_params
}

impl McpHttpEffects for SplitMcpHttpEffects {
    fn execute(
        &self,
        call: PreparedMcpHttpCall,
    ) -> McpFuture<'static, Result<McpHttpResponse, McpError>> {
        let call = match call.with_headers(&self.headers) {
            Ok(call) => call,
            Err(error) => return Box::pin(future::ready(Err(error))),
        };
        let lane = match self.lane(&call) {
            Ok(lane) => lane,
            Err(error) => return Box::pin(future::ready(Err(error))),
        };
        let parts = call.into_parts();
        let validation = match lane {
            HttpLane::Management => self.validate_lifecycle(&parts),
            HttpLane::Lookup => self.validate_lookup(&parts),
            HttpLane::Selected => self.validate_selected(&parts),
        };
        if let Err(error) = validation {
            return Box::pin(future::ready(Err(error)));
        }
        let request_id = parts.request_id.clone();
        {
            let mut state = match self.state.lock() {
                Ok(state) => state,
                Err(_) => {
                    return Box::pin(future::ready(Err(protocol(
                        "selected MCP HTTP authority lock poisoned",
                    ))));
                }
            };
            match lane {
                HttpLane::Selected => {
                    if state.request_id.is_some() {
                        return Box::pin(future::ready(Err(authority(
                            "selected MCP HTTP authority was already spent",
                        ))));
                    }
                    state.request_id = Some(request_id.clone());
                    state.delivery = DeliveryCertainty::PossiblySent;
                }
                HttpLane::Lookup if state.request_id.is_some() || state.lookup_spent => {
                    return Box::pin(future::ready(Err(authority(
                        "collapsed schema lookup authority was already spent",
                    ))));
                }
                HttpLane::Management | HttpLane::Lookup => {
                    if matches!(lane, HttpLane::Lookup) {
                        state.lookup_spent = true;
                    }
                    if state
                        .management
                        .insert(
                            request_id.clone(),
                            ManagedHttpRequest {
                                delivery: DeliveryCertainty::PossiblySent,
                                settlement: None,
                            },
                        )
                        .is_some()
                    {
                        state.management.remove(&request_id);
                        return Box::pin(future::ready(Err(authority(
                            "MCP HTTP lifecycle request identity was reused",
                        ))));
                    }
                }
            }
        }
        let deadline = parts.deadline;
        let oauth = self
            .oauth
            .clone()
            .map(|session| (session, Arc::clone(&self.headers)));
        let exchange = self.claim.exchange(parts.request, deadline);
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let response = exchange.await;
            let delivery = match &response {
                Ok(response) => response.delivery(),
                Err(error) => error.delivery(),
            };
            if let Ok(mut state) = state.lock() {
                match lane {
                    HttpLane::Selected => state.delivery = delivery,
                    HttpLane::Management | HttpLane::Lookup => {
                        if let Some(request) = state.management.get_mut(&request_id) {
                            request.delivery = delivery;
                            if response.is_err() {
                                request.settlement = McpHttpSettlement::new(
                                    request_id.clone(),
                                    McpHttpEnd::Failed,
                                    delivery,
                                )
                                .ok();
                            }
                        }
                    }
                }
            }
            let response = one_hop_response(response.map_err(McpError::from)?)?;
            if response.status() == 401
                && let Some((oauth, headers)) = oauth
            {
                return Err(oauth.unauthorized(&headers, deadline).await);
            }
            Ok(response)
        })
    }

    fn cancel(
        &self,
        request_id: McpRequestId,
    ) -> McpFuture<'static, Result<McpHttpSettlement, McpError>> {
        let selected = self
            .state
            .lock()
            .is_ok_and(|state| state.request_id.as_ref() == Some(&request_id));
        Box::pin(future::ready(if selected {
            self.settle_selected(request_id, McpHttpEnd::Cancelled)
        } else {
            self.settle_management(request_id, McpHttpEnd::Cancelled)
        }))
    }

    fn timeout(
        &self,
        request_id: McpRequestId,
    ) -> McpFuture<'static, Result<McpHttpSettlement, McpError>> {
        let selected = self
            .state
            .lock()
            .is_ok_and(|state| state.request_id.as_ref() == Some(&request_id));
        Box::pin(future::ready(if selected {
            self.settle_selected(request_id, McpHttpEnd::TimedOut)
        } else {
            self.settle_management(request_id, McpHttpEnd::TimedOut)
        }))
    }

    fn settle(
        &self,
        request_id: McpRequestId,
    ) -> McpFuture<'static, Result<McpHttpSettlement, McpError>> {
        let selected = self
            .state
            .lock()
            .is_ok_and(|state| state.request_id.as_ref() == Some(&request_id));
        Box::pin(future::ready(if selected {
            self.settle_selected(request_id, McpHttpEnd::Completed)
        } else {
            self.settle_management(request_id, McpHttpEnd::Completed)
        }))
    }
}

fn one_hop_response(response: OneHopResponse) -> Result<McpHttpResponse, McpError> {
    match response {
        OneHopResponse::Response {
            status,
            headers,
            body,
            delivery,
            ..
        } => McpHttpResponse::response(status, headers, body, delivery),
        OneHopResponse::Redirect {
            status,
            headers,
            location,
            delivery,
            ..
        } => Ok(McpHttpResponse::Redirect {
            status,
            headers,
            location,
            delivery,
        }),
    }
}

fn http_transport_fingerprint(
    profile: [u8; 32],
    admission: &McpAdmissionFingerprint,
    transport: &ForeignTransportTarget,
) -> String {
    let mut hash = Sha256::new();
    hash.update(b"ego:mcp:selected-http:v1");
    hash.update(profile);
    hash.update(admission.capture().as_bytes());
    hash.update([0]);
    hash.update(admission.operation().as_bytes());
    hash.update([0]);
    hash.update(admission.schema().as_bytes());
    hash.update([0]);
    hash.update(transport.to_string().as_bytes());
    format!("sha256:{:x}", hash.finalize())
}

fn stdio_transport_fingerprint(
    config: &McpStdioConfig,
    admission: &McpAdmissionFingerprint,
    spec: &SpawnSpec,
) -> String {
    let mut hash = Sha256::new();
    hash.update(b"ego:mcp:selected-stdio:v1");
    hash.update(admission.capture().as_bytes());
    hash.update([0]);
    hash.update(admission.operation().as_bytes());
    hash.update([0]);
    hash.update(admission.schema().as_bytes());
    hash.update([0]);
    hash.update(config.command.as_bytes());
    for argument in &config.args {
        hash.update([0]);
        hash.update(argument.as_bytes());
    }
    if let Some(cwd) = spec.cwd() {
        hash.update([0]);
        hash.update(cwd.to_string().as_bytes());
    }
    for name in spec.env_policy().names() {
        hash.update([0]);
        hash.update(name.to_string().as_bytes());
    }
    if let Some(timeout) = spec.timeout() {
        hash.update(timeout.as_secs().to_be_bytes());
        hash.update(timeout.subsec_nanos().to_be_bytes());
    }
    format!("sha256:{:x}", hash.finalize())
}

fn cancellation_from_http(end: McpHttpEnd) -> CancellationClassification {
    match end {
        McpHttpEnd::Completed => CancellationClassification::Completed,
        McpHttpEnd::Cancelled => CancellationClassification::Cancelled,
        McpHttpEnd::TimedOut => CancellationClassification::TimedOut,
        McpHttpEnd::Failed => CancellationClassification::Failed,
    }
}

fn cancellation_from_duplex(
    settlement: &ego_core::permit::DuplexSettlement,
) -> CancellationClassification {
    if settlement.cleanup() != &ego_core::permit::CleanupCertainty::Complete {
        return CancellationClassification::Uncertain;
    }
    match settlement.end() {
        DuplexEnd::Exited { code: 0 } => CancellationClassification::Completed,
        DuplexEnd::Cancelled => CancellationClassification::Cancelled,
        DuplexEnd::TimedOut { .. } => CancellationClassification::TimedOut,
        DuplexEnd::Failed | DuplexEnd::Exited { .. } | DuplexEnd::Signalled { .. } => {
            CancellationClassification::Failed
        }
        DuplexEnd::Interrupted => CancellationClassification::Uncertain,
    }
}

fn server_name(value: &str) -> Result<McpServerName, McpError> {
    value
        .parse()
        .map_err(|error: ego_core::config::McpValueError| {
            McpError::new(McpFailure::InvalidValue, error.to_string())
        })
}

fn prepare_error(message: impl Into<String>) -> ToolError {
    ToolError::InvalidParams(message.into())
}

fn execution_error(message: impl Into<String>) -> ToolError {
    ToolError::foreign(message.into(), DeliveryCertainty::DefinitelyUnsent)
}

fn mcp_prepare_error(error: McpError) -> ToolError {
    prepare_error(error.to_string())
}

fn mcp_execution_error(error: McpError) -> ToolError {
    let delivery = error.delivery().unwrap_or(DeliveryCertainty::PossiblySent);
    ToolError::foreign(error.to_string(), delivery)
}

fn continuation(error: ContinuationError) -> McpError {
    McpError::new(McpFailure::Authority, error.to_string())
}

fn settlement_failure(delivery: DeliveryCertainty) -> McpError {
    McpError::with_delivery(
        McpFailure::Authority,
        "MCP continuation terminal state could not be durably recorded",
        delivery,
    )
}

fn unpublished_claim() -> McpError {
    // DEFERRED (2026-11-23): a durable claim with no published outcome stays
    // Claimed. Recovery has no transition to Uncertain or Failed for this
    // cut, and fail_pending only accepts Pending.
    McpError::with_delivery(
        McpFailure::Authority,
        "MCP continuation was claimed but has no recorded outcome and may have been sent. Retrying unchanged cannot help. Check the server for the operation's outcome before issuing a new call.",
        DeliveryCertainty::PossiblySent,
    )
}

fn hook_failure(message: impl Into<String>) -> McpError {
    McpError::new(McpFailure::Authority, message)
}

fn authority(message: impl Into<String>) -> McpError {
    McpError::new(McpFailure::Authority, message)
}

fn protocol(message: impl Into<String>) -> McpError {
    McpError::new(McpFailure::Protocol, message)
}

#[cfg(test)]
mod stdio_fingerprint_tests {
    use super::*;

    // Catches: the projection drops the server's `isError` flag, so a TUIC error
    // answer (b-019 `project_required`) reaches the turn as a successful call.
    #[test]
    fn complete_tool_projection_keeps_the_server_error_flag() {
        for (is_error, expected) in [(Some(true), true), (Some(false), false), (None, false)] {
            let mut result = CallToolResult::success(vec![ContentBlock::text(
                r#"{"error":"project_required: register an authoritative project before reporting progress"}"#,
            )]);
            result.is_error = is_error;
            let projected =
                project_complete(CompleteResult::Tool(result), &|_| unreachable!()).unwrap();
            assert_eq!(projected.tool_error, expected, "{is_error:?}");
        }
    }

    fn inline_search_result(content: Value) -> CallToolResult {
        let mut result = CallToolResult::success(vec![]);
        result.structured_content = Some(content);
        result
    }

    fn tuic_search_content() -> Value {
        serde_json::from_str(include_str!(
            "../tests/fixtures/tuic-search-top-schema.json"
        ))
        .unwrap()
    }

    // Source-derived fixture: TUIC 49f31508b1 handle_search_tools_for_session and
    // catalogue_schema_reuse_avoids_second_discovery_hop (the needle definition).
    // Catches: reading only results[0].inputSchema forces a second describe call.
    #[test]
    fn collapsed_search_tuic_top_schema_admits_without_describe() {
        let content: Value = tuic_search_content();
        for result in [
            inline_search_result(content.clone()),
            CallToolResult::success(vec![ContentBlock::text(content.to_string())]),
        ] {
            let (name, definition) = search_inline_definitions(&result)
                .unwrap()
                .into_iter()
                .next()
                .expect("TUIC search alone must supply the admission definition");
            assert_eq!(name, "needle");
            assert_eq!(definition, content["top_schema"]);
            let management = [
                ("search_tools", serde_json::json!({"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"integer"}},"required":["query"]})),
                ("get_tool_schema", serde_json::json!({"type":"object","properties":{"tool_name":{"type":"string"}},"required":["tool_name"]})),
                ("call_tool", serde_json::json!({"type":"object","properties":{"tool_name":{"type":"string"},"arguments":{"type":"object"}},"required":["tool_name","arguments"]})),
            ].into_iter().map(|(name, parameters)| ego_core::generator::types::ToolDescriptor {
                name: name.into(), description: name.into(), parameters,
            }).collect();
            let bootstrap = McpCollapsedBootstrap::new(management).unwrap();
            let catalogue = crate::McpCollapsedCatalogue::from_schema_response(
                bootstrap,
                &name,
                serde_json::json!({"structuredContent":definition}),
            )
            .expect("search definition must admit the callable tool without a describe response");
            assert_eq!(
                catalogue.tool_names().collect::<Vec<_>>(),
                ["call_tool", "needle"]
            );
        }
    }

    /// Catches: an oversized inline definition bypasses the bounded schema surface.
    #[test]
    fn collapsed_search_inline_schema_rejects_excess_bytes() {
        let top = serde_json::json!({"name":"weather","description":"x".repeat(INLINE_SEARCH_SCHEMA_MAX_BYTES),"inputSchema":{"type":"object"}});
        assert!(search_inline_definitions(&inline_search_result(serde_json::json!({"results":[{"name":"weather","summary":"Weather"}],"top_schema":top}))).unwrap().is_empty());
    }

    #[test]
    fn collapsed_search_does_not_compile_schemas_over_the_total_budget() {
        let exact_cap = |name| {
            let mut definition =
                serde_json::json!({"name":name,"description":"","inputSchema":{"type":"object"}});
            let padding = 16_384 - serde_json::to_vec(&definition).unwrap().len();
            definition["description"] = Value::String("x".repeat(padding));
            definition
        };
        let result = inline_search_result(serde_json::json!({
            "schemas": [exact_cap("first"), exact_cap("second"), exact_cap("overflow")]
        }));
        let before = crate::dynamic::SCHEMA_COMPILES.get();
        let definitions = search_inline_definitions(&result).unwrap();
        assert_eq!(crate::dynamic::SCHEMA_COMPILES.get() - before, 2);
        assert_eq!(
            definitions
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
    }

    /// Catches: a summary or a non-top schema grants dispatcher authority.
    #[test]
    fn collapsed_search_summaries_and_non_top_schemas_do_not_admit() {
        let result = inline_search_result(serde_json::json!({"results":[
            {"name":"weather","summary":"Weather"},
            {"name":"calendar","description":"Calendar","inputSchema":{"type":"object"}}
        ]}));
        assert!(search_inline_definitions(&result).unwrap().is_empty());
        let prose =
            CallToolResult::success(vec![ContentBlock::text("weather: current conditions")]);
        assert!(search_inline_definitions(&prose).unwrap().is_empty());
    }

    /// Catches: the byte cap rejects a definition that fits exactly.
    #[test]
    fn collapsed_search_inline_schema_accepts_exact_cap() {
        let mut top =
            serde_json::json!({"name":"weather","description":"","inputSchema":{"type":"object"}});
        let padding = INLINE_SEARCH_SCHEMA_MAX_BYTES - serde_json::to_vec(&top).unwrap().len();
        top["description"] = Value::String("x".repeat(padding));
        let result = inline_search_result(
            serde_json::json!({"results":[{"name":"weather","summary":"Weather"}],"top_schema":top}),
        );
        assert_eq!(search_inline_definitions(&result).unwrap()[0].0, "weather");
    }

    // Catches: a sibling schema for a non-top hit grants unintended authority.
    #[test]
    fn collapsed_search_inline_schema_rejects_mismatched_top_hit() {
        let mut content: Value = tuic_search_content();
        for results in [serde_json::json!([]), serde_json::json!([{"name":"other"}])] {
            content["results"] = results;
            assert!(
                search_inline_definitions(&inline_search_result(content.clone()))
                    .unwrap()
                    .is_empty()
            );
        }
    }

    // Catches: failed or incomplete searches grant inline schema authority.
    #[test]
    fn collapsed_search_inline_schema_requires_successful_complete_result() {
        let content: Value = tuic_search_content();
        let mut failed = inline_search_result(content.clone());
        failed.is_error = Some(true);
        assert!(search_inline_definitions(&failed).unwrap().is_empty());
        let mut incomplete = inline_search_result(content);
        incomplete.result_type = None;
        assert!(search_inline_definitions(&incomplete).unwrap().is_empty());
    }

    // Catches: inline admission strips optional metadata before schema validation.
    #[test]
    fn collapsed_search_inline_schema_preserves_optional_metadata() {
        let mut content: Value = tuic_search_content();
        content["top_schema"]["annotations"] = serde_json::json!({"readOnlyHint":true});
        let (_, definition) = search_inline_definitions(&inline_search_result(content.clone()))
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(definition, content["top_schema"]);
    }

    struct RejectSchemaPublication;
    impl McpToolSchemaAdmission for RejectSchemaPublication {
        fn reconcile(&self, _: McpToolSchemaCommand) -> McpFuture<'static, Result<(), McpError>> {
            panic!("schema command construction must not publish a registry")
        }
    }

    // Catches: an unsuccessful schema lookup mints a registry admission command.
    #[test]
    fn schema_lookup_admission_requires_a_successful_complete_selected_tool_result() {
        let management = vec![
            ego_core::generator::types::ToolDescriptor {
                name: "search_tools".into(),
                description: "search".into(),
                parameters: serde_json::json!({"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"integer","minimum":1}},"required":["query"],"additionalProperties":false}),
            },
            ego_core::generator::types::ToolDescriptor {
                name: "get_tool_schema".into(),
                description: "lookup".into(),
                parameters: serde_json::json!({"type":"object","properties":{"tool_name":{"type":"string"}},"required":["tool_name"]}),
            },
            ego_core::generator::types::ToolDescriptor {
                name: "call_tool".into(),
                description: "call".into(),
                parameters: serde_json::json!({"type":"object","properties":{"tool_name":{"type":"string"},"arguments":{"type":"object"}},"required":["tool_name","arguments"],"additionalProperties":false}),
            },
        ];
        let collapsed = CollapsedSchemaAdmission {
            bootstrap: McpCollapsedBootstrap::new(management).unwrap(),
            admission: Arc::new(RejectSchemaPublication),
        };
        let config = McpHttpConfig::new(
            "https://example.com/mcp".parse::<url::Url>().unwrap(),
            ego_core::config::McpHttpAuth::None,
            false,
        )
        .unwrap();
        let admission = Arc::new(
            McpServerAdmission::new(
                "fixture".parse().unwrap(),
                McpServerConfig::Http(config.clone()),
                crate::McpTransportMaterial::http(Vec::new()),
            )
            .unwrap(),
        );
        let call = prepare_http(
            &config,
            McpOperation::captured(
                McpSubject::Tool {
                    server: "fixture".into(),
                    name: "get_tool_schema".into(),
                },
                McpOperationKind::CallTool,
                McpAdmissionFingerprint::new("capture", "fixture/get_tool_schema", "schema")
                    .unwrap(),
                serde_json::json!({"tool_name":"weather"}),
                vec![],
            ),
        )
        .unwrap();
        let search = prepare_http(
            &config,
            McpOperation::captured(
                McpSubject::Tool {
                    server: "fixture".into(),
                    name: "search_tools".into(),
                },
                McpOperationKind::CallTool,
                McpAdmissionFingerprint::new("capture", "fixture/search_tools", "schema").unwrap(),
                serde_json::json!({"query":"needle"}),
                vec![],
            ),
        )
        .unwrap();
        let outcome = OperationOutcome::Complete(CompleteResult::Tool(inline_search_result(
            tuic_search_content(),
        )));
        assert!(
            tool_schema_command(
                &outcome,
                search.mcp_envelope().unwrap(),
                admission.clone(),
                "generation",
                Some(&collapsed),
            )
            .unwrap()
            .is_some(),
            "search response must mint admission without a describe call"
        );
        let envelope = call.mcp_envelope().unwrap();
        for failed in [true, false] {
            let mut result = CallToolResult::success(vec![ContentBlock::text(
                r#"{"name":"weather","inputSchema":{"type":"object"}}"#,
            )]);
            result.is_error = Some(failed);
            let outcome = OperationOutcome::Complete(CompleteResult::Tool(result));
            let command = tool_schema_command(
                &outcome,
                envelope,
                admission.clone(),
                "generation",
                Some(&collapsed),
            );
            if failed {
                assert!(command.is_err());
            } else {
                assert!(command.unwrap().is_some());
            }
            assert!(
                tool_schema_command(&outcome, envelope, admission.clone(), "generation", None)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn explicit_stdio_cwd_is_canonical_before_selection() {
        let current = std::env::current_dir().expect("current directory");
        let config = McpStdioConfig::new(
            "/opt/tuic/tuic-bridge".into(),
            Vec::new(),
            Some(current.join("src").join("..")),
            Vec::new(),
        )
        .expect("stdio config");
        let admission = McpServerAdmission::new(
            "tuicommander".parse().expect("server name"),
            McpServerConfig::Stdio(config.clone()),
            crate::McpTransportMaterial::stdio(Vec::new()),
        )
        .expect("admission");

        let planned =
            stdio_spawn_spec(&admission, &config, Duration::from_secs(30)).expect("planned spawn");
        assert_eq!(
            planned.cwd().expect("explicit cwd").as_path(),
            std::fs::canonicalize(current).expect("canonical cwd")
        );
    }

    #[test]
    fn stdio_selection_rejects_cwd_that_is_not_a_directory() {
        let config = McpStdioConfig::new(
            "/opt/tuic/tuic-bridge".into(),
            Vec::new(),
            Some(
                std::env::current_dir()
                    .expect("current directory")
                    .join("Cargo.toml"),
            ),
            Vec::new(),
        )
        .expect("stdio config");
        let admission = McpServerAdmission::new(
            "tuicommander".parse().expect("server name"),
            McpServerConfig::Stdio(config.clone()),
            crate::McpTransportMaterial::stdio(Vec::new()),
        )
        .expect("admission");

        assert!(stdio_spawn_spec(&admission, &config, Duration::from_secs(30)).is_err());
    }

    #[test]
    fn selected_http_parameters_reject_post_permission_authority_changes() {
        let expected = serde_json::json!({"name":"search_tools","arguments":{}});
        let actual = serde_json::json!({
            "name": "search_tools",
            "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": MCP_PROTOCOL_REVISION,
                "io.modelcontextprotocol/clientInfo": {
                    "name": "ego",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "io.modelcontextprotocol/clientCapabilities": {
                    "elicitation": {"form": {"schemaValidation": true}}
                },
                "progressToken": 7
            }
        });
        assert!(selected_wire_params_match(actual.clone(), &expected, false));

        for changed in [
            {
                let mut value = actual.clone();
                value["name"] = serde_json::json!("another_tool");
                value
            },
            {
                let mut value = actual.clone();
                value["arguments"] = serde_json::json!({"unexpected": true});
                value
            },
            {
                let mut value = actual.clone();
                value["_meta"]["inputResponses"] = serde_json::json!({"secret": "forged"});
                value
            },
            {
                let mut value = actual.clone();
                value["_meta"]["io.modelcontextprotocol/protocolVersion"] =
                    serde_json::json!("2025-11-25");
                value
            },
        ] {
            assert!(
                !selected_wire_params_match(changed.clone(), &expected, false),
                "changed selected HTTP authority was accepted: {changed}"
            );
        }
    }
}
