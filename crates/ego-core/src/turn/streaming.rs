use super::*;

impl<'session: 'turn, 'turn> TurnLoop<'session, 'turn> {
    /// Write the open message's one assembled `AssistantMessage`: the item's
    /// only durable text and its only completion.
    fn close_open_message(
        &self,
        turn: TurnId,
        generation: EventId,
        output: &mut GenerationOutput,
    ) -> Result<(), crate::turn::journal::SharedJournalError> {
        let Some(item) = output.message else {
            return Ok(());
        };
        self.journal.append(
            turn,
            Some(item),
            Some(generation),
            EventKind::AssistantMessage {
                text: output.message_text.clone(),
            },
        )?;
        output.last_message = Some(item);
        output.message = None;
        Ok(())
    }

    fn append_generation_output(
        &mut self,
        turn: TurnId,
        event: AiEvent,
        generation: &DrainGeneration<'_>,
        output: &mut GenerationOutput,
        refusal: Option<String>,
        mcp_bucket: Option<loop_guard::FailureBucket>,
    ) -> Result<(), crate::turn::journal::SharedJournalError> {
        let visibility = generation.visibility;
        let catalogue = generation.catalogue;
        let generation = generation.event;
        match event {
            AiEvent::ProviderContent { state, visible } => {
                if visibility == GenerationVisibility::CompactionPrivate {
                    Ok(())
                } else {
                    let item = if visible {
                        if output.message.is_none() {
                            output.message_text.clear();
                        }
                        output.message.take().unwrap_or_default()
                    } else {
                        output.reasoning.take().unwrap_or_default()
                    };
                    let close = if visible {
                        output.last_message = Some(item);
                        self.journal
                            .append(
                                turn,
                                Some(item),
                                Some(generation),
                                EventKind::AssistantMessage {
                                    text: output.message_text.clone(),
                                },
                            )
                            .map(|_| ())
                    } else {
                        // The next visible block must not append to text preceding this server block.
                        self.close_open_message(turn, generation, output)
                    };
                    close.and_then(|_| {
                        self.journal
                            .append(
                                turn,
                                Some(item),
                                None,
                                EventKind::ProviderContent { state, visible },
                            )
                            .map(|_| ())
                    })
                }
            }
            AiEvent::TextBlockEnd => {
                if visibility == GenerationVisibility::CompactionPrivate {
                    Ok(())
                } else {
                    self.close_open_message(turn, generation, output)?;
                    Ok(())
                }
            }
            AiEvent::TextDelta { text } => {
                output.assembled.push_str(&text);
                if output.message.is_none() {
                    output.message_text.clear();
                }
                output.message_text.push_str(&text);
                if visibility == GenerationVisibility::CompactionPrivate {
                    Ok(())
                } else {
                    // Story 842: a chunk is live only. The assembled
                    // `AssistantMessage` is its durable copy.
                    let item = *output.message.get_or_insert_with(ItemId::new);
                    self.journal.publish(&PublicEvent::ItemDelta {
                        turn,
                        item,
                        kind: crate::public::ItemKind::AgentMessage,
                        text,
                    })
                }
            }
            AiEvent::ReasoningDelta { text } => {
                if visibility == GenerationVisibility::CompactionPrivate {
                    Ok(())
                } else {
                    if output.reasoning.is_none() {
                        self.close_open_message(turn, generation, output)?;
                    }
                    let item = *output.reasoning.get_or_insert_with(ItemId::new);
                    self.journal
                        .append(turn, Some(item), None, EventKind::ReasoningDelta { text })
                        .map(|_| ())
                }
            }
            // A reused id ends the generation before anything runs (ADR
            // §6). Not appended, because a `ToolCallStarted` the loop has
            // already decided not to dispatch is a call the log says was
            // made and no result will ever answer.
            AiEvent::ToolCall { call_id, .. }
                if visibility == GenerationVisibility::Conversation
                    && output.seen.contains(&call_id) =>
            {
                output.corrupt = Some(call_id.clone());
                self.journal
                    .append(
                        turn,
                        None,
                        None,
                        EventKind::Error {
                            message: format!(
                                "the provider reused tool call id {call_id}, so a result \
                                     could not be attributed to the call that earned it; \
                                     nothing from this generation was run"
                            ),
                            // The provider misbehaved but classified
                            // nothing: this is our reading of a response
                            // that arrived intact, not an error the
                            // provider reported. `Unclassified` fails
                            // closed, which is right — nobody knows
                            // whether the next generation reuses the id
                            // again.
                            kind: ErrorKind::Unclassified,
                        },
                    )
                    .map(|_| ())
            }
            // The close of the block the deltas opened, so it is journalled
            // against that item and then *takes* it: the next
            // `ReasoningDelta` opens a new one rather than appending to a
            // block the provider has already sealed.
            //
            // `take` and not a peek, because the boundary is the whole
            // point. Anthropic documents a `400` when blocks are not
            // replayed exactly, and two blocks merged into one is not an
            // exact replay — it is a block no provider minted.
            //
            // State with no preceding delta still opens an item. A block
            // whose `thinking` field is empty is the case Anthropic's
            // `400` names explicitly, so an item is exactly what must
            // exist for it.
            AiEvent::ReasoningState(state) => {
                if visibility == GenerationVisibility::CompactionPrivate {
                    Ok(())
                } else {
                    if output.reasoning.is_none() {
                        self.close_open_message(turn, generation, output)?;
                    }
                    // `unwrap_or_default` mints a fresh id here, not a nil
                    // one: `ItemId`'s `Default` is written as `new()`.
                    let item = output.reasoning.take().unwrap_or_default();
                    self.journal
                        .append(turn, Some(item), None, EventKind::ReasoningState { state })
                        .map(|_| ())
                }
            }
            AiEvent::ToolCall {
                call_id,
                name,
                args,
            } => {
                if visibility == GenerationVisibility::CompactionPrivate {
                    output.private_tool_use = true;
                    Ok(())
                } else {
                    self.close_open_message(turn, generation, output)?;
                    let item = ItemId::new();
                    output.seen.insert(call_id.clone());
                    let catalogue = catalogue
                        .expect("a conversation generation always retains its captured catalogue");
                    let selected = refusal.map_or_else(
                        || {
                            catalogue.select(&name).map_err(|cause| {
                                if self.tools.keeps_unconnected(&name, self.effect_ceiling().is_some()) {
                                    format!(
                                        "{name} did not run: no connected MCP server offers it. Retrying unchanged cannot help in this turn. Continue without it, or ask the user to restore the MCP server."
                                    )
                                } else {
                                    cause
                                }
                            })
                        },
                        Err,
                    );
                    let catalogue_generation = catalogue.generation();
                    let capture_authority = catalogue.authority();
                    self.journal
                        .append(
                            turn,
                            Some(item),
                            // The generation that issued it, named as the
                            // causal parent the envelope already has room
                            // for. This is what lets a rebuilt history put
                            // the calls of one generation in one turn; a
                            // second attribution field beside it would be a
                            // second fact that could disagree with this one.
                            Some(generation),
                            EventKind::ToolCallStarted {
                                name: name.clone(),
                                args: args.clone(),
                                // Carried, never dropped: nothing local can
                                // stand in for a provider-issued id, and
                                // without it the next request cannot say
                                // which call a result answers.
                                call_id: Some(call_id),
                            },
                        )
                        .map(|started| {
                            if let Some(bucket) = mcp_bucket {
                                self.loop_guard.attribute_mcp(item, bucket);
                            }
                            output.pending.push(PendingCall {
                                timing: Default::default(),
                                user_effect: None,
                                user_shell: false,
                                item,
                                started,
                                selected: Some(selected),
                                args,
                                _catalogue_generation: catalogue_generation,
                                capture_authority,
                            });
                        })
                }
            }
            _ => unreachable!("only output events are routed here"),
        }
    }

    fn book_held_generation_usage(
        &self,
        turn: TurnId,
        reference: AttemptRef,
        generation: &DrainGeneration<'_>,
        held_usage: Option<Usage>,
        stated_cost: Option<Money>,
    ) -> Result<bool, journal::SharedJournalError> {
        // What was held under a provider-reported settlement, booked once.
        //
        // Only when something arrived. A generation that reported neither
        // tokens nor a cost — a request that never left, say — books nothing,
        // exactly as it did before; the gate still charges it the full
        // reserved bound at settlement, which is where that belongs.
        if held_usage.is_none() && stated_cost.is_none() {
            return Ok(false);
        }
        let usage = held_usage.unwrap_or(Usage::IDENTITY);
        let cost_delta = settled_cost(
            generation.metering,
            generation.quote,
            held_usage.map_or(UsageReport::Missing, UsageReport::Reported),
            stated_cost,
            self.settlement_currency,
        );
        self.journal.append(
            turn,
            None,
            None,
            EventKind::UsageUpdated {
                usage,
                cost_delta,
                attempt: reference,
            },
        )?;
        Ok(true)
    }

    /// Turn one generation's stream into log entries.
    ///
    /// Returns the stream so its caller can settle it. A store failure is
    /// carried back rather than propagated with `?` for the same reason:
    /// leaving here early would drop an unsettled attempt.
    pub(super) async fn drain(
        &mut self,
        turn: TurnId,
        mut stream: AttemptStream,
        generation: DrainGeneration<'_>,
    ) -> Drained {
        let context = generation;
        let DrainGeneration {
            metering,
            quote,
            visibility,
            ..
        } = context;
        let reference = stream.attempt();
        let mut failure = None;
        let mut cancelled = false;
        // Every provider id this session has already used, seeded from the
        // reduction rather than from this response. A decoder can only compare
        // ids inside one response — `settle_identity` does not even do that
        // much, comparing only within a single tool-call index — and reuse of
        // an id from an *earlier* generation is just as unattributable. The
        // set is built once per generation and grown as calls are accepted.
        let state = self.state();
        if visibility == GenerationVisibility::Conversation {
            self.loop_guard.completed(turn, &state);
        }
        let seen: BTreeSet<String> = state
            .items
            .values()
            .filter_map(|item| item.call_id.clone())
            .collect();
        let mut output = GenerationOutput {
            seen,
            ..GenerationOutput::default()
        };
        let mut error_kind = None;
        let mut error_message = None;
        // Under a provider-reported settlement the tokens and the money
        // arrive as two frames, and `EventKind::UsageUpdated` carries them
        // together because they are one observation. So both are held and
        // booked once, when the stream is done — which also removes any
        // dependence on the order a decoder chose to emit them in.
        let held = matches!(
            metering,
            Metering::Currency {
                settlement: SettlementSource::ProviderReported { .. },
                ..
            }
        );
        let mut held_usage: Option<Usage> = None;
        let mut stated_cost: Option<Money> = None;
        let mut accounting_booked = false;
        let mut replay_unsafe = false;
        let mut degenerate = false;
        let mut visible_text = false;
        let mut unrun_output = false;
        let mut provider_failure = None;
        let mut capacity = false;
        let settlement_currency = self.settlement_currency;
        let mut response_calls = loop_guard::ResponseCalls::default();

        let mut observation = GenerationObservation::new(FilterStateScope::Session(
            if visibility == GenerationVisibility::CompactionPrivate {
                GenerationRole::Compaction
            } else {
                self.generation_role
            },
        ));

        loop {
            let deadline = self
                .recovery_deadline
                .map(|deadline| self.retry_pause.deadline(deadline));
            let event = match observation
                .next(
                    &self.journal,
                    &self.cancel,
                    &mut self.control,
                    turn,
                    &mut stream,
                    deadline,
                )
                .await
            {
                Controlled::Completed(Some(event)) => event,
                Controlled::Completed(None) => break,
                Controlled::Interrupted => {
                    cancelled = true;
                    break;
                }
                Controlled::Failed(cause) => {
                    failure = Some(cause);
                    break;
                }
            };
            // Empty deltas neither open a visible item nor consume the
            // pre-output retry authority.
            if matches!(&event, AiEvent::ReasoningDelta { text } | AiEvent::TextDelta { text } if text.is_empty())
            {
                continue;
            }
            // Normalize rejected calls before the shared tool-loop guard sees
            // them: mistaken calls consume its existing response/turn budget.
            let (event, refusal) = match event {
                AiEvent::ToolCallRejected {
                    call_id,
                    name,
                    args,
                    message,
                } => (
                    AiEvent::ToolCall {
                        call_id,
                        name,
                        args,
                    },
                    Some(message),
                ),
                event => (event, None),
            };
            let event = project_generation_event(event);
            // A degenerate argument flood aborts the generation as a transient
            // failure and is never stored; an oversize one is refused with a
            // bounded journal copy.
            let (event, refusal) = match event {
                AiEvent::ToolCall { name, args, .. }
                    if context.visibility == GenerationVisibility::Conversation
                        && let Some(cause) = call_args::degenerate_cause(&args) =>
                {
                    let message = call_args::degenerate_message(&name, args.len(), cause);
                    error_kind = Some(ErrorKind::Transient);
                    error_message = Some(message.clone());
                    degenerate = true;
                    if let Err(error) = self.journal.append(
                        turn,
                        None,
                        None,
                        EventKind::Error {
                            message,
                            kind: ErrorKind::Transient,
                        },
                    ) {
                        failure = Some(error.into());
                    } else if let Err(error) = self.close_unstarted_siblings(turn, &output.pending)
                    {
                        failure = Some(error);
                    }
                    output.pending.clear();
                    break;
                }
                AiEvent::ToolCall {
                    call_id,
                    name,
                    args,
                } if context.visibility == GenerationVisibility::Conversation
                    && args.len() > call_args::MAX_TOOL_CALL_ARGS_BYTES =>
                {
                    let message = call_args::oversize_refusal(&name, args.len());
                    let args = crate::generator::history::bounded_replay_args(&args).into_owned();
                    (
                        AiEvent::ToolCall {
                            call_id,
                            name,
                            args,
                        },
                        Some(message),
                    )
                }
                event => (event, refusal),
            };
            let mut mcp_bucket = None;
            if context.visibility == GenerationVisibility::Conversation
                && let AiEvent::ToolCall { name, args, .. } = &event
            {
                if name == mcp_catalogue::NAME
                    && let Some(Ok(RegisteredTool::Mcp(catalogue))) =
                        context.catalogue.map(|catalogue| catalogue.select(name))
                {
                    mcp_bucket = Some(
                        match refusal
                            .is_none()
                            .then(|| catalogue.failure_member(args))
                            .flatten()
                        {
                            Some(member) => loop_guard::FailureBucket::Tool(member.to_owned()),
                            None => loop_guard::FailureBucket::McpFacade,
                        },
                    );
                }
                match self.loop_guard.observe(
                    turn,
                    context.event,
                    &mut response_calls,
                    name,
                    args,
                    mcp_bucket.as_ref(),
                ) {
                    Ok(Some(text)) => {
                        // The warning opens an item; the narration before it keeps its place.
                        if let Err(error) = self
                            .close_open_message(turn, context.event, &mut output)
                            .and_then(|()| {
                                self.journal
                                    .append(
                                        turn,
                                        Some(ItemId::new()),
                                        None,
                                        EventKind::HostContextAppended {
                                            text,
                                            instruction: false,
                                        },
                                    )
                                    .map(|_| ())
                            })
                        {
                            failure = Some(error.into());
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(violation) => {
                        let message = violation.to_string();
                        self.guard_failure = Some(message.clone());
                        error_kind = Some(ErrorKind::Invalid);
                        error_message = Some(message.clone());
                        output.corrupt = Some(message.clone());
                        if let Err(error) = self.journal.append(
                            turn,
                            None,
                            None,
                            EventKind::Error {
                                message,
                                kind: ErrorKind::Invalid,
                            },
                        ) {
                            failure = Some(error.into());
                        } else if let Err(error) =
                            self.close_unstarted_siblings(turn, &output.pending)
                        {
                            failure = Some(error);
                        }
                        break;
                    }
                }
            }
            replay_unsafe |= matches!(
                event,
                AiEvent::ProviderContent { .. } | AiEvent::ReasoningDelta { .. }
            );
            visible_text |= matches!(
                event,
                AiEvent::TextDelta { .. } | AiEvent::ProviderMessage { .. }
            );
            unrun_output |= matches!(event, AiEvent::ReasoningState(_) | AiEvent::ToolCall { .. });
            // The two differ only in retry safety; the journal records them alike.
            let event = match event {
                AiEvent::ProviderMessage { state } => AiEvent::ProviderContent {
                    state,
                    visible: true,
                },
                event => event,
            };
            let appended = match event {
                AiEvent::ReasoningDropped { .. }
                | AiEvent::FilterNotice { .. }
                | AiEvent::FilterState(_) => {
                    unreachable!("observed by the runner")
                }
                AiEvent::WebSearch { .. } | AiEvent::Citation { .. } => {
                    unreachable!("projected above")
                }
                AiEvent::ToolCallRejected { .. } | AiEvent::ProviderMessage { .. } => {
                    unreachable!("normalized above")
                }
                event @ (AiEvent::ProviderContent { .. }
                | AiEvent::TextDelta { .. }
                | AiEvent::TextBlockEnd
                | AiEvent::ReasoningDelta { .. }
                | AiEvent::ToolCall { .. }
                | AiEvent::ReasoningState(_)) => self.append_generation_output(
                    turn,
                    event,
                    &context,
                    &mut output,
                    refusal,
                    mcp_bucket,
                ),
                AiEvent::Usage(usage) if held => {
                    let mut total = held_usage.unwrap_or(Usage::IDENTITY);
                    total.add(&usage);
                    held_usage = Some(total);
                    Ok(())
                }
                AiEvent::Usage(usage) => {
                    self.journal
                        .append(
                            turn,
                            None,
                            None,
                            EventKind::UsageUpdated {
                                usage,
                                // Settled with the same metering the gate
                                // reserved against, through the one function
                                // `AttemptStream::settle` also uses. A cost the
                                // log computed differently from the gate is a
                                // cost the two can disagree about.
                                cost_delta: settled_cost(
                                    metering,
                                    quote,
                                    UsageReport::Reported(usage),
                                    None,
                                    settlement_currency,
                                ),
                                attempt: reference,
                            },
                        )
                        .map(|_| {
                            accounting_booked = true;
                        })
                }
                // A total for the request, so the last statement replaces
                // the previous one rather than adding to it — the rule
                // `AttemptStream` folds it under.
                AiEvent::ProviderLimits {
                    provider,
                    model,
                    limits,
                } => self
                    .journal
                    .append(
                        turn,
                        None,
                        None,
                        EventKind::ProviderLimitsObserved {
                            provider,
                            model,
                            limits,
                        },
                    )
                    .map(|_| ()),
                AiEvent::ProviderCost { cost } => {
                    stated_cost = Some(cost);
                    Ok(())
                }
                AiEvent::Error { message, kind } => {
                    error_kind = Some(kind);
                    error_message = Some(message.clone());
                    self.journal
                        .append(turn, None, None, EventKind::Error { message, kind })
                        .map(|_| ())
                }
                // Folded by `AttemptStream` into the outcome, which is what
                // `AttemptSettled` carries. A second spelling in the log
                // would be a second place for it to disagree.
                AiEvent::ProviderFailure {
                    cause,
                    retry_after,
                    capacity: refused,
                } => {
                    provider_failure = Some((cause, retry_after));
                    capacity = refused;
                    Ok(())
                }
                AiEvent::LocalFailure { cause } => {
                    provider_failure = Some((cause, None));
                    capacity = false;
                    Ok(())
                }
                AiEvent::ExchangeFailed(_)
                | AiEvent::CacheTransportObserved(_)
                | AiEvent::DeliveryObserved(_)
                | AiEvent::Stop(_) => Ok(()),
            };

            if let Err(cause) = appended {
                failure = Some(cause.into());
                break;
            }
            if self.cancel.is_cancelled() {
                cancelled = true;
                break;
            }
        }

        if failure.is_none() && held {
            match self.book_held_generation_usage(
                turn,
                reference,
                &context,
                held_usage,
                stated_cost,
            ) {
                Ok(booked) => accounting_booked = booked,
                Err(cause) => failure = Some(cause.into()),
            }
        }

        // The assembled message closes the item the live chunks opened, and
        // it is what tells a host the item finished.
        if visibility == GenerationVisibility::Conversation
            && failure.is_none()
            && let Err(cause) = self.close_open_message(turn, context.event, &mut output)
        {
            failure = Some(cause.into());
        }

        Drained {
            stream,
            // Not one of them, and not just the duplicate. Once two calls
            // claim one id, the *first* is no more attributable than the
            // second: a result naming that id answers either. Running the one
            // that happened to arrive first would be picking by stream order,
            // which the provider did not promise means anything.
            pending: if output.corrupt.is_some() {
                Vec::new()
            } else {
                output.pending
            },
            failure,
            cancelled,
            corrupt: output.corrupt,
            error_kind,
            error_message,
            private_text: output.assembled,
            message_text: output.message_text,
            private_tool_use: output.private_tool_use,
            accounting_booked,
            replay_unsafe,
            visible_text,
            message: output.message.or(output.last_message),
            unrun_output,
            degenerate,
            provider_failure,
            capacity,
        }
    }
}

fn project_generation_event(event: AiEvent) -> AiEvent {
    match event {
        AiEvent::Citation { url, title } => {
            let title = title.replace(['\n', '\r', '[', ']', '\\'], " ");
            let text = match url::Url::parse(&url) {
                Ok(url)
                    if matches!(url.scheme(), "http" | "https")
                        && url.host_str().is_some()
                        && url.username().is_empty()
                        && url.password().is_none() =>
                {
                    format!(
                        "\n[{title}]({})",
                        url.as_str().replace('(', "%28").replace(')', "%29")
                    )
                }
                _ => format!("\nSource: {title} (invalid source URL)"),
            };
            AiEvent::TextDelta { text }
        }
        AiEvent::WebSearch { call_id: _, query } => AiEvent::ReasoningDelta {
            text: format!("Searching the web: {query}\n"),
        },
        event => event,
    }
}

#[derive(Default)]
struct GenerationOutput {
    pending: Vec<PendingCall>,
    message: Option<ItemId>,
    // Recovery can mark the last visible item after a block boundary closed it.
    last_message: Option<ItemId>,
    reasoning: Option<ItemId>,
    assembled: String,
    message_text: String,
    seen: BTreeSet<String>,
    corrupt: Option<String>,
    private_tool_use: bool,
}
