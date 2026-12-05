//! Durable session lifecycle operations and the hold extension.

use super::*;

/// Serve one `_it.straus.ego/pause` or `_it.straus.ego/resume`.
///
/// One function for both, because the only thing that differs between them
/// is which lifecycle call the validated request is handed to. Splitting it
/// would duplicate the version check, both id parses and the error mapping —
/// four rules that must not drift apart between the pause path and the
/// resume path.
pub(crate) async fn hold<const RELEASE: bool>(
    lifecycle: Option<&dyn LifecycleOperations>,
    sessions: &Sessions,
    unadmitted: &UnadmittedSessions,
    request: &AcpHoldRequest<RELEASE>,
    responder: Responder<serde_json::Value>,
) -> Result<(), Error> {
    let response = match hold_outcome(lifecycle, sessions, unadmitted, request).await {
        Ok(response) => response,
        Err(error) => return responder.respond_with_error(error),
    };
    match serde_json::to_value(response) {
        Ok(response) => responder.respond(response),
        Err(error) => responder.respond_with_error(Error::internal_error().data(error.to_string())),
    }
}

/// The validated hold request applied to the durable session it reaches, as
/// both protocol versions answer it. `session_id` is that durable session.
pub(crate) async fn hold_outcome<const RELEASE: bool>(
    lifecycle: Option<&dyn LifecycleOperations>,
    sessions: &Sessions,
    unadmitted: &UnadmittedSessions,
    request: &AcpHoldRequest<RELEASE>,
) -> Result<AcpHoldResponse, Error> {
    // Absent lifecycle is unavailable, not partially emulated: the same rule
    // that makes an unadvertised lifecycle method answer `method_not_found`
    // rather than pretend.
    let Some(lifecycle) = lifecycle else {
        return Err(Error::method_not_found());
    };
    let method = hold_method(RELEASE);
    if request.v != 1 {
        return Err(Error::invalid_params().data(format!("unsupported {method} version")));
    }
    let session = match request.session_id.parse::<SessionId>() {
        Ok(session) if !session.uuid().is_nil() => {
            sessions.durable(&v1::SessionId::new(request.session_id.clone()), session)
        }
        _ => {
            return Err(Error::invalid_params().data(format!("invalid {method} sessionId")));
        }
    };
    let request_id = match request.request_id.parse::<RequestId>() {
        Ok(request_id) if !request_id.uuid().is_nil() => request_id,
        _ => {
            return Err(Error::invalid_params().data(format!("invalid {method} requestId")));
        }
    };
    unadmitted.refuse(session)?;
    let outcome = if RELEASE {
        lifecycle.release(session, request_id).await
    } else {
        lifecycle.pause(session, request_id).await
    };
    let state = outcome.map_err(|error| lifecycle_error(&error))?;
    Ok(AcpHoldResponse {
        v: 1,
        session_id: session,
        request_id,
        state,
    })
}

pub(crate) type LifecycleFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, LifecycleError>> + Send + 'a>>;

/// Consumer-owned semantic port used only to compose optional ACP lifecycle
/// capability handlers without coupling the legacy router constructor to a
/// concrete outer store. It contains no ACP DTOs and owns no durable policy.
pub(crate) trait LifecycleOperations: Send + Sync {
    fn storage_root(&self) -> Option<std::path::PathBuf>;

    fn create_with_id(
        &self,
        id: SessionId,
        root: std::path::PathBuf,
        profiles: SessionProfiles,
    ) -> Result<(), LifecycleError>;
    fn list(
        &self,
        cursor: Option<&SessionCursor>,
        root: Option<&Path>,
    ) -> Result<SessionPage, LifecycleError>;
    /// One page most recently updated first, after the session `after`.
    fn list_recent(
        &self,
        after: Option<SessionId>,
        root: Option<&Path>,
    ) -> Result<RecentPage, LifecycleError>;
    fn hold(&self, id: SessionId) -> Result<HoldState, LifecycleError>;
    fn admitted_prompt_item(
        &self,
        id: SessionId,
        request: RequestId,
    ) -> Result<Option<ItemId>, LifecycleError>;
    /// The prompt images `images` name, with their bytes from `id`'s blobs;
    /// an unreadable image is left out.
    fn prompt_images(
        &self,
        id: SessionId,
        images: &[ego_core::generator::types::ImageRef],
    ) -> Vec<ego_core::generator::types::Image>;
    fn meta(&self, id: SessionId) -> Result<SessionMeta, LifecycleError>;
    fn profiles(&self, id: SessionId) -> Result<SessionProfiles, LifecycleError>;
    fn goal(&self, id: SessionId) -> Result<Option<ego_core::goal::GoalRecord>, LifecycleError>;
    fn plan(&self, id: SessionId) -> Result<ego_core::plan::Plan, LifecycleError>;
    fn lineage_info(&self, id: SessionId) -> Result<Option<SessionLineageInfo>, LifecycleError>;
    fn listed_row(
        &self,
        meta: &SessionMeta,
    ) -> Result<(HoldState, Option<SessionLineageInfo>), LifecycleError>;
    fn load<'a>(&'a self, id: SessionId, root: &'a Path) -> LifecycleFuture<'a, SessionAttachment>;
    fn load_conversation<'a>(
        &'a self,
        id: SessionId,
        root: &'a Path,
    ) -> LifecycleFuture<'a, SessionAttachment>;
    fn resume<'a>(
        &'a self,
        id: SessionId,
        root: &'a Path,
    ) -> LifecycleFuture<'a, SessionAttachment>;
    fn fork(
        &self,
        id: SessionId,
        target: SessionId,
        message: Option<ItemId>,
    ) -> LifecycleFuture<'_, ego_core::session_lifecycle::CreatedSession>;
    /// Fork at the tip of an inactive source, or at the last completed turn
    /// of a source whose turn is running, without waiting for that turn.
    fn fork_settled(
        &self,
        id: SessionId,
        target: SessionId,
    ) -> LifecycleFuture<'_, ego_core::session_lifecycle::CreatedSession>;
    fn delete(&self, id: SessionId) -> LifecycleFuture<'_, ()>;
    fn delete_with_force(&self, id: SessionId, force: bool) -> LifecycleFuture<'_, ()>;
    /// Hide a session this server refused to open, durably and without its
    /// writer lease.
    fn quarantine(&self, id: SessionId) -> Result<(), LifecycleError>;
    fn close(&self, id: SessionId) -> LifecycleFuture<'_, ()>;
    fn pause(&self, id: SessionId, request: RequestId) -> LifecycleFuture<'_, HoldState>;
    /// `release` and not `resume`, which this trait already uses for
    /// `session/resume`. The wire name stays `_it.straus.ego/resume`.
    fn release(&self, id: SessionId, request: RequestId) -> LifecycleFuture<'_, HoldState>;
}

pub(crate) const SESSION_PAGE_SIZE: usize = 50;

impl<S> LifecycleOperations for SessionLifecycle<S>
where
    S: SessionLifecycleStore + 'static,
{
    fn storage_root(&self) -> Option<std::path::PathBuf> {
        SessionLifecycle::storage_root(self)
    }

    fn create_with_id(
        &self,
        id: SessionId,
        root: std::path::PathBuf,
        profiles: SessionProfiles,
    ) -> Result<(), LifecycleError> {
        SessionLifecycle::create_with_profiles(self, id, root, profiles).map(|_| ())
    }

    fn list(
        &self,
        cursor: Option<&SessionCursor>,
        root: Option<&Path>,
    ) -> Result<SessionPage, LifecycleError> {
        SessionLifecycle::list(self, cursor, SESSION_PAGE_SIZE, root)
    }

    fn list_recent(
        &self,
        after: Option<SessionId>,
        root: Option<&Path>,
    ) -> Result<RecentPage, LifecycleError> {
        SessionLifecycle::list_recent(self, after, SESSION_PAGE_SIZE, root)
    }

    fn hold(&self, id: SessionId) -> Result<HoldState, LifecycleError> {
        SessionLifecycle::hold(self, id)
    }

    fn admitted_prompt_item(
        &self,
        id: SessionId,
        request: RequestId,
    ) -> Result<Option<ItemId>, LifecycleError> {
        SessionLifecycle::admitted_prompt_item(self, id, request)
    }

    fn prompt_images(
        &self,
        id: SessionId,
        images: &[ego_core::generator::types::ImageRef],
    ) -> Vec<ego_core::generator::types::Image> {
        SessionLifecycle::prompt_images(self, id, images)
    }

    fn meta(&self, id: SessionId) -> Result<SessionMeta, LifecycleError> {
        SessionLifecycle::meta(self, id)
    }

    fn profiles(&self, id: SessionId) -> Result<SessionProfiles, LifecycleError> {
        SessionLifecycle::profiles(self, id)
    }

    fn goal(&self, id: SessionId) -> Result<Option<ego_core::goal::GoalRecord>, LifecycleError> {
        SessionLifecycle::goal(self, id)
    }

    fn plan(&self, id: SessionId) -> Result<ego_core::plan::Plan, LifecycleError> {
        SessionLifecycle::plan(self, id)
    }

    fn lineage_info(&self, id: SessionId) -> Result<Option<SessionLineageInfo>, LifecycleError> {
        SessionLifecycle::lineage_info(self, id)
    }

    fn listed_row(
        &self,
        meta: &SessionMeta,
    ) -> Result<(HoldState, Option<SessionLineageInfo>), LifecycleError> {
        SessionLifecycle::listed_row(self, meta)
    }

    fn load<'a>(&'a self, id: SessionId, root: &'a Path) -> LifecycleFuture<'a, SessionAttachment> {
        Box::pin(SessionLifecycle::load(self, id, root))
    }

    fn load_conversation<'a>(
        &'a self,
        id: SessionId,
        root: &'a Path,
    ) -> LifecycleFuture<'a, SessionAttachment> {
        Box::pin(SessionLifecycle::load_conversation(self, id, root))
    }

    fn resume<'a>(
        &'a self,
        id: SessionId,
        root: &'a Path,
    ) -> LifecycleFuture<'a, SessionAttachment> {
        Box::pin(SessionLifecycle::resume(self, id, root))
    }

    fn pause(&self, id: SessionId, request: RequestId) -> LifecycleFuture<'_, HoldState> {
        Box::pin(SessionLifecycle::pause(self, id, request))
    }

    fn release(&self, id: SessionId, request: RequestId) -> LifecycleFuture<'_, HoldState> {
        Box::pin(SessionLifecycle::release(self, id, request))
    }

    fn fork(
        &self,
        id: SessionId,
        target: SessionId,
        message: Option<ItemId>,
    ) -> LifecycleFuture<'_, ego_core::session_lifecycle::CreatedSession> {
        Box::pin(async move {
            match message {
                Some(message) => self.fork_at_as(id, message, target).await,
                None => self.fork_as(id, target).await,
            }
        })
    }

    fn fork_settled(
        &self,
        id: SessionId,
        target: SessionId,
    ) -> LifecycleFuture<'_, ego_core::session_lifecycle::CreatedSession> {
        Box::pin(self.fork_settled_as(id, target))
    }

    fn delete(&self, id: SessionId) -> LifecycleFuture<'_, ()> {
        Box::pin(async move { SessionLifecycle::delete(self, id).await.map(|_| ()) })
    }
    fn delete_with_force(&self, id: SessionId, force: bool) -> LifecycleFuture<'_, ()> {
        Box::pin(async move {
            SessionLifecycle::delete_with_force(self, id, force)
                .await
                .map(|_| ())
        })
    }

    fn quarantine(&self, id: SessionId) -> Result<(), LifecycleError> {
        SessionLifecycle::quarantine(self, id)
    }

    fn close(&self, id: SessionId) -> LifecycleFuture<'_, ()> {
        Box::pin(async move { SessionLifecycle::close(self, id).await.map(|_| ()) })
    }
}
