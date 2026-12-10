//! Read-only model knowledge at the host's model-resolution boundary.

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::ModelRef;
use crate::generator::capabilities::ReasoningEffortSupport;
use crate::generator::types::{ThinkingLevel, ToolDescriptor};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionProfile {
    pub model: ModelRef,
    pub effort: ThinkingLevel,
}

#[derive(Clone, Debug, Serialize)]
pub struct CatalogueProvider {
    pub id: String,
    pub configured: Option<bool>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CatalogueModel {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    pub efforts: ReasoningEffortSupport,
    pub selection_allowed: bool,
    /// Known model facts do not prove current authentication or reachability.
    pub availability: String,
    pub freshness: String,
    pub provenance: String,
}

/// Account identity is only its canonical provider route and provider-local number.
/// Never carry connection labels, storage keys, environment names or auth diagnostics.
#[derive(Clone, Debug, Serialize)]
pub struct CatalogueAccount {
    pub provider: String,
    pub account: u32,
    pub access: crate::config::ConnectionAccess,
    pub credential: String,
    pub snapshot: Option<String>,
    pub models: Vec<CatalogueModel>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ModelCatalogue {
    pub accounts: Vec<CatalogueAccount>,
    pub snapshot: String,
    pub providers: Vec<CatalogueProvider>,
    pub models: Vec<CatalogueModel>,
    pub effort_ceiling: Option<ThinkingLevel>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogueRequest {
    provider: Option<String>,
    account: Option<u32>,
    query: Option<String>,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ActiveTaskProfile {
    pub id: String,
    pub profile: Option<ExecutionProfile>,
}

pub fn active_foreground_tasks(state: &crate::state::SessionState) -> Vec<ActiveTaskProfile> {
    state
        .items
        .iter()
        .filter(|(_, item)| item.tool_name.as_deref() == Some("task") && item.ok.is_none())
        .filter_map(|(id, item)| {
            let args: serde_json::Value = serde_json::from_str(&item.args).ok()?;
            if args.get("background").and_then(serde_json::Value::as_bool) == Some(true) {
                return None;
            }
            Some(ActiveTaskProfile {
                id: id.to_string(),
                profile: state.task_profiles.get(id).cloned(),
            })
        })
        .collect()
}

impl CatalogueRequest {
    pub(crate) fn render(
        &self,
        catalogue: &ModelCatalogue,
        current: Option<&ExecutionProfile>,
        active: &[ActiveTaskProfile],
    ) -> Result<String, String> {
        let limit = self.limit.unwrap_or(16);
        if !(1..=32).contains(&limit) {
            return Err("model_catalogue limit must be between 1 and 32".into());
        }
        if let Some(provider) = &self.provider
            && !catalogue.providers.iter().any(|row| &row.id == provider)
            && !catalogue
                .accounts
                .iter()
                .any(|row| &row.provider == provider)
        {
            return Err(format!("unknown catalogue provider `{provider}`"));
        }
        let selected_account = match self.account {
            Some(0) => return Err("model_catalogue account must be a positive stable account number; use {\"provider\":\"anthropic\",\"account\":1}".into()),
            Some(number) => {
                let provider = self.provider.as_deref().ok_or_else(||
                    "model_catalogue account requires provider; use {\"provider\":\"anthropic\",\"account\":1}".to_owned())?;
                Some(catalogue.accounts.iter().find(|row| row.provider == provider && row.account == number)
                    .ok_or_else(|| format!("unknown catalogue account {number} for provider `{provider}`; list model_catalogue with that provider to inspect captured accounts; retrying unchanged cannot help"))?)
            }
            None => None,
        };
        let source_models = selected_account.map_or(catalogue.models.as_slice(), |account| {
            account.models.as_slice()
        });
        let query = self.query.as_deref().unwrap_or_default().to_lowercase();
        let mut models: Vec<_> = source_models
            .iter()
            .filter(|row| {
                self.provider.as_ref().is_none_or(|provider| {
                    row.id.split_once('/').is_some_and(|(id, _)| id == provider)
                })
            })
            .filter(|row| {
                let id = row.id.to_lowercase();
                query.split_whitespace().all(|term| id.contains(term))
            })
            .collect();
        // Usable models first, so credential gaps cannot push a configured model off the page.
        models.sort_by_key(|row| match row.availability.as_str() {
            "available" => 0,
            other if other.starts_with("missing_credential") => 2,
            _ => 1,
        });
        let end = self.offset.saturating_add(limit).min(models.len());
        let page = models.get(self.offset..end).unwrap_or_default();
        Ok(json!({
            "snapshot": catalogue.snapshot,
            "scope": selected_account.map(|row| json!({"provider":row.provider,"account":row.account,"snapshot":row.snapshot})),
            "accounts": catalogue.accounts.iter().filter(|row| self.provider.as_ref().is_none_or(|provider| &row.provider == provider)).map(|row| json!({
                "provider":row.provider,"account":row.account,"access":row.access,"credential":row.credential,"snapshot":row.snapshot,
                "facts": if row.snapshot.is_some() { "captured" } else { "unknown_snapshot" }
            })).collect::<Vec<_>>(),
            "current": current,
            "active_tasks": active.iter().take(32).collect::<Vec<_>>(),
            "active_tasks_total": active.len(),
            "effort_ceiling": catalogue.effort_ceiling,
            "providers": catalogue.providers.iter().filter(|row| self.provider.as_ref().is_none_or(|id| id == &row.id)).map(|row| {
                let active = current.is_some_and(|profile| profile.model.0.split_once('/').is_some_and(|(id, _)| id == row.id));
                json!({"id":row.id,"configured":if let Some(account) = selected_account { (account.credential == "present").then_some(true) } else if active { Some(true) } else { row.configured }})
            }).collect::<Vec<_>>(),
            "models": page,
            "next_offset": (end < models.len()).then_some(end),
            "discovery": "Captured facts only; account selection is introspection, not a session rebind. Credential presence does not prove live reachability. Missing or stale snapshots remain unknown; external account changes do not update this capture."
        }).to_string())
    }
}

pub(crate) fn descriptor() -> ToolDescriptor {
    ToolDescriptor {
        name: "model_catalogue".into(),
        description: "List redacted provider-local account numbers and page known canonical model IDs (available models first, optionally filtered by a name query), supported reasoning efforts, availability and optional operator notes on when to use each model. Read-only: no network, authentication, refresh or cache writes. Unknown facts remain unknown; current is the actual resolved execution profile.".into(),
        parameters: json!({"type":"object","additionalProperties":false,"properties":{
            "provider":{"type":"string","description":"Optional canonical provider ID."},
            "account":{"type":"integer","minimum":1,"description":"Optional stable account number scoped to the required canonical provider route. Selects captured account facts only; never switches the session. Omit to list accounts with the ordinary catalogue."},
            "query":{"type":"string","description":"Optional words that must all appear in the model ID, across providers, for example `sol 6.1`."},
            "offset":{"type":"integer","minimum":0,"default":0},
            "limit":{"type":"integer","minimum":1,"maximum":32,"default":16}
        }}),
    }
}

/// Existing host model/effort authority; catalogue knowledge never widens it.
#[derive(Clone, Debug)]
pub struct ModelSelectionCeiling {
    pub models: std::collections::BTreeSet<String>,
    pub effort: ThinkingLevel,
}

impl ModelSelectionCeiling {
    pub fn validate(
        &self,
        model: Option<&ModelRef>,
        effort: Option<ThinkingLevel>,
    ) -> Result<(), String> {
        if model.is_some_and(|model| !self.models.contains(&model.0)) {
            return Err("requested model is outside this run's admitted model set".into());
        }
        if effort.is_some_and(|effort| effort > self.effort) {
            return Err("requested effort exceeds this run's admitted ceiling".into());
        }
        Ok(())
    }
}

/// Bind host metadata and selection authority to the ordinary model source.
/// This wrapper has no independent provider or credential resolver.
pub fn admit_source(
    owner: std::sync::Arc<dyn crate::generation_model_source::GenerationModelSource>,
    default_model: ModelRef,
    metadata: Option<std::sync::Arc<ModelCatalogue>>,
    ceiling: Option<ModelSelectionCeiling>,
) -> std::sync::Arc<dyn crate::generation_model_source::GenerationModelSource> {
    if metadata.is_none() && ceiling.is_none() {
        return owner;
    }
    let mut catalogue =
        metadata.map_or_else(|| owner.catalogue(), |metadata| Ok((*metadata).clone()));
    if let (Ok(catalogue), Some(ceiling)) = (&mut catalogue, &ceiling) {
        for model in &mut catalogue.models {
            model.selection_allowed &= ceiling.models.contains(&model.id);
        }
        for id in &ceiling.models {
            if let Some((provider, _)) = id.split_once('/')
                && !catalogue.providers.iter().any(|row| row.id == provider)
            {
                catalogue.providers.push(CatalogueProvider {
                    id: provider.into(),
                    configured: None,
                });
            }
            if !catalogue.models.iter().any(|model| &model.id == id) {
                catalogue.models.push(CatalogueModel {
                    purpose: None,
                    id: id.clone(),
                    efforts: ReasoningEffortSupport::Unknown,
                    selection_allowed: true,
                    availability: "unknown".into(),
                    freshness: "unknown".into(),
                    provenance: "host_admission".into(),
                });
            }
        }
        catalogue.models.sort_by(|a, b| a.id.cmp(&b.id));
        catalogue.providers.sort_by(|a, b| a.id.cmp(&b.id));
        catalogue.effort_ceiling = Some(ceiling.effort);
        catalogue.snapshot = crate::digest::sha256_hex(
            &serde_json::to_vec(catalogue).expect("catalogue serializes"),
        );
    }
    std::sync::Arc::new(AdmittedSource {
        owner,
        default_model,
        catalogue,
        ceiling,
    })
}

struct AdmittedSource {
    owner: std::sync::Arc<dyn crate::generation_model_source::GenerationModelSource>,
    default_model: ModelRef,
    catalogue: Result<ModelCatalogue, String>,
    ceiling: Option<ModelSelectionCeiling>,
}
impl crate::generation_model_source::GenerationModelSource for AdmittedSource {
    fn catalogue(&self) -> Result<ModelCatalogue, String> {
        self.catalogue.clone()
    }
    fn resolve(
        &self,
        request: crate::generation_model_source::GenerationModelRequest,
    ) -> futures::future::BoxFuture<
        '_,
        Result<
            crate::generation_model_source::GenerationProfile,
            crate::generation_model_source::GenerationModelError,
        >,
    > {
        use crate::generation_model_source::{
            GenerationModelError, GenerationModelErrorClass, GenerationRole,
        };
        Box::pin(async move {
            let primary = !matches!(
                request.role(),
                GenerationRole::Judge | GenerationRole::GoalCheck
            );
            if primary && let Some(ceiling) = &self.ceiling {
                ceiling
                    .validate(
                        Some(request.model().unwrap_or(&self.default_model)),
                        request.thinking(),
                    )
                    .map_err(|message| {
                        GenerationModelError::new(GenerationModelErrorClass::Usage, message)
                    })?;
            }
            let profile = self.owner.resolve(request).await?;
            if primary && let Some(ceiling) = &self.ceiling {
                ceiling
                    .validate(Some(&profile.identity), Some(profile.thinking))
                    .map_err(|message| {
                        GenerationModelError::new(GenerationModelErrorClass::Usage, message)
                    })?;
            }
            Ok(profile)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation_model_source::{
        GenerationModelError, GenerationModelErrorClass, GenerationModelRequest,
        GenerationModelSource, GenerationProfile, GenerationRole,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct InventorySource {
        reads: AtomicUsize,
        resolutions: AtomicUsize,
    }
    impl GenerationModelSource for InventorySource {
        fn catalogue(&self) -> Result<ModelCatalogue, String> {
            let revision = self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(ModelCatalogue {
                accounts: vec![],
                snapshot: format!("revision-{revision}"),
                providers: vec![CatalogueProvider {
                    id: "host".into(),
                    configured: Some(true),
                }],
                models: vec![CatalogueModel {
                    purpose: None,
                    id: "host/known".into(),
                    efforts: ReasoningEffortSupport::Unknown,
                    selection_allowed: true,
                    availability: "unknown".into(),
                    freshness: "unknown".into(),
                    provenance: "test".into(),
                }],
                effort_ceiling: None,
            })
        }
        fn resolve(
            &self,
            _: GenerationModelRequest,
        ) -> futures::future::BoxFuture<'_, Result<GenerationProfile, GenerationModelError>>
        {
            self.resolutions.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Err(GenerationModelError::new(
                    GenerationModelErrorClass::Provider,
                    "owner reached",
                ))
            })
        }
    }

    // Catches: lazy catalogue capture, metadata widening selection, and omitted
    // default selections bypassing the same ceiling as explicit task overrides.
    #[test]
    fn admitted_model_catalogue_freezes_inventory_and_rejects_selection_before_resolution() {
        let owner = Arc::new(InventorySource {
            reads: AtomicUsize::new(0),
            resolutions: AtomicUsize::new(0),
        });
        let source = admit_source(
            owner.clone(),
            ModelRef("host/known".into()),
            None,
            Some(ModelSelectionCeiling {
                models: ["host/allowed".into()].into(),
                effort: ThinkingLevel::Low,
            }),
        );
        assert_eq!(
            owner.reads.load(Ordering::SeqCst),
            1,
            "capture occurs at admission"
        );
        let first = source.catalogue().unwrap();
        owner.catalogue().unwrap(); // Later host inventory changes cannot affect this run.
        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            serde_json::to_value(source.catalogue().unwrap()).unwrap()
        );
        assert!(
            !first
                .models
                .iter()
                .find(|model| model.id == "host/known")
                .unwrap()
                .selection_allowed
        );
        assert!(
            first
                .models
                .iter()
                .find(|model| model.id == "host/allowed")
                .unwrap()
                .selection_allowed
        );
        assert_eq!(first.effort_ceiling, Some(ThinkingLevel::Low));
        for request in [
            GenerationModelRequest::new(GenerationRole::Subagent),
            GenerationModelRequest::new(GenerationRole::Subagent)
                .with_model(ModelRef("host/known".into())),
            GenerationModelRequest::new(GenerationRole::Subagent)
                .with_model(ModelRef("host/allowed".into()))
                .with_thinking(ThinkingLevel::High),
        ] {
            let error = futures::executor::block_on(source.resolve(request))
                .err()
                .unwrap();
            assert_eq!(error.class, GenerationModelErrorClass::Usage);
        }
        assert_eq!(owner.resolutions.load(Ordering::SeqCst), 0);
        let error = futures::executor::block_on(
            source.resolve(
                GenerationModelRequest::new(GenerationRole::Subagent)
                    .with_model(ModelRef("host/allowed".into()))
                    .with_thinking(ThinkingLevel::Low),
            ),
        )
        .err()
        .unwrap();
        assert_eq!(error.message, "owner reached");
        assert_eq!(owner.resolutions.load(Ordering::SeqCst), 1);
    }

    // Catches: models with missing credentials fill the first page and hide a configured model that a name query asks for.
    #[test]
    fn name_query_finds_the_available_model_on_the_first_page() {
        let row = |id: &str, availability: &str| CatalogueModel {
            purpose: None,
            id: id.into(),
            efforts: ReasoningEffortSupport::Unknown,
            selection_allowed: true,
            availability: availability.into(),
            freshness: "cached".into(),
            provenance: "test".into(),
        };
        let mut models: Vec<_> = (0..40)
            .map(|n| {
                row(
                    &format!("aws/gpt-6.1-sol-{n}"),
                    "missing_credential: no key",
                )
            })
            .collect();
        models.push(row("openai-codex/gpt-6.1-sol", "available"));
        let catalogue = ModelCatalogue {
            accounts: vec![],
            snapshot: "s".into(),
            providers: vec![],
            models,
            effort_ceiling: None,
        };
        let page = |request: serde_json::Value| {
            let request: CatalogueRequest = serde_json::from_value(request).unwrap();
            let text = request.render(&catalogue, None, &[]).unwrap();
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };
        let by_query = page(json!({"query": "SOL 6.1", "limit": 1}));
        assert_eq!(by_query["models"][0]["id"], "openai-codex/gpt-6.1-sol");
        let unfiltered = page(json!({"limit": 1}));
        assert_eq!(unfiltered["models"][0]["id"], "openai-codex/gpt-6.1-sol");
        let none = page(json!({"query": "nonexistent"}));
        assert_eq!(none["models"].as_array().unwrap().len(), 0);
    }
}
