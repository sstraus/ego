use std::sync::Arc;

use ego_core::event::time::Clock;
use ego_core::run::RequestId;
use ego_core::session_lifecycle::{
    ActivityFuture, CloseFuture, HoldSignalFuture, SessionActivity, SessionLifecycle,
};
use rusqlite::Connection;

use super::*;
use crate::store::OsIo;

const CUTOFF: u64 = 8_000;
const NOW: Timestamp = Timestamp::from_millis(10_000);
const RETAIN: Duration = Duration::from_secs(2);

struct At(u64);

impl Clock for At {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(self.0)
    }
}

struct InactiveRuns;

impl ego_core::session_lifecycle::SessionRunLifecycle for InactiveRuns {
    fn activity(&self, _: SessionId) -> ActivityFuture<'_> {
        Box::pin(std::future::ready(Ok(SessionActivity::Inactive)))
    }

    fn cancel_and_settle(&self, _: SessionId) -> CloseFuture<'_> {
        unreachable!("attachment does not cancel a run")
    }

    fn hold(&self, _: SessionId, _: RequestId) -> HoldSignalFuture<'_> {
        unreachable!("attachment does not hold a run")
    }
}

fn old_session(root: &Path) -> (Arc<JsonlStore>, SessionId) {
    let store = Arc::new(JsonlStore::new(root.join("sessions"), root, Box::new(OsIo)));
    let old = SessionLifecycle::new(
        Arc::clone(&store),
        Arc::new(InactiveRuns),
        Arc::new(At(1_000)),
    );
    let id = old.create(root.to_path_buf()).unwrap().id;
    (store, id)
}

fn attach_and_release(store: &Arc<JsonlStore>, id: SessionId, root: &Path) {
    let recent = SessionLifecycle::new(
        Arc::clone(store),
        Arc::new(InactiveRuns),
        Arc::new(At(9_000)),
    );
    drop(futures::executor::block_on(recent.attach(id, root)).unwrap());
}

// Catches: the catalogue's busy timeout dropping an attach-only open forever.
#[test]
fn retention_keeps_recent_attachment_after_catalogue_write_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let (store, id) = old_session(dir.path());
    let log = store.log_path(&id);
    let transcript = fs::read(&log).unwrap();

    let connection = Connection::open(store.session_table_path()).unwrap();
    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    // Keep the reservation until attach has returned, beyond any busy timeout.
    attach_and_release(&store, id, dir.path());
    connection.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        connection
            .query_row(
                "SELECT opened FROM sessions WHERE id=?1",
                [id.to_string()],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        1_000,
        "SQLite never recorded the attachment"
    );
    drop(connection);
    // Reopen the store as the next process that starts a daily prune would.
    let next = JsonlStore::new(store.root(), dir.path(), Box::new(OsIo));
    next.prune_expired_sessions(RETAIN, NOW, true)
        .unwrap()
        .unwrap();
    assert_eq!(
        fs::read(&log).expect("retention kept the recently attached session"),
        transcript
    );
    let later = next
        .prune_expired_sessions(RETAIN, Timestamp::from_millis(11_001), false)
        .unwrap()
        .unwrap();
    assert_eq!(later.deleted, [id]);
}

// Catches: deleting an expired candidate based on the snapshot after a newer
// attachment has completed and released the session before the lease probe.
#[test]
fn retention_keeps_attachment_completed_between_snapshot_and_lease_probe() {
    let dir = tempfile::tempdir().unwrap();
    let (store, id) = old_session(dir.path());
    let log = store.log_path(&id);
    let transcript = fs::read(&log).unwrap();
    let table = SessionTable::open(&store.session_table_path()).unwrap();
    let candidate = table.retention_rows().unwrap().remove(0);
    assert_eq!(candidate.id, id);
    assert!(candidate.last_opened.as_millis() < CUTOFF);

    attach_and_release(&store, id, dir.path());
    // This is the production deletion step on the already selected candidate.
    store.expire_session(candidate.id, CUTOFF).unwrap();
    assert_eq!(
        fs::read(&log).expect("the lease-protected expiry kept the newly attached session"),
        transcript
    );
}
