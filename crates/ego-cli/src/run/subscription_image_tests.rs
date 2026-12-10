use super::*;

const TEST: &str = "run::tests::subscription_image_tests::image_gen_binds_selected_subscription";

/// Catches: the registry omitting image_gen for a named login or preparing
/// the image request with the legacy or another named account's token.
#[test]
fn image_gen_binds_selected_subscription() {
    const CHILD: &str = "EGO_IMAGE_SUBSCRIPTION_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST])
            .env(CHILD, "1")
            .env("EGO_HOME", home.path())
            .env_remove("OPENAI_API_KEY")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}"
        );
        return;
    }

    let workspace = tempfile::tempdir().unwrap();
    let home = crate::config::ego_home().unwrap();
    let store = crate::auth::AuthStore::new(&home);
    let access = "head.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdF8xIn19.sig";
    for (slot, token) in [
        ("openai-codex", "legacy"),
        ("connection:personal", "personal"),
        ("connection:work", access),
    ] {
        store
            .put(
                slot,
                crate::auth::AuthEntry::OAuth {
                    access: token.into(),
                    refresh: None,
                    expires: None,
                    scope_binding: None,
                },
            )
            .unwrap();
    }
    let mut effective = ego_core::config::resolve(&[], Trust::Untrusted, None).unwrap();
    effective.connection = Some("work".into());
    let account = ego_core::config::ConnectionConfig {
        name: "Saved subscription".into(),
        vendor: "openai".into(),
        access: ego_core::config::ConnectionAccess::Oauth,
        key_env: None,
        azure_resource: None,
    };
    effective
        .connections
        .insert("personal".into(), account.clone());
    effective.connections.insert("work".into(), account);
    let mut args = protocol_args(None, crate::cli::SessionShape::default());
    args.model = Some("openai-codex/fixture".into());
    let registry = composition::tools_with_mode(
        Some(&vec!["image_gen".into()]),
        None,
        None,
        None,
        ego_core::permit::EnvPolicy::Inherited,
        args.model.as_deref(),
        composition::opt_in_tools(&effective, &args, workspace.path()),
    )
    .expect("the selected subscription must offer image_gen");
    let tool = registry[0].as_effect().unwrap();
    let call = tool
        .prepare(
            serde_json::json!({"prompt": "a cat", "path": "cat.png"}),
            &ego_core::permit::PrepareCtx {
                cwd: CanonPath::new(workspace.path().canonicalize().unwrap()),
                resolver: &ego_tools::fs::OsFs,
            },
        )
        .expect("image_gen must prepare using the selected named slot");
    let (route, request) = call.web_http_envelope().unwrap();
    assert_eq!(route.target().host(), "chatgpt.com");
    assert!(request.headers().iter().any(|header| {
        header.name().eq_ignore_ascii_case("authorization")
            && header.is_secret()
            && header.value() == format!("Bearer {access}").as_bytes()
    }));
    assert!(request.headers().iter().any(|header| {
        header.name().eq_ignore_ascii_case("chatgpt-account-id") && header.value() == b"acct_1"
    }));
}
