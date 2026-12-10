//! Version negotiation at the production router.

use agent_client_protocol::{ConnectTo, Lines};
use futures::channel::mpsc;
use futures::{SinkExt, StreamExt};

/// The JSON-RPC response to one `initialize` with `params`.
async fn initialize(params: serde_json::Value) -> serde_json::Value {
    let (mut to_agent, to_agent_rx) = mpsc::unbounded::<String>();
    let (from_agent, mut from_agent_rx) = mpsc::unbounded::<String>();
    let transport = Lines::new(
        from_agent.sink_map_err(std::io::Error::other),
        to_agent_rx.map(Ok::<_, std::io::Error>),
    );
    let agent = tokio::spawn(crate::support::agent().connect_to(transport));
    let request =
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": params});
    to_agent
        .send(request.to_string())
        .await
        .expect("the agent is listening");
    let line = from_agent_rx
        .next()
        .await
        .expect("an initialize is always answered");
    to_agent.close_channel();
    let _ = agent.await;
    serde_json::from_str(&line).expect("the agent writes JSON-RPC")
}

fn v2_params(wanted: u16) -> serde_json::Value {
    serde_json::json!({
        "protocolVersion": wanted,
        "info": {"name": "a test", "version": "0"},
        "capabilities": {},
    })
}

// Catches: the router configured without the v2 arm, or v1 answered for 2 or 3.
#[tokio::test]
async fn the_router_answers_one_for_one_and_two_for_two_and_newer() {
    let v1 = initialize(serde_json::json!({"protocolVersion": 1, "clientCapabilities": {}})).await;
    assert_eq!(v1["result"]["protocolVersion"], 1, "{v1}");
    assert_eq!(v1["result"]["agentInfo"]["name"], "ego", "{v1}");
    for wanted in [2u16, 3] {
        let v2 = initialize(v2_params(wanted)).await;
        assert_eq!(
            v2["result"]["protocolVersion"], 2,
            "asked for {wanted}: {v2}"
        );
        assert_eq!(v2["result"]["info"]["name"], "ego", "{v2}");
        assert_eq!(
            v2["result"]["info"]["version"],
            env!("CARGO_PKG_VERSION"),
            "{v2}"
        );
    }
}

// Catches: version 0 accepted as v1, or refused without the standard code and data.
#[tokio::test]
async fn version_zero_is_refused_with_32022_naming_the_served_versions() {
    let refused =
        initialize(serde_json::json!({"protocolVersion": 0, "clientCapabilities": {}})).await;
    assert_eq!(refused["error"]["code"], -32022, "{refused}");
    assert_eq!(
        refused["error"]["data"],
        serde_json::json!({"requested": 0, "supported": [1, 2]}),
        "{refused}"
    );
}

// Catches: a v2 initialize without the required client info admitted.
#[tokio::test]
async fn a_v2_initialize_without_info_is_refused() {
    let refused = initialize(serde_json::json!({"protocolVersion": 2, "capabilities": {}})).await;
    assert!(refused["error"].is_object(), "{refused}");
    assert!(refused.get("result").is_none(), "{refused}");
}
