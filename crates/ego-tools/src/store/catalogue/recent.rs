//! Published ordering keys stay fixed while a recent listing discovers repairs.

use ego_core::event::{id::SessionId, time::Timestamp};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use super::{SessionTable, millis};

impl SessionTable {
    pub(in crate::store) fn recent_key(
        &self,
        id: SessionId,
    ) -> rusqlite::Result<Option<Timestamp>> {
        self.0
            .prepare_cached("SELECT updated FROM sessions WHERE id=?1")?
            .query_row([id.to_string()], |row| {
                let at: i64 = row.get(0)?;
                Ok(Timestamp::from_millis(u64::try_from(at).unwrap_or(0)))
            })
            .optional()
    }

    pub(in crate::store) fn defer_recent_repair(
        &self,
        id: SessionId,
        indexed: Timestamp,
        observed: Timestamp,
    ) -> rusqlite::Result<()> {
        self.0
            .prepare_cached(
                "INSERT OR REPLACE INTO session_update_repairs(id, indexed, observed)
                 VALUES (?1, ?2, ?3)",
            )?
            .execute(params![id.to_string(), millis(indexed), millis(observed)])?;
        Ok(())
    }

    /// Apply discovered repairs before choosing the first row of a new walk.
    pub(in crate::store) fn apply_recent_repairs(&mut self) -> rusqlite::Result<()> {
        if !self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_update_repairs)",
            [],
            |row| row.get::<_, bool>(0),
        )? {
            return Ok(());
        }
        let transaction = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // A normal session write may already have changed the indexed key.
        transaction.execute_batch(
            "UPDATE sessions SET updated=repair.observed
             FROM session_update_repairs AS repair
             WHERE sessions.id=repair.id AND sessions.updated=repair.indexed;
             DELETE FROM session_update_repairs;",
        )?;
        transaction.commit()
    }
}
