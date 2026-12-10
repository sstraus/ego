//! v2 notices: the standard `notice` update, sent live and never replayed.
//!
//! Only the stable ID used by hook and cost warnings needs Ego metadata.

use super::*;
use ego_acp::ns::key;

/// One ego notice as a v2 `notice`.
pub fn notice_v2(id: Option<&str>, title: &str, severity: v2::NoticeSeverity) -> v2::SessionUpdate {
    let mut meta = v2::Meta::new();
    if let Some(id) = id {
        meta.insert(key("noticeId"), serde_json::json!(id));
    }
    let notice = v2::Notice::new(severity, title);
    v2::SessionUpdate::Notice(if meta.is_empty() {
        notice
    } else {
        notice.meta(meta)
    })
}

/// A hook error, which does not end the turn: the v2 twin of
/// [`hook_notice_v1`]. A turn failure stays with the turn's `idle`.
pub(crate) fn hook_notice_v2(
    event: &PublicEvent,
    state_after: &SessionState,
) -> Option<v2::SessionUpdate> {
    let PublicEvent::Error {
        turn,
        item,
        message,
        ..
    } = event
    else {
        return None;
    };
    if state_after.non_hook_errors.last() == Some(message) {
        return None;
    }
    Some(notice_v2(
        Some(&format!(
            "hook-notice-{turn:?}-{item:?}-{}",
            state_after.errors.len()
        )),
        message,
        v2::NoticeSeverity::Error,
    ))
}
