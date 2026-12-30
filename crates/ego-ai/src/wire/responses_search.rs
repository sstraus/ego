//! Shared Responses search items, citations and observed usage.
use std::collections::BTreeSet;

use ego_core::generator::port::AiEvent;
use ego_core::generator::types::ReasoningState;
use serde_json::Value;

#[derive(Debug, Default)]
pub(super) struct SearchItems {
    items: BTreeSet<String>,
    searches: BTreeSet<String>,
}

impl SearchItems {
    pub(super) fn observed(&self) -> u64 {
        self.searches.len() as u64
    }

    /// Capture completed search and citation items without limiting provider work.
    pub(super) fn capture(&mut self, frame: &str, dialect: &str, out: &mut Vec<AiEvent>) {
        let Ok(frame) = serde_json::from_str::<Value>(frame) else {
            return;
        };
        let done = frame["type"] == "response.output_item.done";
        let item = &frame["item"];
        let search = item["type"] == "web_search_call";
        if !done {
            return;
        }
        let message = item["type"] == "message";
        if !search && !(message && (has_annotations(item) || item["phase"].is_string())) {
            return;
        }
        let Some(replayed) = output_item(item) else {
            return;
        };
        let blob = replayed.to_string();
        let key = item["id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| blob.clone());
        if !self.items.insert(key.clone()) {
            return;
        }
        if search && item["action"]["type"] == "search" && self.searches.insert(key.clone()) {
            let query = item["action"]["query"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| {
                    let queries: Vec<_> = item["action"]["queries"]
                        .as_array()?
                        .iter()
                        .filter_map(Value::as_str)
                        .collect();
                    (!queries.is_empty()).then(|| queries.join("; "))
                })
                .unwrap_or_else(|| "web search".into());
            let call_id = item["id"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("search-{}", self.searches.len()));
            out.push(AiEvent::WebSearch { call_id, query });
        }
        emit_annotations(item, out);
        let state = ReasoningState {
            connection: None,
            dialect: dialect.into(),
            blob,
        };
        out.push(if message && !has_annotations(item) {
            AiEvent::ProviderMessage { state }
        } else {
            AiEvent::ProviderContent {
                state,
                visible: message,
            }
        });
    }
}

/// The input form of a completed search or message item. A cited message stays
/// complete. `phase` stays because GPT-6.2 discards the reasoning that follows
/// a message replayed without it:
/// https://developers.openai.com/api/docs/guides/reasoning
pub(crate) fn output_item(item: &Value) -> Option<Value> {
    match item["type"].as_str()? {
        "web_search_call" => Some(item.clone()),
        "message" if has_annotations(item) => Some(item.clone()),
        "message" => {
            let text: String = item["content"]
                .as_array()?
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect();
            if text.is_empty() {
                return None;
            }
            let mut message = serde_json::json!({
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": text }],
            });
            if item["phase"].is_string() {
                message["phase"] = item["phase"].clone();
            }
            Some(message)
        }
        _ => None,
    }
}

/// A message that [`output_item`] rebuilt from its text and `phase`. It names no
/// provider object, so any connection may replay it, like plain text.
pub(crate) fn is_plain_message(state: &ReasoningState) -> bool {
    serde_json::from_str::<Value>(&state.blob)
        .is_ok_and(|item| item["type"] == "message" && item.get("id").is_none())
}

pub(super) fn has_annotations(item: &Value) -> bool {
    item["content"].as_array().is_some_and(|parts| {
        parts.iter().any(|part| {
            part["annotations"]
                .as_array()
                .is_some_and(|annotations| !annotations.is_empty())
        })
    })
}

pub(super) fn emit_annotations(item: &Value, out: &mut Vec<AiEvent>) {
    for part in item["content"].as_array().into_iter().flatten() {
        for citation in part["annotations"].as_array().into_iter().flatten() {
            if citation["type"] == "url_citation"
                && let Some(url) = citation["url"].as_str()
            {
                out.push(AiEvent::Citation {
                    url: url.into(),
                    title: citation["title"].as_str().unwrap_or(url).into(),
                });
            }
        }
    }
}

/// Keep the provider's complete object; do not reconstruct encrypted fields or annotations.
pub(super) fn replay(state: &ReasoningState, dialect: &str) -> Option<Value> {
    if state.dialect != dialect {
        return None;
    }
    let item: Value = serde_json::from_str(&state.blob).ok()?;
    match item["type"].as_str()? {
        "web_search_call" => Some(item),
        "message" if item["content"].is_array() => Some(item),
        _ => None,
    }
}
