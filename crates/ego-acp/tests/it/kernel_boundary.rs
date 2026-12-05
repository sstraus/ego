//! The protocol kernel stands on its own.
//!
//! `ego-acp` is reusable only while it carries no ego session semantics, so
//! the first test reads the resolved dependency graph and the second drives
//! the router through a backend that is not ego's.

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agent_client_protocol::{Client, ConnectTo, ConnectionTo, Lines, Responder};
use agent_client_protocol_schema::v1;
use ego_acp::backend::{AcpBackend, BackendFuture};
use futures::channel::mpsc;
use futures::{SinkExt, StreamExt};

// Catches: the protocol kernel still bound to ego semantics.
#[test]
fn the_kernel_has_no_ego_core_dependency() {
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    let output = Command::new(env!("CARGO"))
        .args(["tree", "--offline", "--manifest-path", manifest])
        .args(["-p", "ego-acp", "-e", "normal,build", "--prefix", "none"])
        .output()
        .expect("cargo tree runs");
    assert!(
        output.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let tree = String::from_utf8(output.stdout).expect("cargo tree writes UTF-8");
    assert!(
        tree.lines()
            .any(|line| line.starts_with("agent-client-protocol ")),
        "the tree names the SDK, so it is the real graph:\n{tree}"
    );
    let bound: Vec<&str> = tree
        .lines()
        .filter(|line| line.starts_with("ego-") && !line.starts_with("ego-acp "))
        .collect();
    assert!(bound.is_empty(), "the kernel depends on {bound:?}");
}

/// A backend that is not ego: one session id, every prompt ends its turn.
#[derive(Default)]
struct Fake {
    initialized: AtomicUsize,
    prompts: AtomicUsize,
}

impl AcpBackend for Fake {
    fn capabilities(&self) -> v1::AgentCapabilities {
        v1::AgentCapabilities::new().load_session(false)
    }

    fn agent_info(&self) -> v1::Implementation {
        v1::Implementation::new("fake", "0.0.1")
    }

    fn initialized(&self, _request: &v1::InitializeRequest) {
        self.initialized.fetch_add(1, Ordering::SeqCst);
    }

    fn new_session(
        &self,
        _request: v1::NewSessionRequest,
        responder: Responder<v1::NewSessionResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        Box::pin(async move { responder.respond(v1::NewSessionResponse::new("fake-session")) })
    }

    fn prompt(
        &self,
        request: v1::PromptRequest,
        responder: Responder<v1::PromptResponse>,
        _connection: ConnectionTo<Client>,
    ) -> BackendFuture {
        self.prompts.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            assert_eq!(request.session_id.0.as_ref(), "fake-session");
            responder.respond(v1::PromptResponse::new(v1::StopReason::EndTurn))
        })
    }
}

// Catches: the router answering for ego instead of asking its backend.
#[tokio::test]
async fn a_fake_backend_drives_initialize_new_and_prompt_through_the_router() {
    let backend = Arc::new(Fake::default());
    let (mut to_agent, to_agent_rx) = mpsc::unbounded::<String>();
    let (from_agent, mut from_agent_rx) = mpsc::unbounded::<String>();
    let transport = Lines::new(
        from_agent.sink_map_err(std::io::Error::other),
        to_agent_rx.map(Ok::<_, std::io::Error>),
    );
    let agent = tokio::spawn(ego_acp::router::router(Arc::clone(&backend)).connect_to(transport));

    let mut call = async |id: u64, method: &str, params: serde_json::Value| {
        let request =
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        to_agent
            .send(request.to_string())
            .await
            .expect("the agent is listening");
        loop {
            let line = from_agent_rx
                .next()
                .await
                .expect("every request is answered");
            let frame: serde_json::Value = serde_json::from_str(&line).expect("JSON-RPC");
            if frame["id"] == id {
                return frame;
            }
        }
    };

    let initialized = call(
        1,
        "initialize",
        serde_json::json!({"protocolVersion": 1, "clientCapabilities": {}}),
    )
    .await;
    assert_eq!(initialized["result"]["protocolVersion"], 1, "{initialized}");
    assert_eq!(
        initialized["result"]["agentInfo"]["name"], "fake",
        "{initialized}"
    );
    assert_eq!(
        initialized["result"]["agentCapabilities"]["loadSession"], false,
        "{initialized}"
    );

    let opened = call(
        2,
        "session/new",
        serde_json::json!({"cwd": "/tmp", "mcpServers": []}),
    )
    .await;
    assert_eq!(opened["result"]["sessionId"], "fake-session", "{opened}");

    let prompted = call(
        3,
        "session/prompt",
        serde_json::json!({"sessionId": "fake-session", "prompt": [{"type": "text", "text": "hi"}]}),
    )
    .await;
    assert_eq!(prompted["result"]["stopReason"], "end_turn", "{prompted}");

    let unserved = call(4, "session/list", serde_json::json!({})).await;
    assert_eq!(unserved["error"]["code"], -32601, "{unserved}");

    to_agent.close_channel();
    let _ = agent.await;
    assert_eq!(backend.initialized.load(Ordering::SeqCst), 1);
    assert_eq!(backend.prompts.load(Ordering::SeqCst), 1);
}
