//! Which durable session a v2 session id drives, and which sessions a v2
//! client may name at all.
//!
//! ## A compaction keeps the session id
//!
//! ego compacts into a successor durable session (a clean, checkpoint-seeded
//! session), while v2 reports a compaction inside the same session. The
//! binding from the client's session id to the successor is the successor's
//! durable lineage, written atomically with the successor itself: nothing
//! else has to be persisted for it to survive a restart, and nothing can
//! record a successor that does not exist. [`bound_session`] follows that
//! lineage forward to the latest successor.
//!
//! ## Children are driven by their parent
//!
//! A child task runs in its own durable session, whose run records a subagent
//! origin. v2 reports children with `subagent_update`; they are not listed and
//! cannot be resumed directly.

use super::*;
use ego_core::run::RunOrigin;
use ego_core::session::SessionLineage;

/// Whether `session`'s run is a child task's.
pub(crate) async fn is_child_session<S, E, C, I>(
    controller: &RunController<S, E, C, I>,
    session: SessionId,
) -> bool
where
    S: SessionStore,
    E: RunExecutor,
    C: Clock,
    I: IdSource,
{
    controller
        .status_by_session(session)
        .await
        .is_ok_and(|snapshot| matches!(snapshot.origin(), RunOrigin::Subagent { .. }))
}

/// Refuse a child task's session with `-32602`.
pub(crate) async fn refuse_child_session<S, E, C, I>(
    controller: &RunController<S, E, C, I>,
    session: SessionId,
) -> Result<(), Error>
where
    S: SessionStore,
    E: RunExecutor,
    C: Clock,
    I: IdSource,
{
    if is_child_session(controller, session).await {
        return Err(refused_params(format!(
            "session {session} belongs to a child task, which its parent session drives; \
             resume the parent session instead"
        )));
    }
    Ok(())
}

/// Whether `meta` is a compaction successor, which v2 reports inside the
/// session it continues rather than as a session of its own.
pub(crate) fn is_compaction_successor(meta: &SessionMeta) -> bool {
    matches!(meta.lineage, Some(SessionLineage::Compaction { .. }))
}

/// The durable session the client's `named` session continues in: the end of
/// its compaction lineage, or `named` itself when it was never compacted.
///
/// A lineage that cannot be read leaves the session on `named`, where the
/// caller's own read reports the failure.
pub(crate) fn bound_session(lifecycle: &dyn LifecycleOperations, named: SessionId) -> SessionId {
    let successors = match compaction_successors(lifecycle, named) {
        Ok(successors) => successors,
        Err(error) => {
            tracing::warn!(session = %named, %error, "the compaction lineage could not be read");
            return named;
        }
    };
    let mut current = named;
    let mut visited = HashSet::from([named]);
    while let Some(next) = successors
        .get(&current)
        .and_then(|targets| targets.iter().max().map(|(_, id)| *id))
    {
        if !visited.insert(next) {
            tracing::warn!(session = %named, "the compaction lineage is cyclic");
            break;
        }
        current = next;
    }
    current
}

type CompactionSuccessors = HashMap<SessionId, Vec<(ego_core::event::time::Timestamp, SessionId)>>;

fn compaction_successors(
    lifecycle: &dyn LifecycleOperations,
    named: SessionId,
) -> Result<CompactionSuccessors, LifecycleError> {
    let root = lifecycle.meta(named)?.workspace_root;
    let mut successors = CompactionSuccessors::new();
    let mut cursor = None;
    loop {
        let page = lifecycle.list(cursor.as_ref(), Some(root.as_path()))?;
        for meta in page.items {
            if let Some(SessionLineage::Compaction { source, .. }) = meta.lineage {
                successors
                    .entry(source)
                    .or_default()
                    .push((meta.created, meta.id));
            }
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return Ok(successors),
        }
    }
}

/// Delete successors before their source, so a failed deletion leaves the
/// wire identity available for retry. Forks are separate conversations.
pub(crate) fn compaction_deletion_order(
    lifecycle: &dyn LifecycleOperations,
    named: SessionId,
) -> Result<Vec<SessionId>, LifecycleError> {
    let successors = compaction_successors(lifecycle, named)?;
    let mut order = vec![named];
    let mut visited = HashSet::from([named]);
    let mut index = 0;
    while index < order.len() {
        if let Some(children) = successors.get(&order[index]) {
            for (_, child) in children {
                if visited.insert(*child) {
                    order.push(*child);
                }
            }
        }
        index += 1;
    }
    order.reverse();
    Ok(order)
}

/// Recover the original source of a deterministic compact retry, but only
/// when the target belongs to this wire identity's compaction ancestry.
pub(crate) fn compact_retry_source(
    lifecycle: &dyn LifecycleOperations,
    named: SessionId,
    target: SessionId,
) -> Option<SessionId> {
    let lineage = lifecycle.lineage_info(target).ok()??;
    let SessionLineage::Compaction { source, .. } = lineage.lineage else {
        return None;
    };
    let mut current = source;
    let mut visited = HashSet::new();
    while visited.insert(current) {
        if current == named {
            return Some(source);
        }
        let lineage = lifecycle.lineage_info(current).ok()??;
        let SessionLineage::Compaction { source, .. } = lineage.lineage else {
            return None;
        };
        current = source;
    }
    None
}
