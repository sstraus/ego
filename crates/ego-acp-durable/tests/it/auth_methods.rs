//! Authentication negotiation and requests through the durable ACP backend.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use agent_client_protocol_schema::ProtocolVersion;
use ego_acp_durable::auth::{AuthPort, AuthProvider, AuthRefusal};

use crate::support::{self, Connected};

/// Two providers; only `alpha` holds a credential.
struct Providers;

impl AuthPort for Providers {
    fn providers(&self) -> Vec<AuthProvider> {
        ["alpha", "beta"]
            .into_iter()
            .map(|id| AuthProvider {
                id: id.to_owned(),
                name: id.to_owned(),
            })
            .collect()
    }

    fn login(
        &self,
        provider: &str,
    ) -> Pin<Box<dyn Future<Output = Result<(), AuthRefusal>> + Send + '_>> {
        let provider = provider.to_owned();
        Box::pin(async move {
            if provider == "alpha" {
                Ok(())
            } else {
                Err(AuthRefusal::Required(format!(
                    "run `ego auth login {provider}`"
                )))
            }
        })
    }
}

fn connected() -> Connected {
    let fixture = support::DurableAcpFixture::new();
    Connected::new(fixture.router_with_auth(Arc::new(Providers)))
}

/// A v1 initialize from a client that enabled terminal authentication.
async fn initialize_v1(connection: &mut Connected) -> serde_json::Value {
    initialize_v1_with(connection, serde_json::json!({"auth": {"terminal": true}})).await
}

async fn initialize_v1_with(
    connection: &mut Connected,
    capabilities: serde_json::Value,
) -> serde_json::Value {
    connection
        .request(
            "initialize",
            serde_json::json!({
                "protocolVersion": ProtocolVersion::V1.as_u16(), "clientCapabilities": capabilities
            }),
        )
        .await
        .0
}

async fn initialize_v2(
    connection: &mut Connected,
    capabilities: serde_json::Value,
) -> serde_json::Value {
    connection
        .request(
            "initialize",
            serde_json::json!({
                "protocolVersion": 2,
                "info": {"name": "a test", "version": "0"},
                "capabilities": capabilities,
            }),
        )
        .await
        .0
}

fn ids(methods: &serde_json::Value, kind: &str) -> Vec<String> {
    methods
        .as_array()
        .expect("authMethods is an array")
        .iter()
        // v1 leaves the `agent` method untagged.
        .filter(|method| {
            method
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("agent")
                == kind
        })
        .map(|method| {
            method
                .get("methodId")
                .or_else(|| method.get("id"))
                .and_then(serde_json::Value::as_str)
                .expect("every method has an id")
                .to_owned()
        })
        .collect()
}

// Catches: a missing terminal method, or one `agent` method per provider dropped.
#[tokio::test]
async fn initialize_advertises_the_terminal_login_and_one_agent_method_per_provider() {
    let mut v1 = connected();
    let initialized = initialize_v1(&mut v1).await;
    let methods = &initialized["result"]["authMethods"];
    let terminal = methods
        .as_array()
        .unwrap()
        .iter()
        .find(|method| method["type"] == "terminal")
        .unwrap_or_else(|| panic!("no terminal method: {initialized}"));
    assert_eq!(terminal["args"], serde_json::json!(["auth", "login"]));
    assert_eq!(ids(methods, "agent"), ["alpha", "beta"], "{initialized}");
}

// ACP-AUTH-002. Catches: a terminal method advertised to a v1 client that did
// not enable terminal authentication, which the v1 schema forbids too.
#[tokio::test]
async fn acp_auth_002_v1_withholds_the_terminal_method_from_a_client_without_the_capability() {
    let mut v1 = connected();
    let initialized = initialize_v1_with(&mut v1, serde_json::json!({})).await;
    let methods = &initialized["result"]["authMethods"];
    assert!(ids(methods, "terminal").is_empty(), "{initialized}");
    assert_eq!(ids(methods, "agent"), ["alpha", "beta"], "{initialized}");
}

// Catches: an unknown or terminal id accepted, and a missing credential
// reported as success.
#[tokio::test]
async fn v1_authenticate_refuses_unknown_and_terminal_ids_and_confirms_the_credential() {
    let mut connection = connected();
    let initialized = initialize_v1(&mut connection).await;
    let terminal = ids(&initialized["result"]["authMethods"], "terminal");
    for id in ["nope".to_owned(), terminal[0].clone()] {
        let (refused, _) = connection
            .request("authenticate", serde_json::json!({"methodId": id}))
            .await;
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
    }
    let (accepted, notifications) = connection
        .request("authenticate", serde_json::json!({"methodId": "alpha"}))
        .await;
    assert!(accepted.get("result").is_some(), "{accepted}");
    // No secret moves through a form elicitation.
    assert!(
        !notifications.iter().any(|message| message["method"]
            .as_str()
            .is_some_and(|m| m.contains("elicitation"))),
        "{notifications:?}"
    );
    let (required, _) = connection
        .request("authenticate", serde_json::json!({"methodId": "beta"}))
        .await;
    assert_eq!(required["error"]["code"], -32000, "{required}");
}

// Catches: v2 reports a successful logout despite having no connection-owned
// authentication state, and advertises the login/logout pair anyway.
#[tokio::test]
async fn v2_omits_auth_methods_and_refuses_logout_without_connection_auth() {
    for capabilities in [
        serde_json::json!({}),
        serde_json::json!({"auth": {"terminal": {}}}),
    ] {
        let mut connection = connected();
        let initialized = initialize_v2(&mut connection, capabilities).await;
        let result = initialized.get("result").expect("initialize succeeds");

        let (logout, _) = connection
            .request("auth/logout", serde_json::json!({}))
            .await;
        assert_eq!(logout["error"]["code"], -32601, "{logout}");

        let (login, _) = connection
            .request("auth/login", serde_json::json!({"methodId": "alpha"}))
            .await;
        assert_eq!(login["error"]["code"], -32601, "{login}");

        assert!(
            result
                .get("authMethods")
                .is_none_or(|methods| { methods.as_array().is_some_and(Vec::is_empty) }),
            "{initialized}"
        );
    }
}

// Catches: agent methods advertised, or login accepted, with no port bound.
#[tokio::test]
async fn without_a_bound_port_only_the_terminal_method_exists() {
    let fixture = support::DurableAcpFixture::new();
    let mut connection = Connected::new(fixture.router());
    let initialized = initialize_v1(&mut connection).await;
    let methods = &initialized["result"]["authMethods"];
    assert!(ids(methods, "agent").is_empty(), "{initialized}");
    let (refused, _) = connection
        .request("authenticate", serde_json::json!({"methodId": "alpha"}))
        .await;
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
}
