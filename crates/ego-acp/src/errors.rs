//! Named JSON-RPC error codes and constructors the kernel and its backends share.
//!
//! One place for every code ego answers with, so a host can match on a number
//! (and on `data.kind`) instead of the wording of `message`.
//!
//! ACP reserves `-32768..-32000` for itself and JSON-RPC. Custom codes live
//! outside that range, and each carries `data.kind` so a host learns what the
//! condition is and whether the same request may be sent again.

use std::fmt;

use agent_client_protocol::{Error, ErrorCode};
use serde_json::json;

/// A session was momentarily owned by another writer and the same request may
/// be sent again. `data.kind` is [`KIND_SESSION_BUSY`].
///
/// ACP names no busy code, and none of the ones it does name is true here: the
/// params were valid, the method exists, the session exists, nothing was
/// cancelled, and ego did not fail.
pub const SESSION_BUSY: i32 = 1010;
/// The session is paused; `_it.straus.ego/resume` continues it. `data.kind` is
/// [`KIND_SESSION_HELD`].
pub const SESSION_HELD: i32 = 1011;
/// The last run may have changed something before it stopped. `data.kind` is
/// [`KIND_EFFECT_UNCERTAIN`].
pub const EFFECT_UNCERTAIN: i32 = 1012;

pub const KIND_SESSION_BUSY: &str = "session_busy";
pub const KIND_SESSION_HELD: &str = "session_held";
pub const KIND_EFFECT_UNCERTAIN: &str = "effect_uncertain";

/// A custom error whose `data` is `{kind, detail?}`.
pub fn custom(code: i32, kind: &str, message: impl Into<String>, detail: Option<String>) -> Error {
    let data = match detail {
        Some(detail) => json!({ "kind": kind, "detail": detail }),
        None => json!({ "kind": kind }),
    };
    Error::new(code, message).data(data)
}

/// The session id is well formed but no session of this connection carries it:
/// `-32002` with `data.sessionId`.
pub fn session_not_open(session: impl fmt::Display) -> Error {
    let session = session.to_string();
    Error::new(
        ErrorCode::RESOURCE_NOT_FOUND,
        format!("there is no open session {session}: create or resume one first"),
    )
    .data(json!({ "sessionId": session }))
}

/// A v2 turn that was inserted and then failed.
///
/// v2 forbids an error response after insertion, so the failure travels on
/// `state_update idle` as `stopReason: error` with this code and
/// `data.kind` naming the cause (`budget`, `guard`, `provider`,
/// `context_overflow`, ...). Outside `-32768..-32000`, which JSON-RPC and ACP
/// reserve.
pub const TURN_FAILED: i32 = 1020;

/// The [`TURN_FAILED`] kind of a turn that exhausted the provider context
/// window. v1 answers it as the prompt's error; v2 on `state_update idle`.
pub const KIND_CONTEXT_OVERFLOW: &str = "context_overflow";

/// The [`TURN_FAILED`] kind of a turn whose provider refused to refresh the
/// login. `data` also names the `provider` and its `account` number, as
/// `ego auth status` reports them, and never a token or a credential path.
pub const KIND_AUTH_EXPIRED: &str = "auth_expired";

/// A request refused for what it carried, before any session was reached.
///
/// Root resolution and MCP admission both reject something the caller sent, so
/// `invalid_params` is the truth for them — but they are not lifecycle errors
/// and must not share a mapper with one, or the next correction to either will
/// silently move the other.
pub fn refused_params(error: impl fmt::Display) -> Error {
    Error::invalid_params().data(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Catches: a custom code drifting back into the reserved range.
    #[test]
    fn custom_codes_are_outside_the_reserved_range() {
        for code in [SESSION_BUSY, SESSION_HELD, EFFECT_UNCERTAIN, TURN_FAILED] {
            assert!(!(-32768..=-32000).contains(&code), "{code}");
        }
    }
}
