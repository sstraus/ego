//! `session/fork` is an unstable feature: served only to a client that declared it.
//!
//! Plan Step 11 (R#8). The agent never infers support from its own compiled
//! feature, and the message a fork stops at is an extension name in the ego
//! namespace.

use agent_client_protocol_schema::ProtocolVersion;

use crate::support::{self, Connected};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/target/session-fork-workspace");

async fn initialize(
    connection: &mut Connected,
    capabilities: serde_json::Value,
) -> serde_json::Value {
    connection
        .request(
            "initialize",
            serde_json::json!({
                "protocolVersion": ProtocolVersion::V1.as_u16(),
                "clientCapabilities": capabilities,
            }),
        )
        .await
        .0
}

// Catches: fork advertised or served from the agent's own compiled feature to a
// client that never declared it.
#[tokio::test]
async fn session_fork_without_the_declaration_is_not_advertised_and_is_method_not_found() {
    let fixture = support::DurableAcpFixture::new();
    let (source, _items) = fixture.seed_settled_messages(ROOT);
    let mut connection = Connected::new(fixture.router());
    for capabilities in [
        serde_json::json!({}),
        serde_json::json!({"_meta": {"it.straus.ego/sessionFork": null}}),
    ] {
        let initialized = initialize(&mut connection, capabilities).await;
        let session = &initialized["result"]["agentCapabilities"]["sessionCapabilities"];
        assert!(session.is_object(), "{initialized}");
        assert!(session.get("fork").is_none(), "{initialized}");
        let (refused, _) = connection
            .request(
                "session/fork",
                serde_json::json!({"sessionId": source, "cwd": ROOT, "mcpServers": []}),
            )
            .await;
        assert_eq!(refused["error"]["code"], -32601, "{refused}");
    }
}

// Catches: a declared client refused, or atMessageId read from the retired
// `_meta.ego` spelling instead of the namespaced key.
#[tokio::test]
async fn a_declaring_client_forks_at_the_namespaced_message() {
    let fixture = support::DurableAcpFixture::new();
    let (source, items) = fixture.seed_settled_messages(ROOT);
    let mut connection = Connected::new(fixture.router());
    let initialized = initialize(
        &mut connection,
        serde_json::json!({"_meta": {"it.straus.ego/sessionFork": {}}}),
    )
    .await;
    let fork = &initialized["result"]["agentCapabilities"]["sessionCapabilities"]["fork"];
    assert_eq!(
        fork["_meta"]["it.straus.ego/atMessage"], true,
        "{initialized}"
    );

    let (forked, _) = connection
        .request(
            "session/fork",
            serde_json::json!({
                "sessionId": source, "cwd": ROOT, "mcpServers": [],
                "_meta": {"it.straus.ego/atMessageId": items[0]}
            }),
        )
        .await;
    assert!(forked["result"]["sessionId"].is_string(), "{forked}");
    let announced = connection.announced(ROOT).await;
    let lineage = announced
        .iter()
        .find_map(|message| message["params"]["update"]["_meta"].get("it.straus.ego/lineage"))
        .unwrap_or_else(|| panic!("no lineage announced: {announced:?}"));
    assert_eq!(lineage["atMessageId"], serde_json::json!(items[0]));

    let (retired, _) = connection
        .request(
            "session/fork",
            serde_json::json!({
                "sessionId": source, "cwd": ROOT, "mcpServers": [],
                "_meta": {"ego": {"atMessageId": "not-a-uuid"}}
            }),
        )
        .await;
    assert!(
        retired["result"]["sessionId"].is_string(),
        "the retired spelling must be ignored, not parsed: {retired}"
    );
}
