//! The fresh model-resolution boundary owned by the turn loop.

use std::fmt;
use std::sync::Arc;

use futures::future::BoxFuture;

use crate::budget::{Metering, ResolvedRates};
use crate::config::ModelRef;
use crate::generator::capabilities::ModelCapabilities;
use crate::generator::port::Generator;
use crate::generator::types::ThinkingLevel;

pub use crate::event::domain::GenerationRole;

/// Model authority requested for one generation boundary.
///
/// Skill overrides are carried with the request so they cannot mutate or
/// outlive the session selection that supplies ordinary generations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationModelRequest {
    role: GenerationRole,
    model: Option<ModelRef>,
    thinking: Option<ThinkingLevel>,
}

impl GenerationModelRequest {
    pub fn new(role: GenerationRole) -> Self {
        Self {
            role,
            model: None,
            thinking: None,
        }
    }

    pub fn with_skill_scope(
        mut self,
        model: Option<ModelRef>,
        thinking: Option<ThinkingLevel>,
    ) -> Self {
        self.model = model;
        self.thinking = thinking;
        self
    }

    /// Select one explicit reasoning effort for this resolution without changing its role.
    pub fn with_thinking(mut self, thinking: ThinkingLevel) -> Self {
        self.thinking = Some(thinking);
        self
    }

    /// Select one explicit model for this resolution without changing its role.
    pub fn with_model(mut self, model: ModelRef) -> Self {
        self.model = Some(model);
        self
    }

    pub fn role(&self) -> GenerationRole {
        self.role
    }

    pub fn model(&self) -> Option<&ModelRef> {
        self.model.as_ref()
    }

    pub fn thinking(&self) -> Option<ThinkingLevel> {
        self.thinking
    }
}

/// Everything one generation attempt needs from the currently selected model.
pub struct GenerationProfile {
    pub output_limit: Option<std::num::NonZeroU64>,
    pub identity: ModelRef,
    pub request_model: String,
    pub thinking: ThinkingLevel,
    pub generator: Arc<dyn Generator>,
    pub capabilities: ModelCapabilities,
    pub metering: Metering,
    pub rates: Option<ResolvedRates>,
    pub pricing_unavailable: Option<crate::cost::PricingUnavailable>,
}

const DEFAULT_OUTPUT_TOKENS: u64 = 32_768;

impl GenerationProfile {
    pub fn prompt_cache_request(
        &self,
        request: &crate::generator::types::GenRequest,
    ) -> crate::usage::PromptCacheRequest {
        crate::usage::PromptCacheRequest {
            model: self.identity.0.clone(),
            policy: self.generator.prompt_cache_policy(request),
            identity: None,
        }
    }

    /// The response bound used by both ordinary and judge requests.
    ///
    /// Without a declared model maximum, the default also leaves half of a
    /// known context window for input: a model whose window equals the default
    /// would otherwise reserve its whole window for output.
    pub fn output_ceiling(&self) -> Option<u64> {
        match (self.output_limit, self.capabilities.max_output_tokens) {
            (Some(limit), Some(max)) => Some(limit.get().min(max)),
            (Some(limit), None) => Some(limit.get()),
            (None, Some(max)) => Some(max.min(DEFAULT_OUTPUT_TOKENS)),
            (None, None) => Some(
                self.capabilities
                    .max_context_tokens
                    .map_or(DEFAULT_OUTPUT_TOKENS, |window| window / 2)
                    .min(DEFAULT_OUTPUT_TOKENS),
            ),
        }
    }
}

/// Which existing process-exit policy applies when fresh resolution fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenerationModelErrorClass {
    Usage,
    Provider,
    Internal,
}

/// A provider login that must be renewed, named as `ego auth status` names
/// it: the provider id and its account number. Never a connection id, a
/// label, a token or a credential path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExpiredLogin {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<u32>,
}

/// A typed failure to establish current generation authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationModelError {
    pub class: GenerationModelErrorClass,
    pub message: String,
    /// Set only when the credential refresh was refused and only a new
    /// login can continue. The class stays [`GenerationModelErrorClass::Usage`].
    pub expired_login: Option<ExpiredLogin>,
}

impl GenerationModelError {
    pub fn new(class: GenerationModelErrorClass, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
            expired_login: None,
        }
    }

    /// A refused credential refresh: only a new login can continue.
    pub fn auth_expired(login: ExpiredLogin, message: impl Into<String>) -> Self {
        Self {
            expired_login: Some(login),
            ..Self::new(GenerationModelErrorClass::Usage, message)
        }
    }

    /// How a turn ends when this resolution failure stops it.
    pub fn exit_reason(&self) -> crate::event::domain::ExitReason {
        use crate::event::domain::ExitReason;
        if self.expired_login.is_some() {
            return ExitReason::AuthExpired;
        }
        match self.class {
            GenerationModelErrorClass::Usage => ExitReason::Usage,
            GenerationModelErrorClass::Provider => ExitReason::Provider,
            GenerationModelErrorClass::Internal => ExitReason::Internal,
        }
    }
}

impl fmt::Display for GenerationModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GenerationModelError {}

/// Resolves the current authority immediately before one generation attempt.
pub trait GenerationModelSource: Send + Sync {
    /// Existing metadata only; an unbound host must not fabricate an empty catalogue.
    fn catalogue(&self) -> Result<crate::model_catalogue::ModelCatalogue, String> {
        Err("model catalogue is unavailable in this host".into())
    }

    fn resolve<'a>(
        &'a self,
        request: GenerationModelRequest,
    ) -> BoxFuture<'a, Result<GenerationProfile, GenerationModelError>>;
}
