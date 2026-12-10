use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;

use super::FastSupport;

pub(super) static BUILTIN: LazyLock<TierCatalogue> = LazyLock::new(|| {
    toml::from_str(include_str!("../../catalogue/service-tiers.toml"))
        .expect("builtin service-tier catalogue must be valid")
});

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TierCatalogue {
    pub(super) fast: Vec<TierRow>,
    pub(super) ultrafast: Vec<TierRow>,
    pub(super) ultrafast_promotion: Promotion,
    pub(super) withdrawn_fast: Vec<Withdrawal>,
    pub(super) display_name: BTreeMap<String, String>,
    pub(crate) standard_equivalent: BTreeMap<String, StandardEquivalent>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TierRow {
    pub(super) models: Vec<String>,
    token_price_multiplier: u32,
    included_usage_multiplier: Option<String>,
    source: String,
    account_requirement: String,
    wire_field: String,
    wire_value: String,
    beta_header: Option<String>,
    #[serde(default)]
    pub(super) promotion: bool,
}

impl TierRow {
    pub(super) fn support(&'static self, promotional_multiplier: Option<u32>) -> FastSupport {
        FastSupport {
            token_price_multiplier: promotional_multiplier.unwrap_or(self.token_price_multiplier),
            included_usage_multiplier: self.included_usage_multiplier.as_deref(),
            source: &self.source,
            account_requirement: &self.account_requirement,
            wire_field: &self.wire_field,
            wire_value: &self.wire_value,
            beta_header: self.beta_header.as_deref(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Promotion {
    pub(super) ends_at_unix_seconds: i64,
    pub(super) token_price_multiplier: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Withdrawal {
    pub(super) model_id_fragments: Vec<String>,
    pub(super) reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StandardEquivalent {
    pub(crate) revision_date: String,
    pub(crate) input: String,
    pub(crate) cache_read: String,
    pub(crate) cache_write: String,
    pub(crate) cache_write_extended: Option<String>,
    pub(crate) output: String,
}
