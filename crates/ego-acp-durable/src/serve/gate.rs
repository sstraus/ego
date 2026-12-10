//! The router this agent serves: the SDK's protocol router behind a gate.
//!
//! The SDK router selects v1 for any request that does not select v2,
//! including `protocolVersion: 0`, and rewrites the request to `1` before a
//! handler sees it. [`negotiate`] refuses `0`, so the refusal has to happen
//! before the router: [`AcpRouter`] reads every `initialize` itself and
//! answers a refused version with [`refusal`] instead of handing it over.
//!
//! The SDK router also serves any request that arrives before `initialize`.
//! The standard (`error.mdx`, both versions) answers such a request with
//! `-32600`, so the gate refuses every request other than `initialize` until
//! an `initialize` carrying a served `protocolVersion` has gone through.
//! Notifications pass unchanged; the standard ignores them.

use agent_client_protocol::{
    Agent, AgentProtocolRouter, Channel, Client, ConnectTo, Error, RawJsonRpcMessage,
    RawJsonRpcParams, TransportFrame,
};
use agent_client_protocol_schema::ProtocolVersion;
use futures::StreamExt as _;
use futures::channel::mpsc;

use ego_acp::negotiate::{negotiate, refusal};

/// The protocol router with the version floor and the initialization gate in
/// front of it.
#[derive(Debug)]
pub struct AcpRouter(AgentProtocolRouter);

impl AcpRouter {
    /// Put the gate in front of `router`.
    pub(super) fn new(router: AgentProtocolRouter) -> Self {
        Self(router)
    }
}

/// What the gate does with one frame from the client.
enum Verdict {
    /// Answer the client directly; the router never sees the frame.
    Answer(TransportFrame),
    /// Hand the frame to the router. `initializes` is set for an `initialize`
    /// asking for a served version.
    Forward { initializes: bool },
}

/// The gate's verdict on `frame`, given whether an `initialize` already went
/// through.
fn judge(frame: &TransportFrame, initialized: bool) -> Verdict {
    let TransportFrame::Single(RawJsonRpcMessage::Request(request)) = frame else {
        return Verdict::Forward { initializes: false };
    };
    if request.method.as_ref() != "initialize" {
        if initialized {
            return Verdict::Forward { initializes: false };
        }
        return Verdict::Answer(TransportFrame::Single(RawJsonRpcMessage::response(
            request.id.clone(),
            Err(Error::invalid_request().data(format!(
                "`{}` arrived before initialization completed; send `initialize` first \
                 and wait for its successful response",
                request.method.as_ref()
            ))),
        )));
    }
    let wanted: Option<ProtocolVersion> = match &request.params {
        Some(RawJsonRpcParams::Object(params)) => params
            .get("protocolVersion")
            .and_then(|version| serde_json::from_value(version.clone()).ok()),
        _ => None,
    };
    // Without a readable version the router refuses the request with its own
    // diagnostic, and the connection stays uninitialized.
    let Some(wanted) = wanted else {
        return Verdict::Forward { initializes: false };
    };
    if negotiate(wanted).is_ok() {
        return Verdict::Forward { initializes: true };
    }
    Verdict::Answer(TransportFrame::Single(RawJsonRpcMessage::response(
        request.id.clone(),
        Err(refusal(wanted)),
    )))
}

impl ConnectTo<Client> for AcpRouter {
    async fn connect_to(self, client: impl ConnectTo<Agent>) -> Result<(), Error> {
        let (outer, gate) = Channel::duplex();
        let client_side = ConnectTo::<Client>::connect_to(outer, client);
        let (mut from_client, to_client) = gate.into_parts();
        let router = self.0;
        let (to_router, router_input) = mpsc::unbounded();
        let answers = to_client.clone();
        let forward = async move {
            let mut initialized = false;
            while let Some(frame) = from_client.next().await {
                match judge(&frame, initialized) {
                    Verdict::Answer(answer) => {
                        if answers.unbounded_send(answer).is_err() {
                            break;
                        }
                    }
                    Verdict::Forward { initializes } => {
                        // An `initialize` the router then refuses (a v2
                        // request without `info`) still counts: the gate
                        // judges the version, the router the shape.
                        initialized |= initializes;
                        if to_router.unbounded_send(frame).is_err() {
                            break;
                        }
                    }
                }
            }
            Ok::<(), Error>(())
        };
        let routed = router.connect_to(Channel::new(router_input, to_client));
        futures::try_join!(client_side, routed, forward).map(|_| ())
    }
}
