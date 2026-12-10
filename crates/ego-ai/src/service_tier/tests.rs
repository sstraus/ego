use super::*;

// Catches a promotion that never ends or changes tiers that are not promotional.
#[test]
fn ultrafast_promotion_ends_at_the_configured_boundary() {
    let promotion = &BUILTIN.ultrafast_promotion;
    let before = Timestamp::from_second(promotion.ends_at_unix_seconds - 1).unwrap();
    let end = Timestamp::from_second(promotion.ends_at_unix_seconds).unwrap();
    assert!(BUILTIN.ultrafast.iter().any(|row| row.promotion));
    for row in &BUILTIN.ultrafast {
        let regular = row.support(None);
        for slug in &row.models {
            let early = ultrafast_support(slug, before).unwrap();
            let late = ultrafast_support(slug, end).unwrap();
            assert_eq!(late, regular, "{slug}");
            if row.promotion {
                assert_eq!(
                    early.token_price_multiplier, promotion.token_price_multiplier,
                    "{slug}"
                );
            } else {
                assert_eq!(early, regular, "{slug}");
            }
        }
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
    let support = FastSupport {
        token_price_multiplier: 2,
        ..fast_support("openai/gpt-6.1-sol").unwrap()
    };
    let fast = fast_quote(&quote, &support).unwrap();
    assert_eq!(fast.uncached_input.unwrap().to_string(), "0.000004");
    assert_eq!(fast.cache_read.unwrap().to_string(), "0.0000002");
    assert_eq!(fast.cache_write.unwrap().to_string(), "0.000005");
    assert_eq!(fast.cache_write_extended.unwrap().to_string(), "0.000008");
    assert_eq!(fast.output.unwrap().to_string(), "0.00002");
    assert_eq!(fast.web_search, quote.web_search);
}
#[test]
fn fast_contract_catches_openrouter_slug_or_tariff_drift_from_captured_endpoints() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/service-tier");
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
