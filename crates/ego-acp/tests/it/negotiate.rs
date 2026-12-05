//! Which version a connection is served, as a table and through the router.
//!
//! Plan `plans/acp-v1-v2-standard.md` Step 4: ego serves v1 and v2. A request
//! for 1 gets 1, 2 gets 2, a newer one gets 2, and 0 is refused with the
//! standard `-32022`. The table is read as a function first and then asked of
//! the real SDK router, because the SDK owns the routing and a table only this
//! crate believes would bind nothing.

use std::sync::Arc;

use agent_client_protocol::{Client, ConnectTo, ConnectionTo, Lines, Responder};
use agent_client_protocol_schema::{ProtocolVersion, v1};
use ego_acp::backend::{AcpBackend, BackendFuture};
use ego_acp::negotiate::{SERVED, VersionRefusal, negotiate};
use futures::channel::mpsc;
use futures::{SinkExt, StreamExt};

// Catches: v2 never selected, or the draft handed out for a newer ask.
#[test]
fn each_ask_gets_the_newest_served_version_at_or_below_it() {
    assert_eq!(SERVED, [ProtocolVersion::V1, ProtocolVersion::V2]);
    for (wanted, answered) in [(1u16, 1u16), (2, 2), (3, 2), (65535, 2)] {
        assert_eq!(
            negotiate(ProtocolVersion::from(wanted)),
            Ok(ProtocolVersion::from(answered)),
            "asked for {wanted}"
        );
    }
    assert_eq!(
        negotiate(ProtocolVersion::V0),
        Err(VersionRefusal {
            wanted: ProtocolVersion::V0
        })
    );
}

struct Silent;

impl AcpBackend for Silent {
    fn capabilities(&self) -> v1::AgentCapabilities {
        v1::AgentCapabilities::new()
    }

    fn agent_info(&self) -> v1::Implementation {
        v1::Implementation::new("negotiate-test", "0")
    }

    fn new_session(
        &self,
        _request: v1::NewSessionRequest,
        responder: Responder<v1::NewSessionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        Box::pin(async move {
            responder.respond_with_error(agent_client_protocol::Error::method_not_found())
        })
    }

    fn prompt(
        &self,
        _request: v1::PromptRequest,
        responder: Responder<v1::PromptResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        Box::pin(async move {
            responder.respond_with_error(agent_client_protocol::Error::method_not_found())
        })
    }
}

/// The JSON-RPC response to one `initialize` with `params`.
async fn initialize(params: serde_json::Value) -> serde_json::Value {
    let (mut to_agent, to_agent_rx) = mpsc::unbounded::<String>();
    let (from_agent, mut from_agent_rx) = mpsc::unbounded::<String>();
    let transport = Lines::new(
        from_agent.sink_map_err(std::io::Error::other),
        to_agent_rx.map(Ok::<_, std::io::Error>),
    );
    let agent = tokio::spawn(ego_acp::router::router(Arc::new(Silent)).connect_to(transport));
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
    assert_eq!(v1["result"]["agentInfo"]["name"], "negotiate-test", "{v1}");
    for wanted in [2u16, 3] {
        let v2 = initialize(v2_params(wanted)).await;
        assert_eq!(
            v2["result"]["protocolVersion"], 2,
            "asked for {wanted}: {v2}"
        );
        assert_eq!(v2["result"]["info"]["name"], "negotiate-test", "{v2}");
        assert_eq!(v2["result"]["info"]["version"], "0", "{v2}");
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
