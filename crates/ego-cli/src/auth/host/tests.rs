//! Inputs: selected key/static OAuth/rotating OAuth accounts and public device fields.
//! Failures: expired/revoked access, lost refresh response, process restart,
//! concurrent refresh and unrelated-account isolation. All material is synthetic.

use super::*;
use ego_ai::http::{Http, HttpCall, PreparedHttpCall};
use ego_core::permit::{OneHopResponse, TransportError, TransportFailure};
use futures::future::BoxFuture;
use std::sync::atomic::{AtomicUsize, Ordering};

struct FakeProvider {
    calls: Arc<AtomicUsize>,
    lost: bool,
    unsent: bool,
    revoked: bool,
}

impl Http for FakeProvider {
    fn begin_call(&self) -> Box<dyn HttpCall> {
        Box::new(Self {
            calls: self.calls.clone(),
            lost: self.lost,
            unsent: self.unsent,
            revoked: self.revoked,
        })
    }
}

impl HttpCall for FakeProvider {
    fn execute(
        &mut self,
        _: PreparedHttpCall,
    ) -> BoxFuture<'static, Result<OneHopResponse, TransportError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let lost = self.lost;
        let unsent = self.unsent;
        let revoked = self.revoked;
        Box::pin(async move {
            tokio::task::yield_now().await;
            if unsent {
                return Err(TransportError::definitely_unsent(
                    TransportFailure::Connect("synthetic refused connection".into()),
                ));
            }
            if lost {
                return Err(TransportError::possibly_sent(
                    TransportFailure::ResponseBody("synthetic lost response".into()),
                ));
            }
            let (status, body) = if revoked {
                (
                    400,
                    br#"{"error":"invalid_grant","echo":"REFRESH-CANARY"}"#.to_vec(),
                )
            } else {
                (200, br#"{"access_token":"ACCESS-CANARY","refresh_token":"NEW-REFRESH-CANARY","expires_in":3600}"#.to_vec())
            };
            Ok(OneHopResponse::response(status, Vec::new(), body))
        })
    }
}

struct RetryHelper(AtomicUsize);
impl CredentialCommandPort for RetryHelper {
    fn run<'a>(
        &'a self,
        _: CredentialCommandRequest,
    ) -> BoxFuture<'a, Result<SecretMaterial, CredentialCommandFailure>> {
        let first = self.0.fetch_add(1, Ordering::SeqCst) == 0;
        Box::pin(async move {
            if first {
                return Err(CredentialCommandFailure::CommandTimeout);
            }
            Ok(r#"{"access":"HELPER-ACCESS-CANARY","refresh":"HELPER-REFRESH-CANARY","expires":4102444800000}"#.into())
        })
    }
}

fn oauth_entry(expires: u64) -> AuthEntry {
    AuthEntry::OAuth {
        access: "OLD-ACCESS-CANARY".into(),
        refresh: Some("REFRESH-CANARY".into()),
        expires: Some(expires),
        scope_binding: None,
    }
}

async fn refresh(home: &Path, http: &dyn Http) -> Result<Option<String>, AuthError> {
    refresh_connection_at(
        home,
        "chosen",
        "anthropic",
        CredentialSource::BuiltIn("anthropic".into()),
        None,
        http,
        &OsCredentialCommand,
        &CancelToken::new(),
        None,
    )
    .await
}

#[tokio::test]
async fn host_account_token_contract() {
    assert_eq!(
        device_challenge(
            "openai",
            "https://example.invalid/device",
            "PUBLIC-CODE",
            1800000000,
            5
        ),
        serde_json::json!({"type":"device_code", "provider":"openai", "account":null,
            "verification_uri":"https://example.invalid/device", "user_code":"PUBLIC-CODE", "expires_at":1800000000, "interval":5})
    );
    let home = tempfile::tempdir().unwrap();
    let store = AuthStore::new(home.path());
    let slot = connection_storage_key("chosen");
    store.put(&slot, oauth_entry(1)).unwrap();
    store
        .put(
            "connection:other",
            AuthEntry::ApiKey {
                key: "OTHER-CANARY".into(),
            },
        )
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let http = FakeProvider {
        calls: calls.clone(),
        lost: false,
        unsent: false,
        revoked: false,
    };
    let (a, b) = tokio::join!(refresh(home.path(), &http), refresh(home.path(), &http));
    assert_eq!(
        (a.unwrap(), b.unwrap(), calls.load(Ordering::SeqCst)),
        (None, None, 1)
    );
    let entries = store.read().unwrap();
    let mut config = ego_core::config::ConfigLayer::default();
    config
        .account_numbers
        .entry("openai".into())
        .or_default()
        .insert("chosen".into(), 2);
    let mut connection = ego_core::config::ConnectionConfig {
        name: "Chosen".into(),
        vendor: "openai".into(),
        access: ego_core::config::ConnectionAccess::Oauth,
        key_env: None,
        azure_resource: None,
    };
    let mut output: serde_json::Value = serde_json::from_str(
        &export(
            &config,
            "chosen",
            &connection,
            "openai-codex",
            &entries[&slot],
        )
        .unwrap(),
    )
    .unwrap();
    let expires = output["expires_at"].as_u64().unwrap();
    assert!((now_ms() / 1000 + 3598..=now_ms() / 1000 + 3601).contains(&expires));
    output["expires_at"] = serde_json::json!(1800000000);
    assert_eq!(
        output,
        serde_json::json!({"provider":"openai", "connection":"chosen", "account":2,
        "env":"OPENAI_CODEX_ACCESS_TOKEN", "access_token":"ACCESS-CANARY", "expires_at":1800000000})
    );
    assert_eq!(
        secret_text(match &entries["connection:other"] {
            AuthEntry::ApiKey { key } => key,
            _ => unreachable!(),
        })
        .unwrap(),
        "OTHER-CANARY"
    );
    connection.access = ego_core::config::ConnectionAccess::Key;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &export(
                &config,
                "chosen",
                &connection,
                "openai",
                &AuthEntry::ApiKey {
                    key: "KEY-CANARY".into()
                }
            )
            .unwrap()
        )
        .unwrap(),
        serde_json::json!({"provider":"openai", "connection":"chosen", "account":2, "env":"OPENAI_API_KEY", "access_token":"KEY-CANARY", "expires_at":null})
    );
    let static_oauth = AuthEntry::OAuth {
        access: "STATIC-CANARY".into(),
        refresh: None,
        expires: None,
        scope_binding: None,
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &export(
                &config,
                "chosen",
                &connection,
                "openai-codex",
                &static_oauth
            )
            .unwrap()
        )
        .unwrap()["access_token"],
        "STATIC-CANARY"
    );
    assert_eq!(
        error_json(
            &export(
                &config,
                "chosen",
                &connection,
                "openai-codex",
                &oauth_entry(1)
            )
            .unwrap_err()
        )["error"]["code"],
        "expired_login"
    );

    // A lost response fences the same revision when the store is reopened.
    store.put(&slot, oauth_entry(2)).unwrap();
    let lost = FakeProvider {
        calls: calls.clone(),
        lost: true,
        unsent: false,
        revoked: false,
    };
    let error = refresh(home.path(), &lost).await.unwrap_err();
    assert_eq!(error_json(&error)["error"]["code"], "refresh_uncertain");
    drop(store);
    let error = refresh(home.path(), &http).await.unwrap_err();
    assert_eq!(
        (
            error_json(&error)["error"]["code"].clone(),
            calls.load(Ordering::SeqCst)
        ),
        (serde_json::json!("refresh_uncertain"), 2)
    );
    let store = AuthStore::new(home.path());
    // A different published revision supersedes the old fence.
    store.put(&slot, oauth_entry(3)).unwrap();
    let revoked = FakeProvider {
        calls: calls.clone(),
        lost: false,
        unsent: false,
        revoked: true,
    };
    let error = refresh(home.path(), &revoked).await.unwrap_err();
    assert_eq!(error_json(&error)["error"]["code"], "revoked_login");
    assert_eq!(store.read().unwrap()[&slot].kind(), "expired");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        error_json(&AuthError::InvalidConfig("REFRESH-CANARY".into())),
        serde_json::json!({"type":"error", "error":{"code":"auth_failed", "message":"authentication failed; check the provider and account selection"}})
    );
    for (body, code) in [
        (br#"{"error":"expired_token"}"#.as_slice(), "expired_login"),
        (br#"{"error":"access_denied"}"#.as_slice(), "denied_login"),
    ] {
        let error = check_device_response(&oauth::TokenStatus::new(400, body)).unwrap_err();
        assert_eq!(error_json(&error)["error"]["code"], code);
    }
    store.put(&slot, oauth_entry(4)).unwrap();
    let unsent = FakeProvider {
        calls: calls.clone(),
        lost: false,
        unsent: true,
        revoked: false,
    };
    let error = refresh(home.path(), &unsent).await.unwrap_err();
    assert_eq!(
        error_json(&error)["error"]["code"],
        "temporarily_unavailable"
    );
    assert_eq!(refresh(home.path(), &http).await.unwrap(), None);
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    store.put(&slot, oauth_entry(5)).unwrap();
    let helper = RetryHelper(AtomicUsize::new(0));
    let cancel_for_helper = CancelToken::new();
    let command = || {
        refresh_connection_at(
            home.path(),
            "chosen",
            "anthropic",
            CredentialSource::Command("synthetic-helper".into()),
            None,
            &http,
            &helper,
            &cancel_for_helper,
            None,
        )
    };
    assert_eq!(
        error_json(&command().await.unwrap_err())["error"]["code"],
        "auth_failed"
    );
    assert_eq!(command().await.unwrap(), None);
    assert_eq!(helper.0.load(Ordering::SeqCst), 2);
    let private = fs::read_to_string(home.path().join(format!(
        "auth-refresh-{}.lock",
        ego_core::digest::sha256_hex(slot.as_bytes())
    )))
    .unwrap();
    assert_eq!(private, "");
}

// Inputs: valid keys/static OAuth, optional future expiry and label, exact ID.
// Failures: malformed secret, expired/overflow expiry, key expiry, unsupported
// kind/route, identity mismatch and invalid label must preserve saved material.
#[test]
fn host_import_account_contract() {
    use crate::cli::AuthImportKind::{ApiKey, OauthToken};
    let home = tempfile::tempdir().unwrap();
    let store = AuthStore::new(home.path());
    let create = |kind, target, expires_at, name, secret: &str| {
        import(
            &store,
            home.path(),
            ImportRequest {
                route: "anthropic",
                target,
                kind,
                expires_at,
                name,
            },
            secret.into(),
        )
    };
    let id = create(OauthToken, None, None, Some("Original"), "OAUTH-ORIGINAL").unwrap();
    let config = connection_layer_at(home.path()).unwrap();
    let number = account_number(&config, "anthropic", &id).unwrap();
    let connection = config.connections[&id].clone();
    let output: serde_json::Value = serde_json::from_str(
        &export(
            &config,
            &id,
            &connection,
            "anthropic",
            &store
                .read()
                .unwrap()
                .remove(&connection_storage_key(&id))
                .unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        (output["env"].as_str(), output["expires_at"].clone()),
        (Some("CLAUDE_CODE_OAUTH_TOKEN"), serde_json::Value::Null)
    );
    for (kind, expiry, name, secret) in [
        (ApiKey, None, None, "KEY-REPLACEMENT"),
        (OauthToken, Some(1), None, "BAD-EXPIRY"),
        (OauthToken, Some(u64::MAX), None, "OVERFLOW-EXPIRY"),
        (OauthToken, None, Some("\n"), "BAD-LABEL"),
        (OauthToken, None, None, "MULTI\nLINE"),
        (OauthToken, None, None, ""),
    ] {
        assert!(create(kind, Some(&id), expiry, name, secret).is_err());
        let saved = store
            .read()
            .unwrap()
            .remove(&connection_storage_key(&id))
            .unwrap();
        assert_eq!(
            secret_text(&saved.into_active_secret().unwrap()).unwrap(),
            "OAUTH-ORIGINAL"
        );
        assert_eq!(
            connection_layer_at(home.path()).unwrap().connections[&id].name,
            "Original"
        );
    }
    let expiry = now_ms() / 1000 + 3600;
    assert_eq!(
        create(OauthToken, Some(&id), Some(expiry), None, "OAUTH-REPLACED").unwrap(),
        id
    );
    rename(home.path(), &id, &connection, "Renamed").unwrap();
    let config = connection_layer_at(home.path()).unwrap();
    assert_eq!(
        (
            account_number(&config, "anthropic", &id),
            config.connections[&id].name.as_str()
        ),
        (Some(number), "Renamed")
    );
    let inventory: serde_json::Value =
        serde_json::from_str(&status_json(&store, &config, None, Some("anthropic")).unwrap())
            .unwrap();
    assert_eq!(inventory["credentials"][0]["name"], "Renamed");
    assert_eq!(inventory["credentials"][0]["kind"], "oauth");
    assert_eq!(inventory["credentials"][0]["route"], "anthropic");
    assert_eq!(inventory["credentials"][0]["expires_at"], expiry);
    assert!(rename(home.path(), &id, &connection, "Stale").is_err());
    assert!(create(ApiKey, None, Some(expiry), None, "KEY-INVALID-EXPIRY").is_err());
    let key_id = create(ApiKey, None, None, Some("Key"), "KEY-ORIGINAL").unwrap();
    let config = connection_layer_at(home.path()).unwrap();
    let key = store
        .read()
        .unwrap()
        .remove(&connection_storage_key(&key_id))
        .unwrap();
    let output: serde_json::Value = serde_json::from_str(
        &export(
            &config,
            &key_id,
            &config.connections[&key_id],
            "anthropic",
            &key,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        (output["env"].as_str(), output["expires_at"].clone()),
        (Some("ANTHROPIC_API_KEY"), serde_json::Value::Null)
    );
    assert!(validate_import(&config, "openai-codex", None, OauthToken, None, None).is_ok());
    assert!(validate_import(&config, "openrouter", None, OauthToken, None, None).is_err());
}

// Inputs: explicit base-user browser opt-in, typed bool; failure cases: string
// pretending to be bool and profile writes must not enable browser login.
#[test]
fn host_browser_enablement_is_typed_and_user_base_only() {
    use ego_core::config::{
        ManagedConfigKey, ManagedConfigValue, UserConfigMutation, UserConfigStore, UserConfigTarget,
    };
    let home = tempfile::tempdir().unwrap();
    let config = ego_tools::config::OsUserConfigStore::new(
        Arc::new(ego_tools::store::OsIo),
        home.path().join("config.toml"),
    );
    let key = ManagedConfigKey::parse("auth.anthropic.oauth_login_enabled").unwrap();
    assert!(!key.is_secret());
    assert!(ManagedConfigValue::parse(key.clone(), "\"true\"").is_err());
    let value = ManagedConfigValue::parse(key.clone(), "true").unwrap();
    let profile = UserConfigMutation::ManagedSet {
        target: UserConfigTarget::Profile("work".parse().unwrap()),
        key: key.clone(),
        value: value.clone(),
    };
    assert!(config.mutate(profile).is_err());
    config
        .mutate(UserConfigMutation::ManagedSet {
            target: UserConfigTarget::Base,
            key: key.clone(),
            value,
        })
        .unwrap();
    assert_eq!(
        config
            .snapshot(UserConfigTarget::Base)
            .unwrap()
            .values
            .into_iter()
            .find(|(candidate, _)| candidate == &key)
            .unwrap()
            .1,
        Some(ManagedConfigValue::AuthOAuthLoginEnabled(true))
    );
    assert_eq!(
        connection_layer_at(home.path()).unwrap().auth["anthropic"].oauth_login_enabled,
        Some(true)
    );
    config
        .mutate(UserConfigMutation::ManagedUnset {
            target: UserConfigTarget::Base,
            key,
        })
        .unwrap();
    assert_eq!(
        connection_layer_at(home.path())
            .unwrap()
            .auth
            .get("anthropic")
            .and_then(|row| row.oauth_login_enabled),
        None
    );
}

// Inputs: exact saved account and provider. Failure cases: absent selector and
// mismatched provider must preserve credentials; success deletes config + secret.
#[tokio::test]
async fn host_json_remove_preserves_selection_and_deletes_exact_account() {
    const CHILD: &str = "EGO_HOST_REMOVE_CONTRACT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "auth::host::tests::host_json_remove_preserves_selection_and_deletes_exact_account",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("EGO_HOME", home.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let home = ego_home().unwrap();
    let store = AuthStore::new(&home);
    let id = import(
        &store,
        &home,
        ImportRequest {
            route: "anthropic",
            target: None,
            kind: crate::cli::AuthImportKind::OauthToken,
            expires_at: None,
            name: Some("Removal fixture"),
        },
        "REMOVAL-PRIVATE-TOKEN".into(),
    )
    .unwrap();
    let cancel = CancelToken::new();
    let mut args = crate::cli::AuthArgs {
        name: None,
        connection: None,
        account: None,
        renew: false,
        action: crate::cli::AuthAction::RemoveJson,
        provider: Some("anthropic".into()),
        device: false,
        method: None,
    };
    let before = std::fs::read(home.join("auth.json")).unwrap();
    let error = execute_inner(&args, &cancel).await.unwrap_err();
    assert_eq!(
        error_json(&error),
        serde_json::json!({"type":"error", "error":{"code":"account_required", "message":"account deletion requires --account N or --connection ID"}})
    );
    args.connection = Some(id.clone());
    args.provider = Some("openai".into());
    assert!(execute_inner(&args, &cancel).await.is_err());
    assert_eq!(std::fs::read(home.join("auth.json")).unwrap(), before);
    args.provider = Some("anthropic".into());
    let output: serde_json::Value =
        serde_json::from_str(&execute_inner(&args, &cancel).await.unwrap()).unwrap();
    assert_eq!(
        output,
        serde_json::json!({"type":"success", "provider":"anthropic", "connection":id,
        "account":1, "name":"Removal fixture", "removed":true})
    );
    assert_eq!(
        connection_layer_at(&home).unwrap().connections.get(&id),
        None
    );
    assert!(
        !store
            .read()
            .unwrap()
            .contains_key(&connection_storage_key(&id))
    );
}
