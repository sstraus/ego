use ego_core::state::Usage;
use serde::Deserialize;
use serde_json::{Value, value::RawValue};

use super::Dialect;

#[derive(Deserialize)]
struct CacheUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    input_tokens_details: Option<CacheDetails>,
}

#[derive(Deserialize)]
struct CacheDetails {
    #[serde(default)]
    cached_tokens: u64,
    #[serde(default)]
    cache_write_tokens: u64,
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct ReasoningUsage<T> {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    input_tokens_details: Option<T>,
    #[serde(default)]
    output_tokens_details: Option<OutputDetails>,
}

#[derive(Deserialize)]
struct ReadDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Deserialize)]
struct OutputDetails {
    #[serde(default)]
    reasoning_tokens: u64,
}

pub(super) fn validate_codex(raw: &RawValue) -> serde_json::Result<()> {
    serde_json::from_str::<CacheUsage>(raw.get()).map(|_| ())
}

pub(super) fn map(
    raw: &RawValue,
    applied_ttl: Option<&str>,
    dialect: Dialect,
    mut searches: u64,
) -> Option<Usage> {
    let (input, output, read, written, reasoning) = match dialect {
        Dialect::OpenAi => {
            let usage: ReasoningUsage<CacheDetails> = serde_json::from_str(raw.get()).ok()?;
            let (read, written) = cache_parts(usage.input_tokens_details);
            (
                usage.input_tokens,
                usage.output_tokens,
                read,
                written,
                usage
                    .output_tokens_details
                    .map(|details| details.reasoning_tokens),
            )
        }
        Dialect::Codex => {
            let usage: CacheUsage = serde_json::from_str(raw.get()).ok()?;
            let (read, written) = cache_parts(usage.input_tokens_details);
            (usage.input_tokens, usage.output_tokens, read, written, None)
        }
        Dialect::Xai => {
            let usage: ReasoningUsage<ReadDetails> = serde_json::from_str(raw.get()).ok()?;
            // Successful uses can differ from observed attempts. A supplied zero is real.
            if let Some(reported) =
                serde_json::from_str::<Value>(raw.get())
                    .ok()
                    .and_then(|value| {
                        value["server_side_tool_usage_details"]["web_search_calls"].as_u64()
                    })
            {
                searches = reported;
            }
            (
                usage.input_tokens,
                usage.output_tokens,
                usage
                    .input_tokens_details
                    .map_or(0, |details| details.cached_tokens),
                0,
                usage
                    .output_tokens_details
                    .map(|details| details.reasoning_tokens),
            )
        }
        Dialect::Kimi => {
            let usage: Value = serde_json::from_str(raw.get()).ok()?;
            let details = &usage["input_tokens_details"];
            (
                usage["input_tokens"].as_u64()?,
                count(&usage["output_tokens"])?,
                count(&details["cached_tokens"])?,
                count(&details["cache_write_tokens"])?,
                usage["output_tokens_details"]["reasoning_tokens"].as_u64(),
            )
        }
    };
    let extended = dialect.rules().extended_cache_ttl && applied_ttl == Some("1h");
    Some(Usage {
        uncached_input_tokens: input.checked_sub(read)?.checked_sub(written)?,
        cache_read_tokens: read,
        cache_write_tokens: if extended { 0 } else { written },
        cache_write_extended_tokens: if extended { written } else { 0 },
        output_tokens: output,
        reasoning_tokens: reasoning,
        web_search_requests: searches,
    })
}

fn cache_parts(details: Option<CacheDetails>) -> (u64, u64) {
    details.map_or((0, 0), |details| {
        (details.cached_tokens, details.cache_write_tokens)
    })
}

fn count(value: &Value) -> Option<u64> {
    if value.is_null() {
        Some(0)
    } else {
        value.as_u64()
    }
}
