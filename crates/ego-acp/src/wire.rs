//! Wire types of the extension methods and the MCP-checked session requests.

use agent_client_protocol::{Error, JsonRpcMessage, JsonRpcRequest, UntypedMessage};
use agent_client_protocol_schema::v1;
use serde::{Deserialize, Serialize};

use crate::{errors::refused_params, ns};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AcpCompactRequest {
    pub v: u32,
    pub session_id: String,
    pub request_id: String,
}

impl AcpCompactRequest {
    pub const METHOD: &'static str = ns::COMPACT;
}

impl JsonRpcMessage for AcpCompactRequest {
    fn matches_method(method: &str) -> bool {
        method == Self::METHOD
    }

    fn method(&self) -> &str {
        Self::METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, Error> {
        UntypedMessage::new(self.method(), self)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, Error> {
        if !Self::matches_method(method) {
            return Err(Error::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params)
    }
}

impl JsonRpcRequest for AcpCompactRequest {
    type Response = serde_json::Value;
}

/// Submit text to the currently running turn's durable FIFO.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AcpSteerRequest {
    pub v: u32,
    pub session_id: String,
    pub prompt: Vec<v1::ContentBlock>,
}

impl AcpSteerRequest {
    pub const METHOD: &'static str = ns::STEER;
}

impl JsonRpcMessage for AcpSteerRequest {
    fn matches_method(method: &str) -> bool {
        method == Self::METHOD
    }
    fn method(&self) -> &str {
        Self::METHOD
    }
    fn to_untyped_message(&self) -> Result<UntypedMessage, Error> {
        UntypedMessage::new(self.method(), self)
    }
    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, Error> {
        if !Self::matches_method(method) {
            return Err(Error::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params)
    }
}

impl JsonRpcRequest for AcpSteerRequest {
    type Response = serde_json::Value;
}

/// Force the current provider backoff to finish, without replaying output.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AcpRetryRequest {
    pub v: u32,
    pub session_id: String,
}

impl AcpRetryRequest {
    pub const METHOD: &'static str = ns::RETRY;
}

impl JsonRpcMessage for AcpRetryRequest {
    fn matches_method(method: &str) -> bool {
        method == Self::METHOD
    }
    fn method(&self) -> &str {
        Self::METHOD
    }
    fn to_untyped_message(&self) -> Result<UntypedMessage, Error> {
        UntypedMessage::new(self.method(), self)
    }
    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, Error> {
        if !Self::matches_method(method) {
            return Err(Error::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params)
    }
}
impl JsonRpcRequest for AcpRetryRequest {
    type Response = serde_json::Value;
}

/// One `_it.straus.ego/pause` or `_it.straus.ego/resume`.
///
/// One type for both because they carry the same three fields and differ
/// only in which method names them. [`JsonRpcMessage::matches_method`] is
/// what separates the two, and a second identical struct would be a second
/// place to keep the versioning rule in step.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AcpHoldRequest<const RELEASE: bool> {
    pub v: u32,
    pub session_id: String,
    pub request_id: String,
}

impl<const RELEASE: bool> AcpHoldRequest<RELEASE> {
    pub const METHOD: &'static str = hold_method(RELEASE);
}

pub const fn hold_method(release: bool) -> &'static str {
    if release { ns::RESUME } else { ns::PAUSE }
}

impl<const RELEASE: bool> JsonRpcMessage for AcpHoldRequest<RELEASE> {
    fn matches_method(method: &str) -> bool {
        method == Self::METHOD
    }

    fn method(&self) -> &str {
        Self::METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, Error> {
        UntypedMessage::new(self.method(), self)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, Error> {
        if !Self::matches_method(method) {
            return Err(Error::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params)
    }
}

impl<const RELEASE: bool> JsonRpcRequest for AcpHoldRequest<RELEASE> {
    type Response = serde_json::Value;
}

/// A session request whose MCP selection arrived whole.
///
/// The protocol library drops a server whose transport it does not know and
/// hands over the rest, so an unknown transport would be admitted as an empty
/// selection. Counting the raw entries against the parsed ones refuses the
/// request before any session exists.
#[derive(Debug, Clone)]
pub struct McpChecked<R>(pub R);

impl<R: JsonRpcMessage> JsonRpcMessage for McpChecked<R> {
    fn matches_method(method: &str) -> bool {
        R::matches_method(method)
    }

    fn method(&self) -> &str {
        self.0.method()
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, Error> {
        self.0.to_untyped_message()
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, Error> {
        let request = R::parse_message(method, params)?;
        let raw = serde_json::to_value(params)
            .map_err(|error| Error::internal_error().data(error.to_string()))?;
        let supplied = raw
            .get("mcpServers")
            .and_then(serde_json::Value::as_array)
            .map_or(0, Vec::len);
        let parsed = request
            .to_untyped_message()?
            .params
            .get("mcpServers")
            .and_then(serde_json::Value::as_array)
            .map_or(0, Vec::len);
        if supplied != parsed {
            return Err(refused_params(
                "an MCP server uses a transport this agent does not know",
            ));
        }
        Ok(Self(request))
    }
}

impl<R: JsonRpcRequest> JsonRpcRequest for McpChecked<R> {
    type Response = R::Response;
}
