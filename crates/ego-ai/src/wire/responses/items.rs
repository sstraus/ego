use std::collections::BTreeSet;
use std::num::NonZeroU32;

use ego_core::generator::port::AiEvent;
use ego_core::generator::types::ReasoningState;
use serde_json::Value;

use super::super::responses_search::SearchItems;
use super::{Dialect, event::Event};

const OPENAI: &str = "openai-responses";
const CODEX: &str = "openai-codex-responses";
const XAI: &str = "xai-responses";
use super::super::kimi_responses::DIALECT as KIMI;

#[derive(Default)]
pub(super) struct ProviderItems {
    search: SearchItems,
    openai_items: BTreeSet<String>,
    openai_searches: u64,
}

impl ProviderItems {
    pub(super) fn observed(&self, dialect: Dialect) -> u64 {
        if dialect.rules().completed_items_only {
            self.openai_searches
        } else {
            self.search.observed()
        }
    }

    pub(super) fn capture(
        &mut self,
        frame: &str,
        event: &mut Event,
        dialect: Dialect,
        limit: Option<NonZeroU32>,
        out: &mut Vec<AiEvent>,
    ) -> bool {
        let done = event.kind == "response.output_item.done";
        match dialect {
            Dialect::OpenAi if done => {
                if let Ok(raw) = serde_json::from_str::<Value>(frame) {
                    self.openai_done(&raw["item"], out);
                }
            }
            Dialect::OpenAi => {}
            Dialect::Codex => {
                if self.search.capture(frame, CODEX, out, limit) {
                    return true;
                }
                if let Some(item) = event.codex_reasoning.take() {
                    out.push(AiEvent::ReasoningState(state(CODEX, &item)));
                }
            }
            Dialect::Xai | Dialect::Kimi => {
                let name = if dialect == Dialect::Xai { XAI } else { KIMI };
                self.search.capture(frame, name, out, None);
                if done && let Ok(raw) = serde_json::from_str::<Value>(frame) {
                    let item = &raw["item"];
                    match item["type"].as_str() {
                        Some("reasoning")
                            if dialect.rules().clear_reasoning_and_source_citations
                                || item["encrypted_content"].is_string() =>
                        {
                            out.push(AiEvent::ReasoningState(state(name, item)));
                        }
                        Some("web_search_call")
                            if dialect.rules().clear_reasoning_and_source_citations =>
                        {
                            for source in item["action"]["sources"].as_array().into_iter().flatten()
                            {
                                if let Some(url) = source["url"].as_str() {
                                    out.push(AiEvent::Citation {
                                        url: url.into(),
                                        title: source["title"].as_str().unwrap_or(url).into(),
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        false
    }

    fn openai_done(&mut self, item: &Value, out: &mut Vec<AiEvent>) {
        let Some(id) = item["id"].as_str() else {
            return;
        };
        if !self.openai_items.insert(id.to_owned()) {
            return;
        }
        let visible = match item["type"].as_str() {
            Some("web_search_call") => {
                if item["action"]["type"] == "search" {
                    self.openai_searches += 1;
                    out.push(AiEvent::WebSearch {
                        call_id: id.to_owned(),
                        query: item["action"]["query"]
                            .as_str()
                            .unwrap_or("web search")
                            .to_owned(),
                    });
                }
                false
            }
            Some("message") if super::super::responses_search::has_annotations(item) => {
                super::super::responses_search::emit_annotations(item, out);
                true
            }
            _ => return,
        };
        out.push(AiEvent::ProviderContent {
            state: state(OPENAI, item),
            visible,
        });
    }
}

fn state(dialect: &str, item: &Value) -> ReasoningState {
    ReasoningState {
        connection: None,
        dialect: dialect.into(),
        blob: item.to_string(),
    }
}
