//! Response bodies of the `_it.straus.ego/*` extension methods.

use super::*;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AcpCompactResponse {
    pub(crate) v: u32,
    pub(crate) source_session_id: SessionId,
    pub(crate) source_seq: ego_core::event::id::Seq,
    pub(crate) target_session_id: SessionId,
    pub(crate) publication: ego_core::session::TargetPublication,
    pub(crate) successor_start_request_id: RequestId,
}

impl From<CompactionReceipt> for AcpCompactResponse {
    fn from(receipt: CompactionReceipt) -> Self {
        Self {
            v: 1,
            source_session_id: receipt.source,
            source_seq: receipt.source_seq,
            target_session_id: receipt.target,
            publication: receipt.publication,
            successor_start_request_id: receipt.successor_start_request_id,
        }
    }
}

/// What a hold request found or established.
///
/// The `state` is the whole answer and it is deliberately not a boolean: see
/// [`HoldState`] for why `pending` and `paused` must stay apart on the wire.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AcpHoldResponse {
    pub(crate) v: u32,
    pub(crate) session_id: SessionId,
    pub(crate) request_id: RequestId,
    pub(crate) state: HoldState,
}
