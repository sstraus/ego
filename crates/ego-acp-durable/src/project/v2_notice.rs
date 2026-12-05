//! v2 notices: the standard `notice` update, sent live and never replayed.
//!
//! v1 carries a notice in `session_info_update._meta.ego.notice`. v2 has a
//! standard update for it, so the notice text is its `title` and only what the
//! standard has no field for travels in the ego namespace: the stable notice
//! id and the action a host can offer (`it.straus.ego/noticeId`,
//! `it.straus.ego/action`).

use super::*;
use ego_acp::ns::key;

/// One ego notice as a v2 `notice`.
pub fn notice_v2(
    id: Option<&str>,
    title: &str,
    severity: v2::NoticeSeverity,
    action: Option<&NoticeAction>,
) -> v2::SessionUpdate {
    let mut meta = v2::Meta::new();
    if let Some(id) = id {
        meta.insert(key("noticeId"), serde_json::json!(id));
    }
    if let Some(action) = action {
        meta.insert(key("action"), serde_json::json!(action));
    }
    let notice = v2::Notice::new(severity, title);
    v2::SessionUpdate::Notice(if meta.is_empty() {
        notice
    } else {
        notice.meta(meta)
    })
}

/// An out-of-turn card as a v2 `notice`, its action in the ego namespace.
pub fn project_notice_v2(notice: &AcpNotice) -> v2::SessionUpdate {
    notice_v2(
        Some(&notice.id),
        &notice.text,
        v2::NoticeSeverity::Info,
        Some(&notice.action),
    )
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
        None,
    ))
}
