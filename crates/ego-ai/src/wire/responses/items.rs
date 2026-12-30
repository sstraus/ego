use std::collections::BTreeSet;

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
    /// Searches the provider announced and has not completed, by item id.
    open_searches: BTreeSet<String>,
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
        out: &mut Vec<AiEvent>,
    ) {
        let done = event.kind == "response.output_item.done";
        if let Some(item) = &event.item
            && item.kind.as_deref() == Some("web_search_call")
        {
            let id = item.id.clone().unwrap_or_default();
            if done {
                self.open_searches.remove(&id);
            } else if event.kind == "response.output_item.added" {
                self.open_searches.insert(id);
            }
        }
        match dialect {
            Dialect::OpenAi if done => {
                if let Ok(raw) = serde_json::from_str::<Value>(frame) {
                    self.openai_done(&raw["item"], out);
                }
            }
            Dialect::OpenAi => {}
            Dialect::Codex => {
                self.search.capture(frame, CODEX, out);
                if let Some(item) = event.codex_reasoning.take() {
                    out.push(AiEvent::ReasoningState(state(CODEX, &item)));
                }
            }
            Dialect::Xai | Dialect::Kimi => {
                let name = if dialect == Dialect::Xai { XAI } else { KIMI };
                self.search.capture(frame, name, out);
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
    }

    /// A started search is provider activity even when the response failed
    /// before its item completed. The query is known only from that item.
    pub(super) fn observe_open_searches(&mut self, out: &mut Vec<AiEvent>) {
        out.extend(
            std::mem::take(&mut self.open_searches)
                .into_iter()
                .map(|call_id| AiEvent::WebSearch {
                    call_id,
                    query: "web search".to_owned(),
                }),
        );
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
