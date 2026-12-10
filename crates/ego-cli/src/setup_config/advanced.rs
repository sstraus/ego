use ego_core::config::{
    ConfigLayer, Effective, ProfileLayer, Source, Sourced, Trust, UserConfigTarget,
};

type Layers<'a> = &'a [Sourced<ConfigLayer>];
type Stored = fn(&ConfigLayer, Option<&ProfileLayer>) -> Option<String>;
type Resolved = fn(&Effective, Layers<'_>) -> (String, Option<&'static str>);

pub(super) struct AdvancedSetting {
    pub key: &'static str,
    pub description: &'static str,
    stored: Stored,
    resolved: Resolved,
}

impl AdvancedSetting {
    pub fn details(
        &self,
        target: &UserConfigTarget,
        effective: &Effective,
        layers: Layers<'_>,
    ) -> (String, String, String) {
        let stored = layers
            .iter()
            .find(|layer| layer.source == Source::User)
            .and_then(|layer| match target.profile() {
                Some(name) => {
                    (self.stored)(&layer.value, Some(layer.value.profile.get(name.as_str())?))
                }
                None => (self.stored)(&layer.value, None),
            });
        let (value, source) = (self.resolved)(effective, layers);
        let source = source.map_or_else(
            || effective.advanced_source(self.key).to_string(),
            str::to_owned,
        );
        (stored.unwrap_or_else(|| "unset".into()), value, source)
    }
}

/// File settings that setup exposes for inspection.
pub(super) const ADVANCED: &[AdvancedSetting] = &[
    AdvancedSetting {
        key: "max_output_tokens",
        description: "Limit the length of each model reply.",
        stored: |layer, profile| {
            profile
                .map_or(layer.max_output_tokens, |profile| profile.max_output_tokens)
                .map(|value| value.to_string())
        },
        resolved: |effective, _| {
            (
                effective
                    .max_output_tokens
                    .map_or_else(|| "unset".into(), |value| value.to_string()),
                effective
                    .system_output_ceiling_is_binding()
                    .then_some("system (ceiling)"),
            )
        },
    },
    AdvancedSetting {
        key: "compaction.threshold",
        description: "Compact when the context reaches this percent of the window.",
        stored: |layer, profile| {
            profile
                .is_none()
                .then_some(layer.compaction?.threshold?.get().to_string())
        },
        resolved: |effective, _| (effective.compaction.threshold.get().to_string(), None),
    },
    AdvancedSetting {
        key: "task.model",
        description: "Choose the default model for task children.",
        stored: |layer, profile| {
            profile
                .is_none()
                .then(|| {
                    layer
                        .task
                        .as_ref()?
                        .model
                        .as_ref()
                        .map(|model| model.0.clone())
                })
                .flatten()
        },
        resolved: |effective, _| {
            (
                effective
                    .task
                    .model
                    .as_ref()
                    .map_or_else(|| "unset".into(), |model| model.0.clone()),
                None,
            )
        },
    },
    AdvancedSetting {
        key: "task.effort",
        description: "Choose the default reasoning effort for task children.",
        stored: |layer, profile| {
            profile
                .is_none()
                .then_some(layer.task.as_ref()?.effort?.as_str().to_owned())
        },
        resolved: |effective, _| {
            (
                effective
                    .task
                    .effort
                    .map_or_else(|| "unset".into(), |effort| effort.as_str().to_owned()),
                None,
            )
        },
    },
    AdvancedSetting {
        key: "permissions.allow",
        description: "Allow tool calls that match these exact rules.",
        stored: |layer, profile| {
            permissions(layer, profile).map(|permissions| format!("{:?}", permissions.allow))
        },
        resolved: |effective, _| render_rules(&effective.permissions.allow),
    },
    AdvancedSetting {
        key: "permissions.deny",
        description: "Reject tool calls that match these rules.",
        stored: |layer, profile| {
            permissions(layer, profile).map(|permissions| format!("{:?}", permissions.deny))
        },
        resolved: |effective, _| render_rules(&effective.permissions.deny),
    },
    AdvancedSetting {
        key: "instructions.shared_root",
        description: "Share instructions across repositories under one directory.",
        stored: |layer, profile| {
            profile.is_none().then_some(format!(
                "{:?}",
                layer.instructions.as_ref()?.shared_root.as_ref()?
            ))
        },
        resolved: |effective, _| (format!("{:?}", effective.instructions.shared_root), None),
    },
    AdvancedSetting {
        key: "instructions.exclude_roots",
        description: "Exclude subtrees from shared instructions.",
        stored: |layer, profile| {
            profile
                .is_none()
                .then_some(format!("{:?}", layer.instructions.as_ref()?.exclude_roots))
        },
        resolved: |effective, _| (format!("{:?}", effective.instructions.exclude_roots), None),
    },
    AdvancedSetting {
        key: "auth.PROVIDER.protocol_filter",
        description: "Route provider requests through a local protocol filter.",
        stored: |layer, profile| {
            profile
                .is_none()
                .then(|| protocol_filters(&layer.auth))
                .flatten()
        },
        resolved: |effective, _| {
            let providers = protocol_filters(&effective.auth);
            let source = providers.as_ref().map(|_| "user");
            (providers.unwrap_or_else(|| "unset".into()), source)
        },
    },
    AdvancedSetting {
        key: "hooks",
        description: "Run declared handlers at matching lifecycle events.",
        stored: |layer, profile| {
            (profile.is_none() && !layer.hooks.is_empty()).then(|| format!("{:?}", layer.hooks))
        },
        resolved: |_, layers| {
            let value = ego_core::hook::HookCatalogue::admit_typed(layers, &[], Trust::Untrusted)
                .map_err(|error| error.to_string())
                .and_then(|catalogue| {
                    crate::hooks::render(&catalogue, false).map_err(|error| error.to_string())
                })
                .unwrap_or_else(|error| format!("unavailable: {error}"));
            (value, Some("per-handler authority above"))
        },
    },
    AdvancedSetting {
        key: "mcp.servers",
        description: "Connect to configured external tool servers.",
        stored: |layer, profile| {
            let entries = &profile.map_or(&layer.mcp, |profile| &profile.mcp).servers;
            (!entries.is_empty()).then(|| format!("{entries:?}"))
        },
        resolved: |effective, _| {
            (
                format!("{:?}", effective.mcp.entries()),
                Some("per-entry provenance above"),
            )
        },
    },
    AdvancedSetting {
        key: "ui.statusline.providers",
        description: "Add command-provided values to the status line.",
        stored: |layer, profile| {
            let providers = layer.ui.as_ref()?.statusline.as_ref()?.providers.as_ref()?;
            profile.is_none().then(|| format!("{providers:?}"))
        },
        resolved: |effective, _| {
            (
                format!(
                    "{:?}",
                    effective
                        .ui
                        .statusline
                        .as_ref()
                        .and_then(|line| line.providers.as_ref())
                ),
                None,
            )
        },
    },
];

fn permissions<'a>(
    layer: &'a ConfigLayer,
    profile: Option<&'a ProfileLayer>,
) -> Option<&'a ego_core::config::PermCfg> {
    profile.map_or(layer.permissions.as_ref(), |profile| {
        profile.permissions.as_ref()
    })
}

fn protocol_filters(
    configs: &std::collections::HashMap<String, ego_core::config::AuthProviderLayer>,
) -> Option<String> {
    let mut providers = configs
        .iter()
        .filter_map(|(id, config)| config.protocol_filter.is_some().then_some(id.as_str()))
        .collect::<Vec<_>>();
    providers.sort_unstable();
    (!providers.is_empty()).then(|| format!("configured for {}", providers.join(", ")))
}

fn render_rules(rules: &[ego_core::config::SourcedRule]) -> (String, Option<&'static str>) {
    let values = rules
        .iter()
        .map(|rule| {
            let sources = rule
                .origins()
                .iter()
                .map(|source| source.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            format!("{} ({sources})", rule.rule())
        })
        .collect::<Vec<_>>()
        .join("; ");
    (format!("[{values}]"), Some("per-rule sources above"))
}
