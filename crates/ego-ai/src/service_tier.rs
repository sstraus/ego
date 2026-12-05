//! Catalogue policy from verified provider documentation.
//! See docs/internals/fast-service-tier.md. Unknown support fails closed.

use ego_core::budget::PricingQuote;
use ego_core::cost::Amount;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceTier {
    #[default]
    Standard,
    Fast,
    Ultrafast,
}

impl ServiceTier {
    pub fn from_model_slug(slug: &str) -> Self {
        tiered_model(slug).map_or(Self::Standard, |(_, tier)| tier)
    }

    pub fn support(self, slug: &str) -> Option<FastSupport> {
        match self {
            Self::Standard => None,
            Self::Fast => fast_support(slug),
            Self::Ultrafast => ultrafast_support(slug, time::OffsetDateTime::now_utc()),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Fast => "fast",
            Self::Ultrafast => "ultrafast",
        }
    }

    pub fn validate(self, slug: &str) -> Result<(), String> {
        if self != Self::Standard && self.support(slug).is_none() {
            if self == Self::Fast
                && (slug.contains("claude-opus-4-8") || slug.contains("claude-opus-4.8"))
            {
                return Err(format!(
                    "fast is withdrawn for {slug}: Anthropic removes it on 2026-11-30; use Opus 5.5 for fast, or standard"
                ));
            }
            return Err(format!(
                "{tier} is unavailable for {slug}: the catalogue has no verified {tier} tier and price; use standard",
                tier = self.as_str()
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FastSupport {
    pub token_price_multiplier: u32,
    /// Included subscription allowance is not a currency charge.
    pub included_usage_multiplier: Option<&'static str>,
    pub source: &'static str,
    pub account_requirement: &'static str,
    pub wire_field: &'static str,
    pub wire_value: &'static str,
    pub beta_header: Option<&'static str>,
}

/// Split a verified model variant into its canonical provider slug and speed.
pub fn tiered_model(slug: &str) -> Option<(&str, ServiceTier)> {
    [ServiceTier::Fast, ServiceTier::Ultrafast]
        .into_iter()
        .find_map(|tier| {
            let (base, name) = slug.rsplit_once('-')?;
            (name == tier.as_str() && tier.support(base).is_some()).then_some((base, tier))
        })
}

fn ultrafast_support(slug: &str, now: time::OffsetDateTime) -> Option<FastSupport> {
    let (provider, model) = slug.split_once('/')?;
    let eligible_for_promotion = match model {
        "gpt-6.2-astra" | "gpt-6.2-sol" => true,
        "gpt-6-astra" | "gpt-6.1-sol" => false,
        _ => return None,
    };
    let (source, included_usage_multiplier, account_requirement) = match provider {
        "openai" => (
            "https://developers.openai.com/api/docs/guides/ultrafast-mode",
            None,
            "subject to API organization rate limits and regional availability",
        ),
        "openai-codex" => (
            "https://learn.chatgpt.com/docs/pricing?codex-pricing-speed=ultrafast",
            Some(if eligible_for_promotion { "6" } else { "8" }),
            if model == "gpt-6.2-sol" {
                "ChatGPT Pro 200 in Codex, Pro 500, or eligible Enterprise/Edu workspace"
            } else {
                "ChatGPT Pro 500 or eligible Enterprise/Edu workspace"
            },
        ),
        _ => return None,
    };
    // Published promotion ends at midnight Pacific on March 1, 2027 (08:00 UTC).
    const ULTRAFAST_FULL_RATE_START: i64 = 1_803_888_000;
    Some(FastSupport {
        token_price_multiplier: if eligible_for_promotion
            && now.unix_timestamp() < ULTRAFAST_FULL_RATE_START
        {
            3
        } else {
            6
        },
        included_usage_multiplier,
        source,
        account_requirement,
        wire_field: "service_tier",
        wire_value: "ultrafast",
        beta_header: None,
    })
}

/// Shared by catalogue consumers, selection validation, pricing, and transport.
pub fn fast_support(slug: &str) -> Option<FastSupport> {
    let (provider, model) = slug.split_once('/')?;
    let openai_model = matches!(
        model,
        "gpt-6.2-astra"
            | "gpt-6.2-sol"
            | "gpt-6-astra"
            | "gpt-6.1-sol"
            | "gpt-6.1-terra"
            | "gpt-6-sol"
            | "gpt-6-luna"
    );
    // Opus 4.8 fast is retired upstream on 2026-11-30 and errors with no fallback.
    let anthropic_model = matches!(model, "claude-opus-5-5" | "claude-opus-5");
    match provider {
        "openai" | "openai-codex" if openai_model => Some(FastSupport {
            token_price_multiplier: 2,
            included_usage_multiplier: match (provider, model) {
                ("openai-codex", "gpt-6.2-astra" | "gpt-6.2-sol") => Some("2"),
                ("openai-codex", _) => Some("2.5"),
                _ => None,
            },
            source: if provider == "openai-codex" {
                "https://learn.chatgpt.com/docs/agent-configuration/speed"
            } else {
                "https://developers.openai.com/api/docs/guides/fast-mode"
            },
            account_requirement: "subject to account, model and regional availability",
            wire_field: "service_tier",
            // Codex exposes Fast as a setting, but its Responses route uses priority.
            wire_value: if provider == "openai-codex" {
                "priority"
            } else {
                "fast"
            },
            beta_header: None,
        }),
        "anthropic" if anthropic_model => Some(FastSupport {
            token_price_multiplier: 2,
            included_usage_multiplier: None,
            source: "https://platform.claude.com/docs/en/build-with-claude/fast-mode",
            account_requirement: if model == "claude-opus-5-5" {
                "Start, Build or Scale usage tier"
            } else {
                "research preview access required"
            },
            wire_field: "speed",
            wire_value: "fast",
            beta_header: (model != "claude-opus-5-5").then_some("fast-mode-2026-02-01"),
        }),
        "openrouter" => {
            model
                .strip_prefix("openai/")
                .filter(|m| {
                    matches!(
                        *m,
                        "gpt-6-astra" | "gpt-6.1-sol" | "gpt-6-sol" | "gpt-6-luna"
                    )
                })
                .or_else(|| {
                    model
                        .strip_prefix("anthropic/")
                        .filter(|m| matches!(*m, "claude-opus-5.5" | "claude-opus-5"))
                })?;
            Some(FastSupport {
                token_price_multiplier: 2,
                included_usage_multiplier: None,
                source: "https://openrouter.ai/docs/guides/features/service-tiers",
                account_requirement: "verified upstream fast endpoint; provider-reported settlement, routing may fall back to standard",
                wire_field: "service_tier",
                wire_value: "priority",
                beta_header: None,
            })
        }
        _ => None,
    }
}

/// Multiply token rates only. Search/tool tariffs are not token prices.
/// The same quote bounds and settles the generation.
pub fn fast_quote(quote: &PricingQuote, support: &FastSupport) -> Result<PricingQuote, String> {
    let mut quote = quote.clone();
    let multiplier =
        Amount::new(support.token_price_multiplier.into(), 0).map_err(|error| error.to_string())?;
    for rate in [
        &mut quote.uncached_input,
        &mut quote.cache_read,
        &mut quote.cache_write,
        &mut quote.cache_write_extended,
        &mut quote.output,
    ]
    .into_iter()
    .flatten()
    {
        *rate = rate
            .checked_mul(&multiplier)
            .ok_or("fast token price overflow")?;
    }
    let revision = if support.wire_value == "ultrafast" {
        match support.token_price_multiplier {
            3 => "+ultrafast-promo-2026-12-01",
            _ => "+ultrafast-2027-03-01",
        }
    } else {
        "+fast-2026-10-16"
    };
    quote.revision.0.push_str(revision);
    Ok(quote)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Catches: Sol Fast is refused, uses the API wire spelling on Codex, or inherits the
    // earlier generation's 2.5x included usage rate.
    #[test]
    fn codex_sol_6_2_accepts_fast_at_the_documented_rates() {
        let slug = "openai-codex/gpt-6.2-sol";
        ServiceTier::Fast.validate(slug).unwrap();
        let support = fast_support(slug).unwrap();
        assert_eq!(support.included_usage_multiplier, Some("2"));
        assert_eq!(support.token_price_multiplier, 2);
        assert_eq!(support.wire_field, "service_tier");
        assert_eq!(support.wire_value, "priority");

        let api = fast_support("openai/gpt-6.2-sol").unwrap();
        assert_eq!(api.token_price_multiplier, 2);
        assert_eq!(api.included_usage_multiplier, None);
        assert_eq!(api.wire_field, "service_tier");
        assert_eq!(api.wire_value, "fast");
    }

    #[test]
    fn ultrafast_promotion_and_included_usage_depend_on_the_model() {
        let start = time::OffsetDateTime::from_unix_timestamp(1_803_888_000).unwrap();
        for (model, promotional, included, pro_200) in [
            ("gpt-6.2-astra", 3, "6", false),
            ("gpt-6.2-sol", 3, "6", true),
            ("gpt-6-astra", 6, "8", false),
            ("gpt-6.1-sol", 6, "8", false),
        ] {
            for provider in ["openai", "openai-codex"] {
                let slug = format!("{provider}/{model}");
                let early = ultrafast_support(&slug, start - time::Duration::SECOND).unwrap();
                let late = ultrafast_support(&slug, start).unwrap();
                let expected_included = (provider == "openai-codex").then_some(included);
                assert_eq!(early.wire_value, "ultrafast", "{slug}");
                assert_eq!(early.token_price_multiplier, promotional, "{slug}");
                assert_eq!(late.token_price_multiplier, 6, "{slug}");
                assert_eq!(early.included_usage_multiplier, expected_included, "{slug}");
                assert_eq!(late.included_usage_multiplier, expected_included, "{slug}");
                assert_eq!(
                    early.account_requirement.contains("Pro 200"),
                    provider == "openai-codex" && pro_200,
                    "{slug}"
                );
            }
        }
        for slug in [
            "openai/gpt-6.1-terra",
            "openai-codex/gpt-6-sol",
            "openrouter/openai/gpt-6.2-astra",
        ] {
            assert!(ultrafast_support(slug, start).is_none(), "{slug}");
        }
    }

    // Catch missing Fast rows or a 6.2 allowance copied to Terra.
    #[test]
    fn astra_6_2_and_terra_6_1_accept_fast_at_their_documented_rates() {
        for (model, included) in [("gpt-6.2-astra", "2"), ("gpt-6.1-terra", "2.5")] {
            let codex = fast_support(&format!("openai-codex/{model}")).unwrap();
            assert_eq!(codex.wire_value, "priority");
            assert_eq!(codex.token_price_multiplier, 2);
            assert_eq!(codex.included_usage_multiplier, Some(included));
            let api = fast_support(&format!("openai/{model}")).unwrap();
            assert_eq!(api.wire_value, "fast");
            assert_eq!(api.token_price_multiplier, 2);
            assert_eq!(api.included_usage_multiplier, None);
        }
    }

    #[test]
    fn fast_contract_catches_support_inferred_from_provider_name() {
        for slug in [
            "openai/unknown",
            "openai-codex/codex-auto-review",
            "anthropic/claude-sonnet-5-5",
            "openrouter/unknown/model",
            "gemini/gemini-3.7-pro",
        ] {
            assert!(
                ServiceTier::Fast
                    .validate(slug)
                    .unwrap_err()
                    .contains("no verified fast tier")
            );
            assert!(ServiceTier::Standard.validate(slug).is_ok());
        }
        for slug in [
            "openai/gpt-6.1-sol",
            "openai-codex/gpt-6.1-sol",
            "anthropic/claude-opus-5-5",
            "openrouter/openai/gpt-6.1-sol",
        ] {
            assert_eq!(fast_support(slug).unwrap().token_price_multiplier, 2);
        }
        assert_eq!(
            fast_support("openai-codex/gpt-6.1-sol")
                .unwrap()
                .included_usage_multiplier,
            Some("2.5")
        );
    }

    #[test]
    fn fast_contract_catches_missing_cache_multiplier_or_multiplied_search_tariff() {
        let quote = PricingQuote {
            revision: ego_core::cost::PricingRevision("captured-standard".into()),
            currency: ego_core::cost::CurrencyCode::new("USD").unwrap(),
            uncached_input: Some("0.000002".parse().unwrap()),
            cache_read: Some("0.0000001".parse().unwrap()),
            cache_write: Some("0.0000025".parse().unwrap()),
            cache_write_extended: Some("0.000004".parse().unwrap()),
            output: Some("0.00001".parse().unwrap()),
            web_search: Some("0.01".parse().unwrap()),
            long_context: Vec::new(),
        };
        let fast = fast_quote(&quote, &fast_support("openai/gpt-6.1-sol").unwrap()).unwrap();
        assert_eq!(fast.uncached_input.unwrap().to_string(), "0.000004");
        assert_eq!(fast.cache_read.unwrap().to_string(), "0.0000002");
        assert_eq!(fast.cache_write.unwrap().to_string(), "0.000005");
        assert_eq!(fast.cache_write_extended.unwrap().to_string(), "0.000008");
        assert_eq!(fast.output.unwrap().to_string(), "0.00002");
        assert_eq!(fast.web_search, quote.web_search);
    }
    #[test]
    fn fast_contract_catches_openrouter_slug_or_tariff_drift_from_captured_endpoints() {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/service-tier");
        for model in [
            "openai-gpt-6-astra",
            "openai-gpt-6.1-sol",
            "openai-gpt-6-sol",
            "openai-gpt-6-luna",
            "anthropic-claude-opus-5-5",
            "anthropic-claude-opus-5",
        ] {
            let capture: serde_json::Value = serde_json::from_slice(
                &std::fs::read(root.join(format!("{model}-endpoints.json"))).unwrap(),
            )
            .unwrap();
            let id = capture["data"]["id"].as_str().unwrap();
            let support = fast_support(&format!("openrouter/{id}"))
                .expect("captured canonical model slug must be supported");
            let endpoints = capture["data"]["endpoints"].as_array().unwrap();
            let fast = endpoints
                .iter()
                .find(|endpoint| endpoint["service_tier"] == "priority")
                .unwrap();
            let base_tag = fast["tag"].as_str().unwrap().strip_suffix("/fast").unwrap();
            let standard = endpoints
                .iter()
                .find(|endpoint| endpoint["tag"] == base_tag)
                .unwrap();
            for field in [
                "prompt",
                "completion",
                "input_cache_read",
                "input_cache_write",
            ] {
                if let Some(base) = standard["pricing"][field].as_str() {
                    let base: Amount = base.parse().unwrap();
                    let premium: Amount = fast["pricing"][field].as_str().unwrap().parse().unwrap();
                    assert_eq!(
                        base.checked_mul(
                            &Amount::new(u128::from(support.token_price_multiplier), 0).unwrap()
                        )
                        .unwrap(),
                        premium,
                        "{id} {field}"
                    );
                }
            }
        }
    }
}
