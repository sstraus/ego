//! `session/list` and shared session lookup.

use super::lifecycle::SESSION_PAGE_SIZE;
use super::*;

/// Opaque marker of a `session/list` cursor: the id of the last row returned.
const LIST_CURSOR_PREFIX: &str = "u1.";

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    pub(super) fn list_sessions_v1(
        &self,
        request: v1::ListSessionsRequest,
        responder: Responder<v1::ListSessionsResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let Self {
            roots,
            lifecycle,
            unadmitted,
            ..
        } = self;
        let handler = {
            let lifecycle = lifecycle.clone();
            let roots = Arc::clone(roots);
            let unadmitted = unadmitted.clone();
            async move |request: v1::ListSessionsRequest,
                        responder: Responder<v1::ListSessionsResponse>,
                        _cx: ConnectionTo<Client>| {
                let Some(lifecycle) = &lifecycle else {
                    return responder.respond_with_error(Error::method_not_found());
                };
                let root = match request
                    .cwd
                    .as_deref()
                    .map(|cwd| roots.resolve(cwd))
                    .transpose()
                {
                    Ok(root) => root,
                    Err(error) => return responder.respond_with_error(refused_params(error)),
                };
                // Most recently updated first (the standard asks for recency),
                // after the session the cursor names at its current place. The
                // store orders by `updated` itself, so a page is one query.
                let mut after = match request.cursor.as_deref() {
                    None => None,
                    Some(cursor) => match cursor
                        .strip_prefix(LIST_CURSOR_PREFIX)
                        .and_then(|id| id.parse::<SessionId>().ok())
                    {
                        Some(id) => Some(id),
                        None => {
                            return responder.respond_with_error(lifecycle_error(
                                &LifecycleError::InvalidCursor,
                            ));
                        }
                    },
                };
                // Hidden rows leave their page short, so read on until the
                // response is as full as a page; the cursor names its last row.
                let mut visible = Vec::new();
                let next_cursor = loop {
                    let page = match lifecycle
                        .list_recent(after, root.as_ref().map(RunRoot::as_path))
                    {
                        Ok(page) => page,
                        Err(error) => return responder.respond_with_error(lifecycle_error(&error)),
                    };
                    let mut rows = page.items.into_iter();
                    for meta in rows.by_ref() {
                        after = Some(meta.id);
                        if unadmitted.contains(meta.id) {
                            continue;
                        }
                        visible.push(meta);
                        if visible.len() == SESSION_PAGE_SIZE {
                            break;
                        }
                    }
                    let more = page.has_more || rows.len() > 0;
                    if visible.len() == SESSION_PAGE_SIZE || !page.has_more {
                        break more.then(|| {
                            format!("{LIST_CURSOR_PREFIX}{}", visible[SESSION_PAGE_SIZE - 1].id)
                        });
                    }
                };
                // The catalogue row already says whether a session has lineage,
                // so only a derived session pays for a log replay here.
                let items = visible.into_iter().filter_map(|meta| {
                    let info = lifecycle
                        .listed_row(&meta)
                        .map(|(hold, lineage)| session_info(meta.clone(), hold, lineage));
                    match info {
                        // A session removed after the catalogue read is not a reason
                        // to hide every other session.
                        Err(error @ (LifecycleError::UnknownSession { .. } | LifecycleError::Deleted | LifecycleError::Replay(_) | LifecycleError::Store(_))) => {
                            tracing::warn!(session = %meta.id, %error, "session/list skipped a session that is no longer readable");
                            None
                        }
                        info => Some(info),
                    }
                }).collect::<Result<Vec<_>, _>>();
                match items {
                    Ok(items) => responder
                        .respond(v1::ListSessionsResponse::new(items).next_cursor(next_cursor)),
                    Err(error) => responder.respond_with_error(lifecycle_error(&error)),
                }
            }
        };
        Box::pin(async move { handler(request, responder, cx).await })
    }
}

/// Whether this connection holds `wire` open.
pub(super) fn holds_session(sessions: &Sessions, wire: &v1::SessionId) -> bool {
    sessions.lock().sessions.contains_key(wire)
}

/// The standard `-32002` with `data.sessionId` for a session that does not
/// exist or that this connection does not hold. v1 and v2 share the shape.
pub(super) fn session_not_found(wire: &v1::SessionId) -> Error {
    agent_client_protocol_schema::v2::Error::session_not_found(
        agent_client_protocol_schema::v2::SessionId::new(wire.0.clone()),
    )
    .into()
}
