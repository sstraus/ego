use super::*;

/// Publish one compaction from any CLI runtime using the core receipt contract.
pub(super) async fn publish_compaction(
    store: &JsonlStore,
    request: CompactionTransitionRequest,
    prepare: impl Future<Output = Result<PreparedCompaction, CompactionError>> + Send,
) -> Result<CompactionReceipt, CompactionTransitionError> {
    let mut preparation = DeferredPreparation {
        source: request.source,
        future: Some(Box::pin(prepare)),
    };
    CompactionTransitionService
        .compact(request, &mut preparation, store)
        .await
}

struct DeferredPreparation<'a> {
    source: SessionId,
    future: Option<CompactionFuture<'a, Result<PreparedCompaction, CompactionError>>>,
}

impl CompactionPreparation for DeferredPreparation<'_> {
    fn source(&self) -> SessionId {
        self.source
    }

    fn prepare<'a>(
        &'a mut self,
    ) -> CompactionFuture<'a, Result<PreparedCompaction, CompactionError>> {
        self.future.take().unwrap_or_else(|| {
            Box::pin(std::future::ready(Err(CompactionError::Internal(
                "compaction preparation was requested more than once".to_owned(),
            ))))
        })
    }
}

/// The transition service calls preparation only when the target is missing.
/// Keep the blocking lifecycle inside that boundary so receipt replay has no effects.
pub(super) async fn prepare_with_pre_compact(
    hooks: &SessionHookComposition<'_>,
    request: RequestId,
    prepare: impl Future<Output = Result<PreparedCompaction, CompactionError>>,
) -> Result<PreparedCompaction, CompactionError> {
    if let Err(error) = dispatch_request_hook(
        &hooks.runtime,
        request,
        hooks.turn,
        None,
        HookLifecycle::PreCompact,
    )
    .await
    {
        return Err(match hooks.state.cancel_token().cause() {
            Some(cause) => CompactionError::Cancelled(cause),
            None => compaction_termination(error),
        });
    }
    prepare.await
}

/// Run on the adopted successor's journal. A live transition knows the request;
/// a cold adoption only knows the durable target. Reopening uses its recorded key.
pub(super) async fn post_compact_on_adoption(
    hooks: &SessionHookComposition<'_>,
    session: SessionId,
    request: Option<RequestId>,
    diagnostics: &dyn Diagnostics,
) {
    let identity = hooks.state.inspect(|state| {
        let requested = request.or(state.last_compaction_request);
        if requested.is_none()
            && !matches!(
                state.lineage,
                Some(ego_core::session::SessionLineage::Compaction { .. })
            )
        {
            return None;
        }
        let existing = state
            .hook_occurrences()
            .iter()
            .rev()
            .find_map(|occurrence| {
                let key = occurrence.key();
                match key.owner() {
                    HookOccurrenceOwner::Request { request }
                        if key.lifecycle() == HookLifecycle::PostCompact
                            && requested.is_none_or(|id| id == *request) =>
                    {
                        Some((*request, occurrence.turn()))
                    }
                    _ => None,
                }
            });
        existing.or_else(|| {
            Some((
                requested.unwrap_or_else(|| RequestId::from_uuid(session.uuid())),
                hooks.turn,
            ))
        })
    });
    let outcome = match identity {
        Ok(Some((request, turn))) => dispatch_request_hook(
            &hooks.runtime,
            request,
            turn,
            None,
            HookLifecycle::PostCompact,
        )
        .await
        .map(|_| ()),
        Ok(None) => return,
        Err(error) => Err(hook_journal_termination(error)),
    };
    if let Err(error) = outcome {
        diagnostics.note(&format!(
            "the compaction post hook failed: {}",
            error.exit_reason()
        ));
    }
}
