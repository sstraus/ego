//! One inventory for the streaming tool-policy contract tests.
use serde_json::Value;

use super::{
    WireFormat,
    anthropic_messages::AnthropicMessages,
    chat_max_tokens::{BedrockChat, ChatMaxTokens},
    deepseek::DeepSeek,
    gemini_interactions::GeminiInteractions,
    github_copilot_completions::GithubCopilotCompletions,
    kimi_anthropic::KimiAnthropic,
    kimi_api::KimiApi,
    kimi_openai::KimiOpenAi,
    kimi_responses::KimiResponses,
    minimax_anthropic::MiniMaxAnthropic,
    nous_portal::NousPortal,
    ollama::Ollama,
    openai_codex_responses::OpenAiCodexResponses,
    openai_completions::{OpenAiCompletions, OpenRouterCompletions},
    openai_responses::OpenAiResponses,
    partner_messages,
    xai_responses::XaiResponses,
    zai::Zai,
};

pub(crate) struct Adapter {
    pub name: &'static str,
    pub wire: &'static dyn WireFormat,
    fixture: &'static str,
    /// Whether this fixture exposes a total compatible with the usage mutation.
    pub input_total: bool,
}

const CHAT: &str = include_str!("../../tests/goldens/chat_completions/stream/tool_calls.sse");
const RESPONSES: &str = include_str!("../../tests/goldens/profile/openai/stream/tool_calls.sse");

pub(crate) fn adapters() -> impl Iterator<Item = (&'static Adapter, &'static str)> {
    ADAPTERS.iter().map(|adapter| (adapter, adapter.fixture))
}

static ADAPTERS: &[Adapter] = &[
    adapter("completions", &OpenAiCompletions, CHAT, true),
    adapter("chat-max-tokens", &ChatMaxTokens, CHAT, true),
    adapter("bedrock-chat", &BedrockChat, CHAT, true),
    adapter("kimi-api", &KimiApi, CHAT, true),
    adapter("zai", &Zai, CHAT, true),
    adapter(
        "openrouter",
        &OpenRouterCompletions,
        include_str!("../../tests/goldens/profile/openrouter/stream/tool_calls.sse"),
        true,
    ),
    // DeepSeek uses separate hit/miss counters instead of cached_tokens.
    adapter(
        "deepseek",
        &DeepSeek,
        include_str!("../../tests/goldens/profile/deepseek/stream/tool_calls.sse"),
        false,
    ),
    adapter(
        "ollama",
        &Ollama,
        include_str!("../../tests/goldens/ollama_tool_call.sse"),
        true,
    ),
    adapter(
        "nous",
        &NousPortal,
        include_str!("../../tests/goldens/profile/nous/stream/tool_calls.sse"),
        true,
    ),
    adapter(
        "copilot",
        &GithubCopilotCompletions,
        include_str!("../../tests/goldens/profile/github-copilot/stream/tool_calls.sse"),
        true,
    ),
    adapter("responses", &OpenAiResponses, RESPONSES, true),
    adapter(
        "subscription",
        &OpenAiCodexResponses,
        include_str!("../../tests/goldens/profile/openai-codex/stream/tool_calls.sse"),
        true,
    ),
    adapter(
        "xai",
        &XaiResponses,
        include_str!("../../tests/goldens/xai_responses_tool.sse"),
        true,
    ),
    // The existing Responses golden covers the fields Kimi shares for this tool turn.
    adapter("kimi-responses", &KimiResponses, RESPONSES, true),
    adapter(
        "kimi-openai",
        &KimiOpenAi,
        include_str!("../../tests/goldens/profile/kimi-coding/stream/kimi_openai_tool.sse"),
        true,
    ),
    // Messages reports disjoint input figures: nothing to exceed.
    adapter(
        "kimi-anthropic",
        &KimiAnthropic,
        include_str!("../../tests/goldens/profile/kimi-coding/stream/kimi_anthropic_tool.sse"),
        false,
    ),
    adapter(
        "anthropic",
        &AnthropicMessages,
        include_str!("../../tests/goldens/profile/anthropic/stream/tool_calls.sse"),
        false,
    ),
    adapter(
        "minimax",
        &MiniMaxAnthropic,
        include_str!("../../tests/goldens/profile/minimax-oauth/stream/tool_calls.sse"),
        false,
    ),
    adapter(
        "bedrock-messages",
        &partner_messages::BEDROCK,
        include_str!("../../tests/goldens/profile/bedrock/stream/tool_calls.sse"),
        false,
    ),
    adapter(
        "vertex-messages",
        &partner_messages::VERTEX,
        include_str!("../../tests/goldens/profile/vertex/stream/tool_calls.sse"),
        false,
    ),
    adapter(
        "gemini",
        &GeminiInteractions,
        include_str!("../../tests/goldens/profile/gemini/stream/tool_calls.sse"),
        true,
    ),
];

const fn adapter(
    name: &'static str,
    wire: &'static dyn WireFormat,
    fixture: &'static str,
    input_total: bool,
) -> Adapter {
    Adapter {
        name,
        wire,
        fixture,
        input_total,
    }
}

/// Rewrite every JSON `data:` frame of `fixture`, then append `tail`.
pub(crate) fn transcript(fixture: &str, rewrite: impl Fn(&mut Value), tail: &str) -> String {
    let mut lines: Vec<String> = fixture
        .lines()
        .map(|line| {
            let Some(data) = line.strip_prefix("data: ") else {
                return line.to_owned();
            };
            let Ok(mut data) = serde_json::from_str::<Value>(data) else {
                return line.to_owned();
            };
            walk(&mut data, &rewrite);
            format!("data: {data}")
        })
        .collect();
    lines.push(String::new());
    lines.push(tail.to_owned());
    lines.join("\n") + "\n\n"
}

fn walk(value: &mut Value, rewrite: &impl Fn(&mut Value)) {
    rewrite(value);
    match value {
        Value::Object(fields) => fields.values_mut().for_each(|value| walk(value, rewrite)),
        Value::Array(values) => values.iter_mut().for_each(|value| walk(value, rewrite)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use ego_core::generator::port::AiEvent;
    use futures::StreamExt;
    use serde_json::json;

    use crate::http::HttpResponse;

    use super::*;

    // Catches: the common decoder puts addressed deltas on the last pending
    // call for every route, or applies item_id routing to Codex's stream.
    #[tokio::test]
    async fn responses_interleaved_argument_deltas_keep_each_routes_attribution() {
        let start = RESPONSES.find("\ndata: ").unwrap();
        let boundary = start + RESPONSES[start..].find("\n\n").unwrap() + 2;
        let second = json!({
            "type": "response.output_item.added",
            "item": {"type": "function_call", "id": "fc_2", "call_id": "call_2",
                     "name": "glob", "arguments": ""}
        });
        let stream = format!(
            "{}data: {second}\n\n{}",
            &RESPONSES[..boundary],
            &RESPONSES[boundary..]
        );
        for (name, first, second) in [
            ("responses", r#"{"path":"src/main.rs"}"#, ""),
            ("subscription", "", r#"{"path":"src/main.rs"}"#),
            ("xai", r#"{"path":"src/main.rs"}"#, ""),
            ("kimi-responses", r#"{"path":"src/main.rs"}"#, ""),
        ] {
            let (adapter, _) = adapters()
                .find(|(adapter, _)| adapter.name == name)
                .unwrap();
            let response = HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: Box::pin(futures::stream::iter(
                    stream
                        .as_bytes()
                        .chunks(17)
                        .map(|chunk| Ok(bytes::Bytes::copy_from_slice(chunk)))
                        .collect::<Vec<_>>(),
                )),
            };
            let calls: Vec<_> = adapter
                .wire
                .decode(Ok(response), None)
                .filter_map(|event| async move {
                    match event {
                        AiEvent::ToolCall { call_id, args, .. } => Some((call_id, args)),
                        _ => None,
                    }
                })
                .collect()
                .await;
            assert_eq!(
                calls,
                [
                    ("call_1".into(), first.into()),
                    ("call_2".into(), second.into())
                ],
                "{name}"
            );
        }
    }
}
