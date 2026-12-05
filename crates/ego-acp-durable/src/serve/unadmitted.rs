//! Sessions created in the store and not yet admitted.

use super::*;

/// Sessions a request has created in the store and not yet finished opening.
///
/// Measuring a session's confinement needs it to exist, and its servers are
/// admitted only after that. Until admission settles the session is hidden:
/// not listed, not loadable, not forkable. A host sees it only once it is whole.
#[derive(Clone, Default)]
pub(crate) struct UnadmittedSessions {
    pub(crate) sessions: Arc<Mutex<HashSet<SessionId>>>,
    pub(crate) store_root: Option<std::path::PathBuf>,
}

impl UnadmittedSessions {
    pub(crate) fn hold(&self, session: SessionId) -> UnadmittedSession {
        self.lock().insert(session);
        UnadmittedSession {
            sessions: self.clone(),
            session,
            hidden_for_good: false,
        }
    }

    pub(crate) fn contains(&self, session: SessionId) -> bool {
        self.lock().contains(&session)
    }

    pub(crate) fn refuse(&self, session: SessionId) -> Result<(), Error> {
        if self.contains(session) {
            return Err(lifecycle_error(&LifecycleError::UnknownSession {
                session,
                store_root: self.store_root.clone(),
            }));
        }
        Ok(())
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, HashSet<SessionId>> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// One hidden session. Dropping it publishes the session; `discard` takes it
/// back out of the store instead.
pub(crate) struct UnadmittedSession {
    pub(crate) sessions: UnadmittedSessions,
    pub(crate) session: SessionId,
    pub(crate) hidden_for_good: bool,
}

impl UnadmittedSession {
    /// Delete the session this request created and cannot finish opening. A
    /// session that cannot be deleted (another writer holds it) is quarantined
    /// in the store, so every connection and every later server hides it; only
    /// if that fails too does it stay hidden for the life of this server. The
    /// request fails either way; durable exclusion requires quarantine to succeed.
    pub(crate) async fn discard(
        mut self,
        lifecycle: Option<&dyn LifecycleOperations>,
        refusal: Error,
    ) -> Error {
        let Some(lifecycle) = lifecycle else {
            return refusal;
        };
        match lifecycle.delete(self.session).await {
            Ok(_) => refusal,
            Err(error) => {
                if let Err(quarantine) = lifecycle.quarantine(self.session) {
                    // DEFERRED (2026-10-04): Boss accepts failed quarantine publication
                    // plus a writer-held deletion lease. No durable write can hide the
                    // refused id; ACP stdio reconnect starts a new process and may expose it.
                    self.hidden_for_good = true;
                    tracing::error!(%quarantine, session = %self.session, "a refused session could not be quarantined");
                }
                tracing::error!(%error, session = %self.session, "a refused session could not be deleted");
                Error::internal_error().data(format!(
                    "{}; the session it created could not be removed: {error}",
                    refusal.data.as_ref().map_or_else(
                        || refusal.message.clone(),
                        |data| data
                            .as_str()
                            .map_or_else(|| data.to_string(), str::to_owned),
                    )
                ))
            }
        }
    }
}

impl Drop for UnadmittedSession {
    fn drop(&mut self) {
        if !self.hidden_for_good {
            self.sessions.lock().remove(&self.session);
        }
    }
}
