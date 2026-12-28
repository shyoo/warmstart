use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::{DbError, SCHEMA_BASELINE_VERSION};

const BASELINE_SQL: &str = include_str!("baseline.sql");

struct Migration {
    version: u32,
    apply: fn(&Transaction<'_>) -> rusqlite::Result<()>,
}

fn has_column(tx: &Transaction<'_>, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut stmt = tx.prepare(&format!("pragma table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name.eq_ignore_ascii_case(column) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn migrate_102_epoch_rollout(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "create table if not exists task_epochs (
            id                     text primary key,
            task_id                text not null references tasks(id) on delete cascade,
            epoch_num              integer not null,
            status                 text not null,
            session_id             text,
            trigger                text not null,
            trigger_context_tokens integer,
            threshold_tokens       integer,
            handoff_brief          text,
            handoff_source         text,
            rollout_requested_at   integer,
            started_at             integer not null,
            ended_at               integer
        );
        create unique index if not exists task_epochs_task_num on task_epochs(task_id, epoch_num);
        create index if not exists task_epochs_task on task_epochs(task_id, epoch_num desc);",
    )?;
    if !has_column(tx, "runs", "epoch_id")? {
        tx.execute_batch("alter table runs add column epoch_id text;")?;
    }
    tx.execute_batch("create index if not exists runs_epoch on runs(epoch_id);")?;
    if !has_column(tx, "tasks", "epoch_policy_json")? {
        tx.execute_batch("alter table tasks add column epoch_policy_json text;")?;
    }
    Ok(())
}

fn migrate_103_worker_quota_pacing(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    if !has_column(tx, "workers", "quota_pacing_json")? {
        tx.execute_batch("alter table workers add column quota_pacing_json text;")?;
    }
    Ok(())
}

fn migrate_104_worker_default_efforts(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    if !has_column(tx, "workers", "default_efforts_json")? {
        tx.execute_batch("alter table workers add column default_efforts_json text;")?;
    }
    Ok(())
}

// Append replay-safe migrations here, beginning with version 102. Each migration and its
// version bump commit together. Never change the baseline or an already released migration.
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 102,
        apply: migrate_102_epoch_rollout,
    },
    Migration {
        version: 103,
        apply: migrate_103_worker_quota_pacing,
    },
    Migration {
        version: 104,
        apply: migrate_104_worker_default_efforts,
    },
];

pub(super) fn migrate(connection: &mut Connection) -> Result<(), DbError> {
    migrate_with(connection, MIGRATIONS)
}

fn migrate_with(connection: &mut Connection, migrations: &[Migration]) -> Result<(), DbError> {
    let supported = SCHEMA_BASELINE_VERSION + migrations.len() as u32;
    for (offset, migration) in migrations.iter().enumerate() {
        assert_eq!(
            migration.version,
            SCHEMA_BASELINE_VERSION + 1 + offset as u32
        );
    }

    loop {
        // Re-read under the write lock so concurrent opens cannot both initialize or migrate.
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let next = match version {
            0 => {
                let occupied: bool =
                    tx.query_row("select exists(select 1 from sqlite_schema)", [], |row| {
                        row.get(0)
                    })?;
                if occupied {
                    return Err(DbError::UnversionedDatabase);
                }
                tx.execute_batch(BASELINE_SQL)?;
                SCHEMA_BASELINE_VERSION
            }
            found if found < SCHEMA_BASELINE_VERSION => {
                return Err(DbError::UnsupportedSchemaVersion {
                    found,
                    minimum: SCHEMA_BASELINE_VERSION,
                });
            }
            found if found > supported => {
                return Err(DbError::NewerSchemaVersion { found, supported });
            }
            current if current == supported => return Ok(()),
            current => {
                let migration = &migrations[(current - SCHEMA_BASELINE_VERSION) as usize];
                (migration.apply)(&tx)?;
                migration.version
            }
        };
        tx.pragma_update(None, "user_version", next)?;
        tx.commit()?;
        if next == supported {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forward_migrations_are_atomic_and_accept_replays() {
        let mut connection = Connection::open_in_memory().unwrap();
        let failing_migrations = [
            Migration {
                version: 102,
                apply: |tx| {
                    tx.execute_batch("create table if not exists test_migration (id integer)")
                },
            },
            Migration {
                version: 103,
                apply: |tx| {
                    tx.execute_batch("insert into test_migration values (42)")?;
                    tx.execute_batch("insert into missing_table values (0)")
                },
            },
        ];
        assert!(migrate_with(&mut connection, &failing_migrations).is_err());

        let version = |conn: &Connection| {
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
                .unwrap()
        };
        assert_eq!(version(&connection), 102);
        let count = |conn: &Connection| {
            conn.query_row("select count(*) from test_migration", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        };
        assert_eq!(count(&connection), 0);

        let migrations = [
            Migration {
                version: 102,
                apply: failing_migrations[0].apply,
            },
            Migration {
                version: 103,
                apply: |tx| {
                    tx.execute_batch("create index if not exists test_index on test_migration(id)")
                },
            },
        ];
        migrate_with(&mut connection, &migrations).unwrap();
        assert_eq!(version(&connection), 103);
        connection.pragma_update(None, "user_version", 101).unwrap();
        migrate_with(&mut connection, &migrations).unwrap();
        assert_eq!(version(&connection), 103);
    }

    #[test]
    fn migration_102_epoch_rollout_is_replay_safe_and_supports_task_epoch_crud() {
        let mut connection = Connection::open_in_memory().unwrap();
        migrate_with(&mut connection, MIGRATIONS).unwrap();
        let version: u32 = connection
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 104);

        // Rewind to 101 and replay to prove Migrations 102-104 are idempotent.
        connection.pragma_update(None, "user_version", 101).unwrap();
        migrate_with(&mut connection, MIGRATIONS).unwrap();
        let version_after: u32 = connection
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version_after, 104);

        let dir = std::env::temp_dir().join(format!(
            "warmstart_db_m102_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::Db::open(dir.join("test.db")).unwrap();
        let task = db
            .insert_task(&crate::NewTask {
                id: "task-ep1".into(),
                seq: 1,
                title: "Epoch test".into(),
                status: "ready".into(),
                created_by_json: "{}".into(),
                mandate_json: "{}".into(),
                budget_json: "{}".into(),
                created_at: 1000,
                updated_at: 1000,
                project_id: None,
                parent_task_id: None,
                not_before: None,
                deadline: None,
            })
            .unwrap();
        let ep1 = db
            .insert_task_epoch(&crate::NewTaskEpoch {
                id: "ep-1".into(),
                task_id: task.id.clone(),
                epoch_num: 1,
                status: "active".into(),
                trigger: "initial".into(),
                started_at: 1000,
            })
            .unwrap();
        assert_eq!(db.active_task_epoch(&task.id).unwrap(), Some(ep1.clone()));
        assert_eq!(db.list_task_epochs(&task.id).unwrap().len(), 1);
        let mut closed = ep1;
        closed.status = "closed".into();
        closed.ended_at = Some(2000);
        assert!(db.update_task_epoch(&closed).unwrap());
        assert_eq!(db.active_task_epoch(&task.id).unwrap(), None);
        assert_eq!(db.latest_task_epoch(&task.id).unwrap().unwrap().epoch_num, 1);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_103_worker_quota_pacing_is_replay_safe() {
        let mut connection = Connection::open_in_memory().unwrap();
        migrate_with(&mut connection, MIGRATIONS).unwrap();
        assert!(connection
            .query_row(
                "select exists(select 1 from pragma_table_info('workers') where name = 'quota_pacing_json')",
                [],
                |r| r.get::<_, bool>(0),
            )
            .unwrap());

        // Rewind to 102 and replay to prove Migration 103 is idempotent.
        connection.pragma_update(None, "user_version", 102).unwrap();
        migrate_with(&mut connection, MIGRATIONS).unwrap();
        let version_after: u32 = connection
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version_after, 104);

        let dir = std::env::temp_dir().join(format!(
            "warmstart_db_m103_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::Db::open(dir.join("test.db")).unwrap();
        let mut worker = db
            .insert_worker(&crate::NewWorker {
                id: "w-pace".into(),
                adapter_id: "openai-compatible".into(),
                label: "Codex".into(),
                isolation_root: dir.to_string_lossy().into_owned(),
                created_at: 1000,
            })
            .unwrap();
        assert_eq!(worker.quota_pacing_json, None);
        worker.quota_pacing_json = Some(r#"{"mode":"front_loaded"}"#.into());
        assert!(db.update_worker(&worker).unwrap());
        assert_eq!(
            db.get_worker("w-pace").unwrap().unwrap().quota_pacing_json.as_deref(),
            Some(r#"{"mode":"front_loaded"}"#)
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_104_worker_default_efforts_is_replay_safe() {
        let mut connection = Connection::open_in_memory().unwrap();
        migrate_with(&mut connection, MIGRATIONS).unwrap();
        assert!(connection
            .query_row(
                "select exists(select 1 from pragma_table_info('workers') where name = 'default_efforts_json')",
                [],
                |r| r.get::<_, bool>(0),
            )
            .unwrap());

        // Rewind to 103 and replay to prove Migration 104 is idempotent.
        connection.pragma_update(None, "user_version", 103).unwrap();
        migrate_with(&mut connection, MIGRATIONS).unwrap();
        let version_after: u32 = connection
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version_after, 104);

        let dir = std::env::temp_dir().join(format!(
            "warmstart_db_m104_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::Db::open(dir.join("test.db")).unwrap();
        let mut worker = db
            .insert_worker(&crate::NewWorker {
                id: "w-efforts".into(),
                adapter_id: "antigravity-cli".into(),
                label: "Antigravity".into(),
                isolation_root: dir.to_string_lossy().into_owned(),
                created_at: 1000,
            })
            .unwrap();
        assert_eq!(worker.default_efforts_json, None);
        worker.default_efforts_json = Some(r#"{"claude":"medium","gemini":"high"}"#.into());
        assert!(db.update_worker(&worker).unwrap());
        assert_eq!(
            db.get_worker("w-efforts")
                .unwrap()
                .unwrap()
                .default_efforts_json
                .as_deref(),
            Some(r#"{"claude":"medium","gemini":"high"}"#)
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
