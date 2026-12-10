//! Upstream model families recorded through OpenRouter's Chat Completions
//! route (story 1153-cd2b).
//!
//! Each profile is the OpenRouter row on the `openrouter-completions`
//! mapping, asking for one model of a vendor whose own API ego reaches with a
//! Chat Completions contract. A recording proves two things: the Chat wire
//! shape the Chat decoder reads (text, streamed tool-call fragments, the
//! usage report and the error envelope), and how that model behaves at low
//! reasoning effort. It does **not** prove the vendor's own base URL,
//! credential presentation, request dialect or error bodies; those stay
//! schema-derived on the vendor rows. OpenRouter normalizes the stream, so a
//! field that only the vendor's server emits never appears here.

use ego_ai::provider::{OPENROUTER_BASE, ProviderRow};
use ego_ai::wire::openai_completions::OpenRouterCompletions;
use ego_core::generator::types::ThinkingLevel;

use super::{Ceilings, NESTED, Profile, Provenance};

/// Room for a model that reasons before it answers.
///
/// GLM-5.3 and Qwen3.8-Max on OpenRouter accept no `none` effort, so every
/// family asks for `low` and leaves its reasoning room before the word or the
/// call.
const REASONING: Ceilings = Ceilings {
    text: 512,
    tool: 1024,
};

const SOURCE: &str = "OpenRouter Chat Completions, recorded with EGO_SMOKE_RECORD=1";

const fn family(id: &'static str, model: &'static str) -> Profile {
    Profile {
        id,
        thinking: ThinkingLevel::Low,
        base: OPENROUTER_BASE,
        model,
        row: ProviderRow::openrouter_default,
        wire: &OpenRouterCompletions,
        provenance: Provenance::Recorded,
        source: SOURCE,
        subscription: false,
        error_message_at: NESTED,
        ceilings: REASONING,
    }
}

/// DeepSeek V4.1 Flash, the family of the `deepseek` row.
pub const OPENROUTER_DEEPSEEK: Profile =
    family("openrouter-deepseek", "deepseek/deepseek-v4.1-flash");
/// GLM-5.3, the model of the `zai` Chat mapping.
pub const OPENROUTER_GLM: Profile = family("openrouter-glm", "z-ai/glm-5.3");
/// Kimi K3.1, the model of the `kimi-api` Chat mapping.
pub const OPENROUTER_KIMI: Profile = family("openrouter-kimi", "moonshotai/kimi-k3.1-pro");
/// Qwen3.8-Max, the model of the retained Alibaba/Qwen candidate.
pub const OPENROUTER_QWEN: Profile = family("openrouter-qwen", "qwen/qwen3.8-max-0902");
