//! Notices, provider retry status and activity markers.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpNotice {
    pub id: String,
    pub text: String,
    pub action: NoticeAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NoticeAction {
    OpenResult { path: PathBuf },
    Answer { question_id: String },
    Approve { request_id: String },
}

pub fn project_notice_v1(notice: &AcpNotice) -> v1::SessionUpdate {
    notice_v1(Some(&notice.id), &notice.text, Some(&notice.action))
}

/// The one ACP shape of an ego notice: `_meta["it.straus.ego/notice"]` on a
/// `session_info_update`.
///
/// Never a message chunk. A notice is not model output, and a client that
/// reads the answer from `agent_message_chunk` would join it to the model's
/// words (story 1202-c67e). See
/// `docs/internals/decisions/2026-11-23-acp-notices-are-not-agent-messages.md`.
pub(crate) fn notice_v1(
    id: Option<&str>,
    text: &str,
    action: Option<&NoticeAction>,
) -> v1::SessionUpdate {
    v1::SessionUpdate::SessionInfoUpdate(
        v1::SessionInfoUpdate::new().meta(notice_meta(id, text, action)),
    )
}

pub(crate) fn notice_meta(
    id: Option<&str>,
    text: &str,
    action: Option<&NoticeAction>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut notice = serde_json::json!({"text": text, "salience": "card"});
    if let Some(id) = id {
        notice["id"] = serde_json::json!(id);
    }
    if let Some(action) = action {
        notice["action"] = serde_json::json!(action);
    }
    ego_acp::ns::one("notice", notice)
}

/// The live retry status, as a `session_info_update` patch.
///
/// `session_info_update` because the status is a replaceable property of the
/// session while the wait lasts, not conversational content: a chunk would
/// put it in the transcript and could never be taken back. Only
/// `_meta["it.straus.ego/providerRetry"]` is set, so a client that merges the update as a
/// patch keeps the title and every other namespaced `_meta` key it already holds.
/// `None` is not produced for a non-retry event; the caller decides.
pub fn provider_retry_v1(event: &PublicEvent) -> Option<v1::SessionUpdate> {
    provider_retry_status(event).map(provider_retry_meta)
}

/// The `providerRetry` status of a provider retry event, the same value on
/// both protocol versions.
pub(crate) fn provider_retry_status(event: &PublicEvent) -> Option<serde_json::Value> {
    let PublicEvent::ProviderRetry {
        attempt,
        limit,
        delay_ms,
        kind,
        capacity,
        cause,
        recovery_remaining_ms,
        ..
    } = event
    else {
        return None;
    };
    let seconds = delay_ms.div_ceil(1_000);
    let counter = recovery_remaining_ms.map_or_else(
        || format!("attempt {attempt}/{limit}"),
        |_| format!("attempt {attempt}"),
    );
    Some(serde_json::json!({
        "state": "waiting",
        "phase": if recovery_remaining_ms.is_some() { "recovery" } else { "finite" },
        "recoveryRemainingMs": recovery_remaining_ms,
        "force": {"method": "_it.straus.ego/retry", "version": 1},
        "attempt": attempt,
        "limit": limit,
        "delayMs": delay_ms,
        "kind": kind,
        "capacity": capacity,
        "cause": cause,
        "text": format!(
            "{cause} — {}, retrying in {seconds}s ({counter})",
            if *capacity { "provider at capacity" } else { "connection problem" }
        ),
    }))
}

/// Whether `event` ends a provider wait the client was shown: the provider
/// answered, so the status is cleared.
pub(crate) fn ends_retry_status(event: &PublicEvent) -> bool {
    matches!(
        event,
        PublicEvent::ItemStarted { .. }
            | PublicEvent::ItemDelta { .. }
            | PublicEvent::ItemCompleted { .. }
            | PublicEvent::TurnCompleted { .. }
    )
}

/// The update that ends a retry status: `_meta["it.straus.ego/providerRetry"]` is `null`.
pub fn provider_retry_cleared_v1() -> v1::SessionUpdate {
    provider_retry_meta(serde_json::Value::Null)
}

pub(crate) fn provider_retry_meta(status: serde_json::Value) -> v1::SessionUpdate {
    v1::SessionUpdate::SessionInfoUpdate(
        v1::SessionInfoUpdate::new().meta(ego_acp::ns::one("providerRetry", status)),
    )
}

pub(crate) fn activity_meta() -> v1::Meta {
    ego_acp::ns::one("salience", serde_json::json!("activity"))
}
