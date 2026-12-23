//! Coalesced invalidations for independent search and resume consumers.
//! Writers mark before publication under events.lock. A consumer claims a
//! generation by renaming it before reading. A later write creates a new file;
//! an interrupted claim remains visible until its transaction commits.
use super::JsonlStore;
use ego_core::event::id::SessionId;
use rusqlite::{Connection, OpenFlags, params};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

pub(super) const SEARCH: &str = "search-dirty";
const RESUME: &str = "resume-dirty";

impl JsonlStore {
    pub(super) fn invalidate_history(&self, id: &SessionId) {
        for name in [SEARCH, RESUME] {
            // The first search enumerates the archive. Until then there is no
            // search consumer to acknowledge invalidations.
            if name == SEARCH && !self.root().join("search.sqlite").exists() {
                continue;
            }
            let directory = self.root().join(name);
            let path = directory.join(id.to_string());
            if path.exists() {
                continue;
            }
            if let Err(error) =
                fs::create_dir_all(&directory).and_then(|_| match fs::File::create_new(&path) {
                    Ok(_) => Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                    Err(e) => Err(e),
                })
            {
                tracing::warn!(%error, %id, "session index invalidation failed");
            }
        }
    }

    pub(super) fn changes(&self, queue: &str) -> io::Result<HashSet<SessionId>> {
        let files = match fs::read_dir(self.root().join(queue)) {
            Ok(files) => files,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HashSet::new()),
            Err(e) => return Err(e),
        };
        let mut ids = HashSet::new();
        for file in files {
            if let Some(id) = file?
                .path()
                .file_stem()
                .and_then(|v| v.to_str())
                .and_then(|s| s.parse().ok())
            {
                ids.insert(id);
            }
        }
        Ok(ids)
    }

    pub(super) fn claim_change(&self, queue: &str, id: SessionId) -> io::Result<PathBuf> {
        let file = self.root().join(queue).join(id.to_string());
        let claimed = file.with_extension("pending");
        if claimed.exists() {
            return Ok(claimed);
        }
        match fs::rename(file, &claimed) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        Ok(claimed)
    }

    fn resume_stamp(&self, id: SessionId) -> io::Result<Option<i64>> {
        let Some(revision) = self.io.file_revision(&self.log_path(&id))? else {
            return Ok(None);
        };
        let elapsed = revision
            .modified
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let stamp = i64::try_from(elapsed.as_nanos()).map_err(io::Error::other)?;
        Ok(Some(stamp))
    }

    /// Run off the interactive path. Reconcile external writers daily; between
    /// passes, the picker overlays any changes not yet published here.
    pub fn maintain_resume_order(&self) -> io::Result<()> {
        let mut lock = fd_lock::RwLock::new(
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(self.root().join("resume.lock"))?,
        );
        let Ok(_guard) = lock.try_write() else {
            return Ok(());
        };
        let path = self.root().join("resume.sqlite");
        let mut db = Connection::open(path).map_err(io::Error::other)?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS recent(id TEXT PRIMARY KEY, stamp INTEGER NOT NULL, cwd BLOB); CREATE INDEX IF NOT EXISTS by_workspace ON recent(cwd,stamp DESC,id DESC); CREATE INDEX IF NOT EXISTS by_stamp ON recent(stamp DESC,id DESC); CREATE TABLE IF NOT EXISTS checked(at INTEGER);").map_err(io::Error::other)?;
        let full: bool = db
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM checked WHERE at>unixepoch()-86400)",
                [],
                |r| r.get(0),
            )
            .map_err(io::Error::other)?;
        let mut ids = self.changes(RESUME)?;
        if full {
            for dir in self.io.list_dirs(self.root())? {
                if let Some(id) = session_id(&dir) {
                    ids.insert(id);
                }
            }
        }
        if !full && ids.is_empty() {
            return Ok(());
        }
        let mut claims = Vec::new();
        let tx = db.transaction().map_err(io::Error::other)?;
        if full {
            tx.execute("DELETE FROM recent", [])
                .map_err(io::Error::other)?;
        }
        for id in ids {
            let marker = self.root().join(RESUME).join(id.to_string());
            if marker.exists() || marker.with_extension("pending").exists() {
                let claim = self.claim_change(RESUME, id)?;
                match self.open_events_lock_in_session(&id) {
                    Ok(lock) => {
                        let Ok(_read) = lock.try_read() else { continue };
                        self.save_stamp(&tx, id)?;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        self.save_stamp(&tx, id)?;
                    }
                    Err(e) => return Err(e),
                }
                claims.push(claim);
            } else {
                self.save_stamp(&tx, id)?;
            }
        }
        if full {
            tx.execute_batch("DELETE FROM checked; INSERT INTO checked VALUES(unixepoch());")
                .map_err(io::Error::other)?;
        }
        tx.commit().map_err(io::Error::other)?;
        for path in claims {
            super::cold_read::remove_if_present(&path)?;
        }
        Ok(())
    }

    fn save_stamp(&self, db: &Connection, id: SessionId) -> io::Result<()> {
        if let Some(stamp) = self.resume_stamp(id)? {
            let line = match self.io.read_first_line(&self.log_path(&id)) {
                Ok(line) => line,
                Err(error) if error.kind() == io::ErrorKind::InvalidData => None,
                Err(error) => return Err(error),
            };
            use ego_core::store::codec::{StoreLine, decode_line};
            let cwd = line.and_then(|line| {
                let StoreLine::Header(header) =
                    decode_line(line.strip_suffix(b"\n").unwrap_or(&line)).ok()?
                else {
                    return None;
                };
                Some(
                    header
                        .workspace_root
                        .as_os_str()
                        .as_encoded_bytes()
                        .to_vec(),
                )
            });
            db.prepare_cached("INSERT OR REPLACE INTO recent VALUES(?1,?2,?3)")
                .and_then(|mut q| q.execute(params![id.to_string(), stamp, cwd]))
        } else {
            db.execute("DELETE FROM recent WHERE id=?1", [id.to_string()])
        }
        .map_err(io::Error::other)?;
        Ok(())
    }

    pub(super) fn resume_order(&self, workspace: Option<&Path>) -> Option<Vec<SessionId>> {
        let db = Connection::open_with_flags(
            self.root().join("resume.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()?;
        db.busy_timeout(Duration::from_millis(50)).ok()?;
        let dirty = self.changes(RESUME).ok()?;
        db.query_row("SELECT at FROM checked", [], |row| row.get::<_, i64>(0))
            .ok()?;
        let mut rows = db.prepare(if workspace.is_some() {
            "SELECT stamp,id FROM recent WHERE cwd=?1 UNION ALL SELECT stamp,id FROM recent WHERE cwd IS NULL ORDER BY stamp DESC,id DESC"
        } else {"SELECT stamp,id FROM recent WHERE ?1 IS NULL ORDER BY stamp DESC,id DESC"}).ok()?;
        let mut ordered = rows
            .query_map(
                [workspace.map(|root| root.as_os_str().as_encoded_bytes())],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .ok()?
            .map(|row| {
                let (stamp, id) = row.ok()?;
                Some((stamp, id.parse::<SessionId>().ok()?))
            })
            .collect::<Option<Vec<_>>>()?;
        if !dirty.is_empty() {
            ordered.retain(|(_, id)| !dirty.contains(id));
            for id in dirty {
                if let Some(stamp) = self.resume_stamp(id).ok()? {
                    ordered.push((stamp, id));
                }
            }
            ordered.sort_unstable_by(|a, b| b.cmp(a));
        }
        Some(ordered.into_iter().map(|(_, id)| id).collect())
    }
}

pub(super) fn session_id(dir: &Path) -> Option<SessionId> {
    dir.file_name()?.to_str()?.parse().ok()
}
