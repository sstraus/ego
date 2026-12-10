//! xAI's current Responses API: `POST /v1/responses`, streamed.
//!
//! This mapping is intentionally distinct from
//! [`openai_codex_responses`](super::openai_codex_responses). The public xAI
//! contract and ChatGPT's private Codex backend share parts of the Responses
//! event vocabulary, but not endpoint ownership, request projection, headers,
//! supported reasoning efforts, usage dimensions, or cost declaration.
//!
//! Derived field-by-field from xAI's Responses, streaming, function-calling,
//! reasoning, and cost-tracking documentation, read 2026-08-24. It is vendor
//! schema evidence, not a live server recording.

use std::sync::Arc;

use ego_core::generator::port::AiEvent;
use ego_core::generator::types::{ContentBlock, GenRequest, ImageMediaType, Role, ThinkingLevel};
use futures::stream::BoxStream;
use serde::Serialize;
use serde_json::Value;

use crate::http::{HttpError, HttpRequest, HttpResponse};

use super::provider_cost::ProviderCost;
use super::{RequestRefused, RequestTarget, WireFormat};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct XaiResponses;

impl WireFormat for XaiResponses {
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
        base.as_str() == crate::provider::XAI_BASE
    }

    fn build_request(
        &self,
        target: &RequestTarget<'_>,
        req: &GenRequest,
    ) -> Result<HttpRequest, RequestRefused> {
        build_request(target, req).map_err(RequestRefused::from)
    }

    fn decode(
        &self,
        response: Result<HttpResponse, HttpError>,
        cost: Option<Arc<dyn ProviderCost>>,
    ) -> BoxStream<'static, AiEvent> {
        decode(response, cost)
    }
}

/// Joined onto xAI's public `https://api.x.ai/v1/` base.
pub const PATH: &str = "responses";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inexpressible {
    AudioNotSupported,
    ReasoningStateNotCarriable,
    ReasoningEffortNotSupported(ThinkingLevel),
    ImageMediaTypeNotSupported(ImageMediaType),
    ImageTooLarge { bytes: usize },
    ImageRoleNotSupported,
}

impl std::fmt::Display for Inexpressible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AudioNotSupported => {
                f.write_str("this wire contract does not support audio input")
            }
            Self::ReasoningStateNotCarriable => write!(
                f,
                "xai-responses requires valid private items from its own dialect; dropping foreign state is forbidden"
            ),
            Self::ReasoningEffortNotSupported(level) => write!(
                f,
                "xai-responses cannot express {level:?} on the current grok-4.6 reasoning contract; use low, medium, high, or xhigh"
            ),
            Self::ImageMediaTypeNotSupported(media_type) => write!(
                f,
                "xai-responses image input accepts JPEG and PNG, not {media_type:?}"
            ),
            Self::ImageTooLarge { bytes } => write!(
                f,
                "xai-responses image input is limited to 20 MiB, but this image has {bytes} bytes"
            ),
            Self::ImageRoleNotSupported => {
                write!(f, "xai-responses accepts image input only in user messages")
            }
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
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    model: &'a str,
    stream: bool,
    store: bool,
    include: [&'static str; 1],
    input: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    reasoning: WireReasoning,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_turns: Option<u32>,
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
    },
    WebSearch {
        #[serde(rename = "type")]
        kind: &'static str,
    },
}

fn reasoning_effort(level: ThinkingLevel) -> Result<&'static str, Inexpressible> {
    match level {
        ThinkingLevel::Low => Ok("low"),
        ThinkingLevel::Medium => Ok("medium"),
        ThinkingLevel::High => Ok("high"),
        ThinkingLevel::XHigh => Ok("xhigh"),
        other => Err(Inexpressible::ReasoningEffortNotSupported(other)),
    }
}

fn replay_reasoning(
    state: &ego_core::generator::types::ReasoningState,
) -> Result<Value, Inexpressible> {
    if state.dialect != "xai-responses" {
        return Err(Inexpressible::ReasoningStateNotCarriable);
    }
    let item: Value =
        serde_json::from_str(&state.blob).map_err(|_| Inexpressible::ReasoningStateNotCarriable)?;
    if item["type"] != "reasoning" || !item["encrypted_content"].is_string() {
        return Err(Inexpressible::ReasoningStateNotCarriable);
    }
    Ok(item)
}

const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

fn input_items(req: &GenRequest) -> Result<Vec<Value>, Inexpressible> {
    let mut items = Vec::new();
    for message in req.messages.messages() {
        if message.role == Role::User
            && message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Image { .. }))
        {
            let mut content = Vec::new();
            for block in &message.content {
                if let ContentBlock::Image { image } = block {
                    if !matches!(
                        image.media_type(),
                        ImageMediaType::Jpeg | ImageMediaType::Png
                    ) {
                        return Err(Inexpressible::ImageMediaTypeNotSupported(
                            image.media_type(),
                        ));
                    }
                    if image.bytes().len() > MAX_IMAGE_BYTES {
                        return Err(Inexpressible::ImageTooLarge {
                            bytes: image.bytes().len(),
                        });
                    }
                    content.push(serde_json::json!({
                        "type": "input_image",
                        "image_url": super::openai_completions::image_data_url(image),
                    }));
                }
            }
            for block in &message.content {
                if let ContentBlock::Text { text } = block {
                    content.push(serde_json::json!({
                        "type": "input_text",
                        "text": text,
                    }));
                }
            }
            items.push(serde_json::json!({
                "role": "user",
                "content": content,
            }));
            for block in &message.content {
                match block {
                    ContentBlock::ToolUse {
                        call_id,
                        name,
                        args,
                    } => {
                        items.push(serde_json::json!({
                            "type": "function_call",
                            "call_id": call_id,
                            "name": name,
                            "arguments": args,
                        }));
                    }
                    ContentBlock::ToolResult {
                        call_id, output, ..
                    } => {
                        items.push(serde_json::json!({
                            "type": "function_call_output",
                            "call_id": call_id,
                            "output": output,
                        }));
                    }
                    ContentBlock::Audio { .. } => return Err(Inexpressible::AudioNotSupported),
                    ContentBlock::Reasoning { state } => items.push(replay_reasoning(state)?),
                    ContentBlock::ProviderContent { state, .. } => items.push(
                        super::responses_search::replay(state, "xai-responses")
                            .ok_or(Inexpressible::ReasoningStateNotCarriable)?,
                    ),
                    ContentBlock::Image { .. } | ContentBlock::Text { .. } => {}
                }
            }
            continue;
        }
        for block in &message.content {
            match block {
                ContentBlock::Reasoning { state } => items.push(replay_reasoning(state)?),
                ContentBlock::ProviderContent { state, .. } => items.push(
                    super::responses_search::replay(state, "xai-responses")
                        .ok_or(Inexpressible::ReasoningStateNotCarriable)?,
                ),
                ContentBlock::Audio { .. } => return Err(Inexpressible::AudioNotSupported),
                ContentBlock::Image { .. } => return Err(Inexpressible::ImageRoleNotSupported),
                ContentBlock::Text { text } => match message.role {
                    Role::System | Role::User => items.push(serde_json::json!({
                        "role": match message.role { Role::System => "system", _ => "user" },
                        "content": text,
                    })),
                    Role::Assistant => items.push(serde_json::json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": text }],
                    })),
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
        })
        .collect();
    if req.web_search.is_some() {
        tools.push(WireTool::WebSearch { kind: "web_search" });
    }
    let wire = WireRequest {
        prompt_cache_key: super::cache::routing_key(req, "xai"),
        model: &req.model,
        stream: true,
        store: false,
        include: ["reasoning.encrypted_content"],
        input: input_items(req)?,
        parallel_tool_calls: (!tools.is_empty()).then_some(req.parallel_tool_calls),
        tools,
        reasoning: WireReasoning {
            effort: reasoning_effort(req.thinking)?,
        },
        max_output_tokens: req.max_output_tokens,
        // The documented field bounds the agentic rounds of one response, not
        // individual searches; a round can run several searches. It gets
        // what the turn has left, and ego's turn count, fed by the reported
        // `web_search_calls`, stops offering search once the budget is spent.
        max_turns: req.web_search.map(|search| search.remaining().get()),
    };
    Ok(serde_json::to_vec(&wire).expect("WireRequest serialises"))
}

pub fn build_request(
    target: &RequestTarget<'_>,
    req: &GenRequest,
) -> Result<HttpRequest, Inexpressible> {
    Ok(target.post_json(PATH, request_body(req)?))
}

pub fn decode(
    response: Result<HttpResponse, HttpError>,
    cost: Option<Arc<dyn ProviderCost>>,
) -> BoxStream<'static, AiEvent> {
    super::responses::decode(response, cost, super::responses::Dialect::Xai, None)
}
