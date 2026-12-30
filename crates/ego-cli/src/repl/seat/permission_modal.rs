//! What the permission modal says.
//!
//! Pure text, so the wording can be tested without a terminal. The compact
//! prompt is what an operator needs to decide; everything the policy engine
//! knows about the call sits behind the details key.

use ego_core::config::rule_management::RememberPlan;
use ego_core::permit::analysis::{RiskAssessment, RiskClass, RiskReason};
use ego_core::permit::shell::{ReadOnlyRefusal, read_only_refusal as read_only_refusal_of};
use ego_core::permit::terminal_safe as safe;
use ego_core::permit::{Op, PermissionDecision, PermissionRequest, SessionProcessAction};

/// A command longer than this is cut in the compact prompt so it stays one
/// row on a normal terminal; the details show it whole.
const COMMAND_CAP: usize = 100;

/// The same for the rule list on the `a` row, which also carries the key text.
const RULE_CAP: usize = 60;

/// What, how risky, and the keys. Remembered authority is shown in full,
/// wrapping to the terminal width, before the operator can save it.
pub(super) fn compact_prompt(request: &PermissionRequest, width: usize) -> String {
    let width = width.max(1);
    let mut rows = vec![String::new()];
    let mut prefix = request
        .child_name()
        .map_or_else(String::new, |name| format!("Child {}: ", safe(name)));
    if !prefix.is_empty()
        && request
            .ops()
            .iter()
            .any(|op| matches!(op, Op::Spawn { .. }))
        && crate::render::line::cells(&format!(
            "{prefix}Allow {}?",
            describe_operations(request.ops())
        )) > width
    {
        rows.push(prefix.trim_end().to_owned());
        prefix.clear();
    }
    let mut operations = request
        .ops()
        .iter()
        .map(|op| {
            let description = describe_operation(op);
            let (verb, target) = description.split_once(' ').unwrap_or((&description, ""));
            let room = width.saturating_sub(crate::render::line::cells(&prefix) + verb.len() + 9);
            let target = if matches!(op, Op::Spawn { .. }) {
                crate::render::line::Line::plain(target)
                    .truncate_with_ellipsis(room.max(1))
                    .text()
            } else {
                keep_target(target, room)
            };
            format!("{verb} {target}")
        })
        .collect::<Vec<_>>()
        .join("; ");
    if request.ops().is_empty() {
        operations = safe(request.tool());
    }
    rows.push(format!("{prefix}Allow {operations}?"));
    rows.extend(headline_rows(request, false).into_iter().skip(1));
    rows.extend(disclosure_notice(request));
    rows.push(if let Some(rules) = remembered_rules(request) {
        format!(
            "{}   [a] yes, do not ask again for {}",
            yes_label(request),
            safe(&rules)
        )
    } else {
        yes_label(request)
    });
    rows.push(format!(
        "[n] no, say what to do instead{}   [e] edit   [d] details ",
        keep_blocked_label(request)
    ));
    rows.into_iter()
        .flat_map(|row| {
            if row.is_empty() {
                vec![String::new()]
            } else {
                crate::render::line::Line::plain(row)
                    .wrap(width)
                    .into_iter()
                    .map(|line| line.text())
                    .collect()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Keep the operation target's suffix, measured in display cells, not bytes.
fn keep_target(text: &str, width: usize) -> String {
    use crate::render::line::cells as width_of;
    use unicode_segmentation::UnicodeSegmentation;
    if width_of(text) <= width {
        return text.to_owned();
    }
    let mut kept = Vec::new();
    let mut cells = 1;
    for grapheme in text.graphemes(true).rev() {
        if cells + width_of(grapheme) > width {
            break;
        }
        cells += width_of(grapheme);
        kept.push(grapheme);
    }
    kept.reverse();
    format!("…{}", kept.concat())
}

/// The compact prompt's facts plus everything behind the details key: the
/// reason, the canonical operations, the exact parameters, and what remembering
/// would store and widen.
pub(super) fn details_prompt(
    request: &PermissionRequest,
    capabilities: crate::render::Capabilities,
) -> String {
    let mut rows = headline_rows(request, true);
    rows.push(format!("Tool: {}", safe(request.tool())));
    rows.push(format!("Reason: {}", safe(&request.why().to_string())));
    let operations = request
        .ops()
        .iter()
        .map(|op| match op {
            Op::Write { path, change } => format!(
                "- write {}\n{}",
                serde_json::to_string(&path.to_string()).expect("a path serializes"),
                crate::render::permission_diff::render(change, capabilities)
            ),
            _ => PermissionRequest::new(request.tool(), vec![op.clone()], request.why().clone())
                .to_string()
                .lines()
                .skip(1)
                .collect::<Vec<_>>()
                .join("\n"),
        })
        .collect::<Vec<_>>()
        .join("\n");
    if !operations.is_empty() {
        rows.push(format!("Operations:\n{operations}"));
    }
    if let Some(presentation) = request.presentation() {
        let mut parameters = presentation.parameters().clone();
        if request
            .ops()
            .iter()
            .any(|op| matches!(op, Op::Write { .. }))
            && matches!(request.tool(), "edit" | "write")
            && let Some(fields) = parameters.as_object_mut()
        {
            for name in ["old_string", "new_string", "contents"] {
                if let Some(value) = fields.get_mut(name) {
                    *value = serde_json::Value::String("[shown in bounded diff]".into());
                }
            }
        }
        if request.tool() == "write" {
            redact_write_contents(&mut parameters);
        }
        rows.push(format!(
            "Parameters:\n{}",
            serde_json::to_string_pretty(&parameters).expect("JSON parameters always serialize")
        ));
        match presentation.suggested_remember_plan() {
            Ok(plan) => {
                rows.push("Remembering would add:".into());
                rows.extend(
                    plan.candidate_rows()
                        .map(|(operation, rule)| format!("- operation {operation}: {rule}")),
                );
                for (operation, dimension) in plan.omission_rows() {
                    rows.push(format!(
                        "- widening for operation {operation}: omits {dimension:?}"
                    ));
                }
                rows.extend(disclosure_notice(request));
            }
            Err(error) => rows.push(format!("Remembering is unavailable: {error}")),
        }
    }
    rows.extend(key_rows(request, false));
    rows.join("\n")
}

fn redact_write_contents(parameters: &mut serde_json::Value) {
    if let Some(files) = parameters
        .get_mut("files")
        .and_then(serde_json::Value::as_array_mut)
    {
        for file in files {
            if let Some(contents) = file.get_mut("contents") {
                *contents = serde_json::Value::String("[shown in bounded diff]".into());
            }
        }
    }
}

/// The one row a settled approval leaves in the transcript: what was asked,
/// how it was answered, and the answer's own notice (a remembered rule, an
/// interruption), if any.
pub(super) fn settled_receipt(
    request: &PermissionRequest,
    decision: &PermissionDecision,
    notice: Option<&str>,
) -> String {
    let mut call = if request.ops().is_empty() {
        safe(request.tool())
    } else {
        truncate(&describe_operations(request.ops()), COMMAND_CAP)
    };
    if let Some(name) = request.child_name() {
        call = format!("child {}: {call}", safe(name));
    }
    let mut row = match decision {
        PermissionDecision::Allow | PermissionDecision::AllowOnce => format!("Allowed {call}"),
        PermissionDecision::AllowAlways => format!("Allowed {call} and kept it for this workspace"),
        PermissionDecision::Amend { .. } => format!("Edited {call}"),
        PermissionDecision::Deny => format!("Denied {call}"),
        PermissionDecision::DenyAlways => format!("Denied {call} and kept it blocked"),
        PermissionDecision::DenyWithInstruction { instruction } => {
            format!("Denied {call}; instead: {}", safe(instruction))
        }
    };
    if let Some(notice) = notice {
        row.push_str(" · ");
        row.push_str(&safe(notice));
    }
    row
}

fn headline_rows(request: &PermissionRequest, details: bool) -> Vec<String> {
    let mut rows = vec![format!(
        "Allow {}?",
        truncate(&describe_operations(request.ops()), COMMAND_CAP)
    )];
    if let Some(name) = request.child_name() {
        rows[0] = format!("Child {}: {}", safe(name), rows[0]);
    }
    if let Some(presentation) = request.presentation() {
        let mut risk = risk_words(presentation.risk());
        if let Some(reason) = read_only_refusal(request.ops()) {
            risk.push_str("; not read-only: ");
            risk.push_str(reason);
        }
        rows.push(risk);
        if let Some(reason) = presentation.judge_reason() {
            push_judge_reason(&mut rows, reason, details);
        }
    }
    rows
}

fn push_judge_reason(rows: &mut Vec<String>, reason: &str, details: bool) {
    let full = safe(reason);
    let summary = truncate(&full, COMMAND_CAP);
    rows.push(format!("Judge: {summary}"));
    if details && summary != full {
        rows.push(format!("Judge reason: {full}"));
    }
}

/// Why the shell read-only proof refuses a program this call runs, in plain
/// words. The risk class stays what the policy engine assessed.
fn read_only_refusal(ops: &[Op]) -> Option<&'static str> {
    ops.iter().find_map(|op| {
        let Op::Spawn { spec } = op else {
            return None;
        };
        let argv: Vec<_> = spec
            .argv()
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        Some(match read_only_refusal_of(&argv)? {
            ReadOnlyRefusal::RepositoryHelpers => "git may run repository-configured commands",
            ReadOnlyRefusal::ImplicitSearch => "the command does not name every file it searches",
        })
    })
}

/// `[k]` keeps what the request names refused, when a deny rule can name it.
fn keep_blocked_label(request: &PermissionRequest) -> &'static str {
    if request.keep_blocked_plan().is_some() {
        "   [k] keep blocked"
    } else {
        ""
    }
}

/// `[y]` approves an MCP tool call for every later call of that tool in this session,
/// whatever its arguments, and a native fetch for every later fetch from that host;
/// the prompt must say so.
fn yes_label(request: &PermissionRequest) -> String {
    let base = yes_label_for_tools(request);
    match request.generalized_plan() {
        Some(plan) => {
            let rules = plan
                .candidates
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "{base}   [g] yes, always for the whole family: {}",
                safe(&rules)
            )
        }
        None => base,
    }
}

fn yes_label_for_tools(request: &PermissionRequest) -> String {
    let mut tools: Vec<String> = Vec::new();
    for op in request.ops() {
        if let Op::Opaque { tool, .. } = op {
            let tool = safe(&tool.to_string());
            if !tools.contains(&tool) {
                tools.push(tool);
            }
        }
    }
    if let ([Op::Connect { target, .. }], true) = (request.ops(), request.tool() == "web_fetch") {
        return format!(
            "[y] yes, and every later fetch from {} this session",
            safe(&target.to_string())
        );
    }
    if tools.is_empty() {
        "[y] yes".to_owned()
    } else {
        format!(
            "[y] yes, and every later call of {} this session",
            tools.join(", ")
        )
    }
}

fn key_rows(request: &PermissionRequest, with_details: bool) -> Vec<String> {
    let mut yes = yes_label(request);
    if let Some(rules) = remembered_rules(request) {
        yes.push_str(&format!(
            "   [a] yes, do not ask again for {}",
            truncate(&rules, RULE_CAP)
        ));
    }
    let mut no = format!(
        "[n] no, say what to do instead{}   [e] edit",
        keep_blocked_label(request)
    );
    if with_details {
        no.push_str("   [d] details");
    }
    // The trailing space is where the cursor sits.
    no.push(' ');
    vec![yes, no]
}

/// The warning that `a` would grant value disclosure for a credential file.
fn disclosure_notice(request: &PermissionRequest) -> Option<String> {
    let plan = request.presentation()?.suggested_remember_plan().ok()?;
    plan.discloses_values()
        .then(|| format!("Warning: {}", RememberPlan::DISCLOSURE_NOTICE))
}

/// The rules `a` would store, in the words the rule store prints them.
fn remembered_rules(request: &PermissionRequest) -> Option<String> {
    if let Some(grant) = request.persistable_sandbox_grant() {
        return Some(format!("root {grant}; confirmation follows"));
    }
    let plan = request.presentation()?.suggested_remember_plan().ok()?;
    Some(
        plan.candidates
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
    )
}

fn describe_operations(ops: &[Op]) -> String {
    ops.iter()
        .map(describe_operation)
        .collect::<Vec<_>>()
        .join("; ")
}

fn describe_operation(op: &Op) -> String {
    match op {
        Op::Read { path } => format!("read {}", safe(&path.to_string())),
        Op::List { root, .. } => format!("list {}", safe(&root.to_string())),
        Op::Search { root, query } => {
            format!("search {} for {}", safe(&root.to_string()), safe(query))
        }
        Op::Write { path, .. } => format!("write {}", safe(&path.to_string())),
        Op::Spawn { spec } => format!("run {}", spec.display_command()),
        Op::ReadEvidence { .. } => "read saved tool output".to_owned(),
        Op::SessionProcess { id, action } => {
            let verb = match action {
                SessionProcessAction::Inspect => "inspect",
                SessionProcessAction::Cancel => "cancel",
            };
            format!("{verb} session process {id}")
        }
        Op::Opaque { tool, .. } => format!("call {}", safe(&tool.to_string())),
        Op::Connect { target, .. } | Op::ProtocolConnect { target } => {
            format!("connect to {}", safe(&target.to_string()))
        }
        Op::SecretEgress { authority } => {
            format!("send secrets to {}", safe(&authority.target().to_string()))
        }
    }
}

/// One row, in plain words. The class word differs per class so two
/// classifications never read alike; the reasons say what the engine saw.
fn risk_words(risk: &RiskAssessment) -> String {
    let class = match risk.class {
        RiskClass::Low => "low",
        RiskClass::Bounded => "limited",
        RiskClass::Unknown => "unknown",
        RiskClass::High => "high",
    };
    let reasons = risk
        .reasons
        .iter()
        .map(|reason| match reason {
            RiskReason::ReadOnly => "only reads",
            RiskReason::SessionProcessControl => "controls a session process",
            RiskReason::ScopedWrite => "changes files",
            RiskReason::WorkspaceWrite => "changes files in the workspace",
            RiskReason::OutsideWorkspaceWrite => "changes files outside the workspace",
            RiskReason::ProcessEffectsUnknown => "runs a program",
            RiskReason::IdentityIncomplete => "program not fully identified",
            RiskReason::DynamicCode => "runs code from its arguments",
            RiskReason::ForeignEffectsUnknown => "calls an outside tool",
            RiskReason::NetworkEffectsUnknown => "uses the network",
            RiskReason::SecretRelease => "sends a secret",
            RiskReason::OwnerAdministration => "changes ego's own permissions or configuration",
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("Risk: {class} - {reasons}")
}

fn truncate(text: &str, cap: usize) -> String {
    crate::render::Line::plain(text)
        .truncate_with_ellipsis(cap)
        .text()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Catches: a target made of zero-width clusters passes the modal's width
    // check while the renderer draws one cell for each of them.
    #[test]
    fn keep_target_agrees_with_the_renderer_on_dangling_joiners() {
        let target = format!("{}x", "\u{200d}".repeat(40));
        assert!(crate::render::line::cells(&keep_target(&target, 8)) <= 8);
    }

    // Catches: rendered parameters disclose nested whole-file contents when the
    // details renderer forgets to redact them after policy presentation.
    #[tokio::test]
    async fn write_parameters_redact_each_files_contents() {
        use ego_core::budget::{BudgetGate, SharedBudgetGate};
        use ego_core::config::{Mode, ModelRef, Ruleset};
        use ego_core::cost::CurrencyCode;
        use ego_core::event::id::{ItemId, SessionId};
        use ego_core::event::time::Clock;
        use ego_core::evidence::{EvidenceAdmissionService, RunInvocationId};
        use ego_core::generation_model_source::{
            GenerationModelError, GenerationModelRequest, GenerationModelSource, GenerationProfile,
        };
        use ego_core::generator::capabilities::*;
        use ego_core::generator::fake::FakeGenerator;
        use ego_core::generator::port::AiEvent;
        use ego_core::generator::types::{StopReason, ThinkingLevel};
        use ego_core::permit::{
            CanonPath, DuplexHandle, DuplexSpawner, HttpRequest, HumanApprover, OneHop,
            ProcessError, ProcessExecutor, ResolvedConnect, Resolver, SpawnSpec, ToolResult,
            TransportError, TransportFailure, Typed,
        };
        use ego_core::sink::CollectingSink;
        use ego_core::state::SessionState;
        use ego_core::turn::{
            CancelToken, GenerationRuntime, RetryPause, Session, ToolEffectPorts, Tools,
            TurnConfig, TurnLoop,
        };
        use ego_tools::store::{JsonlStore, LeaseInputs, OsIo, SessionEvidenceStore};
        use futures::future::BoxFuture;
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        #[derive(Debug, Default)]
        struct Capture(Mutex<Option<PermissionRequest>>);
        impl HumanApprover for Capture {
            fn decide<'a>(
                &'a self,
                _: ItemId,
                request: &'a PermissionRequest,
            ) -> BoxFuture<'a, PermissionDecision> {
                *self.0.lock().unwrap() = Some(request.clone());
                Box::pin(async { PermissionDecision::Deny })
            }
        }
        struct Source(Arc<FakeGenerator>);
        impl GenerationModelSource for Source {
            fn resolve<'a>(
                &'a self,
                _: GenerationModelRequest,
            ) -> BoxFuture<'a, Result<GenerationProfile, GenerationModelError>> {
                Box::pin(async move {
                    Ok(GenerationProfile {
                        output_limit: None,
                        identity: ModelRef("test/model".into()),
                        request_model: "model".into(),
                        thinking: ThinkingLevel::Off,
                        generator: self.0.clone(),
                        capabilities: ModelCapabilities {
                            schema_version: ModelCapabilities::SCHEMA_VERSION,
                            audio_input: AudioInputSupport::Unknown,
                            image_input: ImageInputSupport::Unknown,
                            max_context_tokens: Some(8192),
                            max_output_tokens: Some(128),
                            max_tools: Some(8),
                            supports_parallel_tool_calls: false,
                            supports_thinking_block_binding: false,
                            reasoning_carryover: ReasoningCarryover::Unsupported,
                            reasoning_efforts: ReasoningEffortSupport::Any,
                            reasoning_state_dialect: None,
                            cancel: CancelSemantics::Cooperative,
                            cache: CacheRetention::Short,
                            transport: Transport::Sse,
                            default_reasoning_effort: None,
                        },
                        metering: ego_ai::catalogue::unmetered(),
                        pricing_unavailable: None,
                        rates: None,
                    })
                })
            }
        }
        struct Unused;
        impl ProcessExecutor for Unused {
            fn execute<'a>(
                &'a self,
                _: &'a SpawnSpec,
            ) -> BoxFuture<'a, Result<ToolResult, ProcessError>> {
                Box::pin(async { Err(ProcessError::Invariant("unused".into())) })
            }
        }
        impl Resolver for Unused {
            fn resolve(
                &self,
                _: ego_core::permit::NetworkTarget,
                _: Instant,
            ) -> BoxFuture<'static, Result<ego_core::permit::DnsResolution, TransportError>>
            {
                Box::pin(async {
                    Err(TransportError::definitely_unsent(TransportFailure::Offline))
                })
            }
        }
        impl OneHop for Unused {
            fn begin_call(&self) -> Instant {
                Instant::now() + Duration::from_secs(60)
            }
            fn execute(
                &self,
                _: ResolvedConnect,
                _: HttpRequest,
                _: Instant,
            ) -> BoxFuture<'static, Result<ego_core::permit::OneHopResponse, TransportError>>
            {
                Box::pin(async {
                    Err(TransportError::definitely_unsent(TransportFailure::Offline))
                })
            }
        }
        impl DuplexSpawner for Unused {
            fn spawn(
                &self,
                _: SpawnSpec,
            ) -> BoxFuture<'static, Result<DuplexHandle, TransportError>> {
                Box::pin(async {
                    Err(TransportError::definitely_unsent(TransportFailure::Offline))
                })
            }
        }
        impl RetryPause for Unused {
            fn pause(&self, _: Duration) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
        }

        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let first = (0..50)
            .map(|i| format!("first-line-{i:02}\n"))
            .collect::<String>();
        let second = (0..50)
            .map(|i| format!("second-line-{i:02}\n"))
            .collect::<String>();
        let args = serde_json::json!({"files": [
            {"path": "first.txt", "contents": first},
            {"path": "second.txt", "contents": second}
        ]});
        let generator = Arc::new(FakeGenerator::new([
            vec![
                AiEvent::ToolCall {
                    call_id: "call-1".into(),
                    name: "write".into(),
                    args: args.to_string(),
                },
                AiEvent::Stop(StopReason::ToolUse),
            ],
            vec![AiEvent::Stop(StopReason::Stop)],
        ]));
        let store = JsonlStore::new(root.path().join("sessions"), &workspace, Box::new(OsIo));
        let clock = ego_tools::clock::SystemClock;
        let id = SessionId::new();
        let opened = store
            .open_writer(
                &id,
                LeaseInputs {
                    pid: std::process::id(),
                    now: clock.now(),
                    stale_after: Duration::from_secs(60),
                    is_alive: &|_| true,
                },
            )
            .unwrap();
        let evidence = SessionEvidenceStore::open(root.path(), id, 1024 * 1024).unwrap();
        let sink = CollectingSink::new();
        let human = Arc::new(Capture::default());
        let cwd = CanonPath::new(workspace.canonicalize().unwrap());
        let policy = crate::repl::policy_controls::CliGenerationPolicySource::new(
            crate::repl::policy_controls::GenerationPolicySelection::new(
                Mode::Default,
                Ruleset::default(),
            ),
            cwd.clone(),
            Some(human.clone()),
        );
        let admission = Arc::new(EvidenceAdmissionService::new());
        let invocation = RunInvocationId::new();
        admission
            .admit_run_context(
                &opened.writer,
                ego_core::evidence::RunContextEvidence::new(
                    id,
                    invocation,
                    ego_core::run::RunId::new(id, invocation.uuid()),
                    Default::default(),
                ),
            )
            .unwrap();
        let registry: Vec<Arc<dyn ego_core::permit::Tool>> =
            vec![Arc::new(Typed(ego_tools::tools::WriteTool))];
        let effects = ToolEffectPorts::new(
            &ego_tools::fs::OsFs,
            &Unused,
            &evidence,
            Arc::new(Unused),
            Arc::new(Unused),
            Arc::new(Unused),
        );
        let mut turn = TurnLoop::new(
            Session {
                id,
                state: SessionState::default(),
                store: &opened.writer,
                evidence: &opened.writer,
                clock: &clock,
                sink: &sink,
                cancel: CancelToken::new(),
            },
            GenerationRuntime {
                policy_source: Arc::new(policy),
                source: Arc::new(Source(generator)),
                gate: SharedBudgetGate::new(BudgetGate::unlimited(
                    CurrencyCode::new("USD").unwrap(),
                )),
                config: TurnConfig {
                    cache: Some(CacheRetention::Short),
                    system: None,
                    identity: None,
                    token_ceiling: None,
                    retry: 0,
                    fallbacks: vec![],
                },
                admission,
                invocation,
                retry_pause: Arc::new(Unused),
            },
            Tools::new(&registry, effects, cwd),
        )
        .unwrap();
        let outcome = turn.run("write the files").await.unwrap();
        let request = human.0.lock().unwrap().take().unwrap_or_else(|| {
            panic!(
                "real policy requested approval: {outcome:?}; events: {:?}",
                sink.events()
            )
        });
        assert!(request.presentation().is_some());
        let rendered = details_prompt(&request, crate::render::Capabilities::plain());
        let (_, rest) = rendered.split_once("Operations:\n").expect("operations");
        let (operations, parameters) = rest.split_once("Parameters:\n").expect("parameters");
        for (path, prefix) in [("first.txt", "first"), ("second.txt", "second")] {
            assert!(operations.contains(path), "{operations}");
            assert!(parameters.contains(path), "{parameters}");
            assert!(
                operations.contains(&format!("+{prefix}-line-00")),
                "{operations}"
            );
            assert!(
                !operations.contains(&format!("{prefix}-line-49")),
                "{operations}"
            );
            assert!(
                !parameters.contains(&format!("{prefix}-line-00")),
                "{parameters}"
            );
            assert!(
                !parameters.contains(&format!("{prefix}-line-49")),
                "{parameters}"
            );
        }
        assert_eq!(parameters.matches("[shown in bounded diff]").count(), 2);
        assert_eq!(operations.matches("diff lines omitted").count(), 2);
    }

    // Catches: fixed character limits hide the target and wrap decision keys.
    #[cfg(unix)]
    #[test]
    fn rendered_permission_retains_target_at_80_columns() {
        use ego_core::permit::{CanonPath, Change, Escalation, OpName};
        use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
        use std::io::Read;
        for target in ["review-example.txt", "界面-example.txt"] {
            let path = CanonPath::new(format!(
                "/workspace/{}/{target}",
                "long-directory/".repeat(12)
            ));
            let request = PermissionRequest::new(
                "write",
                vec![Op::Write {
                    path: path.clone(),
                    change: Change::Whole(b"hello".to_vec()),
                }],
                Escalation::NoRuleCovers {
                    op: OpName::Write,
                    path: path.clone(),
                },
            );
            for width in [80, 120, 200] {
                let prompt = compact_prompt(&request, width);
                let pair = NativePtySystem::default()
                    .openpty(PtySize {
                        rows: 24,
                        cols: width as u16,
                        pixel_width: 0,
                        pixel_height: 0,
                    })
                    .unwrap();
                let mut command = CommandBuilder::new("/bin/sh");
                command.args(["-c", "printf '%s' \"$1\"", "permission-capture", &prompt]);
                let mut child = pair.slave.spawn_command(command).unwrap();
                drop(pair.slave);
                let mut bytes = Vec::new();
                let mut reader = pair.master.try_clone_reader().unwrap();
                let mut buffer = [0; 4096];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => bytes.extend_from_slice(&buffer[..n]),
                        Err(error) if error.raw_os_error() == Some(5) => break,
                        Err(error) => panic!("PTY read: {error}"),
                    }
                }
                assert!(child.wait().unwrap().success());
                let mut terminal = vt100::Parser::new(24, width as u16, 0);
                terminal.process(&bytes);
                let grid = terminal.screen().contents();
                assert!(
                    grid.lines().any(|row| row.starts_with("Allow write ")
                        && row.ends_with(&format!("{target}?"))),
                    "{width}: {grid}"
                );
                for key in ["[y]", "[n]", "[e]", "[d]"] {
                    assert!(grid.contains(key), "{grid}");
                }
                assert!(
                    prompt
                        .lines()
                        .all(|row| unicode_width::UnicodeWidthStr::width(row) <= width)
                );
                let detail = details_prompt(&request, crate::render::Capabilities::plain());
                assert!(detail.contains(&path.to_string()));
                println!("permission width={width} grid={grid:?}");
            }
        }
    }

    // Catches: long exec arguments hide the executable or alter the settled decision.
    #[test]
    fn permission_width_preserves_exec_and_settled_decisions() {
        use ego_core::config::Mode;
        use ego_core::permit::{CanonPath, EnvPolicy, Escalation, OpName, SpawnSpec};
        let argument = "long argument ".repeat(40);
        let spec = SpawnSpec::new(
            vec!["/bin/echo".into(), argument.clone().into()],
            None,
            None,
            EnvPolicy::Inherited,
        )
        .unwrap();
        let request = PermissionRequest::new(
            "exec",
            vec![Op::Spawn { spec }],
            Escalation::ModeAsks {
                mode: Mode::Default,
                op: OpName::Spawn,
                path: CanonPath::new("/workspace"),
            },
        );
        for width in [80, 120, 200] {
            let prompt = compact_prompt(&request, width);
            assert!(prompt.contains("Allow run /bin/echo"), "{prompt}");
            for key in ["[y]", "[n]", "[e]", "[d]"] {
                assert!(prompt.contains(key));
            }
            assert!(
                prompt
                    .lines()
                    .all(|line| unicode_width::UnicodeWidthStr::width(line) <= width)
            );
        }
        let details = details_prompt(&request, crate::render::Capabilities::plain());
        assert!(details.contains(&argument));
        assert!(
            settled_receipt(&request, &PermissionDecision::Allow, None)
                .starts_with("Allowed run /bin/echo")
        );
        assert!(
            settled_receipt(&request, &PermissionDecision::Deny, None)
                .starts_with("Denied run /bin/echo")
        );
    }

    // Catches: the settled receipt clips a Unicode path by scalar count instead of display cells.
    #[test]
    fn permission_receipt_bounds_paths_in_display_cells() {
        use ego_core::permit::{CanonPath, Change, Escalation, OpName};

        let accented = "e\u{301}".repeat(55);
        for (name, shown) in [
            ("a".repeat(84), format!("{}…", "a".repeat(82))),
            ("界".repeat(50), format!("{}…", "界".repeat(41))),
            (accented.clone(), accented),
        ] {
            let path = CanonPath::new(format!("/workspace/{name}"));
            let request = PermissionRequest::new(
                "write",
                vec![Op::Write {
                    path: path.clone(),
                    change: Change::Whole(b"hello".to_vec()),
                }],
                Escalation::NoRuleCovers {
                    op: OpName::Write,
                    path,
                },
            );
            assert_eq!(
                settled_receipt(&request, &PermissionDecision::Allow, None),
                format!("Allowed write /workspace/{shown}")
            );
        }
    }

    fn risk(class: RiskClass, reasons: Vec<RiskReason>) -> RiskAssessment {
        RiskAssessment { class, reasons }
    }

    // Catches: an external write retaining the misleading workspace wording.
    #[test]
    fn outside_workspace_write_risk_names_the_location() {
        assert_eq!(
            risk_words(&risk(
                RiskClass::Bounded,
                vec![RiskReason::OutsideWorkspaceWrite]
            )),
            "Risk: limited - changes files outside the workspace"
        );
        assert_eq!(
            risk_words(&risk(RiskClass::Bounded, vec![RiskReason::ScopedWrite])),
            "Risk: limited - changes files"
        );
    }

    /// Catches the classifications collapsing into one message, and Rust
    /// variant names leaking into the words.
    #[test]
    fn bounded_and_unknown_risk_read_differently_in_plain_words() {
        let bounded = risk_words(&risk(RiskClass::Bounded, vec![RiskReason::WorkspaceWrite]));
        let unknown = risk_words(&risk(
            RiskClass::Unknown,
            vec![RiskReason::ProcessEffectsUnknown, RiskReason::DynamicCode],
        ));
        assert_eq!(bounded, "Risk: limited - changes files in the workspace");
        assert_eq!(
            unknown,
            "Risk: unknown - runs a program, runs code from its arguments"
        );
        for words in [&bounded, &unknown] {
            assert!(
                !words.contains("Effects") && !words.contains("Scoped"),
                "{words}"
            );
        }
    }

    /// Catches detached process controls losing their target or presenting
    /// cancellation as a read-only operation in the permission modal.
    #[test]
    fn session_process_controls_show_the_action_target_in_the_rendered_prompt() {
        use ego_core::config::Mode;
        use ego_core::permit::{CanonPath, Escalation, OpName};
        let id = ego_core::event::id::DetachedExecId::new();
        for (action, verb) in [
            (SessionProcessAction::Inspect, "inspect"),
            (SessionProcessAction::Cancel, "cancel"),
        ] {
            let request = PermissionRequest::new(
                "exec_control",
                vec![Op::SessionProcess { id, action }],
                Escalation::ModeAsks {
                    mode: Mode::Default,
                    op: OpName::SessionProcess,
                    path: CanonPath::new("/workspace"),
                },
            );
            let rendered = compact_prompt(&request, 120);
            assert!(
                rendered.contains(&format!("Allow {verb} session process {id}?")),
                "{rendered}"
            );
            assert!(rendered.contains("[y] yes"), "{rendered}");
            assert!(rendered.contains("[n] no"), "{rendered}");
        }
    }

    // Catches: bidi argv reorders the approval prompt and tool row visually.
    #[test]
    fn bidi_argv_is_escaped_in_real_permission_prompt_and_tool_row() {
        use ego_core::config::Mode;
        use ego_core::permit::{CanonPath, EnvPolicy, Escalation, OpName, SpawnSpec};
        let hostile = "a\u{202e}txt";
        let spec = SpawnSpec::new(
            vec!["/bin/echo".into(), hostile.into()],
            None,
            None,
            EnvPolicy::Inherited,
        )
        .unwrap();
        let request = PermissionRequest::new(
            "exec",
            vec![Op::Spawn { spec }],
            Escalation::ModeAsks {
                mode: Mode::Default,
                op: OpName::Spawn,
                path: CanonPath::new("/workspace"),
            },
        );
        let prompt = compact_prompt(&request, 120);
        let args = serde_json::json!({"argv": ["/bin/echo", hostile]}).to_string();
        let tool = crate::render::tool_row::record(
            &crate::render::tool_row::Finished {
                name: "exec",
                args: &args,
                ok: true,
                result: hostile,
                result_blocks: None,
                timing: None,
                before_image: None,
            },
            crate::render::Capabilities::plain(),
        );
        for text in [&prompt, &tool.rows, &tool.detail] {
            assert!(text.contains("\\u{202e}"), "unescaped bidi: {text:?}");
            assert!(!text.contains('\u{202e}'), "active bidi: {text:?}");
        }
    }

    /// Catches a command shown differently from the one that would run: an
    /// argument with a space or a quote must read back as one argument.
    #[test]
    fn shell_words_quote_what_a_shell_would_split() {
        use ego_core::permit::shell_word;

        assert_eq!(shell_word("print"), "print");
        assert_eq!(shell_word("print(1); x"), "'print(1); x'");
        assert_eq!(shell_word("it's"), r"'it'\''s'");
        assert_eq!(shell_word(""), "''");
    }

    /// Catches a control character in a command repainting the modal.
    #[test]
    fn controls_are_shown_and_never_sent() {
        assert_eq!(safe("a\u{1b}[2Jb\n"), "a\\u{1b}[2Jb\\n");
        assert_eq!(truncate(&"x".repeat(120), 100).chars().count(), 100);
        assert_eq!(truncate("short", 100), "short");
    }
}

#[cfg(test)]
mod permission_modal_diff_tests {
    use super::*;
    use crate::render::caps::{Capabilities, Terminal};
    use ego_core::permit::{CanonPath, Change, Escalation, Op, OpName};

    fn request(change: Change) -> PermissionRequest {
        let path = CanonPath::new("/workspace/new.py");
        PermissionRequest::new(
            "edit",
            vec![Op::Write {
                path: path.clone(),
                change,
            }],
            Escalation::NoRuleCovers {
                op: OpName::Write,
                path,
            },
        )
    }

    #[test]
    fn clipped_judge_reason_is_shown_in_full_in_details() {
        // Both would fit by raw character count, but not once rendered.
        for (reason, shown) in [
            ("界".repeat(51), "界".repeat(51)),
            ("\n".repeat(51), "\\n".repeat(51)),
        ] {
            let mut rows = Vec::new();
            push_judge_reason(&mut rows, &reason, false);
            assert_eq!(rows.len(), 1);
            assert!(rows[0].ends_with('…'));

            rows.clear();
            push_judge_reason(&mut rows, &reason, true);
            assert_eq!(rows.last().unwrap(), &format!("Judge reason: {shown}"));
        }

        let mut rows = Vec::new();
        push_judge_reason(&mut rows, &"界".repeat(50), true);
        assert_eq!(rows, [format!("Judge: {}", "界".repeat(50))]);
    }

    // Catches: renamed paid POST tools promise host-wide GET session consent.
    #[test]
    fn web_permission_prompt_only_promises_repeated_fetch_consent_for_native_fetch() {
        use ego_core::permit::{HttpRequest, HttpRoute, HttpScheme, NetworkTarget, PreparedCall};
        for (tool, method, remembers_host) in [
            ("web_fetch", "GET", true),
            ("web_search_external", "POST", false),
            ("image_gen", "POST", false),
        ] {
            let route = HttpRoute::new(
                HttpScheme::Https,
                NetworkTarget::new("api.example.com", 443).unwrap(),
            )
            .unwrap();
            let call = PreparedCall::web_http(
                tool,
                route,
                HttpRequest::new(method, "/request", Vec::new(), Vec::new()).unwrap(),
            );
            let request = PermissionRequest::new(
                tool,
                call.ops().to_vec(),
                Escalation::NoRuleCovers {
                    op: OpName::Connect,
                    path: CanonPath::new("/"),
                },
            );
            let prompt = compact_prompt(&request, 160);
            assert_eq!(
                prompt.contains("every later fetch from api.example.com:443"),
                remembers_host,
                "{tool}: {prompt}"
            );
            assert!(prompt.contains("[y] yes"), "{tool}: {prompt}");
        }
    }

    /// Story 957-0130. Catches: `[y]` silently approving every later call of an MCP
    /// tool while the prompt says only "yes".
    #[test]
    fn mcp_tool_prompt_says_yes_covers_the_tool_for_the_session() {
        use ego_core::permit::{ForeignToolId, ForeignTransportTarget, InvocationDigest};
        let request = PermissionRequest::new(
            "mcp",
            vec![Op::Opaque {
                tool: ForeignToolId::new("srv", "write").unwrap(),
                params_digest: InvocationDigest::from_bytes(b"args"),
                transport: ForeignTransportTarget::stdio("srv").unwrap(),
            }],
            Escalation::NoRuleCovers {
                op: OpName::Opaque,
                path: CanonPath::new("/workspace"),
            },
        );
        let prompt = compact_prompt(&request, 120);
        assert!(
            prompt.contains("[y] yes, and every later call of srv/write this session"),
            "{prompt}"
        );
        let plain = compact_prompt(&request_of_write(), 120);
        assert!(
            plain.contains("[y] yes") && !plain.contains("every later call"),
            "{plain}"
        );
    }

    fn request_of_write() -> PermissionRequest {
        request(Change::Whole(b"x".to_vec()))
    }

    #[test]
    fn permission_modal_edit_diff_catches_escaped_string_dump() {
        let request = request(Change::Replace {
            replace_all: false,
            chunks: vec![ego_core::permit::ReplaceChunk {
                old_string: "def subtract(a, b):\n    return a - b\n".into(),
                new_string: "def subtract(a, b):\n    return b - a\n".into(),
            }],
        });
        let out = details_prompt(&request, Capabilities::plain());
        assert!(
            out.contains(
                "@@ -1,2 +1,2 @@\n def subtract(a, b):\n-    return a - b\n+    return b - a"
            ),
            "{out}"
        );
        assert!(!out.contains(r"\n"), "{out}");
        assert!(out.contains("fragment"));
        assert!(out.ends_with("[n] no, say what to do instead   [e] edit "));
        let compact = compact_prompt(&request, 120);
        assert!(!compact.contains("@@"));
        assert!(!compact.contains("return a - b"));
        assert!(compact.lines().count() <= 5);
    }

    #[test]
    fn permission_modal_colour_catches_escapes_in_plain_output() {
        let request = request(Change::Replace {
            replace_all: false,
            chunks: vec![ego_core::permit::ReplaceChunk {
                old_string: "old\n".into(),
                new_string: "new\n".into(),
            }],
        });
        for (tty, no_color, term, flag, coloured) in [
            (true, None, "xterm-256color", false, true),
            (false, None, "xterm-256color", false, false),
            (true, Some("1"), "xterm-256color", false, false),
            (true, Some("0"), "xterm-256color", false, false),
            (true, None, "dumb", false, false),
            (true, None, "xterm-256color", true, false),
        ] {
            let caps = Capabilities::of(&Terminal {
                stdout_is_terminal: tty,
                no_color,
                term: Some(term),
                flag_no_color: flag,
                ..Terminal::default()
            });
            let out = details_prompt(&request, caps);
            assert_eq!(
                out.contains("\x1b["),
                coloured,
                "{tty} {no_color:?} {term} {flag}: {out:?}"
            );
        }
    }

    #[test]
    fn permission_modal_write_diff_catches_missing_additions_and_unbounded_output() {
        let out = details_prompt(
            &request(Change::Whole(b"first\nsecond\n".to_vec())),
            Capabilities::plain(),
        );
        assert!(out.contains("@@ -0,0 +1,2 @@\n+first\n+second"), "{out}");
        assert!(out.contains("previous content is not read"));
        let content = (0..100).map(|n| format!("line {n}\n")).collect::<String>();
        let out = details_prompt(
            &request(Change::Whole(content.into_bytes())),
            Capabilities::plain(),
        );
        // A unified diff has two headers, one hunk header and 100 addition rows.
        assert!(out.contains("[73 diff lines omitted]"), "{out}");
        assert!(!out.contains("+line 99"));
        assert!(out.lines().count() < 45, "{out}");
    }

    #[test]
    fn permission_modal_diff_catches_terminal_controls_and_overwide_lines() {
        let out = details_prompt(
            &request(Change::Whole(
                format!("\x1b[2J{}\n", "界".repeat(1000)).into_bytes(),
            )),
            Capabilities::plain(),
        );
        assert!(!out.contains('\x1b'));
        assert!(out.contains('�'));
        assert!(out.len() < 2000);
    }
}

#[cfg(test)]
mod sandbox_grant_tests {
    use super::*;
    // Catches: a sandbox question renders as "Allow ?", hides its path/no-replay warning,
    // or offers a persisted permission rule instead of session-only authority.
    #[test]
    fn sandbox_prompt_names_session_path_and_no_replay_without_remembering() {
        let grant = ego_core::permit::SandboxGrant::new(
            ego_core::permit::CanonPath::new("/outside/input"),
            ego_core::permit::SandboxAccess::Read,
        );
        let request = PermissionRequest::sandbox_grant(&grant, "/bin/cat /outside/input");
        let prompt = compact_prompt(&request, 160);
        for text in [
            "read /outside/input",
            "for this session",
            "No command will be retried",
            "/bin/cat",
            "[y] yes",
        ] {
            assert!(prompt.contains(text), "{prompt}");
        }
        // A read grant is keepable: `a` stores the path for this workspace.
        assert!(
            prompt.contains(
                "[a] yes, do not ask again for root read /outside/input; confirmation follows"
            ),
            "{prompt}"
        );
        assert!(prompt.contains("[k] keep blocked"), "{prompt}");
        // Execution is a session-only widening: no stored root grants exec.
        let exec = ego_core::permit::SandboxGrant::new(
            ego_core::permit::CanonPath::new("/outside/bin"),
            ego_core::permit::SandboxAccess::Exec,
        );
        let exec_prompt = compact_prompt(
            &PermissionRequest::sandbox_grant(&exec, "/outside/bin/x"),
            160,
        );
        assert!(
            !exec_prompt.contains("[a]") && !exec_prompt.contains("[k]"),
            "{exec_prompt}"
        );
        assert!(request.requires_explicit_answer());
    }
}
