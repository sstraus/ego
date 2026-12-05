//! ACP protocol v1 is frozen.
//!
//! ego serves v1 and v2 on the same endpoint, and v2 is canonical (plan
//! `plans/acp-v1-v2-standard.md` Step 12, decision
//! `docs/internals/decisions/2026-11-28-acp-v2-canonical-v1-frozen.md`). v1
//! is a frozen projection: it gets no new features, no new `_meta` keys and no
//! new capabilities. It is removed when the major editor hosts ship v2.
//!
//! These tests pin the two v1 surfaces that a host observes first:
//!
//! - the `initialize` answer for `protocolVersion: 1`, compared field by field
//!   with `tests/golden/initialize_v1.json`. The agent is the test
//!   composition of `support::agent()`, so the golden holds every extension
//!   that composition serves; the pause and resume hold needs a lifecycle
//!   port that the composition does not have;
//! - the v1 projection golden `tests/golden/session_v1.jsonl`, pinned by a
//!   content fingerprint. `acp_golden` proves that the projection equals the
//!   file; this test proves that nobody regenerated the file.
//!
//! A failure here is not a reason to update the golden. Put the new behavior
//! on v2. Change v1 only to fix a defect, and then update the golden, the
//! fingerprint and the decision record in the same commit.
//!
//! A defect fix outside these two surfaces (the order of a `session/load`
//! replay, the answer to an unknown session id) leaves both goldens
//! unchanged. It is pinned by a test named after its requirement id in
//! `session_lifecycle.rs` and listed under "v1 defect fixes" in the decision
//! record, so the frozen v1 contract stays traceable (story 1231-2b81).

use agent_client_protocol::{ConnectTo, Lines};
use futures::channel::mpsc;
use futures::{SinkExt, StreamExt};

use crate::support;

const FROZEN: &str = "ACP v1 is frozen and gets no new features: put this change on v2 \
                      (docs/internals/06-acp.md section 1). Change v1 only to fix a defect, \
                      and then update this golden and the decision record in the same commit.";

/// The 64-bit FNV-1a digest of `bytes`.
///
/// A fixed, documented function: the standard library hasher is not stable
/// across Rust releases, and a fingerprint must not change with the toolchain.
fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// The fingerprint of `tests/golden/session_v1.jsonl`, without the trailing
/// whitespace that an editor can add.
const SESSION_V1_FINGERPRINT: u64 = 0xd00a_8a54_be96_4d6f;

// Catches: a v1 projection change that regenerated session_v1.jsonl, so that
// acp_golden stays green while the v1 wire changes.
#[test]
fn the_v1_session_golden_is_frozen() {
    let golden = include_str!("../golden/session_v1.jsonl").trim_end();
    assert_eq!(
        fnv1a64(golden.as_bytes()),
        SESSION_V1_FINGERPRINT,
        "tests/golden/session_v1.jsonl changed. {FROZEN}"
    );
}

/// The JSON-RPC response to one v1 `initialize`.
async fn initialize_v1() -> serde_json::Value {
    let (mut to_agent, to_agent_rx) = mpsc::unbounded::<String>();
    let (from_agent, mut from_agent_rx) = mpsc::unbounded::<String>();
    let transport = Lines::new(
        from_agent.sink_map_err(std::io::Error::other),
        to_agent_rx.map(Ok::<_, std::io::Error>),
    );
    let agent = tokio::spawn(support::agent().connect_to(transport));
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}},
    });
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

// Catches: a new v1 capability, auth method or `_meta` key in the initialize
// answer, which would invite v1 hosts to depend on a feature v1 must not grow.
#[tokio::test]
async fn the_v1_initialize_answer_is_frozen() {
    let mut answer = initialize_v1().await;
    // The build version changes with every release and is not a v1 feature.
    if let Some(version) = answer.pointer_mut("/result/agentInfo/version") {
        *version = serde_json::json!("<build>");
    }
    let golden: serde_json::Value =
        serde_json::from_str(include_str!("../golden/initialize_v1.json"))
            .expect("the golden is JSON");
    assert_eq!(
        answer,
        golden,
        "the v1 initialize answer changed. {FROZEN}\nactual: {}",
        serde_json::to_string_pretty(&answer).unwrap()
    );
}
