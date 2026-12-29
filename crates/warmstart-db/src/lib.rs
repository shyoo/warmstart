/*! SQLite WAL store backed by bundled `rusqlite`. */

mod migrations;
mod repositories;

pub use repositories::{
    NewProject, NewRecurringTask, NewRun, NewSession, NewTask, NewTaskEpoch, NewWorker, Project,
    RecurringTask, Run, Session, Task, TaskEpoch, Worker,
};
pub use rusqlite::{Connection, Row};
pub use warmstart_protocol::SCHEMA_BASELINE_VERSION;

/// Borrow a UTF-8 `TEXT` column from a SQLite row without allocating a `String`.
pub fn row_str<'a>(row: &'a rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<&'a str> {
    row.get_ref(idx)?.as_str().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(err))
    })
}

use std::{
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use rusqlite::{OpenFlags, Transaction, TransactionBehavior};

const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);
const MAX_IDLE_READERS: usize = 4;

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("database path error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported database schema version {found}; upgrade via Warmstart v0.3.18 first (minimum supported: {minimum})")]
    UnsupportedSchemaVersion { found: u32, minimum: u32 },
    #[error("database schema version {found} is newer than this build supports ({supported}); upgrade Warmstart")]
    NewerSchemaVersion { found: u32, supported: u32 },
    #[error("database contains schema objects with user_version = 0; use Warmstart v0.3.18 to upgrade a legacy Warmstart database first")]
    UnversionedDatabase,
    #[error("SQLite could not enable WAL (journal_mode = {0})")]
    WalUnavailable(String),
    #[error("worker isolation roots must be representable as UTF-8 paths")]
    NonUtf8IsolationRoot,
    #[error("database writer mutex was poisoned")]
    WriterPoisoned,
}

/// Open one store per daemon. The writer is serialized independently of the readers.
pub struct Db {
    writer: Mutex<Connection>,
    readers: ReadPool,
    write_epoch: AtomicU64,
    pricing_epoch: AtomicU64,
    pricing_dirty: Arc<AtomicBool>,
    suppress_pricing_runs: Arc<AtomicBool>,
}

struct SuppressPricingRunsGuard<'a>(&'a AtomicBool);

impl Drop for SuppressPricingRunsGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn is_pricing_table(table: &str) -> bool {
    table.eq_ignore_ascii_case("runs")
        || table.eq_ignore_ascii_case("quota_samples")
        || table.eq_ignore_ascii_case("spend_samples")
        || table.eq_ignore_ascii_case("workers")
}

impl Db {
    /// Open a file-backed database in an existing directory, initializing or upgrading its schema.
    /// Use the same native path for all SQLite connections. Relative paths are resolved at open.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DbError> {
        let path = std::path::absolute(path)?;
        let mut writer = Connection::open(&path)?;
        configure_connection(&writer)?;
        writer.execute_batch("pragma wal_autocheckpoint = 1000;")?;
        migrations::migrate(&mut writer)?;
        let mode: String = writer.query_row("pragma journal_mode = wal", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(DbError::WalUnavailable(mode));
        }

        let pricing_dirty = Arc::new(AtomicBool::new(false));
        let suppress_pricing_runs = Arc::new(AtomicBool::new(false));
        let hook_dirty = Arc::clone(&pricing_dirty);
        let hook_suppress_runs = Arc::clone(&suppress_pricing_runs);
        writer.update_hook(Some(
            move |_action: rusqlite::hooks::Action, _db: &str, table: &str, _rowid: i64| {
                if table.eq_ignore_ascii_case("runs")
                    && hook_suppress_runs.load(Ordering::Acquire)
                {
                    return;
                }
                if is_pricing_table(table) {
                    hook_dirty.store(true, Ordering::Release);
                }
            },
        ));

        let readers = ReadPool {
            path,
            idle: Mutex::new(Vec::with_capacity(MAX_IDLE_READERS)),
        };
        Ok(Self {
            writer: Mutex::new(writer),
            readers,
            write_epoch: AtomicU64::new(1),
            pricing_epoch: AtomicU64::new(1),
            pricing_dirty,
            suppress_pricing_runs,
        })
    }

    /// Run a read on a read-only connection. Return owned data and finish any read transaction
    /// inside the callback so the connection can be reused.
    pub fn read<T>(
        &self,
        query: impl FnOnce(&Connection) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        let reader = self.readers.checkout()?;
        let result = query(&reader);
        if reader.is_autocommit() {
            self.readers.recycle(reader);
        }
        result
    }

    /// Monotonic counter incremented after every committed write transaction.
    pub fn write_epoch(&self) -> u64 {
        self.write_epoch.load(Ordering::Acquire)
    }

    /// Monotonic counter incremented only when a committed write transaction touched a pricing
    /// input table (`runs`, `quota_samples`, `spend_samples`, or `workers`).
    pub fn pricing_epoch(&self) -> u64 {
        self.pricing_epoch.load(Ordering::Acquire)
    }

    /// Run an atomic write under the writer mutex. An error rolls back the whole transaction.
    /// Callers should keep the callback short and issue all of its writes through the transaction.
    pub fn write<T>(
        &self,
        action: impl FnOnce(&Transaction<'_>) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        let mut writer = self.writer.lock().map_err(|_| DbError::WriterPoisoned)?;
        self.pricing_dirty.store(false, Ordering::Release);
        let outcome = (|| {
            let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = action(&tx)?;
            tx.commit()?;
            Ok(result)
        })();
        match outcome {
            Ok(result) => {
                self.write_epoch.fetch_add(1, Ordering::Release);
                if self.pricing_dirty.swap(false, Ordering::AcqRel) {
                    self.pricing_epoch.fetch_add(1, Ordering::Release);
                }
                Ok(result)
            }
            Err(err) => {
                self.pricing_dirty.store(false, Ordering::Release);
                Err(err)
            }
        }
    }

    /// Update only `runs.activity_json` without bumping `pricing_epoch`.
    ///
    /// Activity narration has no effect on run pricing, so excluding it from `pricing_epoch`
    /// prevents active streaming runs from forcing full-history pricing rebuilds.
    pub fn set_run_activity_json(
        &self,
        run_id: &str,
        activity_json: &str,
        coalesce: bool,
    ) -> Result<usize, DbError> {
        let writer = self.writer.lock().map_err(|_| DbError::WriterPoisoned)?;
        self.suppress_pricing_runs.store(true, Ordering::Release);
        let _guard = SuppressPricingRunsGuard(&self.suppress_pricing_runs);
        let sql = if coalesce {
            "update runs set activity_json = coalesce(?, activity_json) where id = ?"
        } else {
            "update runs set activity_json = ? where id = ?"
        };
        let rows = writer.execute(sql, (activity_json, run_id))?;
        if rows > 0 {
            self.write_epoch.fetch_add(1, Ordering::Release);
        }
        Ok(rows)
    }

    /// Fill `runs.note` only when currently NULL, without bumping `pricing_epoch`.
    pub fn set_run_note_if_null(&self, run_id: &str, note: &str) -> Result<usize, DbError> {
        let writer = self.writer.lock().map_err(|_| DbError::WriterPoisoned)?;
        self.suppress_pricing_runs.store(true, Ordering::Release);
        let _guard = SuppressPricingRunsGuard(&self.suppress_pricing_runs);
        let rows = writer.execute(
            "update runs set note = coalesce(note, ?) where id = ?",
            (note, run_id),
        )?;
        if rows > 0 {
            self.write_epoch.fetch_add(1, Ordering::Release);
        }
        Ok(rows)
    }

    /// Ask SQLite to release cached page memory on the writer and every idle reader connection.
    pub fn shrink_memory(&self) {
        if let Ok(writer) = self.writer.lock() {
            let _ = writer.execute_batch("pragma shrink_memory;");
        }
        if let Ok(idle) = self.readers.idle.lock() {
            for reader in idle.iter() {
                let _ = reader.execute_batch("pragma shrink_memory;");
            }
        }
    }

    /// Repair paths after the data directory has been adopted, before serving RPCs. Supply all
    /// previous default directories. When the operator overrides the data directory, supply none.
    pub fn repoint_isolation_roots(
        &self,
        current: &Path,
        legacy_roots: &[PathBuf],
    ) -> Result<usize, DbError> {
        if legacy_roots.is_empty() {
            return Ok(0);
        }
        self.write(|tx| {
            let mut query = tx.prepare("select id, isolation_root from workers")?;
            let workers = query
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut update = tx.prepare("update workers set isolation_root = ? where id = ?")?;
            let mut changed = 0;
            for (id, root) in workers {
                let root = Path::new(&root);
                // A retry must not move workers already repaired, even with overlapping roots.
                if path_suffix(root, current).is_some() {
                    continue;
                }
                if let Some(suffix) = legacy_roots
                    .iter()
                    .find_map(|legacy| path_suffix(root, legacy))
                {
                    if suffix
                        .components()
                        .all(|component| matches!(component, Component::Normal(_)))
                        && !suffix.as_os_str().is_empty()
                    {
                        let target = current.join(suffix);
                        let target = target.to_str().ok_or(DbError::NonUtf8IsolationRoot)?;
                        changed += update.execute((target, id))?;
                    }
                }
            }
            Ok(changed)
        })
    }
}

// Compare components so sibling roots and literal SQL wildcard characters stay distinct.
fn path_suffix<'a>(path: &'a Path, prefix: &Path) -> Option<&'a Path> {
    #[cfg(not(windows))]
    {
        path.strip_prefix(prefix).ok()
    }
    #[cfg(windows)]
    {
        let mut parts = path.components();
        for expected in prefix.components() {
            let actual = parts.next()?;
            if actual.as_os_str().to_string_lossy().to_lowercase()
                != expected.as_os_str().to_string_lossy().to_lowercase()
            {
                return None;
            }
        }
        Some(parts.as_path())
    }
}

fn configure_connection(connection: &Connection) -> rusqlite::Result<()> {
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.execute_batch(
        "pragma foreign_keys = on; pragma synchronous = normal; pragma cache_size = -16384;",
    )
}

struct ReadPool {
    path: PathBuf,
    idle: Mutex<Vec<Connection>>,
}

impl ReadPool {
    fn checkout(&self) -> rusqlite::Result<Connection> {
        if let Some(reader) = self
            .idle
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .pop()
        {
            return Ok(reader);
        }

        // Open outside the mutex. The limit applies to cached connections, so a burst of
        // concurrent reads never queues behind a connection checked out by another caller.
        let reader = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure_connection(&reader)?;
        Ok(reader)
    }

    fn recycle(&self, reader: Connection) {
        let mut idle = self.idle.lock().unwrap_or_else(|err| err.into_inner());
        if idle.len() < MAX_IDLE_READERS {
            idle.push(reader);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "warmstart_db_epoch_test_{}_{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("test.db")
    }

    #[test]
    fn pricing_epoch_ignores_unrelated_writes_and_rollbacks() {
        let path = temp_db_path("pricing_epoch");
        let db = Db::open(&path).unwrap();
        let initial_write = db.write_epoch();
        let initial_pricing = db.pricing_epoch();

        // Unrelated table write bumps write_epoch, not pricing_epoch.
        db.write(|tx| {
            tx.execute(
                "insert into settings (key, value, updated_at) values ('k', 'v', 1)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(db.write_epoch(), initial_write + 1);
        assert_eq!(db.pricing_epoch(), initial_pricing);

        // Rolled-back write to a pricing table bumps neither epoch.
        let err: Result<(), DbError> = db.write(|tx| {
            tx.execute(
                "insert into workers (id, adapter_id, label, isolation_root, created_at) values ('w1', 'claude', 'W1', '/tmp/w1', 1)",
                [],
            )?;
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at) values ('w1', '5h', '5h', 10.0, 'poll', 100)",
                [],
            )?;
            Err(DbError::WriterPoisoned)
        });
        assert!(err.is_err());
        assert_eq!(db.write_epoch(), initial_write + 1);
        assert_eq!(db.pricing_epoch(), initial_pricing);

        // Committed write to workers bumps pricing_epoch.
        db.write(|tx| {
            tx.execute(
                "insert into workers (id, adapter_id, label, isolation_root, created_at) values ('w1', 'claude', 'W1', '/tmp/w1', 1)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(db.write_epoch(), initial_write + 2);
        assert_eq!(db.pricing_epoch(), initial_pricing + 1);

        // Committed write to quota_samples bumps pricing_epoch again.
        db.write(|tx| {
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at) values ('w1', '5h', '5h', 12.5, 'poll', 200)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(db.pricing_epoch(), initial_pricing + 2);

        // Another unrelated write leaves pricing_epoch unchanged.
        db.write(|tx| {
            tx.execute(
                "insert or replace into settings (key, value, updated_at) values ('k', 'v2', 2)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(db.pricing_epoch(), initial_pricing + 2);

        // Non-pricing runs column updates bump write_epoch, not pricing_epoch.
        db.write(|tx| {
            tx.execute(
                "insert into runs (id, worker_id, started_at, kind) values ('r-np', 'w1', 100, 'work')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(db.pricing_epoch(), initial_pricing + 3);
        let we_before = db.write_epoch();
        assert_eq!(
            db.set_run_activity_json("r-np", r#"{"lines":[]}"#, true)
                .unwrap(),
            1
        );
        assert_eq!(db.write_epoch(), we_before + 1);
        assert_eq!(db.pricing_epoch(), initial_pricing + 3);
        assert_eq!(db.set_run_note_if_null("r-np", "exit note").unwrap(), 1);
        assert_eq!(db.write_epoch(), we_before + 2);
        assert_eq!(db.pricing_epoch(), initial_pricing + 3);

        // Regular runs updates still bump pricing_epoch.
        db.write(|tx| {
            tx.execute("update runs set input_tokens = 10 where id = 'r-np'", [])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(db.pricing_epoch(), initial_pricing + 4);

        drop(db);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
