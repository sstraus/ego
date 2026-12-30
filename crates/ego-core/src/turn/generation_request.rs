use super::*;
use crate::model_prompts::INSTRUCTION_CONTEXT_HEADER;

const GOAL_CONTEXT_HEADER: &str =
    "Current context data. Ego-owned session goal state (replaces the previous goal state):\n";
const PIN_CONTEXT_HEADER: &str =
    "Current context data. Pinned user constraints (replaces the previous pin list):\n";

impl<'session: 'turn, 'turn> TurnLoop<'session, 'turn> {
    /// The effect tools a generation may offer: the active skill's scope,
    /// else the inherited ceiling, else every admitted tool.
    /// The admitted tools of one generation, with the skill announcement this
    /// lineage already sent: a skill installed or removed later must not
    /// change the provider-cached tool block of a resume or fork.
    pub(super) fn capture_tools(&mut self) -> Result<GenerationToolCatalogue, ToolCatalogueError> {
        let ceiling = self.effect_ceiling();
        let mut catalogue = self.tools.capture_with_effect_ceiling(ceiling.as_deref())?;
        catalogue.freeze_skills(&mut self.prompt_snapshot.skills);
        Ok(catalogue)
    }

    pub(super) fn effect_ceiling(&self) -> Option<Vec<&str>> {
        self.active_skill_scope
            .as_ref()
            .map(crate::skill::ActiveSkillScope::effect_tools)
            .or_else(|| {
                self.inherited_effect_tools
                    .as_ref()
                    .map(|tools| tools.iter().map(String::as_str).collect())
            })
    }

    pub(super) fn prepare_candidate_request(
        &mut self,
        turn: TurnId,
        candidate: Option<&ModelRef>,
        profile: &GenerationProfile,
        walk: &GenerationWalk,
        catalogue: &GenerationToolCatalogue,
        mut candidate_conversation: Conversation,
    ) -> Result<std::ops::ControlFlow<Generated, Option<(GenRequest, Conversation)>>, StoreError>
    {
        let policy_snapshot = walk.capture.snapshot();
        let live_descriptors = catalogue.descriptors();
        let scoped = self.effect_ceiling().is_some();
        let dialect = &profile.capabilities.reasoning_state_dialect;
        let snapshots = self.prompt_snapshot.tools.get_or_insert_with(Vec::new);
        let index = snapshots
            .iter()
            .position(|tools| &tools.dialect == dialect)
            .unwrap_or_else(|| {
                snapshots.push(crate::session::PromptTools {
                    dialect: dialect.clone(),
                    descriptors: live_descriptors.clone(),
                });
                snapshots.len() - 1
            });
        // A changed schema starts a tool epoch for this dialect. Description-only
        // changes retain the definitions already sent to the model.
        if live_descriptors.iter().any(|live| {
            snapshots[index]
                .descriptors
                .iter()
                .any(|tool| tool.name == live.name && tool.parameters != live.parameters)
        }) {
            snapshots[index].descriptors = live_descriptors.clone();
        }
        // Remember tools first offered later in the session too: a headless
        // resume uses this snapshot to retain an interactive offer of `context`.
        for live in &live_descriptors {
            if !snapshots[index]
                .descriptors
                .iter()
                .any(|tool| tool.name == live.name)
            {
                snapshots[index].descriptors.push(live.clone());
            }
        }
        let frozen = &snapshots[index];
        // Membership still follows the live catalogue, except for a server that
        // did not connect: dropping its tools, and offering them again after a
        // later resume, would invalidate the reasoning the provider holds twice.
        let descriptors: Vec<_> = frozen
            .descriptors
            .iter()
            .filter(|tool| {
                live_descriptors.iter().any(|live| live.name == tool.name)
                    || self.tools.keeps_unconnected(&tool.name, scoped)
            })
            .cloned()
            .collect();
        let mut notes = self.tools.context_notes();
        if let (Some(stored), Some(live)) = (
            frozen
                .descriptors
                .iter()
                .find(|tool| tool.name == "mcp_skill"),
            live_descriptors
                .iter()
                .find(|tool| tool.name == "mcp_skill"),
        ) && stored.description != live.description
        {
            notes.push(live.description.clone());
        }
        let mcp_servers = catalogue.mcp_servers();
        let measured = self.state();
        // Only this turn's own attachments can reject it. Old attachments and
        // tool evidence become receipts in the same capability projection.
        if let Some(limit) = profile.capabilities.replay_image_byte_limit() {
            let mut prompts = measured
                .items
                .values()
                .filter(|item| item.turn == turn && item.kind == crate::state::ItemKind::UserPrompt)
                .collect::<Vec<_>>();
            prompts.sort_by_key(|item| item.seq);
            let oversized_images = prompts
                .into_iter()
                .flat_map(|item| &item.images)
                .enumerate()
                .filter(|(_, image)| image.reference().bytes > limit)
                .collect::<Vec<_>>();
            if !oversized_images.is_empty() {
                if let Some(candidate) = candidate {
                    let gaps = oversized_images
                        .into_iter()
                        .map(|(offset, image)| CapabilityGap::ImageTooLarge {
                            index: offset + 1,
                            bytes: image.reference().bytes,
                            max: limit,
                        })
                        .collect();
                    self.journal.append(
                        turn,
                        None,
                        None,
                        EventKind::FallbackDecision {
                            candidate: candidate.clone(),
                            decision: FallbackDecision::Skipped { gaps },
                        },
                    )?;
                    return Ok(std::ops::ControlFlow::Continue(None));
                }
                let refusals = oversized_images
                    .into_iter()
                    .map(|(_, image)| format!(
                        "Image {} refused: {} raw bytes exceed the {limit}-byte replay limit. Resize or compress this image and attach it again; its payload is omitted while this replay limit applies.",
                        image.reference(), image.reference().bytes,
                    ))
                    .collect::<Vec<_>>();
                return self
                    .refuse(turn, refusals.join("\n"), ExitReason::Usage)
                    .map(std::ops::ControlFlow::Break);
            }
        }
        let unsent = context_capacity::unsent_delta_tokens(&measured);
        let projected = context_capacity::projected(measured.context, unsent);
        let has_history = measured.items.values().any(|item| {
            matches!(
                item.kind,
                crate::state::ItemKind::Assistant | crate::state::ItemKind::ToolCall
            )
        });
        if let Some(message) = context_capacity::exhausted(
            projected,
            profile.capabilities.max_context_tokens,
            unsent,
            has_history,
        ) {
            // An oversized first prompt cannot recover through compaction. Existing
            // conversations still yield pressure when the provider omits usage.
            let exit = if measured.context.used_tokens.is_none() && !has_history {
                ExitReason::Usage
            } else {
                ExitReason::ContextOverflow
            };
            if self.automatic_compaction && exit == ExitReason::ContextOverflow {
                return Ok(std::ops::ControlFlow::Break(Generated::Ended(
                    ExitReason::ContextOverflow,
                )));
            }
            return self
                .refuse(turn, message, exit)
                .map(std::ops::ControlFlow::Break);
        }

        if self.automatic_compaction && compaction_due(projected, self.compaction_threshold) {
            // Pressure recovery is a host transition, not a user-visible failure.
            return Ok(std::ops::ControlFlow::Break(Generated::Ended(
                ExitReason::ContextOverflow,
            )));
        }

        // Per candidate: a fallback runs on a different model, and the
        // model must be told the one actually answering.
        // Stated whenever this candidate offers hosted search.
        let hosted_search =
            profile.generator.supports_web_search() && catalogue.admits_hosted_search();
        let identity = self.config.identity.as_ref().map(|identity| {
            identity.render(
                self.session_id,
                &profile.identity,
                profile.thinking,
                &policy_snapshot,
                &mcp_servers,
                (
                    hosted_search.then_some(crate::generator::types::HostedSearch::REQUEST_LIMIT),
                    profile.capabilities.supports_parallel_tool_calls,
                ),
            )
        });
        let mcp_context = catalogue.mcp_context();
        let instructions = if mcp_context.is_some() {
            &[]
        } else {
            catalogue.instructions()
        };
        let host_context = CandidateHostContext {
            identity: identity.as_deref(),
            notes,
            mcp: mcp_context.as_ref(),
            instructions,
        };
        let (messages, stable_messages) =
            self.with_host_context(turn, candidate_conversation.clone(), &host_context)?;
        let mut request = GenRequest {
            web_search: hosted_search.then_some(crate::generator::types::HostedSearch {
                max_requests: crate::generator::types::HostedSearch::REQUEST_LIMIT,
                allow_live_access: catalogue.admits_live_hosted_search(),
            }),
            cache: Some(crate::generator::types::PromptCache {
                verifier: None,
                session_id: self.session_id,
                lineage_root: self.lineage_root,
                retention: profile
                    .capabilities
                    .cache
                    .request_retention(self.config.cache),
                stable_messages,
            }),
            model: profile.request_model.clone(),
            messages,
            tools: descriptors.clone(),
            thinking: profile.thinking,
            max_output_tokens: profile.output_ceiling(),
            parallel_tool_calls: profile.capabilities.supports_parallel_tool_calls,
        };
        let repaired = self.prepare_candidate_conversation(
            turn,
            candidate,
            candidate_conversation,
            &mut request,
            (
                walk.primary_capabilities
                    .as_ref()
                    .unwrap_or(&profile.capabilities),
                &profile.capabilities,
            ),
            &host_context,
        )?;
        candidate_conversation = repaired;

        let baseline = candidate.map(|_| {
            walk.primary_capabilities
                .as_ref()
                .unwrap_or(&profile.capabilities)
        });
        if let Err(error) = GenerationRunner::preflight(profile, &request, baseline) {
            match candidate {
                Some(candidate) => {
                    let decision = match error {
                        PreflightError::Capability(gaps) => FallbackDecision::Skipped { gaps },
                        PreflightError::Expressibility(error) => {
                            FallbackDecision::ExpressibilitySkipped {
                                message: error.to_string(),
                            }
                        }
                    };
                    self.journal.append(
                        turn,
                        None,
                        None,
                        EventKind::FallbackDecision {
                            candidate: candidate.clone(),
                            decision,
                        },
                    )?;
                }
                None => {
                    self.journal.append(
                        turn,
                        None,
                        None,
                        EventKind::Error {
                            message: error.to_string(),
                            kind: ErrorKind::Unclassified,
                        },
                    )?;
                }
            }
            return Ok(std::ops::ControlFlow::Continue(None));
        }

        Ok(std::ops::ControlFlow::Continue(Some((
            request,
            candidate_conversation,
        ))))
    }

    fn prepare_candidate_conversation(
        &mut self,
        turn: TurnId,
        candidate: Option<&ModelRef>,
        mut candidate_conversation: Conversation,
        request: &mut GenRequest,
        capabilities: (
            &crate::generator::capabilities::ModelCapabilities,
            &crate::generator::capabilities::ModelCapabilities,
        ),
        host_context: &CandidateHostContext<'_>,
    ) -> Result<Conversation, StoreError> {
        // One path for the primary and every fallback: provider state the
        // target does not accept is removed before the gaps are asked, so a
        // history minted by another provider (a resumed session, a model
        // switch, a fallback) is replayed as its visible text and tool calls
        // instead of failing every turn. The journal keeps the state.
        let (sanitized, dropped_blocks, dialects) =
            drop_unaccepted_state(candidate_conversation, capabilities.1);
        candidate_conversation = sanitized;
        if dropped_blocks > 0 {
            match candidate {
                Some(candidate) => {
                    self.journal.append(
                        turn,
                        None,
                        None,
                        EventKind::FallbackDecision {
                            candidate: candidate.clone(),
                            decision: FallbackDecision::ReasoningDropped {
                                dropped_blocks,
                                dialects,
                            },
                        },
                    )?;
                }
                None => tracing::info!(
                    dropped_blocks,
                    ?dialects,
                    "removed provider state this model does not accept"
                ),
            }
            let (messages, stable_messages) =
                self.with_host_context(turn, candidate_conversation.clone(), host_context)?;
            request.messages = messages;
            if let Some(cache) = request.cache.as_mut() {
                cache.stable_messages = stable_messages;
            }
        }
        // Keep candidate_conversation canonical for retries and fallback walks;
        // only the dispatched/countable request receives this model's projection.
        request.messages = crate::generator::capabilities::project_tool_images(
            request.messages.clone(),
            capabilities.1,
        );
        Ok(candidate_conversation)
    }

    pub(super) fn main_model_request(&self) -> GenerationModelRequest {
        let request = GenerationModelRequest::new(self.generation_role);
        let Some(scope) = self.active_skill_scope.as_ref() else {
            return request;
        };
        request.with_skill_scope(
            scope.model().map(|model| ModelRef(model.to_owned())),
            scope.thinking(),
        )
    }

    /// The rebuilt history with the configured system prompt and the exact
    /// durable skill instructions admitted for this turn in front of it.
    ///
    /// Rebuilt through [`Conversation::new`] rather than pushed into: a
    /// `Conversation` is a *checked* history, and there is deliberately no way
    /// to add a message to one without checking it again. The check cannot
    /// fail here — a block of text makes no tool call and answers none, so a
    /// history that validated a moment ago still does — which is what the
    /// `expect` says.
    pub(super) fn with_system(&mut self, history: Conversation) -> Conversation {
        let role = self.prompt_snapshot.role;
        let role_text = self.prompt_snapshot.role_text.get_or_insert_with(|| {
            match role {
                PromptRole::Plain => "",
                PromptRole::Root => crate::model_prompts::ROOT_ORCHESTRATION,
                PromptRole::Worker => crate::model_prompts::INTERNAL_CHILD_ROLE,
            }
            .to_owned()
        });
        let role_text = (!role_text.is_empty()).then_some(role_text.as_str());
        let identity = match (self.prompt_snapshot.base_identity.as_deref(), role_text) {
            (Some(base), Some(role)) => Some(format!("{base}\n\n{role}")),
            (Some(text), None) | (None, Some(text)) => Some(text.to_owned()),
            (None, None) => None,
        };
        if self.prompt_snapshot.system.is_none()
            && identity.is_none()
            && self.active_skill_invocations.is_empty()
        {
            return history;
        }
        let mut messages: Vec<Message> = history.into();
        let mut system_messages = Vec::new();
        if let Some(identity) = identity {
            system_messages.push(Message::text(Role::System, identity));
        }
        if let Some(system) = self.prompt_snapshot.system.as_ref() {
            system_messages.push(Message::text(Role::System, &system.text));
        }
        messages.splice(0..0, system_messages);
        Conversation::new(messages)
            .expect("a text message adds no call and answers none, so a valid history stays valid")
    }

    /// Changed provider-visible context is appended after the complete history.
    fn with_host_context(
        &mut self,
        turn: TurnId,
        history: Conversation,
        host_context: &CandidateHostContext<'_>,
    ) -> Result<(Conversation, usize), StoreError> {
        let mut notes = host_context.notes.clone();
        if let Some(context) = self.hook_context(turn) {
            notes.push(context);
        }
        if let (Some(frozen), Some(live)) = (
            self.prompt_snapshot.skills.as_deref(),
            self.tools.skill_catalogue(),
        ) && let Some(changes) = tools::skill_changes(frozen, &tools::skill_announcement(&live))
        {
            notes.push(changes);
        }
        let plan = self.state().plan;
        if !plan.steps.is_empty() {
            notes.push(format!(
                "Current durable worklist: {}",
                serde_json::to_string(&plan).expect("plan serializes")
            ));
        }
        // The note depends only on the journal-derived plan and counter, so it is identical
        // while the condition holds and enters the context once per stale window.
        if let Some(reminder) =
            crate::plan::stale_plan_reminder(&plan, self.state().plan_calls_since_update)
        {
            notes.push(reminder);
        }
        for server in host_context
            .instructions
            .iter()
            .filter(|server| !server.text().is_empty())
        {
            let mut rendered = format!(
                "Instructions from MCP server \"{}\":\n{}",
                server.server(),
                server.text()
            );
            if server.truncated() {
                rendered.push_str(&format!(
                    "\n…[truncated at {} bytes]",
                    crate::mcp::FOREIGN_VISIBLE_BYTES
                ));
            }
            notes.push(rendered);
        }
        let mut messages: Vec<Message> = history.into();
        let stable_messages = messages.len();
        let state = self.state();
        let checkpoint = state.context_checkpoint_seq();
        let mut prior: Vec<_> = state
            .items
            .values()
            .filter(|item| item.kind == crate::state::ItemKind::HostContext)
            .filter(|item| checkpoint.is_none_or(|seq| item.seq > seq))
            .collect();
        prior.sort_by_key(|item| item.seq);

        // A delivery-safe retry can start from pre-admission history. Restore
        // every missing durable observation, including skill authority, in order.
        // Count occurrences: a repeated delta after a state reversion is not the
        // same evidence as an earlier byte-identical delta.
        let mut occurrences = std::collections::BTreeMap::<&str, usize>::new();
        if checkpoint.is_none()
            && let Some(ancestor) = &self.ancestor
        {
            for message in ancestor.conversation().messages() {
                if matches!(message.role, Role::User | Role::HostInstruction)
                    && let [ContentBlock::Text { text }] = message.content.as_slice()
                {
                    *occurrences.entry(text.as_str()).or_default() += 1;
                }
            }
        }
        // Memory hints are also HostContext items, but history may merge them
        // with operator input. Only our boundary-preserving context records can
        // be absent from the pre-admission candidate history on this path.
        for item in prior
            .iter()
            .filter(|item| item.text.starts_with("Current context data."))
        {
            let count = occurrences.entry(item.text.as_str()).or_default();
            *count += 1;
            let durable = Message::text(
                if item.host_instruction {
                    Role::HostInstruction
                } else {
                    Role::User
                },
                &item.text,
            );
            if messages
                .iter()
                .filter(|message| **message == durable)
                .count()
                < *count
            {
                messages.push(durable);
            }
        }

        let previous = host_context::previous(prior.iter().map(|item| item.text.as_str()));
        let mut semantic = String::new();
        if let Some(identity) = host_context.identity {
            semantic.push_str(identity);
            semantic.push('\n');
        }
        for note in notes {
            semantic.push_str("Host-provided context:\n");
            semantic.push_str(&note);
            semantic.push('\n');
        }
        if let Some(rendered) = host_context::update(
            previous.as_ref(),
            &semantic,
            host_context.mcp,
            &self.journal.clock().local_datetime(),
        ) {
            self.journal.append(
                turn,
                Some(ItemId::new()),
                None,
                EventKind::HostContextAppended {
                    instruction: false,
                    text: rendered.clone(),
                },
            )?;
            messages.push(Message::text(Role::User, rendered));
        }

        // A checkpoint or fork can carry a goal without a local state record.
        // Announce empty goal state too, so clearing an inherited goal takes effect.
        let inherited = checkpoint.is_some()
            || self
                .ancestor
                .as_ref()
                .is_some_and(|ancestor| !ancestor.conversation().messages().is_empty());
        let goal = state
            .goal
            .as_ref()
            .filter(|goal| goal.state == crate::goal::GoalState::Active);
        let goal_text = match goal {
            Some(goal) => format!(
                "Active session goal: {}\nGoal ID: {}\nGoal owner: {}",
                goal.objective,
                goal.id,
                match goal.owner {
                    crate::goal::GoalOwner::Operator => "operator",
                    crate::goal::GoalOwner::Automated => "automated",
                    crate::goal::GoalOwner::Check => "check",
                }
            ),
            None => "No active session goal.".to_owned(),
        };
        for (header, text, present) in [
            (GOAL_CONTEXT_HEADER, goal_text, goal.is_some() || inherited),
            (
                PIN_CONTEXT_HEADER,
                state.constraints.request_frame(),
                !state.constraints.is_default(),
            ),
        ] {
            let previous = prior
                .iter()
                .rev()
                .find(|item| item.text.starts_with(header));
            let rendered = format!("{header}{text}");
            if previous.is_some_and(|item| item.text == rendered)
                || (!present && previous.is_none())
            {
                continue;
            }
            self.journal.append(
                turn,
                Some(ItemId::new()),
                None,
                EventKind::HostContextAppended {
                    instruction: true,
                    text: rendered.clone(),
                },
            )?;
            messages.push(Message::text(Role::HostInstruction, rendered));
        }

        // Skill instructions are admitted authority, not a host-state refresh.
        // Retain their exact bytes once per invocation, outside the display cap.
        for invocation in self.active_skill_invocations.values() {
            // Keep the host-item boundary on replay, even when the next
            // user input follows a skill without an assistant text message.
            let marker = format!(
                "Current context data. Admitted skill authority.\nAdmitted skill instruction (invocation {};",
                invocation.id()
            );
            if prior.iter().any(|item| item.text.starts_with(&marker)) {
                continue;
            }
            let rendered = format!(
                "{marker} {}):\n{}\n{}",
                invocation.provenance_tag(),
                invocation.rendered_text(),
                if self.directly_invoked(invocation.id()) {
                    DIRECT_SKILL_REQUEST
                } else {
                    ""
                }
            );
            self.journal.append(
                turn,
                Some(ItemId::new()),
                None,
                EventKind::HostContextAppended {
                    instruction: false,
                    text: rendered.clone(),
                },
            )?;
            messages.push(Message::text(Role::User, rendered));
        }
        if self.refresh_instructions {
            let rendered = format!(
                "{INSTRUCTION_CONTEXT_HEADER}{}",
                self.config.system.as_ref().map_or_else(
                    || "No session instructions remain.".to_owned(),
                    |system| format!("Instructions re-read by the host:\n{}", system.text),
                )
            );
            // Read the latest record from the complete candidate history, not
            // only local items: a fork can inherit an earlier refresh.
            let previous = messages
                .iter()
                .rev()
                .filter(|message| message.role == Role::HostInstruction)
                .flat_map(|message| message.content.iter().rev())
                .find_map(|block| match block {
                    ContentBlock::Text { text } if text.starts_with(INSTRUCTION_CONTEXT_HEADER) => {
                        Some(text)
                    }
                    _ => None,
                });
            let changed = previous.map_or_else(
                || {
                    self.config.system.as_ref().map(|system| &system.text)
                        != self
                            .prompt_snapshot
                            .system
                            .as_ref()
                            .map(|system| &system.text)
                },
                |text| text != &rendered,
            );
            if changed {
                self.journal.append(
                    turn,
                    Some(ItemId::new()),
                    None,
                    EventKind::HostContextAppended {
                        instruction: true,
                        text: rendered.clone(),
                    },
                )?;
                messages.push(Message::text(Role::HostInstruction, rendered));
            }
            self.refresh_instructions = false;
        }

        Ok((
            Conversation::new(messages).expect("context data adds no tool call or answer"),
            stable_messages,
        ))
    }

    /// True when the user, not the model, invoked this skill or command.
    fn directly_invoked(&self, invocation: crate::event::skill::SkillInvocationId) -> bool {
        self.state().skill_events().iter().any(|event| {
            matches!(event, crate::state::SkillEvent::Instruction(admitted)
                if admitted.invocation == invocation
                    && admitted.parent.is_none()
                    && admitted.item.is_some())
        })
    }

    pub(super) fn durable_skill_messages(&self) -> Result<Vec<Message>, StoreError> {
        let receipts = self.journal.inspect(|state| {
            let checkpoint = state.context_checkpoint_seq();
            state
                .skill_events()
                .iter()
                .filter_map(|event| match event {
                    crate::state::SkillEvent::Instruction(receipt)
                        if checkpoint.is_none_or(|seq| receipt.seq > seq)
                            && !self
                                .active_skill_invocations
                                .contains_key(&receipt.invocation) =>
                    {
                        Some(receipt.as_ref().clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        })?;
        let mut messages = Vec::new();
        for evidence in receipts {
            let admitted =
                crate::skill::SkillInvocation::from_receipt(&evidence, self.tools.blob_store())
                    .map_err(skill_store_error)?;
            if admitted.fork_wait().is_some() {
                continue;
            }
            let text = admitted.rendered_text();
            let request = if evidence.parent.is_none() && evidence.item.is_some() {
                DIRECT_SKILL_REQUEST
            } else {
                ""
            };
            messages.push(Message::text(
                Role::User,
                format!(
                    "Admitted skill instruction (invocation {}; source={:?} \
                     location={} digest={}):\n{text}{request}",
                    evidence.invocation, evidence.source, evidence.location, evidence.source_digest,
                ),
            ));
        }
        Ok(messages)
    }

    /// Compose verified ancestors and the local suffix with one ledger owner.
    pub(super) fn rebuild_history(
        &self,
    ) -> Result<
        (Conversation, Vec<crate::generator::history::Repair>),
        crate::generator::types::HistoryError,
    > {
        let state = self.state();
        if let Some(call_id) = batch::pending_outer_call_id(&state) {
            return Err(crate::generator::types::HistoryError::CallUnanswered {
                call_id: call_id.to_owned(),
            });
        }
        let ancestor = match &self.ancestor {
            Some(replayed)
                if state.context_checkpoint_seq().is_none()
                    && !replayed.conversation().messages().is_empty() =>
            {
                Some(replayed.conversation().clone())
            }
            // Compaction lineage has no fork prefix. In particular, do not
            // synthesize a second ledger ahead of the local checkpoint.
            _ => None,
        };
        let (history, repairs) = conversation_from_with_blobs(&state, self.tools.blob_store())?;
        let Some(ancestor) = ancestor else {
            return Ok((history, repairs));
        };
        let mut messages: Vec<Message> = ancestor.into();
        messages.extend(Vec::<Message>::from(history));
        Conversation::new(messages).map(|history| (history, repairs))
    }
}

struct CandidateHostContext<'a> {
    identity: Option<&'a str>,
    notes: Vec<String>,
    mcp: Option<&'a serde_json::Value>,
    instructions: &'a [crate::mcp::McpServerInstructions],
}
