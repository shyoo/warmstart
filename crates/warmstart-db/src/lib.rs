/*! SQLite WAL store backed by bundled `rusqlite`. */

mod migrations;
mod repositories;

pub use repositories::{
    NewProject, NewRun, NewSession, NewTask, NewWorker, Project, Run, Session, Task, Worker,
};
pub use warmstart_protocol::SCHEMA_BASELINE_VERSION;

use std::{
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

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
}

impl Db {
    /// Open a file-backed database in an existing directory, initializing or upgrading its schema.
    /// Use the same native path for all SQLite connections. Relative paths are resolved at open.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DbError> {
        let path = std::path::absolute(path)?;
        let mut writer = Connection::open(&path)?;
        configure_connection(&writer)?;
        migrations::migrate(&mut writer)?;
        let mode: String = writer.query_row("pragma journal_mode = wal", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(DbError::WalUnavailable(mode));
        }

        let readers = ReadPool {
            path,
            idle: Mutex::new(Vec::with_capacity(MAX_IDLE_READERS)),
        };
        Ok(Self {
            writer: Mutex::new(writer),
            readers,
            write_epoch: AtomicU64::new(1),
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
    /// Derived caches (such as run/task pricing) key on this to stay fresh across all writers.
    pub fn write_epoch(&self) -> u64 {
        self.write_epoch.load(Ordering::Acquire)
    }

    /// Run an atomic write under the writer mutex. An error rolls back the whole transaction.
    /// Callers should keep the callback short and issue all of its writes through the transaction.
    pub fn write<T>(
        &self,
        action: impl FnOnce(&Transaction<'_>) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        let mut writer = self.writer.lock().map_err(|_| DbError::WriterPoisoned)?;
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = action(&tx)?;
        tx.commit()?;
        self.write_epoch.fetch_add(1, Ordering::Release);
        Ok(result)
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
    connection.execute_batch("pragma foreign_keys = on; pragma synchronous = normal;")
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
