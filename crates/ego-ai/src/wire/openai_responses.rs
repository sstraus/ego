//! OpenAI's public Responses API: `POST /v1/responses`, streamed, unstored.
//!
//! Deliberately a third Responses mapping rather than a branch in either
//! existing one, because
//! `docs/guides/providers.md`
//! says so and gives the reason: "Private Codex Responses differs in endpoint,
//! identity, headers, and request/stream behavior; it is not evidence for
//! public OpenAI." [`openai_codex_responses`](super::openai_codex_responses)
//! speaks ChatGPT's private backend and carries its identity;
//! [`xai_responses`](super::xai_responses) speaks xAI's. All three decode
//! overlapping slices of the same *event vocabulary*, which is a shared shape
//! and not a shared contract — the distinction
//! `2026-08-21-a-shared-shape-is-not-a-shared-contract.md` exists to keep.
//!
//! # What the evidence for this file actually is
//!
//! Derived field by field from OpenAI's published Responses reference, the
//! reasoning guide and the streaming guide, read **2026-09-07**. It is vendor
//! schema evidence and **not a live server recording**, which is why the
//! `openai` row is not promoted (`ProviderRow::openai_at`): this repository
//! holds no OpenAI key, so conformance check five has never been made for
//! these bytes. `crates/ego-cli/tests/it/smoke.rs` is where that closes, on a
//! machine that has a key and names the provider.
//!
//! # Two facts worth stating because they look like omissions
//!
//! **`store: false` on every request.** The Responses API defaults `store` to
//! `true`, which would leave a copy of every prompt and completion in
//! OpenAI's retention. A harness that governs what leaves a machine does not
//! opt into that silently, and the ADR names retention as part of the contract
//! this mapping follows.
//!
//! **No per-model effort list here.** The vendor's accepted `reasoning.effort`
//! values differ per model — gpt-6-astra rejects `none` with a 400 while
//! gpt-5.6 accepts six levels — so a list written into this file would be
//! wrong for some model the day it was written. Every [`ThinkingLevel`] has an
//! OpenAI spelling, so this mapping projects all seven and lets
//! `ModelCapabilities::reasoning_efforts` refuse the wrong one *before* a
//! request is built, naming both sides. That is where per-model facts belong
//! and it is already checked; duplicating a guess here would be the second
//! answer to a question the catalogue answers.

use std::sync::Arc;

use ego_core::generator::port::AiEvent;
use ego_core::generator::types::{ContentBlock, GenRequest, ImageMediaType, Role, ThinkingLevel};
use futures::stream::BoxStream;
use serde::Serialize;
use serde_json::Value;
use serde_json::value::RawValue;

use crate::http::{HttpError, HttpRequest, HttpResponse};

use super::provider_cost::ProviderCost;
use super::{RequestRefused, RequestTarget, WireFormat};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OpenAiResponses;

impl WireFormat for OpenAiResponses {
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
        base.as_str() == crate::provider::OPENAI_BASE
    }

    fn prompt_cache_policy(&self, req: &GenRequest) -> ego_core::usage::PromptCachePolicy {
        ego_core::usage::PromptCachePolicy {
            ttl_seconds: cache_retention(req).and_then(|_| std::num::NonZeroU64::new(86_400)),
            // The older-model guide states a maximum retention, not renewal on read.
            refresh_on_read: false,
            lock_ttl: false,
        }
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

/// Joined onto OpenAI's public `https://api.openai.com/v1/` base.
///
/// The Chat Completions path this row used to send is `chat/completions`, and
/// a guard test asserts no public OpenAI request can still reach it.
pub const PATH: &str = "responses";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inexpressible {
    AudioNotSupported,
    ReasoningStateNotCarriable,
    ProviderContentNotCarriable,
    ImageMediaTypeNotSupported(ImageMediaType),
    ImageRoleNotSupported,
}

impl std::fmt::Display for Inexpressible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AudioNotSupported => {
                f.write_str("this wire contract does not support audio input")
            }
            Self::ProviderContentNotCarriable => write!(
                f,
                "openai-responses cannot replay provider content from another dialect or invalid JSON"
            ),
            Self::ReasoningStateNotCarriable => write!(
                f,
                "openai-responses has no established projection for ego's opaque reasoning state; dropping it is forbidden"
            ),
            Self::ImageMediaTypeNotSupported(media_type) => write!(
                f,
                "openai-responses image input accepts PNG, JPEG, WEBP and non-animated GIF, not {media_type:?}"
            ),
            Self::ImageRoleNotSupported => write!(
                f,
                "openai-responses accepts image input only in user messages"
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
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<&'static str>,
    model: &'a str,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tool_calls: Option<u32>,
    /// Always `false`. See this module's header: the default is `true`.
    store: bool,
    input: Vec<WireInput<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    reasoning: WireReasoning,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum WireInput<'a> {
    Value(Value),
    Replayed(&'a RawValue),
}

#[derive(Debug, Serialize)]
struct WireReasoning {
    effort: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum WireTool<'a> {
    WebSearch {
        #[serde(rename = "type")]
        kind: &'static str,
    },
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
}

/// OpenAI's spelling for every level [`ThinkingLevel`] can produce.
///
/// Total, and that is the point — see this module's header. Which of these a
/// given model accepts is a per-model fact the catalogue already holds.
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

fn carries_reasoning(req: &GenRequest) -> bool {
    req.messages
        .messages()
        .iter()
        .flat_map(|message| &message.content)
        .any(|block| matches!(block, ContentBlock::Reasoning { .. }))
}

fn input_items(req: &GenRequest) -> Result<Vec<WireInput<'_>>, Inexpressible> {
    let mut items = Vec::new();
    for message in req.messages.messages() {
        let has_image = message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. }));
        if has_image {
            if message.role != Role::User {
                return Err(Inexpressible::ImageRoleNotSupported);
            }
            // One user message carrying every image and every text part of
            // that turn, images first: the vendor's own examples put the
            // picture before the question about it, and a stable order is
            // what makes the request fixture pinnable.
            let mut content = Vec::new();
            for block in &message.content {
                if let ContentBlock::Image { image } = block {
                    let media_type = image.media_type();
                    if !matches!(
                        media_type,
                        ImageMediaType::Png
                            | ImageMediaType::Jpeg
                            | ImageMediaType::Webp
                            | ImageMediaType::Gif
                    ) {
                        return Err(Inexpressible::ImageMediaTypeNotSupported(media_type));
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
            items.push(WireInput::Value(
                serde_json::json!({ "role": "user", "content": content }),
            ));
        }
        for block in &message.content {
            match block {
                // Never sent: `carries_reasoning` already refused the request
                // that contains one, so this arm is unreachable for reasoning
                // ego minted. It stays explicit rather than falling into a
                // wildcard so that adding a block kind is a compile error
                // here rather than a silently dropped field.
                ContentBlock::ProviderContent { state, .. } => {
                    if state.dialect != "openai-responses" {
                        return Err(Inexpressible::ProviderContentNotCarriable);
                    }
                    items.push(WireInput::Replayed(
                        serde_json::from_str::<&RawValue>(&state.blob)
                            .map_err(|_| Inexpressible::ProviderContentNotCarriable)?,
                    ));
                }
                ContentBlock::Reasoning { .. } => {}
                // Handled above when the message had one, and refused above
                // when the role was wrong.
                ContentBlock::Audio { .. } => return Err(Inexpressible::AudioNotSupported),
                ContentBlock::Image { .. } => {}
                ContentBlock::Text { text } if !has_image => match message.role {
                    Role::System => items.push(WireInput::Value(serde_json::json!({
                        "role": "system",
                        "content": text,
                    }))),
                    Role::User => items.push(WireInput::Value(serde_json::json!({
                        "role": "user",
                        "content": text,
                    }))),
                    Role::Assistant => items.push(WireInput::Value(serde_json::json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": text }],
                    }))),
                },
                ContentBlock::Text { .. } => {}
                ContentBlock::ToolUse {
                    call_id,
                    name,
                    args,
                } => items.push(WireInput::Value(serde_json::json!({
                    "type": "function_call",
                    "call_id": call_id,
                    "name": name,
                    "arguments": args,
                }))),
                ContentBlock::ToolResult {
                    call_id, output, ..
                } => items.push(WireInput::Value(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                }))),
            }
        }
    }
    Ok(items)
}

/// The exact JSON bytes this format would send for `req`.
///
/// Separate from [`build_request`] so a golden can pin the body without a URL
/// or a credential in it, exactly as the Chat mapping this replaces did.
pub fn request_body(req: &GenRequest) -> Result<Vec<u8>, Inexpressible> {
    if super::request_has_audio(req) {
        return Err(Inexpressible::AudioNotSupported);
    }
    if carries_reasoning(req) {
        return Err(Inexpressible::ReasoningStateNotCarriable);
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
    if req.web_search.is_some() {
        tools.push(WireTool::WebSearch { kind: "web_search" });
    }
    let wire = WireRequest {
        // `max_tool_calls` bounds one response, so it gets what the turn has
        // left; ego's own turn count stops offering search at zero.
        max_tool_calls: req.web_search.map(|search| search.remaining().get()),
        prompt_cache_key: super::cache::routing_key(req, "openai"),
        prompt_cache_retention: cache_retention(req),
        model: &req.model,
        stream: true,
        store: false,
        input: input_items(req)?,
        parallel_tool_calls: (!tools.is_empty()).then_some(req.parallel_tool_calls),
        tools,
        reasoning: WireReasoning {
            effort: reasoning_effort(req.thinking),
        },
        max_output_tokens: req.max_output_tokens,
    };
    Ok(serde_json::to_vec(&wire).expect("WireRequest has no non-string map keys and no NaN"))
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
    super::responses::decode(response, cost, super::responses::Dialect::OpenAi, None)
}

fn cache_retention(req: &GenRequest) -> Option<&'static str> {
    req.cache.as_ref().and_then(|cache| {
        // Current vendor guide: GPT-5.6+ uses a different TTL contract.
        // Do not infer support from a model-name prefix.
        const EXTENDED: &[&str] = &[
            "gpt-5.5",
            "gpt-5.5-pro",
            "gpt-5.4",
            "gpt-5.2",
            "gpt-5.1-codex-max",
            "gpt-5.1",
            "gpt-5.1-codex",
            "gpt-5.1-codex-mini",
            "gpt-5.1-chat-latest",
            "gpt-5",
            "gpt-5-codex",
            "gpt-4.1",
        ];
        (cache.retention == ego_core::generator::capabilities::CacheRetention::Long
            && EXTENDED.contains(&req.model.as_str()))
        .then_some("24h")
    })
}
