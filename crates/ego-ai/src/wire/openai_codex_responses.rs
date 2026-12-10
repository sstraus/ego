//! The `openai-codex-responses` wire format: `POST /codex/responses`, streamed.
//!
//! ChatGPT/Codex subscription backend, not Platform `api.openai.com`. Pi names
//! this shape separately from `openai-responses` (`internals/16-subscription-login.md`
//! §4.1). The body is Responses (`input`, `instructions`, `reasoning.effort`);
//! the path and identity headers are Codex's.

use std::sync::Arc;

use ego_core::generator::port::AiEvent;
use ego_core::generator::types::{
    ContentBlock, GenRequest, HostedSearch, Message, Role, ThinkingLevel,
};
use futures::stream::BoxStream;
use serde::Serialize;
use serde_json::Value;

use crate::http::{HttpError, HttpRequest, HttpResponse};

use super::provider_cost::ProviderCost;
use super::{RequestRefused, RequestTarget, WireFormat};

/// The mapping a Codex subscription row names.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OpenAiCodexResponses;

impl WireFormat for OpenAiCodexResponses {
    fn supports_web_search(&self) -> bool {
        true
    }

    fn supports_default_web_search(
        &self,
        _model: &str,
        base: &url::Url,
        _credential: &crate::provider::ResolvedCredential,
        _strategy: &crate::provider::CredentialStrategy,
    ) -> bool {
        base.as_str() == crate::provider::OPENAI_CODEX_BASE
    }

    fn websocket(&self) -> bool {
        true
    }

    fn build_request(
        &self,
        target: &RequestTarget<'_>,
        req: &GenRequest,
    ) -> Result<HttpRequest, RequestRefused> {
        build_request(target, req).map_err(RequestRefused::from)
    }

    fn cache_request_identity(
        &self,
        body: &[u8],
        scope: String,
        previous_input_items: Option<usize>,
    ) -> Option<ego_core::usage::CacheRequestIdentity> {
        super::cache::responses_request_identity(body, scope, previous_input_items)
    }

    fn decode(
        &self,
        response: Result<HttpResponse, HttpError>,
        cost: Option<Arc<dyn ProviderCost>>,
    ) -> BoxStream<'static, AiEvent> {
        self.decode_generation(response, cost, None)
    }

    fn decode_generation(
        &self,
        response: Result<HttpResponse, HttpError>,
        _cost: Option<Arc<dyn ProviderCost>>,
        search: Option<HostedSearch>,
    ) -> BoxStream<'static, AiEvent> {
        super::responses::decode(
            response,
            None,
            super::responses::Dialect::Codex,
            // The cutoff bounds one response. The turn gate stops offering
            // search once the turn has spent its budget.
            search.map(|search| search.max_requests),
        )
    }
}

/// Joined onto `https://chatgpt.com/backend-api/`.
pub const PATH: &str = "codex/responses";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inexpressible {
    AudioNotSupported,
    ReasoningStateNotCarriable,
}

impl std::fmt::Display for Inexpressible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AudioNotSupported => {
                f.write_str("this wire contract does not support audio input")
            }
            Inexpressible::ReasoningStateNotCarriable => write!(
                f,
                "openai-codex-responses requires valid encrypted reasoning items from its own dialect"
            ),
        }
    }
}

impl std::error::Error for Inexpressible {}

impl From<Inexpressible> for RequestRefused {
    fn from(refused: Inexpressible) -> Self {
        RequestRefused::new(refused.to_string())
    }
}

#[derive(Debug, Serialize)]
struct WireRequest<'a> {
    model: &'a str,
    stream: bool,
    store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    input: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    reasoning: WireReasoning,
    include: [&'static str; 1],
}

#[derive(Debug, Serialize)]
struct WireReasoning {
    effort: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum WireTool<'a> {
    Function {
        #[serde(rename = "type")]
        kind: &'static str,
        name: &'a str,
        description: &'a str,
        parameters: &'a Value,
        /// Always `false`. Omitting it makes the Responses endpoint normalise
        /// the schema to strict mode, which moves every optional property
        /// into `required`; the model then sends fields the tool forbids.
        /// https://developers.openai.com/api/docs/guides/migrate-to-responses
        strict: bool,
    },
    WebSearch {
        #[serde(rename = "type")]
        kind: &'static str,
        external_web_access: bool,
    },
}

fn reasoning_effort(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "none",
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::XHigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

/// The constant `instructions` sent with any system text. GPT-6.2 Sol never
/// reads the `instructions` field from the prompt cache, so the variable system
/// text goes in the first input item, where the cached prefix covers it. See
/// `internals/2026-11-20-codex-instructions-cache-gap.md`.
pub const CODEX_INSTRUCTIONS: &str = "Follow the developer message at the start of the input.";

fn system_instructions(messages: &[Message]) -> Option<String> {
    let text: Vec<&str> = messages
        .iter()
        .filter(|message| message.role == Role::System)
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if text.is_empty() {
        None
    } else {
        Some(text.join("\n"))
    }
}

fn input_items(messages: &[Message]) -> Result<Vec<Value>, Inexpressible> {
    let mut items = Vec::new();
    for message in messages {
        if message.role == Role::System {
            continue;
        }
        for block in &message.content {
            match block {
                ContentBlock::ProviderContent { state, .. } => {
                    items.push(
                        super::responses_search::replay(state, "openai-codex-responses")
                            .ok_or(Inexpressible::ReasoningStateNotCarriable)?,
                    );
                }
                ContentBlock::Reasoning { state } => {
                    if state.dialect != "openai-codex-responses" {
                        return Err(Inexpressible::ReasoningStateNotCarriable);
                    }
                    let item: Value = serde_json::from_str(&state.blob)
                        .map_err(|_| Inexpressible::ReasoningStateNotCarriable)?;
                    if item["type"] != "reasoning" || !item["encrypted_content"].is_string() {
                        return Err(Inexpressible::ReasoningStateNotCarriable);
                    }
                    items.push(item);
                }
                ContentBlock::Audio { .. } => {
                    unreachable!("audio is refused before wire serialization")
                }
                ContentBlock::Image { image } => items.push(serde_json::json!({
                    "role": "user",
                    "content": [{
                        "type": "input_image",
                        "image_url": super::openai_completions::image_data_url(image),
                    }],
                })),
                ContentBlock::Text { text } => match message.role {
                    Role::User => items.push(serde_json::json!({
                        "role": "user",
                        "content": text,
                    })),
                    Role::Assistant => items.push(serde_json::json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": text }],
                    })),
                    Role::System => {}
                },
                ContentBlock::ToolUse {
                    call_id,
                    name,
                    args,
                } => items.push(serde_json::json!({
                    "type": "function_call",
                    "call_id": call_id,
                    "name": name,
                    "arguments": args,
                })),
                ContentBlock::ToolResult {
                    call_id, output, ..
                } => items.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                })),
            }
        }
    }
    Ok(items)
}

pub fn request_body(req: &GenRequest) -> Result<Vec<u8>, Inexpressible> {
    encode(req).map(|(body, _)| body)
}

/// The body and its routing key. The key covers the model, the leading
/// developer item and the tools: the prefix that new sessions share.
fn encode(req: &GenRequest) -> Result<(Vec<u8>, Option<String>), Inexpressible> {
    if super::request_has_audio(req) {
        return Err(Inexpressible::AudioNotSupported);
    }
    let mut tools: Vec<WireTool<'_>> = req
        .tools
        .iter()
        .filter(|tool| req.web_search.is_none() || tool.name != "web_search")
        .map(|tool| WireTool::Function {
            kind: "function",
            name: &tool.name,
            description: &tool.description,
            parameters: &tool.parameters,
            strict: false,
        })
        .collect();
    if let Some(search) = req.web_search {
        // This route has no established individual-search count field.
        // Cached defaults: https://learn.chatgpt.com/docs/web-search.md,
        // checked 2026-11-16. Explicit selection retains live access.
        tools.push(WireTool::WebSearch {
            kind: "web_search",
            external_web_access: search.allow_live_access,
        });
    }
    let system = system_instructions(req.messages.messages());
    let mut input = input_items(req.messages.messages())?;
    if let Some(text) = &system {
        input.insert(
            0,
            serde_json::json!({
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": text }],
            }),
        );
    }
    let stable_prefix =
        serde_json::to_vec(&(&req.model, system.is_some().then(|| &input[0]), &tools))
            .expect("Codex stable prefix serialises");
    let key = super::cache::prefix_routing_key(req, "openai-codex", &stable_prefix);
    let wire = WireRequest {
        model: &req.model,
        stream: true,
        store: false,
        prompt_cache_key: key.clone(),
        instructions: system.is_some().then(|| CODEX_INSTRUCTIONS.to_owned()),
        input,
        parallel_tool_calls: (!tools.is_empty()).then_some(req.parallel_tool_calls),
        tools,
        include: ["reasoning.encrypted_content"],
        reasoning: WireReasoning {
            effort: reasoning_effort(req.thinking),
        },
    };
    Ok((
        serde_json::to_vec(&wire).expect("WireRequest serialises"),
        key,
    ))
}

pub fn build_request(
    target: &RequestTarget<'_>,
    req: &GenRequest,
) -> Result<HttpRequest, Inexpressible> {
    let (body, key) = encode(req)?;
    let mut request = target.post_json(PATH, body);
    // ChatGPT routes the cache by the session header, not by the body key:
    // both carry the prefix key so that new sessions reuse the cached prefix.
    // The ego session identity stays in the journal and the socket binding.
    if let Some(key) = key {
        request
            .headers
            .retain(|header| !header.name().eq_ignore_ascii_case("session-id"));
        request.headers.push(crate::http::public_header(
            "session-id",
            key.clone().into_bytes(),
        ));
        request
            .headers
            .retain(|header| !header.name().eq_ignore_ascii_case("x-client-request-id"));
        request.headers.push(crate::http::public_header(
            "x-client-request-id",
            key.into_bytes(),
        ));
    }
    if !request
        .headers
        .iter()
        .any(|header| header.name().eq_ignore_ascii_case("openai-beta"))
    {
        request.headers.push(crate::http::public_header(
            "openai-beta",
            b"responses=experimental".to_vec(),
        ));
    }
    Ok(request)
}
