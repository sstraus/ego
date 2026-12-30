use serde::Deserialize;
use serde_json::{Value, value::RawValue};

use super::usage;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::wire) enum Dialect {
    OpenAi,
    Codex,
    Xai,
    Kimi,
}

#[derive(Clone, Copy)]
pub(super) enum EventFormat {
    Typed,
    Codex,
    Tolerant,
}

/// Shared lifecycle choices. These describe what Ego accepts, not guarantees
/// that every upstream deployment emits the corresponding event shape.
pub(super) struct DialectRules {
    pub format: EventFormat,
    pub label: &'static str,
    pub provider: &'static str,
    pub sse_end_marker: bool,
    pub explicit_incomplete: bool,
    pub raw_reasoning_delta: bool,
    pub overwrite_call_identity: bool,
    pub route_delta_by_item: bool,
    pub deferred_failure: bool,
    pub nested_error_is_authoritative: bool,
    pub extended_cache_ttl: bool,
    pub completed_items_only: bool,
    pub clear_reasoning_and_source_citations: bool,
}

// The public Responses stream gives incomplete its own event and associates
// function deltas with an item. Hosted search is accounted from completed items.
const OPENAI: DialectRules = DialectRules {
    format: EventFormat::Typed,
    label: "the OpenAI response stream",
    provider: "OpenAI",
    sse_end_marker: true,
    explicit_incomplete: true,
    raw_reasoning_delta: true,
    overwrite_call_identity: false,
    route_delta_by_item: true,
    deferred_failure: false,
    nested_error_is_authoritative: false,
    extended_cache_ttl: false,
    completed_items_only: true,
    clear_reasoning_and_source_citations: false,
};
// Session-stream fixtures require typed reasoning envelopes. The inherited
// call-delta routing does not consult item_id, unlike the public SSE path.
const CODEX: DialectRules = DialectRules {
    format: EventFormat::Codex,
    label: "the response stream",
    provider: "the Codex backend",
    route_delta_by_item: false,
    completed_items_only: false,
    ..OPENAI
};
// Preserve the pre-unification stream's deferred errors and terminal mapping;
// no explicit incomplete-event contract is assumed for this route.
const XAI: DialectRules = DialectRules {
    label: "the xAI response stream",
    provider: "xAI",
    explicit_incomplete: false,
    deferred_failure: true,
    completed_items_only: false,
    ..OPENAI
};
// Preserve the tolerant pre-unification decoder: independent field parsing,
// nested error precedence, omission-sensitive call metadata, and source URLs.
// Extended cache settlement requires the TTL echoed on the terminal response.
const KIMI: DialectRules = DialectRules {
    format: EventFormat::Tolerant,
    label: "the Kimi response stream",
    provider: "Kimi",
    sse_end_marker: false,
    explicit_incomplete: true,
    raw_reasoning_delta: false,
    overwrite_call_identity: true,
    nested_error_is_authoritative: true,
    extended_cache_ttl: true,
    clear_reasoning_and_source_citations: true,
    ..XAI
};

impl Dialect {
    pub(super) fn rules(self) -> &'static DialectRules {
        match self {
            Self::OpenAi => &OPENAI,
            Self::Codex => &CODEX,
            Self::Xai => &XAI,
            Self::Kimi => &KIMI,
        }
    }

    pub(super) fn failure_message(self, code: Option<&str>) -> String {
        match (self, code) {
            (Self::OpenAi, Some(code)) => {
                format!("OpenAI reported streamed Responses error {code}")
            }
            (Self::OpenAi, None) => "OpenAI reported a streamed Responses error".into(),
            (Self::Codex, Some(code)) => {
                format!("the Codex backend reported streamed error {code}")
            }
            (Self::Codex, None) => "the Codex backend reported response.failed".into(),
            (Self::Xai, Some(code)) => format!("xAI reported streamed Responses error {code}"),
            (Self::Xai, None) => "xAI reported a streamed Responses error".into(),
            (Self::Kimi, Some(code)) => format!("Kimi reported streamed Responses error {code}"),
            (Self::Kimi, None) => "Kimi reported a streamed Responses error".into(),
        }
    }

    pub(super) fn status_message(self, status: &str, code: Option<&str>) -> String {
        match self {
            Self::OpenAi => format!("OpenAI reported response status {status}"),
            Self::Codex => format!("the Codex backend reported response status {status}"),
            Self::Xai => format!("xAI reported response status {status}"),
            Self::Kimi => self.failure_message(code),
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Event {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub delta: Option<String>,
    #[serde(default)]
    pub item_id: Option<String>,
    #[serde(default)]
    pub item: Option<OutputItem>,
    #[serde(default)]
    pub response: Option<Completed>,
    #[serde(default)]
    error: Option<EventError>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(skip)]
    pub codex_reasoning: Option<Value>,
}

#[derive(Deserialize)]
pub(super) struct OutputItem {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub call_id: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub arguments: Option<String>,
}

#[derive(Default, Deserialize)]
pub(super) struct Completed {
    #[serde(default)]
    pub input_transformations: Value,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub usage: Option<Box<RawValue>>,
    #[serde(default)]
    pub error: Option<EventError>,
    #[serde(skip)]
    pub cache_ttl: Option<String>,
    #[serde(skip)]
    pub content_filtered: bool,
}

#[derive(Default, Deserialize)]
pub(super) struct EventError {
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
}

impl EventError {
    fn from_object(value: &Value) -> Self {
        Self {
            code: string(&value["code"]),
            message: string(&value["message"]),
        }
    }
}

impl Event {
    pub(super) fn parse(frame: &str, dialect: Dialect) -> Option<Self> {
        let rules = dialect.rules();
        let parsed = match rules.format {
            EventFormat::Typed => serde_json::from_str(frame),
            EventFormat::Codex => {
                serde_json::from_str::<CodexEvent>(frame).and_then(CodexEvent::normalize)
            }
            EventFormat::Tolerant => match serde_json::from_str::<Value>(frame) {
                Ok(value) => return Some(Self::tolerant(value)),
                Err(_) => {
                    tracing::warn!(
                        provider = rules.provider,
                        "skipping a Responses event this mapping cannot decode"
                    );
                    return None;
                }
            },
        };
        match parsed {
            Ok(event) => Some(event),
            Err(error) => {
                tracing::warn!(%error, provider = rules.provider, "skipping a Responses event this mapping cannot decode");
                None
            }
        }
    }

    fn tolerant(value: Value) -> Self {
        // This dialect reads fields independently, including on malformed objects.
        let item = &value["item"];
        let response = &value["response"];
        let raw_usage = &response["usage"];
        let usage = if raw_usage.is_object() {
            serde_json::value::to_raw_value(raw_usage).ok()
        } else {
            None
        };
        let error = &value["error"];
        let response_error = &response["error"];
        Self {
            kind: string(&value["type"]).unwrap_or_default(),
            delta: string(&value["delta"]),
            item_id: string(&value["item_id"]),
            item: Some(OutputItem {
                kind: string(&item["type"]),
                call_id: string(&item["call_id"]),
                id: string(&item["id"]),
                name: string(&item["name"]),
                arguments: string(&item["arguments"]),
            }),
            response: Some(Completed {
                input_transformations: response["input_transformations"].clone(),
                status: string(&response["status"]),
                usage,
                error: response_error
                    .is_object()
                    .then(|| EventError::from_object(response_error)),
                cache_ttl: string(&response["prompt_cache_options"]["ttl"]),
                content_filtered: response["incomplete_details"]["reason"] == "content_filter",
            }),
            error: error.is_object().then(|| EventError::from_object(error)),
            message: string(&value["message"]),
            code: string(&value["code"]),
            codex_reasoning: None,
        }
    }

    pub(super) fn failure(self, dialect: Dialect) -> EventError {
        let nested = self
            .response
            .and_then(|response| response.error)
            .or(self.error);
        if dialect.rules().nested_error_is_authoritative
            && let Some(error) = nested
        {
            return error;
        }
        let EventError { code, message } = nested.unwrap_or_default();
        EventError {
            code: code.or(self.code),
            message: message.or(self.message),
        }
    }
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

// Codex validates its reasoning fields even on non-reasoning items, and
// ignores item_id entirely. The other typed dialects use the base item.
#[derive(Deserialize)]
struct CodexEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    delta: Option<String>,
    #[serde(default)]
    item: Option<CodexItem>,
    #[serde(default)]
    response: Option<Completed>,
    #[serde(default)]
    error: Option<EventError>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    code: Option<String>,
}

#[derive(Deserialize)]
struct CodexItem {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    call_id: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
    #[serde(default)]
    encrypted_content: Option<String>,
    #[serde(default)]
    summary: Vec<Value>,
}

impl CodexEvent {
    fn normalize(self) -> serde_json::Result<Event> {
        // Badly typed usage invalidates the entire Codex frame; arithmetic
        // inconsistencies are handled later, once the terminal is consumed.
        if let Some(raw) = self
            .response
            .as_ref()
            .and_then(|response| response.usage.as_deref())
        {
            usage::validate_codex(raw)?;
        }
        let mut codex_reasoning = None;
        let item = self.item.map(|item| {
            if self.kind == "response.output_item.done"
                && item.kind.as_deref() == Some("reasoning")
                && let Some(encrypted_content) = item.encrypted_content
            {
                codex_reasoning = Some(serde_json::json!({
                    "type": "reasoning",
                    "id": item.id,
                    "encrypted_content": encrypted_content,
                    "summary": item.summary
                }));
            }
            OutputItem {
                kind: item.kind,
                call_id: item.call_id,
                id: item.id,
                name: item.name,
                arguments: item.arguments,
            }
        });
        Ok(Event {
            kind: self.kind,
            delta: self.delta,
            item_id: None,
            item,
            response: self.response,
            error: self.error,
            message: self.message,
            code: self.code,
            codex_reasoning,
        })
    }
}
