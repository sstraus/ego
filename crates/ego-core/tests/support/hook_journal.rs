use std::sync::Mutex;

use ego_core::event::domain::DomainEvent;
use ego_core::event::id::SessionId;
use ego_core::run::{RunAppend, RunRevision, RunTransaction};
use ego_core::store::session_store::{SessionEntry, SessionMeta, SessionStore, StoreError};
use futures::stream::BoxStream;

#[derive(Default)]
pub struct HookJournal {
    events: Mutex<Vec<DomainEvent>>,
}

impl HookJournal {
    pub fn events(&self) -> Vec<DomainEvent> {
        self.events.lock().expect("journal events").clone()
    }
}

impl SessionStore for HookJournal {
    fn append(&self, _id: &SessionId, event: &DomainEvent) -> Result<(), StoreError> {
        self.events
            .lock()
            .expect("journal events")
            .push(event.clone());
        Ok(())
    }

    fn read(
        &self,
        _id: &SessionId,
    ) -> Result<BoxStream<'static, Result<SessionEntry, StoreError>>, StoreError> {
        let events = self
            .events
            .lock()
            .expect("journal events")
            .iter()
            .cloned()
            .map(|event| Ok(SessionEntry::Event(event)))
            .collect::<Vec<_>>();
        Ok(Box::pin(futures::stream::iter(events)))
    }

    fn compare_and_append_run(
        &self,
        _session: &SessionId,
        _expected_revision: Option<RunRevision>,
        _transaction: RunTransaction,
    ) -> Result<RunAppend, StoreError> {
        panic!("run transactions are outside this hook fixture")
    }

    fn list(&self) -> Result<Vec<SessionMeta>, StoreError> {
        panic!("session listing is outside this hook fixture")
    }
}
