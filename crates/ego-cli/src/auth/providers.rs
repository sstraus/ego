//! Built-in host authentication support, independent of accounts and opt-in policy.

use super::*;
use crate::cli::AuthImportKind;
use ego_core::config::ConnectionAccess;

// Accepted imports and catalogue eligibility are one policy: a direct import may
// remain supported without being offered for lasting account management.
struct ImportMethod {
    route: &'static str,
    kind: AuthImportKind,
    /// Whether catalogue-driven hosts should offer this accepted method.
    offered: bool,
}

const IMPORTS: &[ImportMethod] = &[
    ImportMethod {
        route: "anthropic",
        kind: AuthImportKind::ApiKey,
        offered: true,
    },
    ImportMethod {
        route: "openai",
        kind: AuthImportKind::ApiKey,
        offered: true,
    },
    ImportMethod {
        route: "openrouter",
        kind: AuthImportKind::ApiKey,
        offered: true,
    },
    ImportMethod {
        route: "anthropic",
        kind: AuthImportKind::OauthToken,
        offered: true,
    },
    ImportMethod {
        route: "openai-codex",
        kind: AuthImportKind::OauthToken,
        // Pasted subscription access tokens cannot renew. Keep direct import
        // compatibility without offering this as a lasting account method.
        offered: false,
    },
];

pub(super) fn supports_import(route: &str, kind: AuthImportKind) -> bool {
    IMPORTS
        .iter()
        .any(|method| method.route == route && method.kind == kind)
}

pub(super) fn supports_browser(flow: BuiltInFlow) -> bool {
    matches!(
        flow,
        BuiltInFlow::Anthropic | BuiltInFlow::OpenAiCodex | BuiltInFlow::OpenRouter
    )
}

pub(super) fn supports_device(flow: BuiltInFlow) -> bool {
    // MiniMax's special device protocol and ordinary device request support
    // remain owned by the same validator used before a host login starts.
    host::device_flow(flow.id()).is_ok()
}

pub(super) fn login_access(route: &str) -> ConnectionAccess {
    if oauth::built_in(route) == Some(BuiltInFlow::OpenRouter) {
        ConnectionAccess::Key
    } else {
        ConnectionAccess::Oauth
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum MethodId {
    DeviceOauth,
    BrowserOauth,
    OauthToken,
    ApiKey,
}

#[derive(Serialize)]
struct Method {
    id: MethodId,
    kind: &'static str,
    route: &'static str,
}

#[derive(Serialize)]
struct Provider {
    id: &'static str,
    name: &'static str,
    methods: Vec<Method>,
}

fn display_name(id: &str) -> &'static str {
    match id {
        "openai" => "OpenAI",
        "anthropic" => "Anthropic",
        "github-copilot" => "GitHub Copilot",
        "xai" => "xAI",
        "kimi-coding" => "Kimi Coding",
        "minimax" => "MiniMax",
        "nous" => "Nous",
        "openrouter" => "OpenRouter",
        _ => unreachable!("every built-in host authentication family has a display name"),
    }
}

fn kind(access: ConnectionAccess) -> &'static str {
    match access {
        ConnectionAccess::Key => "api_key",
        ConnectionAccess::Oauth => "oauth",
    }
}

fn add(
    providers: &mut BTreeMap<&'static str, Provider>,
    route: &'static str,
    id: MethodId,
    access: ConnectionAccess,
) {
    let family = connection_vendor(route);
    providers
        .entry(family)
        .or_insert_with(|| Provider {
            id: family,
            name: display_name(family),
            methods: Vec::new(),
        })
        .methods
        .push(Method {
            id,
            kind: kind(access),
            route,
        });
}

/// No configuration or credential store is needed to describe implemented support.
pub(super) fn json() -> Result<String, AuthError> {
    #[derive(Serialize)]
    struct Catalogue {
        v: u8,
        providers: Vec<Provider>,
    }

    let mut providers = BTreeMap::new();
    for &flow in BuiltInFlow::all() {
        let route = flow.id();
        let access = login_access(route);
        if supports_device(flow) {
            add(&mut providers, route, MethodId::DeviceOauth, access);
        }
        if supports_browser(flow) {
            add(&mut providers, route, MethodId::BrowserOauth, access);
        }
    }
    for method in IMPORTS.iter().filter(|method| method.offered) {
        let id = match method.kind {
            AuthImportKind::ApiKey => MethodId::ApiKey,
            AuthImportKind::OauthToken => MethodId::OauthToken,
        };
        add(
            &mut providers,
            method.route,
            id,
            host::import_access(method.kind),
        );
    }
    for provider in providers.values_mut() {
        provider.methods.sort_by_key(|method| method.id);
    }
    serde_json::to_string(&Catalogue {
        v: 1,
        providers: providers.into_values().collect(),
    })
    .map(|json| format!("{json}\n"))
    .map_err(|_| {
        host::error(
            "output_failed",
            "could not encode provider capabilities JSON",
        )
    })
}
