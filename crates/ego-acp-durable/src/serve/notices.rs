//! The live ACP delivery boundary for notices produced outside a model turn.

use super::*;

/// The live ACP delivery boundary for notices produced outside a model turn.
#[derive(Clone, Default)]
pub struct AcpNotices {
    pub(crate) connections: Arc<Mutex<HashMap<v1::SessionId, NoticeConnection>>>,
    pub(crate) recorder: Arc<Mutex<Option<Arc<NoticeRecorder>>>>,
    pub(crate) auth: Arc<Mutex<Option<Arc<dyn crate::auth::AuthPort>>>>,
}

pub(crate) type NoticeRecorder = dyn Fn(
        ego_core::event::id::SessionId,
        ego_core::store::session_store::NoticeDelivery,
    ) -> Result<(), String>
    + Send
    + Sync;

pub(crate) struct NoticeConnection {
    pub(crate) owner: Arc<()>,
    pub(crate) connection: ConnectionTo<Client>,
    pub(crate) closed_watcher: tokio::task::AbortHandle,
    pub(crate) seat: NoticeSeat,
}

/// What a seat receives besides live notices.
pub(crate) enum NoticeSeat {
    /// v1: notices in v1's shape, and result-resume prompts.
    V1 {
        resume: ResumeQueue,
        resume_worker: tokio::task::AbortHandle,
    },
    /// v2: live standard `notice` updates only. A result-resume turn runs
    /// through the v1 prompt reply, so a v2 seat serves none.
    V2,
}

impl Drop for NoticeConnection {
    fn drop(&mut self) {
        self.closed_watcher.abort();
        if let NoticeSeat::V1 { resume_worker, .. } = &self.seat {
            resume_worker.abort();
        }
    }
}

impl AcpNotices {
    /// Bind the authority behind the `agent` authentication methods.
    pub fn set_auth(&self, auth: Arc<dyn crate::auth::AuthPort>) {
        *self.auth.lock().expect("auth port lock poisoned") = Some(auth);
    }

    /// Bind the session journal owned by the host's composition root.
    pub fn set_delivery_recorder(&self, recorder: Arc<NoticeRecorder>) {
        *self.recorder.lock().expect("notice recorder lock poisoned") = Some(recorder);
    }
    pub fn connected(&self, session: &v1::SessionId) -> bool {
        self.connections
            .lock()
            .expect("ACP notice connection lock poisoned")
            .get(session)
            .is_some_and(|seat| !seat.connection.is_incoming_closed())
    }

    /// Caller reserves durability before enqueueing. A disconnected seat refuses work.
    pub fn resume(
        &self,
        session: &v1::SessionId,
        id: String,
        prompt: String,
    ) -> Result<oneshot::Receiver<Result<(), String>>, Error> {
        let connections = self
            .connections
            .lock()
            .expect("ACP notice connection lock poisoned");
        let seat = connections
            .get(session)
            .filter(|seat| !seat.connection.is_incoming_closed())
            .ok_or_else(|| Error::from(ErrorCode::RESOURCE_NOT_FOUND))?;
        match &seat.seat {
            NoticeSeat::V1 { resume, .. } => Ok(resume.push(id, prompt)),
            NoticeSeat::V2 => Err(Error::invalid_request()
                .data("an ACP v2 session receives live notices only, not result-resume prompts")),
        }
    }

    pub(crate) fn register(
        &self,
        session: v1::SessionId,
        connection: ConnectionTo<Client>,
        sessions: Sessions,
        handler: PromptHandler,
    ) {
        let (resume, resume_worker) =
            ResumeQueue::start(session.clone(), connection.clone(), sessions, handler);
        self.insert_seat(
            session,
            connection,
            NoticeSeat::V1 {
                resume,
                resume_worker,
            },
        );
    }

    /// Register a v2 connection for live notices.
    pub(crate) fn register_v2(&self, session: v1::SessionId, connection: ConnectionTo<Client>) {
        self.insert_seat(session, connection, NoticeSeat::V2);
    }

    fn insert_seat(
        &self,
        session: v1::SessionId,
        connection: ConnectionTo<Client>,
        seat: NoticeSeat,
    ) {
        let owner = Arc::new(());
        let notices = self.clone();
        let watched_session = session.clone();
        let watched_owner = Arc::clone(&owner);
        let watched_connection = connection.clone();
        let closed_watcher = tokio::spawn(async move {
            watched_connection.incoming_closed().await;
            notices.unregister_if_owner(&watched_session, &watched_owner);
        })
        .abort_handle();
        let previous = self
            .connections
            .lock()
            .expect("ACP notice connection lock poisoned")
            .insert(
                session.clone(),
                NoticeConnection {
                    owner: Arc::clone(&owner),
                    connection: connection.clone(),
                    closed_watcher,
                    seat,
                },
            );
        if let Some(previous) = previous {
            previous.closed_watcher.abort();
        }
        if connection.is_incoming_closed() {
            self.unregister_if_owner(&session, &owner);
        }
    }

    pub(crate) fn unregister(&self, session: &v1::SessionId) {
        let removed = self
            .connections
            .lock()
            .expect("ACP notice connection lock poisoned")
            .remove(session);
        if let Some(removed) = removed {
            removed.closed_watcher.abort();
        }
    }

    pub(crate) fn unregister_if_owner(&self, session: &v1::SessionId, owner: &Arc<()>) {
        let removed = {
            let mut connections = self
                .connections
                .lock()
                .expect("ACP notice connection lock poisoned");
            if connections
                .get(session)
                .is_some_and(|current| Arc::ptr_eq(&current.owner, owner))
            {
                connections.remove(session)
            } else {
                None
            }
        };
        if let Some(removed) = removed {
            removed.closed_watcher.abort();
        }
    }

    /// Publish a normal ACP update even when no `session/prompt` is active.
    pub fn publish(&self, session: &v1::SessionId, notice: &AcpNotice) -> Result<(), Error> {
        let mut connections = self
            .connections
            .lock()
            .expect("ACP notice connection lock poisoned");
        let Some(registered) = connections.get(session) else {
            return Err(Error::from(ErrorCode::RESOURCE_NOT_FOUND));
        };
        if registered.connection.is_incoming_closed() {
            if let Some(removed) = connections.remove(session) {
                removed.closed_watcher.abort();
            }
            return Err(Error::from(ErrorCode::RESOURCE_NOT_FOUND));
        }
        let recorder = self
            .recorder
            .lock()
            .expect("notice recorder lock poisoned")
            .clone()
            .ok_or_else(|| {
                Error::internal_error().data("notice delivery journal is not configured")
            })?;
        let session_id = session
            .to_string()
            .parse()
            .map_err(|_| Error::invalid_params().data("invalid notice session id"))?;
        let sent = match registered.seat {
            NoticeSeat::V1 { .. } => {
                registered
                    .connection
                    .send_notification(v1::SessionNotification::new(
                        session.clone(),
                        project_notice_v1(notice),
                    ))
            }
            NoticeSeat::V2 => registered.connection.send_notification(
                agent_client_protocol_schema::v2::UpdateSessionNotification::new(
                    agent_client_protocol_schema::v2::SessionId::new(session.0.clone()),
                    crate::project::project_notice_v2(notice),
                ),
            ),
        };
        if sent.is_err()
            && let Some(removed) = connections.remove(session)
        {
            removed.closed_watcher.abort();
        }
        sent?;
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| Error::internal_error().data(error.to_string()))?;
        let delivered_at = ego_core::event::time::Timestamp::from_millis(
            u64::try_from(at.as_millis())
                .map_err(|error| Error::internal_error().data(error.to_string()))?,
        );
        recorder(
            session_id,
            ego_core::store::session_store::NoticeDelivery {
                card_id: notice.id.clone(),
                source_path: match &notice.action {
                    crate::project::NoticeAction::OpenResult { path } => Some(path.clone()),
                    _ => None,
                },
                delivered_at,
            },
        )
        .map_err(|error| {
            Error::internal_error().data(format!(
                "notice was queued but delivery journal failed: {error}"
            ))
        })
    }
}
