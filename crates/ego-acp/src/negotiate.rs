//! Which protocol version this agent agrees to speak.
//!
//! See `docs/internals/decisions/2026-08-21-the-version-an-agent-answers-with.md`;
//! plan `plans/acp-v1-v2-standard.md` Step 4 supersedes its §6.2 (v2 is served).
//!
//! ## The SDK routes; this module states the rule
//!
//! [`Agent::protocol_router`](agent_client_protocol::Agent::protocol_router)
//! sends a request for `2` or newer to the v2 arm and everything else to the v1
//! arm, rewriting the version before a handler sees it. [`negotiate`] is the
//! statement of what that configuration answers, and
//! [`AcpRouter`](crate::gate::AcpRouter) enforces the one row the SDK does not:
//! a version below every served one is refused with `-32022`.
//!
//! ## It is still not an echo
//!
//! The answer picks the projection (v1 or v2), and those have different
//! variant sets, so each arm states the version it serves rather than repeating
//! the client's.

use agent_client_protocol_schema::{ProtocolVersion, v2};

/// Every protocol version this build serves, oldest first.
///
/// v2 is canonical; v1 is a frozen projection removed when Zed and JetBrains
/// ship v2.
pub const SERVED: [ProtocolVersion; 2] = [ProtocolVersion::V1, ProtocolVersion::V2];

/// A client asked for a version below every served one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionRefusal {
    pub wanted: ProtocolVersion,
}

/// The version this agent answers `initialize` with: the newest served version
/// at or below `wanted`.
///
/// | asked | answered |
/// |---|---|
/// | `0` | refused (`-32022`) |
/// | `1` | `1` |
/// | `2` and above | `2` |
///
/// Total by construction: every `u16` deserialises as a `ProtocolVersion`.
pub fn negotiate(wanted: ProtocolVersion) -> Result<ProtocolVersion, VersionRefusal> {
    SERVED
        .iter()
        .rev()
        .find(|served| **served <= wanted)
        .copied()
        .ok_or(VersionRefusal { wanted })
}

/// The error an `initialize` asking for `wanted` is refused with: the standard
/// `-32022` with `data {requested, supported}`.
pub fn refusal(wanted: ProtocolVersion) -> agent_client_protocol::Error {
    v2::Error::unsupported_protocol_version(wanted, &SERVED).into()
}

/// The served versions as a sentence, for diagnostics.
pub fn served_list() -> String {
    SERVED.map(|version| version.to_string()).join(" and ")
}

/// The client explicitly accepts version 1 of the ego child activity extension.
pub fn child_activity_requested(
    capabilities: &agent_client_protocol_schema::v1::ClientCapabilities,
) -> bool {
    crate::ns::get(capabilities.meta.as_ref(), "childActivity")
        .and_then(|activity| activity.get("version"))
        .and_then(serde_json::Value::as_u64)
        == Some(1)
}

/// The client explicitly accepts version 1 of the ego compaction transition
/// update (`session_info_update._meta["it.straus.ego/compacted"]`).
pub fn compacted_requested(
    capabilities: &agent_client_protocol_schema::v1::ClientCapabilities,
) -> bool {
    crate::ns::get(capabilities.meta.as_ref(), "compacted")
        .and_then(|compacted| compacted.get("version"))
        .and_then(serde_json::Value::as_u64)
        == Some(1)
}
