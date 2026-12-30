//! ego's extension methods on ACP v2, and the compaction both versions share.
//!
//! v2 has no standard request to compact, pause or release a session, so the
//! v1 methods `_it.straus.ego/compact`, `_it.straus.ego/pause` and
//! `_it.straus.ego/resume` serve it with the same parameters and the same
//! durable semantics. What differs is the v2 session model: the client's
//! session id stays the session it named (a compaction continues it, it does
//! not replace it), and state changes are announced as standard updates.

use agent_client_protocol_schema::v2;

use super::*;

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    /// Validate `request` and compact the session it names, with the session
    /// profiles restored on the source and carried to the successor. Both
    /// protocol versions answer from this receipt.
    pub(super) fn compaction(
        &self,
        request: AcpCompactRequest,
        preserve_identity: bool,
        progress: Option<ConnectionTo<Client>>,
    ) -> impl Future<Output = Result<CompactionReceipt, Error>> + Send + 'static {
        let compaction = self.compaction.clone();
        let controller = Arc::clone(&self.controller);
        let lifecycle = self.lifecycle.clone();
        let confinement = self.confinement.clone();
        let unadmitted = self.unadmitted.clone();
        let sessions = self.sessions.clone();
        async move {
            let Some(compaction) = compaction else {
                return Err(Error::method_not_found());
            };
            if request.v != 1 {
                return Err(Error::invalid_params()
                    .data(format!("unsupported {} version", ego_acp::ns::COMPACT)));
            }
            let named = match request.session_id.parse::<SessionId>() {
                Ok(source) if !source.uuid().is_nil() => source,
                _ => return Err(Error::invalid_params().data("invalid compaction sessionId")),
            };
            let request_id = match request.request_id.parse::<RequestId>() {
                Ok(request_id) if !request_id.uuid().is_nil() => request_id,
                _ => return Err(Error::invalid_params().data("invalid compaction requestId")),
            };
            let wire = v1::SessionId::new(request.session_id.clone());
            let source = if preserve_identity {
                match lifecycle.as_ref() {
                    Some(lifecycle) => compact_retry_source(
                        lifecycle.as_ref(),
                        named,
                        RequestId::session_id(request_id),
                    )
                    .unwrap_or_else(|| sessions.durable(&wire, named)),
                    None => sessions.durable(&wire, named),
                }
            } else {
                sessions.durable(&wire, named)
            };
            unadmitted.refuse(source)?;
            let profile_root = match &lifecycle {
                Some(lifecycle) => {
                    let meta = lifecycle
                        .meta(source)
                        .map_err(|error| lifecycle_error(&error))?;
                    let root = RunRoot::new(meta.workspace_root)
                        .map_err(|error| Error::internal_error().data(error.to_string()))?;
                    restore_session_profiles(
                        controller.as_ref(),
                        lifecycle.as_ref(),
                        confinement.as_ref(),
                        source,
                        source,
                        &root,
                    )
                    .await?;
                    Some(root)
                }
                None => None,
            };
            let notify = |status, error: Option<String>| {
                if let Some(cx) = &progress {
                    let mut update =
                        v2::CompactionUpdate::new(request_id.uuid().to_string()).status(status);
                    if let Some(error) = error {
                        update = update.error(error);
                    }
                    v2_turn::send_update(cx, &wire, v2::SessionUpdate::CompactionUpdate(update));
                }
            };
            notify(v2::CompactionStatus::InProgress, None);
            let receipt = match compaction
                .compact_bound(
                    CompactionTransitionRequest { request_id, source },
                    preserve_identity.then(|| sessions.tasks(&wire)).flatten(),
                )
                .await
            {
                Ok(receipt) => receipt,
                Err(error) => {
                    let status = match &error {
                        ego_core::compact::CompactionTransitionError::Preparation(
                            ego_core::compact::CompactionError::Cancelled(_),
                        ) => v2::CompactionStatus::Cancelled,
                        _ => v2::CompactionStatus::Failed,
                    };
                    notify(status, Some(error.to_string()));
                    return Err(Error::internal_error().data(error.to_string()));
                }
            };
            if let (Some(lifecycle), Some(root)) = (&lifecycle, &profile_root)
                && let Err(error) = restore_session_profiles(
                    controller.as_ref(),
                    lifecycle.as_ref(),
                    confinement.as_ref(),
                    source,
                    receipt.target,
                    root,
                )
                .await
            {
                notify(v2::CompactionStatus::Failed, Some(error.to_string()));
                return Err(error);
            }
            Ok(receipt)
        }
    }

    /// v2 `_it.straus.ego/compact`.
    ///
    /// The client keeps its session id: a published successor becomes the
    /// session the id drives on this connection (and, through the durable
    /// lineage, after a reconnect), and the compaction is announced as the
    /// standard `compaction_update` whose `compactionId` the answer repeats.
    pub(super) fn compact_v2(
        &self,
        request: AcpCompactRequest,
        responder: Responder<serde_json::Value>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let wire = v1::SessionId::new(request.session_id.clone());
        let sessions = self.sessions.clone();
        let compaction = self.compaction(request, true, Some(cx.clone()));
        Box::pin(async move {
            let receipt = match compaction.await {
                Ok(receipt) => receipt,
                Err(error) => return responder.respond_with_error(error),
            };
            let compaction_id = receipt.successor_start_request_id.uuid().to_string();
            let update = v2::CompactionUpdate::new(compaction_id.clone());
            let update = if receipt.publication.switch_target() {
                let named = wire.0.parse().expect("compaction validated the wire id");
                sessions.rebind(&wire, named, receipt.source, receipt.target);
                update.status(v2::CompactionStatus::Completed)
            } else {
                update.status(v2::CompactionStatus::Failed).error(
                    receipt
                        .publication
                        .diagnostic()
                        .unwrap_or_default()
                        .to_owned(),
                )
            };
            v2_turn::send_update(&cx, &wire, v2::SessionUpdate::CompactionUpdate(update));
            responder.respond(serde_json::json!({
                "v": 1,
                "sessionId": wire.0,
                "compactionId": compaction_id,
                "sourceSeq": receipt.source_seq,
                "publication": receipt.publication,
            }))
        })
    }

    /// v2 `_it.straus.ego/pause` and `_it.straus.ego/resume`.
    ///
    /// The answer names the client's session, not the compaction successor
    /// that holds the hold, and the new hold state follows as a
    /// `session_info_update`. A pause that waits for a running turn answers
    /// `pending`; that turn ends with `state_update idle` and stop reason
    /// `_it.straus.ego/paused`, preceded by the `paused` hold state.
    pub(super) fn hold_v2<const RELEASE: bool>(
        &self,
        request: AcpHoldRequest<RELEASE>,
        responder: Responder<serde_json::Value>,
        cx: ConnectionTo<Client>,
    ) -> BackendFuture {
        let lifecycle = self.lifecycle.clone();
        let sessions = self.sessions.clone();
        let unadmitted = self.unadmitted.clone();
        Box::pin(async move {
            let outcome =
                match hold_outcome(lifecycle.as_deref(), &sessions, &unadmitted, &request).await {
                    Ok(outcome) => outcome,
                    Err(error) => return responder.respond_with_error(error),
                };
            let wire = v1::SessionId::new(request.session_id.clone());
            let state = outcome.state;
            let mut answer = match serde_json::to_value(outcome) {
                Ok(answer) => answer,
                Err(error) => {
                    return responder
                        .respond_with_error(Error::internal_error().data(error.to_string()));
                }
            };
            answer["sessionId"] = serde_json::json!(request.session_id);
            responder.respond(answer)?;
            v2_turn::send_update(&cx, &wire, v2_turn::hold_info_v2(state));
            if RELEASE && let Some(tasks) = sessions.tasks(&wire) {
                tasks.notify();
            }
            Ok(())
        })
    }
}
