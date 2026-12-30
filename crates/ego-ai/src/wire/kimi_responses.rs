//! Moonshot Kimi Responses API: `POST /v1/responses`, streamed.
//!
//! Derived field by field from the public OpenAPI schema and guide at
//! `https://platform.kimi.ai/docs/api/responses` and
//! `https://platform.kimi.ai/docs/guide/context-caching`, read 2026-11-21.
//! This is vendor schema evidence, not a live service recording.
//!
//! The endpoint is stateless: `store` is always false and
//! `previous_response_id` and `conversation` are always null. Every turn
//! therefore replays the earlier output items unchanged in `input`, which is
//! also what keeps the request prefix cacheable. The request schema has no
//! `store`, `previous_response_id`, `parallel_tool_calls` or
//! `reasoning.encrypted_content` include, so none of them is sent.

use std::sync::Arc;

use ego_core::generator::capabilities::CacheRetention;
use ego_core::generator::port::AiEvent;
use ego_core::generator::types::{ContentBlock, GenRequest, ReasoningState, Role, ThinkingLevel};
use futures::stream::BoxStream;
use serde_json::{Value, json};

use crate::http::{HttpError, HttpRequest, HttpResponse};

use super::provider_cost::ProviderCost;
use super::{RequestRefused, RequestTarget, WireFormat};

/// Joined onto the Moonshot `https://api.moonshot.ai/v1/` base.
pub const PATH: &str = "responses";
/// Replay dialect of reasoning items and search items this mapping mints.
pub const DIALECT: &str = "kimi-responses";
/// Documented `max_output_tokens` ceiling of the K3 series.
const MAX_OUTPUT_TOKENS: u64 = 1_048_576;
/// HMAC domain label of the cache affinity key; never sent in clear.
const CACHE_LABEL: &str = "kimi-api";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct KimiResponses;

impl WireFormat for KimiResponses {
    /// Cache write is always on: an omitted `prompt_cache_options` is the
    /// documented 5m tier, so `None` retention still reports 300 seconds.
    fn prompt_cache_policy(&self, req: &GenRequest) -> ego_core::usage::PromptCachePolicy {
        let long = req
            .cache
            .as_ref()
            .is_some_and(|cache| cache.retention == CacheRetention::Long);
        ego_core::usage::PromptCachePolicy {
            ttl_seconds: std::num::NonZeroU64::new(if long { 3_600 } else { 300 }),
            refresh_on_read: true,
            lock_ttl: true,
        }
    }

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
        base.as_str() == crate::provider::KIMI_API_BASE
    }

    fn build_request(
        &self,
        target: &RequestTarget<'_>,
        req: &GenRequest,
    ) -> Result<HttpRequest, RequestRefused> {
        Ok(target.post_json(PATH, request_body(req)?))
    }

    fn decode(
        &self,
        response: Result<HttpResponse, HttpError>,
        cost: Option<Arc<dyn ProviderCost>>,
    ) -> BoxStream<'static, AiEvent> {
        decode(response, cost)
    }
}

fn refused(why: impl Into<String>) -> RequestRefused {
    RequestRefused::new(format!("kimi-responses: {}", why.into()))
}

fn effort(level: ThinkingLevel) -> Result<&'static str, RequestRefused> {
    match level {
        ThinkingLevel::Low => Ok("low"),
        ThinkingLevel::High => Ok("high"),
        ThinkingLevel::Max => Ok("max"),
        other => Err(refused(format!(
            "reasoning effort {other:?} is not served; use low, high or max"
        ))),
    }
}

/// Replay one item this mapping minted, unchanged, as the guide requires.
fn replay(state: &ReasoningState) -> Result<Value, RequestRefused> {
    let foreign = || {
        refused(format!(
            "cannot replay provider state minted by {}; dropping it would break preserved reasoning",
            state.dialect
        ))
    };
    if state.dialect != DIALECT {
        return Err(foreign());
    }
    let item: Value = serde_json::from_str(&state.blob).map_err(|_| foreign())?;
    match item["type"].as_str() {
        Some("reasoning") if item["summary"].is_array() || item["content"].is_array() => Ok(item),
        _ => super::responses_search::replay(state, DIALECT).ok_or_else(foreign),
    }
}

/// One user message of `input_text`/`input_image` parts in block order. The
/// schema accepts data-URL images and documents no size or media-type limit.
fn flush_parts(items: &mut Vec<Value>, parts: &mut Vec<Value>) {
    if !parts.is_empty() {
        items.push(json!({"type":"message","role":"user","content":std::mem::take(parts)}));
    }
}

fn input_items(req: &GenRequest) -> Result<Vec<Value>, RequestRefused> {
    let mut items = Vec::new();
    for message in req.messages.messages() {
        let with_image = message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. }));
        let mut parts = Vec::new();
        for block in &message.content {
            match block {
                ContentBlock::Image { image } => {
                    parts.push(json!({
                        "type":"input_image",
                        "image_url":super::openai_completions::image_data_url(image)
                    }));
                    continue;
                }
                ContentBlock::Text { text } if with_image => {
                    parts.push(json!({"type":"input_text","text":text}));
                    continue;
                }
                _ => flush_parts(&mut items, &mut parts),
            }
            items.push(match block {
                ContentBlock::Text { text } => match message.role {
                    // `developer` is the documented system-instruction role.
                    Role::System | Role::HostInstruction => {
                        json!({"type":"message","role":"developer","content":text})
                    }
                    Role::User => json!({"type":"message","role":"user","content":text}),
                    Role::Assistant => json!({
                        "type":"message","role":"assistant",
                        "content":[{"type":"output_text","text":text}]
                    }),
                },
                ContentBlock::ToolUse {
                    call_id,
                    name,
                    args,
                } => json!({"type":"function_call","call_id":call_id,"name":name,"arguments":args}),
                ContentBlock::ToolResult {
                    call_id, output, ..
                } => json!({"type":"function_call_output","call_id":call_id,"output":output}),
                ContentBlock::Reasoning { state } | ContentBlock::ProviderContent { state, .. } => {
                    replay(state)?
                }
                ContentBlock::Audio { .. } => {
                    return Err(refused("the request schema has no audio input part"));
                }
                ContentBlock::Image { .. } => unreachable!("image parts are collected above"),
            });
        }
        flush_parts(&mut items, &mut parts);
    }
    Ok(items)
}

pub fn request_body(req: &GenRequest) -> Result<Vec<u8>, RequestRefused> {
    if req.parallel_tool_calls {
        return Err(refused(
            "the request schema has no parallel tool-call control",
        ));
    }
    if req
        .max_output_tokens
        .is_some_and(|cap| cap == 0 || cap > MAX_OUTPUT_TOKENS)
    {
        return Err(refused(format!(
            "max_output_tokens must be within 1..={MAX_OUTPUT_TOKENS}"
        )));
    }
    let mut tools: Vec<Value> = req
        .tools
        .iter()
        .filter(|tool| req.web_search.is_none() || tool.name != "web_search")
        .map(|tool| {
            json!({
                "type":"function","name":tool.name,
                "description":tool.description,"parameters":tool.parameters
            })
        })
        .collect();
    let mut body = json!({
        "model": req.model,
        "input": input_items(req)?,
        "stream": true,
        "reasoning": {"effort": effort(req.thinking)?},
    });
    let object = body.as_object_mut().expect("a JSON object literal");
    if req.web_search.is_some() {
        // No per-request search limit exists in the schema; only the tool.
        tools.push(json!({"type":"web_search"}));
        object.insert("include".into(), json!(["web_search_call.action.sources"]));
    }
    if !tools.is_empty() {
        object.insert("tools".into(), Value::Array(tools));
    }
    if let Some(cap) = req.max_output_tokens {
        object.insert("max_output_tokens".into(), cap.into());
    }
    if let Some(key) = super::cache::routing_key(req, CACHE_LABEL) {
        let ttl = match req.cache.as_ref().map(|cache| cache.retention) {
            Some(CacheRetention::Long) => "1h",
            _ => "5m",
        };
        object.insert("prompt_cache_key".into(), key.into());
        object.insert(
            "prompt_cache_options".into(),
            json!({"mode":"implicit","ttl":ttl}),
        );
    }
    Ok(serde_json::to_vec(&body).expect("a JSON value serialises"))
}

pub fn decode(
    response: Result<HttpResponse, HttpError>,
    cost: Option<Arc<dyn ProviderCost>>,
) -> BoxStream<'static, AiEvent> {
    super::responses::decode(response, cost, super::responses::Dialect::Kimi)
}
