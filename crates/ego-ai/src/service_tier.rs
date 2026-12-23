//! Catalogue policy from verified provider documentation.
//! See docs/guides/providers.md. Unknown support fails closed.

use ego_core::budget::PricingQuote;
use ego_core::cost::Amount;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

mod catalogue;
use catalogue::{BUILTIN, StandardEquivalent, TierRow};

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
            Self::Ultrafast => ultrafast_support(slug, Timestamp::now()),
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
                && let Some(withdrawal) = BUILTIN
                    .withdrawn_fast
                    .iter()
                    .find(|row| row.model_id_fragments.iter().any(|id| slug.contains(id)))
            {
                return Err(format!(
                    "fast is withdrawn for {slug}: {}",
                    withdrawal.reason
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

fn find_row(rows: &'static [TierRow], slug: &str) -> Option<&'static TierRow> {
    rows.iter()
        .find(|row| row.models.iter().any(|model| model == slug))
}

fn ultrafast_support(slug: &str, now: Timestamp) -> Option<FastSupport> {
    let row = find_row(&BUILTIN.ultrafast, slug)?;
    let promotion = &BUILTIN.ultrafast_promotion;
    let multiplier = (row.promotion && now.as_second() < promotion.ends_at_unix_seconds)
        .then_some(promotion.token_price_multiplier);
    Some(row.support(multiplier))
}

/// Shared by catalogue consumers, selection validation, pricing, and transport.
pub fn fast_support(slug: &str) -> Option<FastSupport> {
    Some(find_row(&BUILTIN.fast, slug)?.support(None))
}

pub(crate) fn standard_api_rates(slug: &str) -> Option<&'static StandardEquivalent> {
    BUILTIN.standard_equivalent.get(slug)
}

/// The catalogue name of a model with its independent tier badge.
/// `slug` is the row's own id, which carries the tier suffix; `display_name`
/// is the source-published name of the base model. `None` when the source
/// published no name, so the caller keeps the raw id.
pub fn model_label(display_name: Option<&str>, slug: &str) -> Option<String> {
    let name = display_name?;
    Some(match ServiceTier::from_model_slug(slug) {
        ServiceTier::Standard => name.to_owned(),
        ServiceTier::Fast => format!("{name} · Fast"),
        ServiceTier::Ultrafast => format!("{name} · Ultrafast"),
    })
}

/// The picker and ACP selector spelling of one model: its catalogue name,
/// tier badge and provider. `None` when no name was published.
pub fn picker_label(
    display_name: Option<&str>,
    slug: &crate::catalogue::ModelSlug,
) -> Option<String> {
    let label = model_label(display_name, &slug.to_string())?;
    Some(format!("{label}  ({})", slug.provider))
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
mod tests;
