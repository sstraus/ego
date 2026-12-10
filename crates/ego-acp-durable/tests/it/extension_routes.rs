use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::support::{Connected, DurableAcpFixture};

const SESSION: &str = "00000000-0000-0000-0000-000000000091";

// Catches: an extension being advertised under a different name from its route,
// a route disappearing from initialize, or v1 steering leaking into v2.
#[tokio::test]
async fn initialize_advertises_exactly_the_served_extension_methods() {
    let fixture = DurableAcpFixture::new();
    for version in [1, 2] {
        let mut connection = Connected::new(fixture.router_with_confinement(None));
        let meta = if version == 1 {
            connection.initialize().await["result"]["agentCapabilities"]["_meta"].clone()
        } else {
            connection
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": 2,
                        "info": {"name": "extension-route-test", "version": "0"},
                        "capabilities": {}
                    }),
                )
                .await
                .0["result"]["capabilities"]["_meta"]
                .clone()
        };
        let advertised: BTreeSet<_> = meta
            .as_object()
            .expect("initialize returns extension capabilities")
            .values()
            .flat_map(|capability| ["method", "pause", "resume"].map(|field| &capability[field]))
            .filter_map(Value::as_str)
            .collect();

        let mut served = BTreeSet::new();
        for (method, params) in [
            (
                "_it.straus.ego/steer",
                json!({"v": 0, "sessionId": SESSION, "prompt": []}),
            ),
            (
                "_it.straus.ego/retry",
                json!({"v": 0, "sessionId": SESSION}),
            ),
            (
                "_it.straus.ego/compact",
                json!({"v": 0, "sessionId": SESSION, "requestId": SESSION}),
            ),
            (
                "_it.straus.ego/pause",
                json!({"v": 0, "sessionId": SESSION, "requestId": SESSION}),
            ),
            (
                "_it.straus.ego/resume",
                json!({"v": 0, "sessionId": SESSION, "requestId": SESSION}),
            ),
        ] {
            let (response, _) = connection.request(method, params).await;
            if version == 2 && method == "_it.straus.ego/steer" {
                assert_eq!(response["error"]["code"], -32601, "{method}: {response}");
            } else {
                // A well-formed request with the wrong extension version reaches
                // the handler but requires no session or persistent effect.
                assert_eq!(response["error"]["code"], -32602, "{method}: {response}");
                assert!(
                    response["error"]["data"]
                        .to_string()
                        .contains(&format!("unsupported {method} version")),
                    "{method} reached its extension handler: {response}"
                );
                served.insert(method);
            }
        }
        assert_eq!(advertised, served, "ACP v{version}");
        connection.abort().await;
    }
}
