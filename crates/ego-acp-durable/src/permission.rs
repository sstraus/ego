//! ACP v1 permission adapter: the connected host is the sole human seat.
//!
//! `docs/integrations/acp.md`
//! makes the connected client the only person in an ACP-owned turn, and
//! forbids the adapter from opening stdin when that client cannot answer.
//! Everything below exists to keep both halves of that true: the question
//! carries the canonical operation, and every answer that is not an explicit
//! grant settles as a denial.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use agent_client_protocol::{Client, ConnectionTo, RequestCancellationHandle};
use agent_client_protocol_schema::{ProtocolVersion, v1, v2};
use ego_core::config::ManagedRuleEffect;
use ego_core::config::rule_management::RememberPlan;
use ego_core::event::id::ItemId;
use ego_core::permit::{Escalation, HumanApprover, Op, PermissionDecision, PermissionRequest};

/// Atomic user-rule mutation owned by the binary, never by the ACP host.
pub trait PermissionRuleWriter: std::fmt::Debug + Send + Sync {
    /// Whether a stored user deny covers a sandbox request.
    fn denies_sandbox(
        &self,
        grant: &ego_core::permit::SandboxGrant,
        workspace: &std::path::Path,
    ) -> Result<bool, String>;

    fn remember<'a>(
        &'a self,
        effect: ManagedRuleEffect,
        plan: RememberPlan,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;
}

#[derive(Clone, Copy)]
enum AnswerKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

/// One connection's ACP permission boundary. Durable request ordering and the
/// evaluation that follows the answer remain core-owned.
#[derive(Clone)]
pub struct AcpPermissionAdapter {
    session: v1::SessionId,
    connection: Option<ConnectionTo<Client>>,
    rule_writer: Option<Arc<dyn PermissionRuleWriter>>,
    session_approval: Arc<AtomicBool>,
    protocol: ProtocolVersion,
}

impl std::fmt::Debug for AcpPermissionAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpPermissionAdapter")
            .field("session", &self.session)
            .field("connected", &self.connection.is_some())
            .field("remembering", &self.rule_writer.is_some())
            .finish()
    }
}

impl AcpPermissionAdapter {
    /// Wire IDs for the one-turn and user-rule-backed answers.
    pub const ALLOW_ONCE: &'static str = "allow-once";
    pub const REJECT_ONCE: &'static str = "reject-once";
    pub const ALLOW_ALWAYS: &'static str = "allow-always";
    pub const ALLOW_SESSION: &'static str = "allow-session";
    pub const REJECT_ALWAYS: &'static str = "reject-always";

    pub fn new(session: v1::SessionId) -> Self {
        Self {
            session,
            connection: None,
            rule_writer: None,
            session_approval: Arc::new(AtomicBool::new(false)),
            protocol: ProtocolVersion::V1,
        }
    }

    pub fn live(session: v1::SessionId, connection: ConnectionTo<Client>) -> Self {
        Self {
            session,
            connection: Some(connection),
            rule_writer: None,
            session_approval: Arc::new(AtomicBool::new(false)),
            protocol: ProtocolVersion::V1,
        }
    }

    pub fn with_rule_writer(mut self, rule_writer: Option<Arc<dyn PermissionRuleWriter>>) -> Self {
        self.rule_writer = rule_writer;
        self
    }

    pub fn with_session_approval(mut self, approval: Arc<AtomicBool>) -> Self {
        self.session_approval = approval;
        self
    }

    /// Ask on the wire version the connection negotiated.
    pub fn with_protocol(mut self, protocol: ProtocolVersion) -> Self {
        self.protocol = protocol;
        self
    }

    pub fn approver(&self) -> Arc<dyn HumanApprover> {
        Arc::new(self.clone())
    }

    /// The question, addressed to the host.
    ///
    /// `item` is the durable tool-call item, and `project.rs` already used it
    /// as the streamed `ToolCallId`. Reusing it here is what lets the host
    /// render the prompt on the call the operator is watching rather than as
    /// a free-floating dialog.
    pub fn permission_request(
        session: &v1::SessionId,
        item: ItemId,
        tool: &str,
        ops: &[Op],
        why: &Escalation,
    ) -> v1::RequestPermissionRequest {
        let title = PermissionRequest::new(tool, ops.to_vec(), why.clone()).to_string();
        Self::wire_request(session, item, title, false, false)
    }

    fn wire_request(
        session: &v1::SessionId,
        item: ItemId,
        title: String,
        rememberable: bool,
        explicit_answer: bool,
    ) -> v1::RequestPermissionRequest {
        let tool_call = v1::ToolCallUpdate::new(
            v1::ToolCallId::new(item.to_string()),
            v1::ToolCallUpdateFields::new().title(title),
        );
        let options = Self::answers(rememberable, explicit_answer)
            .into_iter()
            .map(|(id, name, kind)| {
                let kind = match kind {
                    AnswerKind::AllowOnce => v1::PermissionOptionKind::AllowOnce,
                    AnswerKind::AllowAlways => v1::PermissionOptionKind::AllowAlways,
                    AnswerKind::RejectOnce => v1::PermissionOptionKind::RejectOnce,
                    AnswerKind::RejectAlways => v1::PermissionOptionKind::RejectAlways,
                };
                v1::PermissionOption::new(v1::PermissionOptionId::new(id), name, kind)
            })
            .collect();
        v1::RequestPermissionRequest::new(session.clone(), tool_call, options)
    }

    /// The offered answers. Every name states the scope the answer really has:
    /// "this session" ends with the session, "always" writes a user rule.
    fn answers(
        rememberable: bool,
        explicit_answer: bool,
    ) -> Vec<(&'static str, &'static str, AnswerKind)> {
        let mut answers = vec![
            (Self::ALLOW_ONCE, "Allow once", AnswerKind::AllowOnce),
            (Self::REJECT_ONCE, "Reject once", AnswerKind::RejectOnce),
        ];
        if !explicit_answer {
            answers.push((
                Self::ALLOW_SESSION,
                "Allow all for this session",
                AnswerKind::AllowAlways,
            ));
        }
        if rememberable && !explicit_answer {
            answers.push((
                Self::ALLOW_ALWAYS,
                "Allow always (remember displayed rules)",
                AnswerKind::AllowAlways,
            ));
            answers.push((
                Self::REJECT_ALWAYS,
                "Reject always (remember displayed rules)",
                AnswerKind::RejectAlways,
            ));
        }
        answers
    }

    /// The v2 question. Its subject is the streamed tool call the operator is
    /// watching (`item`), the same id the projection used for it.
    pub fn permission_request_v2(
        session: &v2::SessionId,
        item: ItemId,
        title: String,
        ops: &[Op],
        rememberable: bool,
        explicit_answer: bool,
    ) -> v2::RequestPermissionRequest {
        let options = Self::answers(rememberable, explicit_answer)
            .into_iter()
            .map(|(id, name, kind)| {
                let kind = match kind {
                    AnswerKind::AllowOnce => v2::PermissionOptionKind::AllowOnce,
                    AnswerKind::AllowAlways => v2::PermissionOptionKind::AllowAlways,
                    AnswerKind::RejectOnce => v2::PermissionOptionKind::RejectOnce,
                    AnswerKind::RejectAlways => v2::PermissionOptionKind::RejectAlways,
                };
                v2::PermissionOption::new(v2::PermissionOptionId::new(id), name, kind)
            })
            .collect();
        let mut call =
            v2::ToolCallUpdate::new(v2::ToolCallId::new(item.to_string())).title(title.clone());
        // An absent key, not `null`: on a v2 patch `null` clears the metadata.
        if let Some(meta) = mcp_tool_meta(ops) {
            call = call.meta(meta);
        }
        v2::RequestPermissionRequest::new(session.clone(), title, options).subject(
            v2::RequestPermissionSubject::from(v2::ToolCallPermissionSubject::new(call)),
        )
    }

    /// The live question's title and whether it can be remembered.
    fn live_title(&self, request: &PermissionRequest) -> (String, bool) {
        let plan = self
            .rule_writer
            .as_ref()
            .and_then(|_| request.presentation())
            .and_then(|presentation| presentation.remember_plan().ok());
        let mut title = request.to_string();
        if let Some(plan) = plan {
            for (_, rule) in plan.candidate_rows() {
                title.push_str(&format!("\nRemembered rule: {rule}"));
            }
            for (_, dimension) in plan.omission_rows() {
                title.push_str(&format!(
                    "\nRemembering omits: {}",
                    format!("{dimension:?}").to_lowercase()
                ));
            }
            if plan.discloses_values() {
                title.push_str(&format!("\nWarning: {}", RememberPlan::DISCLOSURE_NOTICE));
            }
        }
        (title, plan.is_some())
    }

    /// What the host answered, in core's vocabulary.
    ///
    /// Only a one-turn grant can be decided without the rule writer. The
    /// `*_always` answers are handled by `decide_live` after persistence.
    /// `Cancelled` and an unknown option ID deny.
    ///
    /// There is no `Amend`. ACP v1 has no shape for returning replacement
    /// tool parameters, so the ACP seat is a truthful two-answer downgrade of
    /// the three-answer vocabulary rather than a pretend amendment.
    pub fn decision(response: &v1::RequestPermissionResponse) -> PermissionDecision {
        match &response.outcome {
            v1::RequestPermissionOutcome::Selected(selected) => {
                Self::selected_decision(Some(selected.option_id.0.as_ref()))
            }
            _ => PermissionDecision::Deny,
        }
    }

    fn selected_decision(selected: Option<&str>) -> PermissionDecision {
        match selected {
            Some(Self::ALLOW_ONCE) => PermissionDecision::AllowOnce,
            _ => PermissionDecision::Deny,
        }
    }

    /// Waits as long as the host does, deliberately.
    ///
    /// ACP v1 defines no timeout, deadline or expiry on a permission
    /// request — the pinned schema has no such field anywhere. It defines
    /// the opposite: `RequestPermissionOutcome::Cancelled` exists precisely
    /// for this, and a client that cancels the turn MUST answer every
    /// pending request with it. The bound belongs to the host.
    ///
    /// A wall-clock timeout here would be worse than none. It would refuse
    /// an operation on the operator's behalf while the host is still
    /// legitimately waiting for a click, and the host would never learn it:
    /// from its side the prompt is still open.
    async fn decide_live(&self, item: ItemId, request: PermissionRequest) -> PermissionDecision {
        let Some(connection) = self.connection.as_ref() else {
            // No seat is not consent, and the fallback a terminal would offer
            // is the second invisible human the ADR rejects.
            return PermissionDecision::Deny;
        };
        // A previous tool-session grant cannot approve newly reconstructed
        // execution authority. Use this same permission seat for a fresh answer.
        if self.session_approval.load(Ordering::Acquire) && !request.requires_explicit_answer() {
            return PermissionDecision::Allow;
        }
        let (title, rememberable) = self.live_title(&request);
        let explicit = request.requires_explicit_answer();
        let answer = if self.protocol >= ProtocolVersion::V2 {
            let wire = Self::permission_request_v2(
                &v2::SessionId::new(self.session.0.clone()),
                item,
                title,
                request.ops(),
                rememberable,
                explicit,
            );
            let sent = connection.send_request(wire);
            let _pending = PendingPermission::register(&self.session, sent.cancellation_handle());
            sent.block_task()
                .await
                .map(|response| match response.outcome {
                    v2::RequestPermissionOutcome::Selected(selected) => {
                        Some(selected.option_id.0.to_string())
                    }
                    _ => None,
                })
        } else {
            let wire = Self::wire_request(&self.session, item, title, rememberable, explicit);
            let sent = connection.send_request(wire);
            let _pending = PendingPermission::register(&self.session, sent.cancellation_handle());
            sent.block_task()
                .await
                .map(|response| match response.outcome {
                    v1::RequestPermissionOutcome::Selected(selected) => {
                        Some(selected.option_id.0.to_string())
                    }
                    _ => None,
                })
        };
        match answer {
            Ok(selected) => self.apply_answer(&request, selected.as_deref()).await,
            // A transport failure settles the waiting boundary without
            // granting authority; the run records the denial, not a hang.
            Err(error) => {
                tracing::warn!(%error, "ACP permission request failed");
                PermissionDecision::Deny
            }
        }
    }

    async fn apply_answer(
        &self,
        request: &PermissionRequest,
        selected: Option<&str>,
    ) -> PermissionDecision {
        if request.requires_explicit_answer() {
            return Self::selected_decision(selected);
        }
        let Some(selected) = selected else {
            return PermissionDecision::Deny;
        };
        match selected {
            Self::ALLOW_SESSION => {
                self.session_approval.store(true, Ordering::Release);
                PermissionDecision::Allow
            }
            Self::ALLOW_ALWAYS => {
                self.remember_answer(request, ManagedRuleEffect::Allow)
                    .await
            }
            Self::REJECT_ALWAYS => self.remember_answer(request, ManagedRuleEffect::Deny).await,
            _ => Self::selected_decision(Some(selected)),
        }
    }

    async fn remember_answer(
        &self,
        request: &PermissionRequest,
        effect: ManagedRuleEffect,
    ) -> PermissionDecision {
        let Some(writer) = &self.rule_writer else {
            return PermissionDecision::Deny;
        };
        let Some(plan) = request
            .presentation()
            .and_then(|presentation| presentation.remember_plan().ok())
        else {
            return PermissionDecision::Deny;
        };
        match writer.remember(effect, plan.clone()).await {
            Ok(()) if effect == ManagedRuleEffect::Allow => PermissionDecision::Allow,
            Ok(()) => PermissionDecision::Deny,
            Err(error) => {
                tracing::warn!(%error, "ACP remembered permission could not be stored");
                PermissionDecision::Deny
            }
        }
    }
}

/// The MCP server and tool a permission is for, as `_meta["it.straus.ego/mcpTool"]`.
///
/// The first foreign operation is the tool the call names, the one its
/// `rawInput` belongs to. A collapsed dispatch adds its inner tool after it.
fn mcp_tool_meta(ops: &[Op]) -> Option<ego_acp::ns::Meta> {
    let tool = ops.iter().find_map(|op| match op {
        Op::Opaque { tool, .. } => Some(tool),
        _ => None,
    })?;
    let identity = serde_json::json!({"server": tool.server(), "tool": tool.name()});
    Some(
        [(ego_acp::ns::key("mcpTool"), identity)]
            .into_iter()
            .collect(),
    )
}

/// Permission requests a host has not answered yet, by wire session id.
///
/// ACP requires the agent to send `$/cancel_request` for a pending
/// `session/request_permission` when it receives `session/cancel`, so the
/// host stops showing a dialog nobody will read. The cancel handler and the
/// adapter live on different tasks and share only the session id, which is
/// globally unique, so the registry is keyed by it.
type PendingRegistry =
    std::sync::Mutex<std::collections::HashMap<String, Vec<(u64, RequestCancellationHandle)>>>;

static PENDING_PERMISSIONS: std::sync::LazyLock<PendingRegistry> =
    std::sync::LazyLock::new(Default::default);

static NEXT_PENDING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Removes its request from the registry once the host has answered.
struct PendingPermission {
    session: String,
    key: u64,
}

impl PendingPermission {
    fn register(session: &v1::SessionId, handle: RequestCancellationHandle) -> Self {
        let key = NEXT_PENDING.fetch_add(1, Ordering::Relaxed);
        let session = session.to_string();
        PENDING_PERMISSIONS
            .lock()
            .expect("pending permission registry")
            .entry(session.clone())
            .or_default()
            .push((key, handle));
        Self { session, key }
    }
}

impl Drop for PendingPermission {
    fn drop(&mut self) {
        let mut pending = PENDING_PERMISSIONS
            .lock()
            .expect("pending permission registry");
        if let Some(requests) = pending.get_mut(&self.session) {
            requests.retain(|(key, _)| *key != self.key);
            if requests.is_empty() {
                pending.remove(&self.session);
            }
        }
    }
}

/// Send `$/cancel_request` for every permission request this session has
/// pending. The host still answers each one (with `cancelled`), and that
/// answer is what settles the turn.
pub fn cancel_pending_permissions(session: &v1::SessionId) {
    let handles: Vec<RequestCancellationHandle> = PENDING_PERMISSIONS
        .lock()
        .expect("pending permission registry")
        .get(&session.to_string())
        .map(|requests| requests.iter().map(|(_, handle)| handle.clone()).collect())
        .unwrap_or_default();
    for handle in handles {
        if let Err(error) = handle.cancel() {
            tracing::warn!(%error, "a pending permission request could not be cancelled");
        }
    }
}

impl HumanApprover for AcpPermissionAdapter {
    fn decide<'a>(
        &'a self,
        item: ItemId,
        request: &'a PermissionRequest,
    ) -> Pin<Box<dyn Future<Output = PermissionDecision> + Send + 'a>> {
        Box::pin(self.decide_live(item, request.clone()))
    }
}
