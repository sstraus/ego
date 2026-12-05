//! v2 `session/list` and `tool_call/cancel`.

use super::*;

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    /// v2 `session/list`: the sessions a client can resume. Child tasks and
    /// compaction successors are not sessions of their own on v2: a child is
    /// reported by its parent's `subagent_update`, a successor continues the
    /// session it compacted.
    pub(super) fn list_sessions_v2_durable(
        &self,
        request: agent_client_protocol_schema::v2::ListSessionsRequest,
        responder: Responder<agent_client_protocol_schema::v2::ListSessionsResponse>,
        _cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        use agent_client_protocol_schema::v2;
        let controller = Arc::clone(&self.controller);
        let roots = Arc::clone(&self.roots);
        let lifecycle = self.lifecycle.clone();
        let unadmitted = self.unadmitted.clone();
        Box::pin(async move {
            let Some(lifecycle) = &lifecycle else {
                return responder.respond_with_error(Error::method_not_found());
            };
            // A filter is not a working directory: an absolute path the
            // resolver refuses (one that does not exist) is still compared as
            // given, so it lists the sessions recorded there, usually none.
            let root = match request
                .cwd
                .as_ref()
                .map(|cwd| {
                    roots
                        .resolve(&cwd.0)
                        .or_else(|error| RunRoot::new(cwd.0.clone()).map_err(|_| error))
                })
                .transpose()
            {
                Ok(root) => root,
                Err(error) => return responder.respond_with_error(refused_params(error)),
            };
            let mut cursor = match request
                .cursor
                .as_ref()
                .map(|cursor| SessionCursor::parse(cursor.0.to_string()))
                .transpose()
            {
                Ok(cursor) => cursor,
                Err(error) => return responder.respond_with_error(lifecycle_error(&error)),
            };
            // Hidden rows are filtered out of their page, so keep reading
            // pages until the response is as full as a page, with the cursor
            // on the last row read, as v1 `session/list` does.
            let mut visible = Vec::new();
            let mut wanted = None;
            let next_cursor = loop {
                let page =
                    match lifecycle.list(cursor.as_ref(), root.as_ref().map(RunRoot::as_path)) {
                        Ok(page) => page,
                        Err(error) => return responder.respond_with_error(lifecycle_error(&error)),
                    };
                let wanted = *wanted.get_or_insert(page.items.len());
                for meta in page.items {
                    if unadmitted.contains(meta.id)
                        || is_compaction_successor(&meta)
                        || is_child_session(controller.as_ref(), meta.id).await
                    {
                        continue;
                    }
                    // A deleted session is gone from the list, as on v1.
                    match lifecycle.listed_row(&meta) {
                        Ok(_) => {}
                        Err(LifecycleError::Deleted) => continue,
                        Err(error) => {
                            tracing::warn!(session = %meta.id, %error, "session/list skipped a session that is no longer readable");
                            continue;
                        }
                    }
                    visible.push(meta);
                }
                match page.next_cursor {
                    Some(next) if visible.len() < wanted => cursor = Some(next),
                    next => break next,
                }
            };
            let sessions = visible
                .into_iter()
                .map(|meta| {
                    // ego's hold, summary and lineage keys, as on a v1 row.
                    let extension = match lifecycle.listed_row(&meta) {
                        Ok((hold, lineage)) => {
                            Some(session_meta(hold, meta.summary.as_deref(), lineage))
                        }
                        Err(error) => {
                            tracing::warn!(session = %meta.id, %error, "session/list omits the metadata of a session it could not read");
                            None
                        }
                    };
                    v2::SessionInfo::new(meta.id.to_string(), meta.workspace_root)
                        .title(meta.title)
                        .updated_at(meta.updated.to_rfc3339())
                        .meta(extension)
                })
                .collect();
            responder.respond(v2::ListSessionsResponse::new(sessions).next_cursor(
                next_cursor.map(|cursor| v2::SessionListCursor::new(cursor.to_string())),
            ))
        })
    }

    /// v2 `tool_call/cancel`. Only a running exec advertises
    /// `capabilities.cancel`. The turn stops that exec alone and goes on;
    /// the call reports a final `cancelled` once the turn accepted it. An
    /// exec that finished first reports its own final status instead.
    pub(super) fn cancel_tool_call_v2_durable(
        &self,
        request: agent_client_protocol_schema::v2::CancelToolCallRequest,
        responder: Responder<agent_client_protocol_schema::v2::CancelToolCallResponse>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        use agent_client_protocol_schema::v2;
        let wire = v1::SessionId::new(request.session_id.0.clone());
        let tool_call = request.tool_call_id.0.to_string();
        let not_running = |tool_call: &str, wire: &v1::SessionId, cause: &str| {
            refused_params(format!(
                "tool call {tool_call} is not a running exec in session {wire} ({cause}); \
                 only a tool call that advertised capabilities.cancel can be cancelled, \
                 and only while it runs"
            ))
        };
        let ingress = self
            .v2_turns
            .running_exec(&wire, &tool_call)
            .and_then(|item| match self.sessions.steering(&wire) {
                Ok(Some(ingress)) => Some((item, ingress)),
                _ => None,
            });
        let Some((item, ingress)) = ingress else {
            let error = not_running(&tool_call, &wire, "unknown or already final");
            return Box::pin(async move { responder.respond_with_error(error) });
        };
        let turns = self.v2_turns.clone();
        // The turn coordinator answers between its effects; keep the
        // connection free for the updates of the turn meanwhile.
        Box::pin(async move {
            cx.clone().spawn(async move {
                if let Err(error) = ingress.cancel_tool(item).await {
                    return responder.respond_with_error(not_running(
                        &tool_call,
                        &wire,
                        &error.to_string(),
                    ));
                }
                for update in turns.cancel_exec(&wire, &tool_call).unwrap_or_default() {
                    v2_turn::send_update(&cx, &wire, update);
                }
                responder.respond(v2::CancelToolCallResponse::new())
            })?;
            Ok(())
        })
    }
}
