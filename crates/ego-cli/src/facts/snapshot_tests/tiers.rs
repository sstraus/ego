use std::collections::BTreeSet;

use ego_ai::service_tier::ServiceTier;

use super::builtin_only;

// Catches a tier row naming a nonexistent builtin model or a route whose
// effective support disagrees with the authored rows.
#[test]
fn service_tier_rows_reference_builtin_models_and_drive_support() {
    let catalogue = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../ego-ai/catalogue/service-tiers.toml");
    let policy =
        std::fs::read_to_string(catalogue).expect("the builtin catalogue owns premium tier facts");
    let policy: toml::Table = toml::from_str(&policy).unwrap();
    let models = builtin_only();
    for tier in [ServiceTier::Fast, ServiceTier::Ultrafast] {
        let authored: BTreeSet<_> = policy[tier.as_str()]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|group| group["models"].as_array().unwrap())
            .map(|slug| slug.as_str().unwrap())
            .collect();
        let actual: BTreeSet<_> = models
            .iter()
            .filter_map(|(slug, _)| tier.support(slug).map(|_| slug.as_str()))
            .collect();
        let retired = super::super::builtin().retired;
        // Router tiers can be supplied by discovery rather than a builtin row.
        for slug in authored
            .iter()
            .filter(|slug| !slug.starts_with("openrouter/"))
        {
            assert!(
                models.iter().any(|(model, _)| model.as_str() == *slug)
                    || retired.contains_key(*slug),
                "{tier:?}: unknown native model {slug}"
            );
        }
        let authored_builtin = authored
            .into_iter()
            .filter(|slug| models.iter().any(|(model, _)| model.as_str() == *slug))
            .collect();
        assert_eq!(
            actual, authored_builtin,
            "{tier:?} support across the builtin catalogue"
        );
    }
}
