//! Shared Responses SSE lifecycle. Each dialect keeps its existing request and event contract.
mod event;
mod items;
mod usage;

use std::collections::BTreeMap;
use std::sync::Arc;

use ego_core::cost::Money;
use ego_core::generator::port::AiEvent;
use ego_core::generator::types::{ErrorKind, StopReason};
use ego_core::state::Usage;
use futures::stream::BoxStream;

use crate::http::{HttpError, HttpResponse};

use super::provider_cost::ProviderCost;
use super::sse::SseDecoder;
use super::{FailureClass, StreamSink, classify_stream_code, streamed_failure};
use event::{Event, EventError};
use items::ProviderItems;

pub(super) use event::Dialect;

pub(super) fn decode(
    response: Result<HttpResponse, HttpError>,
    cost: Option<Arc<dyn ProviderCost>>,
    dialect: Dialect,
) -> BoxStream<'static, AiEvent> {
    super::decode_response(
        response,
        Box::new(Decoder {
            dialect,
            cost,
            sse: SseDecoder::default(),
            items: ProviderItems::default(),
            calls: BTreeMap::new(),
            stop: None,
            failure: None,
            usage: None,
            usage_incoherent: false,
            stated_cost: None,
        }),
    )
}

#[derive(Default)]
struct PartialCall {
    id: Option<String>,
    name: Option<String>,
    args: String,
}

struct Decoder {
    dialect: Dialect,
    sse: SseDecoder,
    items: ProviderItems,
    calls: BTreeMap<String, PartialCall>,
    stop: Option<StopReason>,
    failure: Option<(String, FailureClass)>,
    usage: Option<Usage>,
    usage_incoherent: bool,
    cost: Option<Arc<dyn ProviderCost>>,
    stated_cost: Option<Money>,
}

impl StreamSink for Decoder {
    fn visit_tool_arguments(&self, visit: &mut dyn FnMut(&str, &str, &str)) {
        for (key, call) in &self.calls {
            visit(key, call.name.as_deref().unwrap_or_default(), &call.args);
        }
    }

    fn push(&mut self, chunk: &[u8]) -> Vec<AiEvent> {
        let mut out = Vec::new();
        for frame in self.sse.push(chunk) {
            self.consume(&frame, &mut out);
        }
        out
    }

    fn usage_incoherent(&self) -> bool {
        self.usage_incoherent
    }

    fn finish(mut self: Box<Self>, transport: Option<HttpError>) -> Vec<AiEvent> {
        let mut out = Vec::new();
        if let Some(error) = &transport {
            out.push(AiEvent::DeliveryObserved(error.delivery()));
        }
        if self.stop.is_none() {
            self.items.observe_open_searches(&mut out);
        }
        if let Some((message, class)) = self.failure {
            out.extend(streamed_failure(message, class));
        }
        // Absent identities pass on empty; the shared stage decides.
        out.extend(self.calls.into_values().map(|call| AiEvent::ToolCall {
            call_id: call.id.unwrap_or_default(),
            name: call.name.unwrap_or_default(),
            args: call.args,
        }));
        if let Some(usage) = self.usage {
            out.push(AiEvent::Usage(usage));
        }
        if let Some(cost) = self.stated_cost {
            out.push(AiEvent::ProviderCost { cost });
        }
        if let Some(stop) = self.stop {
            out.push(AiEvent::Stop(stop));
        } else {
            let kind = transport
                .as_ref()
                .map_or(ErrorKind::Transient, HttpError::kind);
            let label = self.dialect.rules().label;
            let message = match transport {
                Some(error) => format!("{label} failed: {error}"),
                None if self.dialect.rules().sse_end_marker && self.sse.has_partial_frame() => {
                    format!("{label} was cut in the middle of an event")
                }
                None => format!("{label} ended without a terminal Responses event"),
            };
            out.push(AiEvent::Error { message, kind });
            out.push(AiEvent::Stop(StopReason::Error));
        }
        out
    }
}

impl Decoder {
    fn consume(&mut self, frame: &str, out: &mut Vec<AiEvent>) {
        if frame == "[DONE]" && self.dialect.rules().sse_end_marker {
            if self.stop.is_none() {
                self.stop = Some(self.success());
            }
            return;
        }
        let Some(mut event) = Event::parse(frame, self.dialect) else {
            return;
        };
        self.items.capture(frame, &mut event, self.dialect, out);
        match event.kind.as_str() {
            "response.output_text.delta" => {
                if let Some(text) = event.delta.filter(|text| !text.is_empty()) {
                    out.push(AiEvent::TextDelta { text });
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta"
                if event.kind == "response.reasoning_summary_text.delta"
                    || self.dialect.rules().raw_reasoning_delta =>
            {
                if let Some(text) = event.delta.filter(|text| !text.is_empty()) {
                    out.push(AiEvent::ReasoningDelta { text });
                }
            }
            "response.output_item.added" => {
                if let Some(item) = event.item
                    && item.kind.as_deref() == Some("function_call")
                {
                    let key = item
                        .id
                        .clone()
                        .or(item.call_id.clone())
                        .unwrap_or_else(|| format!("call-{}", self.calls.len()));
                    let call = self.calls.entry(key).or_default();
                    if self.dialect.rules().overwrite_call_identity {
                        call.id = item.call_id;
                        call.name = item.name;
                    } else {
                        if let Some(id) = item.call_id.or(item.id) {
                            call.id = Some(id);
                        }
                        if let Some(name) = item.name {
                            call.name = Some(name);
                        }
                    }
                    if let Some(args) = item.arguments {
                        call.args.push_str(&args);
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = event.delta {
                    let call = match event.item_id {
                        Some(id) if self.dialect.rules().route_delta_by_item => {
                            self.calls.get_mut(&id)
                        }
                        _ => self.calls.values_mut().last(),
                    };
                    if let Some(call) = call {
                        call.args.push_str(&delta);
                    }
                }
            }
            "response.completed" => self.terminal(event, out),
            "response.incomplete" if self.dialect.rules().explicit_incomplete => {
                self.terminal(event, out);
            }
            "response.failed" | "error" => {
                let EventError { code, message } = event.failure(self.dialect);
                let class = classify_stream_code(code.as_deref());
                let message =
                    message.unwrap_or_else(|| self.dialect.failure_message(code.as_deref()));
                self.fail(message, class, out);
            }
            _ => {}
        }
    }

    fn terminal(&mut self, event: Event, out: &mut Vec<AiEvent>) {
        let response = event.response.unwrap_or_default();
        if let Some(notice) = super::reasoning_dropped(
            response
                .input_transformations
                .as_array()
                .into_iter()
                .flatten()
                .filter(|entry| entry["type"] == "reasoning" && entry["action"] == "removed"),
        ) {
            out.push(notice);
        }
        if let Some(raw) = response.usage.as_deref() {
            if let Some(cost) = self.cost.as_ref().and_then(|decoder| decoder.read(raw)) {
                self.stated_cost = Some(cost);
            }
            match usage::map(
                raw,
                response.cache_ttl.as_deref(),
                self.dialect,
                self.items.observed(self.dialect),
            ) {
                Some(usage) => self.usage = Some(usage),
                None => self.usage_incoherent = true,
            }
        }
        let status = response.status.as_deref().unwrap_or("completed");
        match status {
            "incomplete" if response.content_filtered => self.fail(
                "the provider's content filter stopped the generation".into(),
                FailureClass {
                    kind: ErrorKind::Refused,
                    capacity: false,
                },
                out,
            ),
            "incomplete" => self.stop = Some(StopReason::Length),
            "failed" | "cancelled" => {
                let EventError { code, message } = response.error.unwrap_or_default();
                let class = classify_stream_code(code.as_deref());
                let message =
                    message.unwrap_or_else(|| self.dialect.status_message(status, code.as_deref()));
                self.fail(message, class, out);
            }
            _ => self.stop = Some(self.success()),
        }
    }

    fn success(&self) -> StopReason {
        if self.calls.is_empty() {
            StopReason::Stop
        } else {
            StopReason::ToolUse
        }
    }

    fn fail(&mut self, message: String, class: FailureClass, out: &mut Vec<AiEvent>) {
        self.items.observe_open_searches(out);
        // Deferred streams can report the same refusal more than once.
        if self.dialect.rules().deferred_failure {
            match &mut self.failure {
                None => self.failure = Some((message, class)),
                Some((_, first)) if first.kind == ErrorKind::Unclassified => *first = class,
                Some(_) => {}
            }
        } else {
            out.extend(streamed_failure(message, class));
        }
        self.stop = Some(StopReason::Error);
    }
}
