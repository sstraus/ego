//! Deliver advisory v2 notices from session work that outlives a connection.

use super::*;
use agent_client_protocol_schema::v2;

/// Shared by all routers served by one ACP listener.
#[derive(Clone, Default)]
pub struct AcpNotices {
    pending: Arc<Mutex<HashMap<v1::SessionId, PendingNotice>>>,
    owner: Arc<()>,
}

struct Seat {
    owner: Arc<()>,
    connection: ConnectionTo<Client>,
}

struct PendingNotice {
    seat: Option<Seat>,
    notice: Option<v2::Notice>,
}

impl AcpNotices {
    /// Each router may detach only its own seat.
    pub(crate) fn for_connection(self) -> Self {
        Self {
            owner: Arc::new(()),
            ..self
        }
    }

    fn seat(&self, connection: ConnectionTo<Client>) -> Seat {
        Seat {
            owner: Arc::clone(&self.owner),
            connection,
        }
    }

    /// Retain a delivery route while a session's background measurement runs.
    pub(crate) fn start(&self, session: v1::SessionId, connection: ConnectionTo<Client>) {
        self.pending.lock().expect("ACP notices lock").insert(
            session,
            PendingNotice {
                seat: Some(self.seat(connection)),
                notice: None,
            },
        );
    }

    /// Attach and deliver any pending notice after the successful resume reply.
    /// Holding the lock through the reply keeps a concurrent completion from
    /// sending to the new client before it learns that resume succeeded.
    pub(crate) fn reattach(
        &self,
        session: &v1::SessionId,
        connection: ConnectionTo<Client>,
        respond: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut pending = self.pending.lock().expect("ACP notices lock");
        respond()?;
        if let Some(entry) = pending.get_mut(session) {
            if let Some(notice) = &entry.notice {
                if send(
                    &connection,
                    session,
                    v2::SessionUpdate::Notice(notice.clone()),
                ) {
                    pending.remove(session);
                }
            } else {
                entry.seat = Some(self.seat(connection));
            }
        }
        Ok(())
    }

    pub(crate) fn detach(&self, session: &v1::SessionId) {
        let mut pending = self.pending.lock().expect("ACP notices lock");
        if let Some(entry) = pending.get_mut(session)
            && entry
                .seat
                .as_ref()
                .is_some_and(|seat| Arc::ptr_eq(&seat.owner, &self.owner))
        {
            entry.seat = None;
        }
    }

    pub(crate) fn discard(&self, session: &v1::SessionId) {
        self.pending
            .lock()
            .expect("ACP notices lock")
            .remove(session);
    }

    /// Send terminal readiness to the current seat. Resume reads current
    /// options itself, so only an unsent notice needs to outlive detachment.
    pub(crate) fn publish(
        &self,
        session: &v1::SessionId,
        update: Option<v2::ConfigOptionUpdate>,
        mut notice: Option<v2::Notice>,
    ) {
        let mut pending = self.pending.lock().expect("ACP notices lock");
        let Some(entry) = pending.remove(session) else {
            // The session was deleted while the measurement ran.
            return;
        };
        if let Some(seat) = entry.seat {
            if let Some(message) = &notice
                && send(
                    &seat.connection,
                    session,
                    v2::SessionUpdate::Notice(message.clone()),
                )
            {
                notice = None;
            }
            if let Some(update) = update {
                send(
                    &seat.connection,
                    session,
                    v2::SessionUpdate::ConfigOptionUpdate(update),
                );
            }
        }
        if notice.is_some() {
            pending.insert(session.clone(), PendingNotice { seat: None, notice });
        }
    }
}

fn send(
    connection: &ConnectionTo<Client>,
    session: &v1::SessionId,
    update: v2::SessionUpdate,
) -> bool {
    !connection.is_incoming_closed()
        && connection
            .send_notification(v2::UpdateSessionNotification::new(
                v2::SessionId::new(session.0.clone()),
                update,
            ))
            .is_ok()
}
