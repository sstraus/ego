//! Nucleus: filesystem source authority and provider/account isolation.

use super::*;
use crate::capability_roots::CapabilityRoot;
use crate::model::CliGenerationModelSource;
use ego_ai::http::{Http, HttpCall};
use ego_core::ceiling::Ceilings;
use ego_core::config::{ConnectionAccess, ConnectionConfig};
use ego_core::generation_model_source::{
    GenerationModelErrorClass, GenerationModelRequest, GenerationRole,
};
use ego_core::generator::types::ThinkingLevel;
use ego_core::turn::CancelToken;
use std::os::unix::fs::symlink;

struct NoHttp;

impl Http for NoHttp {
    fn begin_call(&self) -> Box<dyn HttpCall> {
        panic!("native model admission must not dispatch HTTP");
    }
}

// Catches: duplicate refusal spam, a denied project alias suppressing a valid
// user source, aliases inheriting the caller provider, or switching its account.
#[tokio::test]
async fn shared_skill_aliases_preserve_account_and_root_authority() {
    const CHILD: &str = "EGO_SKILL_ALIAS_ACCOUNT_CHILD";
    const TEST: &str =
        "skill::account_isolation_tests::shared_skill_aliases_preserve_account_and_root_authority";
    let Some(mode) = std::env::var_os(CHILD) else {
        for available in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", TEST, "--nocapture"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", home.path())
                .env("EGO_HOME", home.path())
                .env(
                    CHILD,
                    if available {
                        "available"
                    } else {
                        "unavailable"
                    },
                );
            if available {
                command.env("ANTHROPIC_API_KEY", "synthetic-skill-admission-key");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "available={available}\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains(&format!("test {TEST} ... ok"))
            );
        }
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let first = dir.path().join("agents");
    let second = dir.path().join("claude");
    let shared = dir.path().join("shared");
    for root in [&project, &first, &second, &shared] {
        fs::create_dir_all(root).unwrap();
    }
    for (name, model) in [
        ("sonnet", "sonnet"),
        ("opus", "opus"),
        ("inherited", "InHeRiT"),
        ("qualified", "anthropic/claude-sonnet-5-5"),
        ("nested", "openrouter/z-ai/glm-4.7"),
        ("unresolved", "mystery-model"),
        ("partial", "claude"),
        ("missing-provider", "/sonnet"),
        ("missing-model", "anthropic/"),
    ] {
        let source = shared.join(name);
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("SKILL.md"), format!("---\nname: {name}\ndescription: Check source authority.\nmodel: {model}\n---\nKeep working.\n")).unwrap();
        for root in [&first, &second] {
            symlink(&source, root.join(name)).unwrap();
        }
    }
    symlink(shared.join("sonnet"), project.join("sonnet")).unwrap();
    let discovery = SkillDiscovery {
        roots: vec![
            CapabilityRoot {
                source: SkillSourceAuthority::Project,
                path: project.clone(),
                family: None,
            },
            CapabilityRoot {
                source: SkillSourceAuthority::User,
                path: first.clone(),
                family: None,
            },
            CapabilityRoot {
                source: SkillSourceAuthority::User,
                path: second.clone(),
                family: None,
            },
        ],
        command_roots: Vec::new(),
        trusted_project: true,
    };
    let catalogue = SkillCatalogue::discover(discovery, &["help"]).unwrap();
    let captured = catalogue.capture().unwrap();
    assert_eq!(
        captured.descriptor("sonnet").unwrap().model(),
        Some("anthropic/claude-sonnet-5-5")
    );
    assert_eq!(
        captured.descriptor("opus").unwrap().model(),
        Some("anthropic/claude-opus-5-5")
    );
    assert_eq!(captured.descriptor("inherited").unwrap().model(), None);
    assert_eq!(
        captured.descriptor("qualified").unwrap().model(),
        Some("anthropic/claude-sonnet-5-5")
    );
    assert_eq!(
        captured.descriptor("nested").unwrap().model(),
        Some("openrouter/z-ai/glm-4.7")
    );
    assert_eq!(
        captured.source_paths.get("sonnet"),
        Some(&first.join("sonnet/SKILL.md"))
    );
    let errors: Vec<_> = captured
        .diagnostics
        .iter()
        .map(|error| (error.name.as_str(), error.message.as_str()))
        .collect();
    assert_eq!(
        errors,
        vec![
            (
                "missing-model",
                "field `model`: `anthropic/` is not a provider/model slug, e.g. ollama/qwen3; use `inherit` to keep the caller's model"
            ),
            (
                "missing-provider",
                "field `model`: `/sonnet` is not a provider/model slug, e.g. ollama/qwen3; use `inherit` to keep the caller's model"
            ),
            (
                "partial",
                "field `model`: unknown model alias `claude`; use `opus`, `sonnet`, `haiku`, or an explicit provider/model slug; use `inherit` to keep the caller's model"
            ),
            ("sonnet", "resolves outside its canonical skill root"),
            (
                "unresolved",
                "field `model`: unknown model alias `mystery-model`; use `opus`, `sonnet`, `haiku`, or an explicit provider/model slug; use `inherit` to keep the caller's model"
            ),
        ]
    );
    for name in ["unresolved", "partial", "missing-provider", "missing-model"] {
        for result in [
            captured.catalogue.authorize_model(name),
            captured.catalogue.authorize_user(name),
        ] {
            assert_eq!(
                result.unwrap_err().to_string(),
                format!("there is no admitted skill named {name}")
            );
        }
    }
    let caller = ModelRef("openai-codex/gpt-6.1-sol".into());
    let connections = BTreeMap::from([(
        "caller".into(),
        ConnectionConfig {
            name: "Caller".into(),
            vendor: "openai".into(),
            access: ConnectionAccess::Oauth,
            key_env: Some("MISSING_CALLER_KEY".into()),
            azure_resource: None,
        },
    )]);
    let pinned = Arc::new(
        CliGenerationModelSource::new(
            caller.clone(),
            Some(ThinkingLevel::Low),
            None,
            Ceilings::default(),
            Default::default(),
        )
        .with_connections(Some("caller".into()), connections, Default::default()),
    );
    let unbound = Arc::new(CliGenerationModelSource::new(
        caller.clone(),
        Some(ThinkingLevel::Low),
        None,
        Ceilings::default(),
        Default::default(),
    ));
    pinned
        .selection()
        .install(caller.clone(), ThinkingLevel::Low)
        .unwrap();
    unbound
        .selection()
        .install(caller.clone(), ThinkingLevel::Low)
        .unwrap();
    for (name, expected) in [("sonnet", "claude-sonnet-5-5"), ("opus", "claude-opus-5-5")] {
        let request = GenerationModelRequest::new(GenerationRole::Main).with_skill_scope(
            Some(ModelRef(
                captured.descriptor(name).unwrap().model().unwrap().into(),
            )),
            None,
        );
        let refused = pinned
            .clone()
            .bind(Arc::new(NoHttp), CancelToken::new(), None)
            .resolve(request.clone())
            .await
            .err()
            .expect("a skill cannot switch a selected account");
        assert_eq!(
            refused.message,
            "selected account belongs to openai, not anthropic"
        );
        let resolved = unbound
            .clone()
            .bind(Arc::new(NoHttp), CancelToken::new(), None)
            .resolve(request)
            .await;
        if mode == "available" {
            let resolved = resolved.unwrap();
            assert_eq!(resolved.identity.0, format!("anthropic/{expected}"));
            assert_eq!(resolved.request_model, expected);
        } else {
            let error = resolved
                .err()
                .expect("a missing route cannot admit generation");
            assert_eq!(error.class, GenerationModelErrorClass::Usage);
            assert_eq!(
                error.message,
                "not signed in to the subscription; sign in with 'ego auth login anthropic'"
            );
        }
        assert_eq!(pinned.selection().snapshot().unwrap().identity, caller);
        assert_eq!(unbound.selection().snapshot().unwrap().identity, caller);
    }
}
