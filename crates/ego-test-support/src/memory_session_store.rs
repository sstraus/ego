//! An in-memory journal with the writer and run revision contracts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;

use ego_core::event::domain::DomainEvent;
use ego_core::event::id::SessionId;
use ego_core::event::time::Timestamp;
use ego_core::run::{RunAppend, RunRevision, RunTransaction};
use ego_core::store::session_store::{SessionEntry, SessionMeta, SessionStore, StoreError};
use futures::stream::{self, BoxStream};

use crate::session_writer;

#[derive(Default)]
pub struct MemorySessionStore {
    writers: Mutex<BTreeSet<SessionId>>,
    entries: Mutex<BTreeMap<SessionId, Vec<SessionEntry>>>,
}

impl SessionStore for MemorySessionStore {
    fn open_writer_lease(
        &self,
        id: &SessionId,
        _: Timestamp,
    ) -> Result<ego_core::store::session_store::SessionWriterLease<'_>, StoreError> {
        session_writer::open(self, &self.writers, *id)
    }

    fn append(&self, id: &SessionId, event: &DomainEvent) -> Result<(), StoreError> {
        self.entries
            .lock()
            .expect("entries")
            .entry(*id)
            .or_default()
            .push(SessionEntry::Event(event.clone()));
        Ok(())
    }

    fn read(
        &self,
        id: &SessionId,
    ) -> Result<BoxStream<'static, Result<SessionEntry, StoreError>>, StoreError> {
        let entries = self
            .entries
            .lock()
            .expect("entries")
            .get(id)
            .cloned()
            .ok_or(StoreError::NotFound)?;
        Ok(Box::pin(stream::iter(
            entries.into_iter().map(Ok::<_, StoreError>),
        )))
    }

    fn list(&self) -> Result<Vec<SessionMeta>, StoreError> {
        Ok(self
            .entries
            .lock()
            .expect("entries")
            .keys()
            .map(|id| SessionMeta {
                profiles: Default::default(),
                id: *id,
                workspace_root: PathBuf::from("/workspace"),
                model: None,
                created: Timestamp::EPOCH,
                updated: Timestamp::EPOCH,
                title: None,
                summary: None,
                summary_failures: 0,
                lineage: None,
            })
            .collect())
    }

    fn compare_and_append_run(
        &self,
        session: &SessionId,
        expected_revision: Option<RunRevision>,
        transaction: RunTransaction,
    ) -> Result<RunAppend, StoreError> {
        let mut entries = self.entries.lock().expect("entries");
        let current = entries.get(session).and_then(|items| {
            items.iter().rev().find_map(|entry| match entry {
                SessionEntry::RunTransaction(tx) => Some(tx.revision()),
                SessionEntry::Event(_) => None,
                SessionEntry::Evidence(_)
                | SessionEntry::NoticeDelivered(_)
                | SessionEntry::ModelSelected(_) => None,
            })
        });
        if current != expected_revision {
            return Ok(current.map_or(
                RunAppend::Conflict {
                    actual: RunRevision::new(0),
                },
                |actual| RunAppend::Conflict { actual },
            ));
        }
        entries
            .entry(*session)
            .or_default()
            .push(SessionEntry::RunTransaction(transaction));
        Ok(RunAppend::Committed {
            revision: current.map_or_else(|| RunRevision::new(1), RunRevision::next),
        })
    }
}
