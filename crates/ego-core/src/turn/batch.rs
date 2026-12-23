//! `mcp_batch`: several independent MCP lookups behind one model tool call.
//!
//! The batch exists for providers that can emit only one tool call per
//! generation. It is not a second permission path and not a scheduler: every
//! member is prepared before any effect runs, then runs serially, in the
//! order the model wrote, through the same per-call admission, hooks and
//! journal as a lone call. The first member that does not complete cleanly
//! stops the batch and the rest are answered "not run".
//!
//! Overlapping members is a separate, unimplemented step: it needs an
//! operator-owned eligibility rule that this module does not invent.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};

use super::*;
use crate::secrets::SecretValues;
use crate::state::{ItemKind, ItemState, SessionState};

pub(crate) const TOOL_NAME: &str = "mcp_batch";
const MIN_MEMBERS: usize = 2;
const MAX_MEMBERS: usize = 8;
/// Bound on the serialised member arguments, summed over the batch.
const MAX_ARGS_BYTES: usize = 64 * 1024;
/// Bound on the combined answer the model reads back.
const MAX_ANSWER_BYTES: usize = 64 * 1024;
const MAX_OUTPUT_FIELDS: usize = 16;
const MAX_FIELD_BYTES: usize = 128;

/// The MCP effect tools of one captured catalogue. Nothing else is a member.
#[derive(Clone)]
pub struct BatchTool {
    members: Vec<Arc<dyn crate::permit::Tool>>,
    stable: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    calls: Vec<RequestMember>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestMember {
    tool: String,
    schema: Option<String>,
    #[serde(default)]
    arguments: Value,
    #[serde(default)]
    output_fields: Vec<String>,
}

/// A validated batch. Holding one proves the shape and bounds, not the
/// members' own arguments: those are checked by [`TurnLoop::run_batch`]
/// before the first effect.
pub(crate) struct BatchRequest {
    members: Vec<BatchMember>,
}

struct BatchMember {
    tool: Arc<dyn crate::permit::Tool>,
    args: String,
    name: String,
    output_fields: Vec<String>,
}

impl BatchTool {
    /// A live MCP catalogue keeps the descriptor across refreshes, even if
    /// it temporarily cannot satisfy a batch.
    pub(crate) fn new(members: Vec<Arc<dyn crate::permit::Tool>>, stable: bool) -> Option<Self> {
        (stable || members.len() >= MIN_MEMBERS).then_some(Self { members, stable })
    }

    /// The same batch restricted to members `keep` admits.
    pub(crate) fn restricted(&self, keep: impl Fn(&str) -> bool) -> Option<Self> {
        Self::new(
            self.members
                .iter()
                .filter(|tool| keep(&tool.descriptor().name))
                .cloned()
                .collect(),
            self.stable,
        )
    }

    pub(crate) fn descriptor(&self) -> crate::generator::types::ToolDescriptor {
        let tool_name = if self.stable {
            "Exact name from MCP discovery."
        } else {
            "Exact MCP tool name from the tool list."
        };
        let mut member = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["tool", "arguments"],
            "properties": {
                "tool": { "type": "string", "description": tool_name },
                "arguments": { "type": "object", "description": "Arguments matching that tool's schema." },
                "output_fields": {
                    "type": "array",
                    "maxItems": MAX_OUTPUT_FIELDS,
                    "uniqueItems": true,
                    "items": { "type": "string", "minLength": 1, "maxLength": MAX_FIELD_BYTES },
                    "description": "Optional top-level fields to keep from a successful JSON object returned as text. Include any cursor you need."
                }
            }
        });
        if self.stable {
            member["properties"]["schema"] = json!({"type": "string", "description": "Current token from MCP discovery or schema lookup. Optional for tools listed under call_without_schema; required for other tools."});
        }
        crate::generator::types::ToolDescriptor {
            name: TOOL_NAME.to_owned(),
            description: format!(
                "Run {MIN_MEMBERS} to {MAX_MEMBERS} independent MCP tool calls in one step and read all answers together. \
                 Use it only for lookups whose arguments do not depend on each other's results. Members run one after the other in the \
                 order given; each is permission-checked on its own, and the batch stops at the first member that fails, is refused or \
                 needs input or starts an MCP task, so later members are reported as not run. Only MCP tools are accepted; call anything else directly."
            ),
            parameters: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["calls"],
                "properties": {
                    "calls": {
                        "type": "array",
                        "minItems": MIN_MEMBERS,
                        "maxItems": MAX_MEMBERS,
                        "items": member
                    }
                }
            }),
        }
    }

    pub(crate) fn parse(&self, params: Value) -> Result<BatchRequest, String> {
        let example = if self.stable {
            r#"{"calls":[{"tool":"<call_without_schema tool>","arguments":{}},{"tool":"<other mcp tool>","schema":"<token>","arguments":{}}]}"#
        } else {
            r#"{"calls":[{"tool":"<mcp tool>","arguments":{}},{"tool":"<mcp tool>","arguments":{}}]}"#
        };
        let request: Request = serde_json::from_value(params).map_err(|error| {
            format!(
                "{TOOL_NAME} arguments are invalid: {error}. Nothing ran. Retrying unchanged cannot help; use the shape {example}."
            )
        })?;
        if !(MIN_MEMBERS..=MAX_MEMBERS).contains(&request.calls.len()) {
            let single = if self.stable {
                "use the mcp tool for one call"
            } else {
                "call one tool directly"
            };
            return Err(format!(
                "{TOOL_NAME} takes {MIN_MEMBERS} to {MAX_MEMBERS} calls and got {}. Nothing ran. Send a batch inside that range or {single}.",
                request.calls.len()
            ));
        }
        let mut total = 0_usize;
        let mut members = Vec::with_capacity(request.calls.len());
        for (index, member) in request.calls.into_iter().enumerate() {
            let fields = &member.output_fields;
            if fields.len() > MAX_OUTPUT_FIELDS
                || fields.iter().enumerate().any(|(index, field)| {
                    field.is_empty()
                        || field.len() > MAX_FIELD_BYTES
                        || fields[..index].contains(field)
                })
            {
                return Err(format!(
                    "{TOOL_NAME} call {index}: output_fields accepts up to {MAX_OUTPUT_FIELDS} distinct, nonempty field names of at most {MAX_FIELD_BYTES} bytes. Nothing ran. Shorten or omit output_fields."
                ));
            }
            let tool = self
                .members
                .iter()
                .find(|tool| tool.descriptor().name == member.tool)
                .cloned()
                .ok_or_else(|| {
                    let source = if self.stable { "MCP discovery" } else { "the tool list" };
                    format!(
                        "{TOOL_NAME} call {index}: `{}` is unavailable in this batch's MCP catalogue. Nothing ran. Retrying unchanged cannot help. Use {source} to find the exact available name.",
                        member.tool
                    )
                })?;
            if self.stable {
                let definition = RegisteredTool::from(Arc::clone(&tool)).descriptor();
                mcp_catalogue::require_call_schema(
                    &format!("{TOOL_NAME} call {index}"),
                    &definition,
                    member.schema.as_deref(),
                )
                .map_err(|error| format!("{error} No members ran."))?;
            }
            let args = serde_json::to_string(&member.arguments).expect("a JSON value serialises");
            total = total.saturating_add(args.len());
            if total > MAX_ARGS_BYTES {
                return Err(format!(
                    "{TOOL_NAME} arguments exceed {MAX_ARGS_BYTES} bytes in total. Nothing ran. Split the batch."
                ));
            }
            members.push(BatchMember {
                tool,
                args,
                name: member.tool,
                output_fields: member.output_fields,
            });
        }
        Ok(BatchRequest { members })
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;
    use crate::permit::{PreparedCall, ToolError};

    struct Definition(&'static str, &'static str);

    impl crate::permit::Tool for Definition {
        fn descriptor(&self) -> crate::permit::ToolDescriptor {
            crate::permit::ToolDescriptor {
                name: self.0.into(),
                description: self.1.into(),
                schema: serde_json::from_value(json!({"type":"object"})).expect("schema"),
            }
        }

        fn prepare(
            &self,
            _: Value,
            _: &crate::permit::PrepareCtx<'_>,
        ) -> Result<PreparedCall, ToolError> {
            panic!("batch schema validation must finish before preparation");
        }

        fn execute<'a, 'io>(
            &'a self,
            _: PreparedCall,
            _: &'a dyn crate::permit::GuardedIo<'io>,
        ) -> futures::future::BoxFuture<'a, Result<crate::mcp::ToolExecution, ToolError>>
        where
            'io: 'a,
        {
            panic!("batch schema validation cannot execute a tool");
        }
    }

    #[test]
    fn a_stale_batch_member_refuses_the_entire_request_before_preparation() {
        let a: Arc<dyn crate::permit::Tool> = Arc::new(Definition("a", "unchanged"));
        let b: Arc<dyn crate::permit::Tool> = Arc::new(Definition("b", "replacement"));
        let token = |tool: Arc<dyn crate::permit::Tool>| {
            mcp_catalogue::schema_token(&RegisteredTool::from(tool).descriptor())
        };
        let mut request = json!({"calls": [
            {"tool":"a","arguments":{},"schema":token(Arc::clone(&a))},
            {"tool":"b","arguments":{},"schema":token(Arc::new(Definition("b", "original")))}
        ]});
        let batch = BatchTool::new(vec![a, Arc::clone(&b)], true).expect("live batch");
        let error = batch
            .parse(request.clone())
            .err()
            .expect("stale token must fail");
        assert!(error.contains("mcp_batch call 1 for b"));
        assert!(error.contains("No members ran."));
        request["calls"][1]["schema"] = json!(token(b));
        assert!(batch.parse(request).is_ok());
    }

    #[test]
    fn batch_projection_masks_decoded_json_and_preserves_unprojectable_output() {
        let secrets = SecretValues::new([b"known-secret".to_vec()]);
        let original = r#"{"value":"known-secr\u0065t","debug":"omit"}"#;
        let result = ToolResult::builtin(original);
        let projected = member_output(&result, &["value".into()], &secrets);
        assert!(!projected.contains("known-secret"));
        let value: Value = serde_json::from_str(&projected).expect("projection JSON");
        assert_eq!(value["omitted_fields"], 1);
        assert!(
            !value["fields"]["value"]
                .as_str()
                .unwrap()
                .contains("known-secret")
        );
        assert_eq!(result.model_text(), original);

        let fallback = member_output(&result, &["missing".into()], &secrets);
        assert!(fallback.contains("output_fields were unavailable"));
        assert!(fallback.ends_with(original));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    TaskStarted,
    Error,
    NotRun,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::TaskStarted => "task_started",
            Self::Error => "error",
            Self::NotRun => "not_run",
        }
    }
}

struct Answer {
    tool: String,
    status: Status,
    output: String,
}

fn member_output(result: &ToolResult, fields: &[String], secrets: &SecretValues) -> String {
    let mut output = result.model_text();
    if !result.images().is_empty() {
        output.push_str("\n[image content omitted from the batch answer; the call already ran]");
    }
    if fields.is_empty() {
        return output;
    }
    if matches!(result.provenance(), crate::permit::ToolResultProvenance::Foreign { result } if result.visible_truncated())
    {
        return format!(
            "[MCP text was truncated before field selection; ordinary preview follows.]\n{output}"
        );
    }
    if let Ok(Value::Object(object)) = serde_json::from_str(&output) {
        let selected: Option<std::collections::BTreeMap<_, _>> = fields
            .iter()
            .map(|field| object.get(field).map(|value| (field, value)))
            .collect();
        if let Some(selected) = selected {
            let mut projection = json!({
                "fields": selected,
                "omitted_fields": object.len().saturating_sub(selected.len())
            });
            // Decoding JSON escapes can expose a match hidden in the already
            // masked text. Apply the same masking policy to the new projection.
            secrets.mask_json(&mut projection);
            return secrets.mask(&projection.to_string());
        }
    }
    format!("[Requested output_fields were unavailable; ordinary tool output follows.]\n{output}")
}

fn render(answers: &[Answer]) -> String {
    let mut budget = MAX_ANSWER_BYTES;
    let results: Vec<Value> = answers
        .iter()
        .enumerate()
        .map(|(index, answer)| {
            let mut output = answer.output.as_str();
            let mut truncated = false;
            if output.len() > budget {
                let end = crate::text_bound::prefix(output, budget);
                output = &output[..end];
                truncated = true;
            }
            budget = budget.saturating_sub(output.len());
            let mut entry = json!({
                "index": index,
                "tool": answer.tool,
                "status": answer.status.label(),
                "output": output,
            });
            if truncated {
                entry["truncated"] = json!("answer budget reached; do not repeat a completed call solely to retrieve omitted output");
            }
            entry
        })
        .collect();
    json!({ "results": results }).to_string()
}

/// The combined answer of a batch whose member suspended for input and then
/// settled, rebuilt from durable member items only. `None` unless every
/// started member is complete and one of them was suspended: a plain crash cut
/// has no such proof and stays torn. Members that never started are reported
/// as not started, never as run.
fn settled_suspension(
    state: &SessionState,
    outer: ItemId,
    item: &ItemState,
    secrets: &SecretValues,
) -> Option<(bool, String)> {
    let request: Request = serde_json::from_str(&item.args).ok()?;
    let mut members: Vec<(ItemId, &ItemState)> = state
        .items
        .iter()
        .filter(|(_, member)| member.batch_member == Some(outer))
        .map(|(id, member)| (*id, member))
        .collect();
    members.sort_by_key(|(_, member)| member.seq);
    if members.is_empty() || members.len() > request.calls.len() {
        return None;
    }
    let mut suspended = None;
    let mut answers = Vec::with_capacity(request.calls.len());
    for (index, (call, (member_id, member))) in request.calls.iter().zip(&members).enumerate() {
        if !member.completed {
            return None;
        }
        if state.foreign_question_settled_for(*member_id) {
            suspended = Some(index);
        }
        let ok = member.ok == Some(true);
        answers.push(Answer {
            tool: call.tool.clone(),
            status: if ok { Status::Ok } else { Status::Error },
            output: member
                .tool_result
                .as_ref()
                .map_or_else(String::new, |result| {
                    member_output(result, if ok { &call.output_fields } else { &[] }, secrets)
                }),
        });
    }
    let suspended = suspended? + 1;
    let all_ok = answers.iter().all(|answer| answer.status == Status::Ok);
    let complete = answers.len() == request.calls.len();
    for call in &request.calls[answers.len()..] {
        answers.push(Answer {
            tool: call.tool.clone(),
            status: Status::NotRun,
            output: format!(
                "not started: member {suspended} was suspended for input and the batch stopped there; nothing was dispatched for this call. Call it directly if it is still needed."
            ),
        });
    }
    Some((all_ok && complete, render(&answers)))
}

/// The outer provider call must not receive a synthetic torn answer while
/// the original member still owns a live question.
pub(super) fn pending_outer_call_id(state: &SessionState) -> Option<&str> {
    let member = state.items.get(&state.pending_question()?.tool_call())?;
    let outer = state.items.get(&member.batch_member?)?;
    if outer.completed || outer.tool_name.as_deref() != Some(TOOL_NAME) {
        return None;
    }
    outer.call_id.as_deref()
}

impl<'s: 't, 't> TurnLoop<'s, 't> {
    /// Answer each `mcp_batch` whose member suspended for input and has since
    /// settled, once, with one combined result. Fresh input checks all turns.
    ///
    /// While the member's question is open the outer call stays unfinished and
    /// owned (`SessionState::torn_tool_errors` skips it), so recovery never
    /// answers it torn. Nothing here dispatches: the member settled through
    /// its own durable continuation, and later members are reported as not
    /// started because the registry and policy that admitted the batch are not
    /// recaptured on a reopened session.
    pub(super) fn settle_suspended_batches(
        &mut self,
        turn: Option<TurnId>,
    ) -> Result<(), StoreError> {
        let settled: Vec<_> = {
            let state = self.state();
            state
                .items
                .iter()
                .filter(|(_, item)| {
                    turn.is_none_or(|turn| item.turn == turn)
                        && item.kind == ItemKind::ToolCall
                        && !item.completed
                        && item.batch_member.is_none()
                        && item.tool_name.as_deref() == Some(TOOL_NAME)
                })
                .filter_map(|(id, item)| {
                    let started = item.tool_call_started?;
                    let (ok, text) =
                        settled_suspension(&state, *id, item, self.tools.secret_values())?;
                    Some((item.turn, *id, started, ok, text))
                })
                .collect()
        };
        for (turn, item, started, ok, text) in settled {
            self.journal.append(
                turn,
                Some(item),
                Some(started),
                EventKind::ToolCallCompleted {
                    ok,
                    result: self.tools.masked_result(ToolResult::builtin(text)),
                },
            )?;
        }
        Ok(())
    }

    /// Run one validated batch. The outer call is answered with one combined
    /// result in member order; every member keeps its own journal item.
    pub(super) async fn run_batch(
        &mut self,
        policy: &PolicyEngine,
        policy_snapshot: &Arc<GenerationPolicySnapshot>,
        turn: TurnId,
        outer: &PendingCall,
        request: BatchRequest,
    ) -> Result<ToolOutcome, StoreError> {
        let refuse = |text: String| ToolOutcome::Answered {
            ok: false,
            result: ToolResult::builtin(text),
        };
        // Every member is prepared before the first effect, so a bad member
        // can never leave its predecessors run and the model unanswered.
        let mut prepared = Vec::with_capacity(request.members.len());
        for (index, member) in request.members.iter().enumerate() {
            let BatchMember {
                tool, args, name, ..
            } = member;
            let outcome = self
                .tools
                .prepare_selected(RegisteredTool::Effect(Arc::clone(tool)), args)
                .await;
            match outcome {
                Ok(PreparedToolCall::Effect {
                    tool,
                    call,
                    presentation,
                }) if call.mcp_envelope().is_some() => prepared.push((tool, *call, presentation)),
                Ok(_) => {
                    return Ok(refuse(format!(
                        "{TOOL_NAME} call {index}: `{name}` is not an MCP effect. Nothing ran. Call it directly."
                    )));
                }
                Err(error) => {
                    return Ok(refuse(format!(
                        "{TOOL_NAME} call {index} (`{name}`): {error} Nothing ran. Correct that member's arguments and resend the batch."
                    )));
                }
            }
        }

        let mut answers: Vec<Answer> = request
            .members
            .iter()
            .map(|member| Answer {
                tool: member.name.clone(),
                status: Status::NotRun,
                output: "not run: the batch stopped at an earlier member".to_owned(),
            })
            .collect();
        let mut stopped = false;
        for (
            index,
            (
                effect,
                BatchMember {
                    args,
                    name,
                    output_fields,
                    ..
                },
            ),
        ) in prepared.into_iter().zip(request.members.iter()).enumerate()
        {
            if let Some(reason) = self.must_stop() {
                return Ok(ToolOutcome::Ended(reason));
            }
            let item = ItemId::new();
            let started = self.journal.append(
                turn,
                Some(item),
                Some(outer.started),
                EventKind::BatchMemberStarted {
                    batch: outer.item,
                    index: u8::try_from(index).expect("a batch has at most eight members"),
                    name: name.clone(),
                    args: args.clone(),
                },
            )?;
            let mut member = PendingCall {
                timing: Default::default(),
                user_effect: None,
                user_shell: false,
                item,
                started,
                selected: None,
                args: args.clone(),
                _catalogue_generation: outer._catalogue_generation.clone(),
                capture_authority: outer.capture_authority.clone(),
            };
            let dispatch_started = Instant::now();
            let outcome = self
                .run_effect_tool(policy, policy_snapshot, turn, &mut member, effect)
                .await?;
            if member.timing.execution_ms.is_none() {
                let elapsed =
                    u64::try_from(dispatch_started.elapsed().as_millis()).unwrap_or(u64::MAX);
                member.timing.execution_ms =
                    Some(elapsed.saturating_sub(member.timing.approval_wait_ms));
            }
            self.journal.append(
                turn,
                Some(item),
                Some(started),
                EventKind::ToolCallMeasured {
                    timing: member.timing,
                },
            )?;
            let (status, mut result, hook_call) = match outcome {
                ToolOutcome::Executed {
                    status,
                    result,
                    hook_call,
                } => (status, result, Some(hook_call)),
                ToolOutcome::Answered { ok, result } => {
                    (ExecutionStatus::from_ok(ok), result, None)
                }
                // A member the policy refused at a boundary is that member's
                // failed answer; any other refusal is a decision the turn
                // must act on, exactly as for a lone call.
                ToolOutcome::Refused { denial } if denial.authority() == Authority::Boundary => (
                    ExecutionStatus::Failed,
                    self.tools
                        .masked_result(ToolResult::builtin(denial.to_string())),
                    None,
                ),
                other @ (ToolOutcome::Refused { .. } | ToolOutcome::Unanswerable { .. }) => {
                    let denial = match &other {
                        ToolOutcome::Refused { denial } => refused_tool(denial),
                        ToolOutcome::Unanswerable { pending } => unanswerable_tool(pending),
                        _ => unreachable!("matched above"),
                    };
                    answers[index].status = Status::Error;
                    answers[index].output = denial.action.clone();
                    self.journal.append(
                        turn,
                        Some(item),
                        Some(started),
                        EventKind::ToolCallCompleted {
                            ok: false,
                            result: self
                                .tools
                                .masked_result(ToolResult::builtin(denial.action.clone())),
                        },
                    )?;
                    return Ok(ToolOutcome::BatchStopped {
                        denial: Some(denial),
                        result: ToolResult::builtin(render(&answers)),
                    });
                }
                // The member suspended for input and the question settled in
                // this process (or ended the turn): the member's own item is
                // already complete, so the outer call is answered once from
                // the durable member items. Later members never start.
                other @ (ToolOutcome::Recorded | ToolOutcome::Ended(_)) => {
                    self.settle_suspended_batches(Some(turn))?;
                    return Ok(other);
                }
                // Root readmission happens before dispatch. The turn driver
                // records the outer answer and re-admits; include prior
                // results so the model does not retry the whole batch.
                ToolOutcome::RootReadmission { result } => {
                    answers[index].output = result.model_text();
                    self.journal.append(
                        turn,
                        Some(item),
                        Some(started),
                        EventKind::ToolCallCompleted {
                            ok: false,
                            result: self.tools.masked_result(result),
                        },
                    )?;
                    return Ok(ToolOutcome::RootReadmission {
                        result: ToolResult::builtin(render(&answers)),
                    });
                }
                // The outer call stays unfinished and owned until its member
                // settles; see `settle_suspended_batches`.
                ToolOutcome::QuestionRequired => return Ok(ToolOutcome::QuestionRequired),
                ToolOutcome::BatchStopped { .. } => {
                    unreachable!("a member cannot dispatch a batch")
                }
            };
            let ok = status.ok();
            let waiting_for_user = status == ExecutionStatus::Completed
                && hook_call.is_some()
                && blocked_progress(args, &result);
            self.tools.finish_result(&mut result, self.invocation, item);
            let output = member_output(
                &result,
                if status == ExecutionStatus::Completed {
                    output_fields
                } else {
                    &[]
                },
                self.tools.secret_values(),
            );
            self.journal.append(
                turn,
                Some(item),
                Some(started),
                EventKind::ToolCallCompleted { ok, result },
            )?;
            if let Some(hook_call) = hook_call {
                let lifecycle = if ok {
                    HookLifecycle::PostToolUse
                } else {
                    HookLifecycle::PostToolUseFailure
                };
                let _ = self
                    .dispatch_hook(
                        HookCausality::item(item, turn, started),
                        HookEvent::tool_call(lifecycle, HookSubject::Item { item }, hook_call),
                    )
                    .await;
            }
            answers[index] = Answer {
                tool: name.clone(),
                status: match status {
                    ExecutionStatus::Completed => Status::Ok,
                    ExecutionStatus::TaskStarted => Status::TaskStarted,
                    ExecutionStatus::Failed => Status::Error,
                },
                output,
            };
            if waiting_for_user {
                for later in &mut answers[index + 1..] {
                    later.output =
                        "not run: an earlier member reported that it is waiting for the user"
                            .to_owned();
                }
                return Ok(ToolOutcome::BatchStopped {
                    denial: None,
                    result: ToolResult::builtin(render(&answers)),
                });
            }
            if status != ExecutionStatus::Completed {
                if status == ExecutionStatus::TaskStarted {
                    for later in &mut answers[index + 1..] {
                        later.output = "not run: an earlier member started an MCP task. Call this member directly if still needed; do not restart the task.".to_owned();
                    }
                }
                stopped = true;
                break;
            }
        }
        Ok(ToolOutcome::Answered {
            ok: !stopped,
            result: ToolResult::builtin(render(&answers)),
        })
    }
}

#[cfg(test)]
mod descriptor_tests {
    use super::*;

    // Catches: the published stable-batch schema rejects supported tokenless members.
    #[test]
    fn stable_batch_schema_accepts_tokenless_members() {
        let descriptor = BatchTool::new(vec![], true).unwrap().descriptor();
        let schema = jsonschema::validator_for(&descriptor.parameters).unwrap();
        let input = json!({"calls":[
            {"tool":"small_a","arguments":{}},
            {"tool":"small_b","arguments":{}}
        ]});
        assert!(schema.is_valid(&input));
        assert_eq!(
            descriptor.parameters["properties"]["calls"]["items"]["required"],
            json!(["tool", "arguments"])
        );
    }
}
