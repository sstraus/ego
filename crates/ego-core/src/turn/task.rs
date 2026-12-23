//! Ephemeral, depth-one children over the ordinary turn loop.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use futures::future::{BoxFuture, join_all};
use futures::stream::BoxStream;
use serde::Deserialize;
use serde_json::{Value, json};

use super::*;
use crate::event::domain::DomainEvent;
use crate::run::{RunAppend, RunRevision, RunTransaction};
use crate::sink::EventSink;
use crate::store::session_store::{SessionEntry, SessionMeta, SessionStore};

/// Owner-configured defaults for task children (`[task]`). A field left unset
/// keeps the parent's value. Precedence: explicit task call, named agent,
/// this default, parent. Forks use only the explicit call and parent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildDefaults {
    pub model: Option<ModelRef>,
    pub effort: Option<crate::generator::types::ThinkingLevel>,
}

impl ChildDefaults {
    /// Apply one higher layer field by field.
    pub fn merge(&mut self, layer: &ChildDefaults) {
        if layer.model.is_some() {
            self.model.clone_from(&layer.model);
        }
        if layer.effort.is_some() {
            self.effort = layer.effort;
        }
    }
}

/// A trusted, immutable task definition. All authority fields are ceilings.
#[derive(Clone, Debug)]
pub struct NamedAgent {
    pub name: String,
    pub prompt: String,
    pub model: Option<ModelRef>,
    pub effort: Option<crate::generator::types::ThinkingLevel>,
    pub tools: Option<BTreeSet<String>>,
    pub mode: Option<Mode>,
    pub deny: Vec<crate::permit::rule::Rule>,
    pub sandbox: Option<crate::permit::Confinement>,
    /// When present, only the existing workspace root is admitted.
    pub roots: Option<Vec<crate::permit::CanonPath>>,
}

struct NamedModelSource {
    owner: Arc<dyn GenerationModelSource>,
    model: Option<ModelRef>,
    effort: Option<crate::generator::types::ThinkingLevel>,
}
impl GenerationModelSource for NamedModelSource {
    fn catalogue(&self) -> Result<crate::model_catalogue::ModelCatalogue, String> {
        self.owner.catalogue()
    }
    fn resolve<'a>(
        &'a self,
        request: GenerationModelRequest,
    ) -> BoxFuture<
        'a,
        Result<GenerationProfile, crate::generation_model_source::GenerationModelError>,
    > {
        let request = match &self.model {
            Some(model) if request.model().is_none() => request.with_model(model.clone()),
            Some(_) => request,
            None => request,
        };
        let request = match self.effort {
            Some(effort) => request.with_thinking(effort),
            None => request,
        };
        self.owner.resolve(request)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskRequest {
    name: String,
    prompt: String,
    agent: Option<String>,
    model: Option<ModelRef>,
    effort: Option<crate::generator::types::ThinkingLevel>,
    worklist_step: Option<String>,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    fork: bool,
}

pub(super) fn descriptor() -> ToolDescriptor {
    ToolDescriptor {
        name: crate::tool_catalogue::TASK.name.into(),
        description: "Run an isolated child agent with your tools, permissions, sandbox, offline posture and shared budget. Children cannot delegate. Send task calls alone; several task calls run concurrently and return together. A child sees only its prompt unless fork=true; write a self-contained brief. Returns only its bounded final answer. Set background=true for durable standalone work that must outlive this parent turn; returns an ID immediately. ".into(),
        parameters: json!({"type":"object", "additionalProperties":false,
            "required":["name","prompt"], "properties": {
                "model":{"type":"string","minLength":1,"description":"Canonical provider/model ID from model_catalogue. Overrides named-agent and task defaults. Forks support explicit selection if the target accepts the inherited conversation. No silent model substitution."},
                "effort":{"type":"string","enum":crate::generator::types::ThinkingLevel::NAMES,"description":"Reasoning effort supported by the selected model, as reported by model_catalogue. Explicit values override child defaults; omitted fork values inherit the parent."},
                "background":{"type":"boolean", "default":false, "description":"Launch a durable child and return its ID without waiting. Parent interruption does not cancel it."},
                "fork":{"type":"boolean", "default":false, "description":"Start the child from this conversation instead of an empty one, so the prompt only needs the directive. Cache reuse depends on model and provider. The child runs one turn, cannot delegate, and returns only its final answer. Not valid with background or agent."},
                "worklist_step":{"type":"string", "description":"Optional foreground-only binding to an existing durable worklist action. Omit or leave empty when unbound. Child execution marks a bound step in_progress, then completed or blocked. Background tasks do not accept a worklist binding."},
                "name":{"type":"string", "minLength":1,"maxLength":80},
                "prompt":{"type":"string", "minLength":1,"maxLength":65536},
                "agent":{"type":"string", "minLength":1,"maxLength":80}
            }}),
    }
}

pub(super) fn parse(params: Value) -> Result<TaskRequest, String> {
    let mut request: TaskRequest = serde_json::from_value(params)
        .map_err(|error| format!("task was called with invalid arguments: {error}"))?;
    request.worklist_step = request.worklist_step.filter(|id| !id.trim().is_empty());
    if request.name.trim().is_empty()
        || request.name.chars().count() > 80
        || request.name.chars().any(char::is_control)
        || request.name.contains('›')
        || request.prompt.trim().is_empty()
        || request.prompt.len() > crate::mcp::FOREIGN_VISIBLE_BYTES
    {
        return Err("task requires a printable name of 1–80 characters and a nonempty prompt of at most 64 KiB".into());
    }
    Ok(request)
}

/// A durable task crosses the same product-owned child boundary as forked skills.
#[derive(Clone, Debug)]
pub struct BackgroundTaskLaunch {
    pub invocation: crate::event::id::SubagentInvocationId,
    pub turn: TurnId,
    pub item: ItemId,
    pub started: EventId,
    pub prompt: String,
    pub model: Option<ModelRef>,
    pub model_explicit: bool,
    pub effort: Option<crate::generator::types::ThinkingLevel>,
    pub mode: Mode,
    pub policy: GenerationPolicyDigest,
    pub tools: BTreeSet<String>,
}

pub trait BackgroundTaskPort: Send + Sync {
    /// Rebuilding the session must not end work owned by this port.
    fn readmission_ready(&self) -> bool {
        false
    }

    /// Aggregate corrected usage across the durable family, including the parent.
    /// Hosts without a separate durable child ledger retain local accounting.
    fn family_usage(&self) -> Result<Option<Usage>, StoreError> {
        Ok(None)
    }

    /// The same durable execution facts used by task inspection.
    fn execution_profiles(&self) -> Result<Vec<crate::model_catalogue::ActiveTaskProfile>, String> {
        Ok(Vec::new())
    }

    fn launch_task(&self, task: BackgroundTaskLaunch) -> BoxFuture<'_, Result<(), String>>;
    /// Collect only settled children; never wait for a live child at a boundary.
    fn refresh_tasks(&self, state: SessionState) -> BoxFuture<'_, Result<(), String>>;
}

/// Task guidance is the same in every host; external coordination uses its own API.
pub fn delegation_guidance() -> &'static str {
    crate::model_prompts::DELEGATION_GUIDANCE
}

/// Only accounting crosses into the parent's durable log. Conversation and
/// tool details belong to the child's ephemeral store and reduction.
struct TaskStore<'s> {
    parent: SharedJournal<'s>,
    turn: TurnId,
    started: EventId,
    events: Mutex<Vec<DomainEvent>>,
}

impl SessionStore for TaskStore<'_> {
    fn append(&self, _: &SessionId, event: &DomainEvent) -> Result<(), StoreError> {
        let kind = match &event.kind {
            EventKind::GenerationStarted { attempt, .. } => Some(EventKind::GenerationStarted {
                profile: None,
                attempt: *attempt,
                role: GenerationRole::Subagent,
                cache: None,
                snapshot: None,
            }),
            kind @ (EventKind::UsageUpdated { .. }
            | EventKind::UsageCorrected { .. }
            | EventKind::AttemptSettled { .. }) => Some(kind.clone()),
            _ => None,
        };
        if let Some(kind) = kind {
            self.parent
                .append(self.turn, None, Some(self.started), kind)?;
        }
        self.events
            .lock()
            .map_err(|_| StoreError::Io(std::io::Error::other("child journal lock")))?
            .push(event.clone());
        Ok(())
    }

    fn read(
        &self,
        _: &SessionId,
    ) -> Result<BoxStream<'static, Result<SessionEntry, StoreError>>, StoreError> {
        let entries = self
            .events
            .lock()
            .map_err(|_| StoreError::Io(std::io::Error::other("child journal lock")))?
            .iter()
            .cloned()
            .map(|event| Ok(SessionEntry::Event(event)))
            .collect::<Vec<_>>();
        Ok(Box::pin(futures::stream::iter(entries)))
    }

    fn compare_and_append_run(
        &self,
        _: &SessionId,
        _: Option<RunRevision>,
        _: RunTransaction,
    ) -> Result<RunAppend, StoreError> {
        Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "task children cannot create durable runs",
        )))
    }

    fn list(&self) -> Result<Vec<SessionMeta>, StoreError> {
        Ok(Vec::new())
    }
}

/// The shared activity vocabulary for foreground and durable child projections.
/// Text is presentation only; consumers apply their own terminal and storage bounds.
pub fn child_activity(event: &PublicEvent) -> Option<String> {
    match event {
        PublicEvent::TurnStarted { .. } => Some("Working".to_owned()),
        PublicEvent::ItemDelta {
            kind: crate::public::ItemKind::Reasoning,
            ..
        } => Some("Thinking".to_owned()),
        PublicEvent::ItemDelta {
            kind: crate::public::ItemKind::AgentMessage,
            ..
        } => Some("Responding".to_owned()),
        PublicEvent::ItemStarted {
            kind: crate::public::ItemKind::Tool,
            name: Some(name),
            text,
            ..
        } => {
            let args: Value = text
                .as_deref()
                .and_then(|text| serde_json::from_str(text).ok())
                .unwrap_or(Value::Null);
            Some(match args.get("path").and_then(Value::as_str) {
                Some(path) => format!("{name} {path}"),
                None => name.clone(),
            })
        }
        PublicEvent::ItemStarted {
            kind: crate::public::ItemKind::Permission,
            ..
        } => Some("Waiting for permission".to_owned()),
        PublicEvent::ItemCompleted {
            kind: crate::public::ItemKind::Tool,
            ..
        }
        | PublicEvent::UsageUpdated { .. } => Some("Working".to_owned()),
        _ => None,
    }
}

/// The parent journal serializes publication to the existing terminal writer.
/// No child transcript is appended to the parent conversation.
struct TaskSink<'s> {
    parent: SharedJournal<'s>,
    turn: TurnId,
    name: String,
    item: ItemId,
    child_turn: Mutex<Option<TurnId>>,
    /// Output tokens already in a forked child's inherited state.
    inherited_output_tokens: u64,
}

impl TaskSink<'_> {
    fn settle(&self, outcome: crate::public::ChildOutcome) {
        let Some(turn) = self.child_turn.lock().expect("child lifecycle lock").take() else {
            return;
        };
        if let Err(error) = self.parent.publish(&PublicEvent::ChildLifecycle {
            turn: self.turn,
            item: self.item,
            child: crate::public::ChildIdentity::Foreground { turn },
            phase: crate::public::ChildPhase::Settled { outcome },
        }) {
            tracing::error!(%error, "child settlement publication failed");
        }
    }
}
impl EventSink for TaskSink<'_> {
    fn publish(&self, event: &PublicEvent, state: &SessionState) {
        use crate::public::{ChildIdentity, ChildOutcome, ChildPhase};
        match event {
            PublicEvent::GenerationProfileSelected { profile, .. } => {
                if let Err(error) = self.parent.append(
                    self.turn,
                    Some(self.item),
                    None,
                    EventKind::TaskProfileSelected {
                        profile: profile.clone(),
                    },
                ) {
                    tracing::error!(%error, "child profile publication failed");
                }
            }
            PublicEvent::TurnStarted { turn } => {
                *self.child_turn.lock().expect("child lifecycle lock") = Some(*turn);
                if let Err(error) = self.parent.publish(&PublicEvent::ChildLifecycle {
                    turn: self.turn,
                    item: self.item,
                    child: ChildIdentity::Foreground { turn: *turn },
                    phase: ChildPhase::Started,
                }) {
                    tracing::error!(%error, "child admission publication failed");
                }
            }
            PublicEvent::TurnCompleted {
                ok, exit_reason, ..
            } => {
                self.settle(match exit_reason {
                    ExitReason::Cancelled(_) => ChildOutcome::Interrupted,
                    ExitReason::Completed if *ok => ChildOutcome::Completed,
                    _ => ChildOutcome::Failed,
                });
            }
            _ => {}
        }
        // Keep progress on the same serialized publication path as nested tools.
        let activity = child_activity(event);
        if let Some(activity) = activity
            && let Err(error) = self.parent.publish(&PublicEvent::ChildProgress {
                turn: self.turn,
                item: self.item,
                activity,
                output_tokens: state
                    .usage
                    .output_tokens
                    .saturating_sub(self.inherited_output_tokens),
            })
        {
            tracing::error!(%error, "child activity publication failed");
        }
        let event = match event {
            PublicEvent::ItemStarted {
                item,
                kind: crate::public::ItemKind::Tool,
                name,
                text,
                ..
            } => PublicEvent::ItemStarted {
                turn: self.turn,
                item: *item,
                kind: crate::public::ItemKind::Tool,
                name: name.as_ref().map(|tool| format!("{} › {tool}", self.name)),
                text: text.clone(),
            },
            PublicEvent::ItemCompleted {
                item,
                kind: crate::public::ItemKind::Tool,
                ok,
                text,
                ..
            } => PublicEvent::ItemCompleted {
                turn: self.turn,
                item: *item,
                kind: crate::public::ItemKind::Tool,
                ok: *ok,
                text: text.clone(),
            },
            // ACP needs the child call id to attach its existing permission modal.
            PublicEvent::ItemStarted {
                item,
                kind: crate::public::ItemKind::Permission,
                name,
                text,
                ..
            } => PublicEvent::ItemStarted {
                turn: self.turn,
                item: *item,
                kind: crate::public::ItemKind::Permission,
                name: name.clone(),
                text: text
                    .as_ref()
                    .map(|text| format!("Child {}: {text}", self.name)),
            },
            PublicEvent::ItemCompleted {
                item,
                kind: crate::public::ItemKind::Permission,
                ok,
                text,
                ..
            } => PublicEvent::ItemCompleted {
                turn: self.turn,
                item: *item,
                kind: crate::public::ItemKind::Permission,
                ok: *ok,
                text: text.clone(),
            },
            _ => return,
        };
        // Publication has no persistence path. Accounting failures instead
        // propagate from TaskStore::append and abandon the child's turn.
        if let Err(error) = self.parent.publish(&event) {
            tracing::error!(%error, "child progress publication failed");
        }
    }
}

struct TaskPolicySource {
    owner: Arc<dyn GenerationPolicySource>,
    snapshot: Arc<GenerationPolicySnapshot>,
    definition: Option<NamedAgent>,
}
impl GenerationPolicySource for TaskPolicySource {
    fn current(&self) -> Result<Arc<PolicyEngine>, String> {
        Ok(self.capture()?.policy())
    }
    fn capture(&self) -> Result<GenerationPolicyCapture, String> {
        let capture = self.owner.restore(self.snapshot.clone())?;
        match &self.definition {
            Some(definition) => capture
                .task_ceiling(
                    definition.mode,
                    &definition.deny,
                    definition.roots.as_deref(),
                )
                .map_err(|error| error.to_string()),
            None => Ok(capture),
        }
    }
    fn restore(
        &self,
        snapshot: Arc<GenerationPolicySnapshot>,
    ) -> Result<GenerationPolicyCapture, String> {
        if snapshot.digest() != self.capture()?.snapshot().digest() {
            return Err("task cannot widen its captured parent policy".into());
        }
        self.capture()
    }
}

struct TaskExecution<'s, 't> {
    session: SessionId,
    parent: SharedJournal<'s>,
    background: Option<Arc<dyn BackgroundTaskPort + 't>>,
    turn: TurnId,
    evidence: &'s dyn EvidenceStore,
    clock: &'s dyn Clock,
    runtime: GenerationRuntime,
    tools: Tools<'t>,
    cancel: CancelToken,
    /// The parent context of a `fork: true` child; `None` for a clean child.
    fork: Option<Arc<ForkSeed>>,
    judge: Option<JudgeContext>,
    analysis_cache: Option<(
        Arc<dyn crate::permit::analysis::PermissionAnalysisCache>,
        crate::config::Trust,
    )>,
    analysis_observation: Option<ExecObservation>,
    effect_ceiling: Option<Arc<BTreeSet<String>>>,
    skill_review_enabled: bool,
    skill_review_cache: Option<Arc<dyn super::SkillReviewCache>>,
    elicitor: Option<Arc<dyn Elicitor>>,
}

impl<'s: 't, 't> TaskExecution<'s, 't> {
    fn run(
        self,
        started: EventId,
        item: ItemId,
        request: TaskRequest,
    ) -> BoxFuture<'t, Result<(bool, ToolResult), StoreError>> {
        Box::pin(async move {
            let store = TaskStore {
                parent: self.parent.clone(),
                turn: self.turn,
                started,
                events: Mutex::new(Vec::new()),
            };
            // The child's own items and usage start after the inherited state.
            let state = self
                .fork
                .as_ref()
                .map(|seed| seed.state.clone())
                .unwrap_or_default();
            let inherited_seq = state.last_seq;
            let sink = TaskSink {
                parent: self.parent.clone(),
                turn: self.turn,
                name: request.name,
                item,
                child_turn: Mutex::new(None),
                inherited_output_tokens: state.usage.output_tokens,
            };
            let mut child = TurnLoop::new(
                Session {
                    id: self.session,
                    state,
                    store: &store,
                    evidence: self.evidence,
                    clock: self.clock,
                    sink: &sink,
                    cancel: self.cancel.clone(),
                },
                self.runtime,
                self.tools,
            )
            .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))?;
            let parent = self.parent.clone();
            let background_profiles = self.background.clone();
            child.task_usage = Some(Arc::new(move || {
                if let Some(port) = &self.background
                    && let Some(usage) = port.family_usage()?
                {
                    return Ok(usage);
                }
                parent.inspect(|state| state.usage).map_err(Into::into)
            }));
            let parent_profiles = self.parent.clone();
            child.task_family_profiles = Some(Arc::new(move || {
                let mut profiles = parent_profiles
                    .inspect(crate::model_catalogue::active_foreground_tasks)
                    .map_err(|error| error.to_string())?;
                if let Some(port) = &background_profiles {
                    profiles.extend(port.execution_profiles()?);
                }
                Ok(profiles)
            }));
            child.generation_role = GenerationRole::Subagent;
            child.skill_review_enabled = self.skill_review_enabled;
            child.skill_review_cache = self.skill_review_cache;
            child.judge = self.judge;
            child.analysis_cache = self.analysis_cache;
            child.analysis_observation = self.analysis_observation;
            child.inherited_effect_tools = self.effect_ceiling;
            child.elicitor = self.elicitor;
            if let Some(seed) = &self.fork {
                child.prompt_snapshot = seed.prompt_snapshot.clone();
                TurnLoop::supply_base_identity(
                    &mut child.prompt_snapshot,
                    child.config.identity.as_ref(),
                );
                child.lineage_root = seed.lineage_root;
                child.ancestor = seed.ancestor.clone();
                child.single_turn = true;
            }
            // A fork inherits conversation context, not the parent's root
            // role. Every accepted internal child gets its own worker role
            // before its first model request, independent of named-agent text.
            child.set_prompt_role(PromptRole::Worker);
            let child_started = std::time::Instant::now();
            let outcome = child.run(&request.prompt).await;
            // Storage/accounting errors can abandon a turn without TurnCompleted.
            // The actual foreground owner still retracts its admitted child once.
            sink.settle(crate::public::ChildOutcome::Failed);
            let outcome = outcome.map_err(|error| error.cause)?;
            let state = child.state();
            let final_text = state
                .items
                .values()
                .filter(|item| {
                    item.kind == crate::state::ItemKind::Assistant && item.seq > inherited_seq
                })
                .max_by_key(|item| item.seq)
                .map(|item| item.text.clone())
                .unwrap_or_default();
            let (text, suffix) = if outcome.ok {
                (final_text, String::new())
            } else {
                let reason = match outcome.exit_reason {
                    ExitReason::Completed => "completed unsuccessfully",
                    ExitReason::Cancelled(CancelCause::User) => "cancelled by the user",
                    ExitReason::Cancelled(CancelCause::Timeout) => "timed out",
                    ExitReason::Cancelled(CancelCause::Host) => "cancelled by the host",
                    ExitReason::Paused => "paused",
                    ExitReason::Budget => "budget limit reached",
                    ExitReason::Usage => "unsupported request",
                    ExitReason::PermissionRequired => "permission required",
                    ExitReason::ContextOverflow => "context window exhausted",
                    ExitReason::Provider => "provider failure",
                    ExitReason::AuthExpired => "provider login expired",
                    ExitReason::Guard => "generation guard stopped the child",
                    ExitReason::Internal => "internal failure",
                };
                (
                    if final_text.is_empty() {
                        "It produced no assistant text.".to_owned()
                    } else {
                        format!("Its last assistant text follows:\n{final_text}")
                    },
                    format!(
                        "\nChild ended: {reason} after {}s",
                        child_started.elapsed().as_secs()
                    ),
                )
            };
            Ok((
                outcome.ok,
                child
                    .tools
                    .masked_result(ToolResult::builtin(bounded_result(text, &suffix))),
            ))
        })
    }
}

fn bounded_result(mut text: String, suffix: &str) -> String {
    let limit = crate::mcp::FOREIGN_VISIBLE_BYTES - suffix.len();
    let marker = "\n… [task result truncated]";
    if text.len() > limit {
        let end = crate::text_bound::prefix(&text, limit - marker.len());
        text.truncate(end);
        text.push_str(marker);
    }
    text.push_str(suffix);
    text
}

impl<'s: 't, 't> TurnLoop<'s, 't> {
    pub(super) async fn run_tasks(
        &mut self,
        turn: TurnId,
        snapshot: &Arc<GenerationPolicySnapshot>,
        pending: &mut [PendingCall],
    ) -> Result<BTreeSet<ItemId>, StoreError> {
        let mut completed = BTreeSet::new();
        let serial = Arc::new(futures::lock::Mutex::new(()));
        let mut work = Vec::new();
        let mut claimed_steps = BTreeSet::new();
        for call in pending {
            // Earlier task admissions may have awaited. Do not start another
            // effect after a pause or cancel reaches the batch.
            if self.must_stop().is_some() {
                return Ok(completed);
            }
            if !matches!(call.selected.as_ref(), Some(Ok(RegisteredTool::Task))) {
                continue;
            }
            call.selected.take();
            let request = self
                .tools
                .prepare_selected(RegisteredTool::Task, &call.args)
                .await;
            let request = match request {
                Ok(PreparedToolCall::Task(request)) => request,
                Ok(_) => unreachable!("task registry entry prepares a task"),
                Err(error) => {
                    self.journal.append(
                        turn,
                        Some(call.item),
                        Some(call.started),
                        EventKind::ToolCallCompleted {
                            ok: false,
                            result: self.tools.masked_result(ToolResult::builtin(error)),
                        },
                    )?;
                    completed.insert(call.item);
                    continue;
                }
            };
            let refusal = if self.tools.is_task_child() {
                Some("a task child cannot delegate; answer the directive yourself")
            } else if request.fork && request.background {
                Some(
                    "fork does not accept background; a durable child cannot inherit this conversation",
                )
            } else if request.fork && request.agent.is_some() {
                Some(
                    "fork does not accept agent; a forked child inherits this conversation and your tools",
                )
            } else if request.fork && self.fork_seed.is_none() {
                Some("fork has no parent request to inherit")
            } else {
                None
            };
            if let Some(error) = refusal {
                self.journal.append(
                    turn,
                    Some(call.item),
                    Some(call.started),
                    EventKind::ToolCallCompleted {
                        ok: false,
                        result: self
                            .tools
                            .masked_result(ToolResult::builtin(error.to_owned())),
                    },
                )?;
                completed.insert(call.item);
                continue;
            }
            let definition = request
                .agent
                .as_ref()
                .map(|name| {
                    self.tools
                        .named_agents
                        .iter()
                        .find(|agent| &agent.name == name)
                        .cloned()
                        .ok_or_else(|| {
                            if self.tools.named_agents.is_empty() {
                                format!("unknown named agent `{name}`; no named agents are configured, omit agent for an ordinary task")
                            } else {
                                let available = self
                                    .tools
                                    .named_agents
                                    .iter()
                                    .map(|agent| agent.name.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                format!("unknown named agent `{name}`; available: {available}")
                            }
                        })
                        .and_then(|definition| {
                            if definition.sandbox.is_some_and(|sandbox| {
                                self.config
                                    .identity
                                    .as_ref()
                                    .is_none_or(|identity| sandbox != identity.sandbox)
                            }) {
                                return Err(
                                    "named agent sandbox must match the captured parent backend"
                                        .into(),
                                );
                            }
                            snapshot
                                .validate_task_roots(definition.roots.as_deref())
                                .map_err(str::to_owned)?;
                            Ok(definition)
                        })
                })
                .transpose();
            let definition = match definition {
                Ok(definition) => definition,
                Err(error) => {
                    self.journal.append(
                        turn,
                        Some(call.item),
                        Some(call.started),
                        EventKind::ToolCallCompleted {
                            ok: false,
                            result: self.tools.masked_result(ToolResult::builtin(error)),
                        },
                    )?;
                    completed.insert(call.item);
                    continue;
                }
            };
            if let Some(id) = &request.worklist_step {
                let update = crate::plan::PlanUpdate::Step {
                    id: id.clone(),
                    status: crate::plan::StepStatus::InProgress,
                    reason: None,
                };
                let valid = if claimed_steps.insert(id.clone()) {
                    let mut plan = self.state().plan;
                    plan.apply(&update).map_err(|error| {
                        if plan.steps.iter().any(|step| &step.id == id) {
                            return error;
                        }
                        let advice = if plan.steps.is_empty() {
                            "no worklist actions are defined; omit worklist_step for an unbound task"
                                .to_owned()
                        } else {
                            let ids = plan
                                .steps
                                .iter()
                                .map(|step| step.id.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            format!(
                                "available worklist actions: {ids}; omit worklist_step for an unbound task"
                            )
                        };
                        format!("{error}; {advice}")
                    })
                } else {
                    Err(format!(
                        "worklist action already assigned in this batch: {id}"
                    ))
                };
                if let Err(error) = valid {
                    self.journal.append(
                        turn,
                        Some(call.item),
                        Some(call.started),
                        EventKind::ToolCallCompleted {
                            ok: false,
                            result: self.tools.masked_result(ToolResult::builtin(error)),
                        },
                    )?;
                    completed.insert(call.item);
                    continue;
                }
            }
            if request.background {
                if self.must_stop().is_some() {
                    return Ok(completed);
                }
                // Do not silently drop named-agent policy or plan ownership on a durable run.
                let launched = if request.agent.is_some() || request.worklist_step.is_some() {
                    Err("background task does not accept agent or worklist_step; use an explicit prompt".to_owned())
                } else if let Some(port) = &self.background_task_port {
                    let mut tools: BTreeSet<_> = self.tools.effect_names().into_iter().collect();
                    if let Some(ceiling) = self.inherited_effect_tools.as_ref() {
                        tools.retain(|name| ceiling.contains(name));
                    }
                    if let Some(scope) = self.active_skill_scope.as_ref() {
                        let allowed = scope.effect_tools();
                        tools.retain(|name| allowed.contains(&name.as_str()));
                    }
                    let invocation = crate::event::id::SubagentInvocationId::from_uuid(
                        call.item.to_string().parse().expect("item UUID"),
                    )
                    .expect("item UUIDv7");
                    port.launch_task(BackgroundTaskLaunch {
                        invocation,
                        turn,
                        item: call.item,
                        started: call.started,
                        prompt: request.prompt,
                        model_explicit: request.model.is_some(),
                        model: request
                            .model
                            .clone()
                            .or_else(|| self.tools.child_defaults.model.clone())
                            .or_else(|| self.main_model_identity.clone()),
                        effort: request
                            .effort
                            .or(self.tools.child_defaults.effort)
                            .or_else(|| {
                                self.execution_profile
                                    .as_ref()
                                    .map(|profile| profile.effort)
                            }),
                        mode: snapshot.mode(),
                        policy: snapshot
                            .analysis_cache_digest(self.tools.mcp_output_root())
                            .map_err(|error| {
                                StoreError::Io(std::io::Error::other(error.to_string()))
                            })?,
                        tools,
                    })
                    .await
                    .map(|()| format!("background agent {invocation}"))
                } else {
                    Err("durable background tasks are unavailable in this host".to_owned())
                };
                let (ok, text) = match launched {
                    Ok(text) => (true, text),
                    Err(error) => (false, error),
                };
                self.journal.append(
                    turn,
                    Some(call.item),
                    Some(call.started),
                    EventKind::ToolCallCompleted {
                        ok,
                        result: self.tools.masked_result(ToolResult::builtin(text)),
                    },
                )?;
                completed.insert(call.item);
                continue;
            }
            let mut request = request;
            if let Some(definition) = &definition {
                request.prompt = format!("{}\n\n{}", definition.prompt, request.prompt);
            }
            // Omitted fork overrides keep the actual parent selection, not child defaults.
            let defaults = if request.fork {
                &ChildDefaults::default()
            } else {
                &self.tools.child_defaults
            };
            let selected_model = request
                .model
                .clone()
                .or_else(|| {
                    definition
                        .as_ref()
                        .and_then(|definition| definition.model.clone())
                })
                .or_else(|| defaults.model.clone());
            let child_model = selected_model
                .clone()
                .or_else(|| self.main_model_identity.clone());
            let child_effort = request
                .effort
                .or_else(|| definition.as_ref().and_then(|definition| definition.effort))
                .or(defaults.effort)
                .or_else(|| {
                    self.execution_profile
                        .as_ref()
                        .map(|profile| profile.effort)
                });
            let source = if child_model.is_some() || child_effort.is_some() {
                Arc::new(NamedModelSource {
                    owner: self.source.clone(),
                    model: child_model.clone(),
                    effort: child_effort,
                }) as Arc<dyn GenerationModelSource>
            } else {
                self.source.clone()
            };
            let task = TaskExecution {
                session: self.session_id,
                parent: self.journal.clone(),
                background: self.background_task_port.clone(),
                turn,
                evidence: self.evidence,
                clock: self.journal.clock(),
                runtime: GenerationRuntime {
                    source,
                    policy_source: Arc::new(TaskPolicySource {
                        owner: self.policy_source.clone(),
                        snapshot: snapshot.clone(),
                        definition: definition.clone(),
                    }),
                    gate: self.gate.clone(),
                    config: {
                        let mut config = self.config.clone();
                        if selected_model.is_some() {
                            config.fallbacks.clear();
                        }
                        config
                    },
                    admission: self.admission.clone(),
                    invocation: self.invocation,
                    retry_pause: self.retry_pause.clone(),
                },
                tools: self
                    .tools
                    .task_child(
                        request.name.clone(),
                        serial.clone(),
                        self.cancel.clone(),
                        definition
                            .as_ref()
                            .and_then(|definition| definition.tools.clone()),
                        request.fork,
                    )
                    .map_err(|error| StoreError::Io(std::io::Error::other(error.to_string())))?,
                cancel: self.cancel.clone(),
                skill_review_enabled: self.skill_review_enabled,
                skill_review_cache: self.skill_review_cache.clone(),
                fork: request.fork.then(|| self.fork_seed.clone()).flatten(),
                judge: self.judge.clone(),
                analysis_cache: self.analysis_cache.clone(),
                analysis_observation: self.analysis_observation.clone(),
                elicitor: self.elicitor.clone(),
                effect_ceiling: self
                    .active_skill_scope
                    .as_ref()
                    .map(|scope| {
                        Arc::new(
                            scope
                                .effect_tools()
                                .into_iter()
                                .map(str::to_owned)
                                .collect(),
                        )
                    })
                    .or_else(|| self.inherited_effect_tools.clone()),
            };
            let journal = self.journal.clone();
            let item = call.item;
            let started = call.started;
            work.push(async move {
                let binding = if let Some(id) = request.worklist_step.clone() {
                    match journal.start_worklist_task(turn, item, started, id)? {
                        Ok(binding) => Some(binding),
                        Err(error) => {
                            journal.append(
                                turn,
                                Some(item),
                                Some(started),
                                EventKind::ToolCallCompleted {
                                    ok: false,
                                    result: ToolResult::builtin(error),
                                },
                            )?;
                            return Ok(item);
                        }
                    }
                } else {
                    None
                };
                let outcome = task.run(started, item, request).await;
                if let Some(binding) = binding {
                    binding.finish(matches!(&outcome, Ok((true, _))))?;
                }
                let (ok, result) = outcome?;
                journal.append(
                    turn,
                    Some(item),
                    Some(started),
                    EventKind::ToolCallCompleted { ok, result },
                )?;
                Ok::<_, StoreError>(item)
            });
        }
        if self.must_stop().is_some() {
            return Ok(completed);
        }
        let results = await_controlled(
            &self.journal,
            &self.cancel,
            &mut self.control,
            turn,
            join_all(work),
            InterruptDisposition::AwaitEffect,
            None,
        )
        .await;
        match results {
            Controlled::Completed(results) => {
                for result in results {
                    completed.insert(result?);
                }
            }
            Controlled::Failed(cause) => return Err(cause),
            Controlled::Interrupted => unreachable!("task batch awaits child settlement"),
        }
        Ok(completed)
    }
}

#[cfg(test)]
mod tests {
    use super::bounded_result;

    #[test]
    fn oversized_child_text_preserves_the_failure_reason() {
        // Catches: head truncation discards the final failure line (1403-9b26).
        let suffix = "\nChild ended: provider failure after 7s";
        let result = bounded_result("é".repeat(crate::mcp::FOREIGN_VISIBLE_BYTES), suffix);
        assert!(result.len() <= crate::mcp::FOREIGN_VISIBLE_BYTES);
        assert!(result.ends_with(suffix));
        assert!(result.contains("… [task result truncated]"));
        assert_eq!(bounded_result("answer".into(), ""), "answer");
        assert_eq!(
            bounded_result("no text".into(), suffix),
            format!("no text{suffix}")
        );
    }
}

#[cfg(test)]
mod delegation_guidance_regression {
    #[test]
    fn delegation_guidance_names_history_open_not_tasks_command() {
        let guidance = super::delegation_guidance();
        assert!(guidance.contains("history-open"), "{guidance}");
        assert!(guidance.contains("only the user can cancel"), "{guidance}");
        assert!(!guidance.contains("/tasks"), "{guidance}");
    }
}
