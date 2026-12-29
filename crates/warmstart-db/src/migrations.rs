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

fn migrate_106_worker_watches(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    if !has_column(tx, "delegation_brief_alarms", "worker_watch")? {
        tx.execute_batch("alter table delegation_brief_alarms add column worker_watch integer not null default 0;")?;
    }
    if !has_column(tx, "delegation_brief_alarms", "stalled_children_json")? {
        tx.execute_batch("alter table delegation_brief_alarms add column stalled_children_json text not null default '{}';")?;
    }
    Ok(())
}

fn migrate_107_runs_completed_tokens_index(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "create index if not exists runs_completed_tokens
            on runs(input_tokens, output_tokens)
            where outcome = 'completed' and (input_tokens + output_tokens) > 0;",
    )
}

fn migrate_108_recurring_tasks(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "create table if not exists recurring_tasks (
            id               text primary key,
            seq              integer not null unique,
            title            text not null,
            prompt           text not null,
            project_id       text references projects(id) on delete set null,
            kind             text not null default 'work',
            priority         text not null default 'P2',
            finish_policy    text not null default 'inherit',
            workspace_mode   text not null default 'inherit',
            constraints_json text not null default '{}',
            mandate_json     text not null default '{}',
            budget_json      text not null default '{}',
            schedule_json    text not null,
            timezone         text not null default 'local',
            enabled          integer not null default 1,
            overlap_policy   text not null default 'allow',
            missed_policy    text not null default 'run_once',
            next_run_at      integer,
            last_run_at      integer,
            last_task_id     text references tasks(id) on delete set null,
            last_status      text,
            last_note        text,
            run_count        integer not null default 0,
            max_runs         integer,
            created_by_json  text not null default '{\"kind\":\"human\"}',
            created_at       integer not null,
            updated_at       integer not null,
            deleted_at       integer
        );
        create index if not exists recurring_tasks_due
            on recurring_tasks(enabled, next_run_at)
            where deleted_at is null and enabled = 1 and next_run_at is not null;
        create index if not exists recurring_tasks_project
            on recurring_tasks(project_id)
            where deleted_at is null;",
    )?;
    if !has_column(tx, "tasks", "recurring_task_id")? {
        tx.execute_batch(
            "alter table tasks add column recurring_task_id text references recurring_tasks(id) on delete set null;",
        )?;
    }
    tx.execute_batch(
        "create index if not exists tasks_recurring
            on tasks(recurring_task_id)
            where recurring_task_id is not null;",
    )
}

fn migrate_105_backfill_opening_prompts(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "update task_messages set role = 'human' where role = 'user';

        insert into task_messages (task_id, role, text, run_id, ts, delivered_at, event, detail, queued, sort_order)
        select
            t.id,
            case when json_extract(t.created_by_json, '$.kind') = 'controller' then 'controller' else 'human' end,
            trim(t.title),
            null,
            t.created_at,
            case
                when exists (select 1 from runs r where r.task_id = t.id)
                  or t.status in ('completed', 'cancelled', 'failed')
                then t.created_at
                else null
            end,
            null,
            null,
            0,
            0
        from tasks t
        where length(trim(t.title)) > 0
          and not exists (
              select 1 from task_messages m
               where m.task_id = t.id
                 and m.run_id is null
                 and m.role in ('human', 'agent', 'controller')
                 and (m.sort_order = 0 or m.ts <= t.created_at + 5000 or trim(m.text) = trim(t.title))
          );",
    )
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
    Migration {
        version: 105,
        apply: migrate_105_backfill_opening_prompts,
    },
    Migration {
        version: 106,
        apply: migrate_106_worker_watches,
    },
    Migration {
        version: 107,
        apply: migrate_107_runs_completed_tokens_index,
    },
    Migration {
        version: 108,
        apply: migrate_108_recurring_tasks,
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
        assert_eq!(version, 108);

        // Rewind to 101 and replay to prove Migrations 102-107 are idempotent.
        connection.pragma_update(None, "user_version", 101).unwrap();
        migrate_with(&mut connection, MIGRATIONS).unwrap();
        let version_after: u32 = connection
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version_after, 108);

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
        assert_eq!(version_after, 108);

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
        assert_eq!(version_after, 108);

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

    #[test]
    fn migration_105_backfill_opening_prompts_is_replay_safe() {
        let mut conn = Connection::open_in_memory().unwrap();
        // Build schema up to 104 first so we can seed realistic pre-105 rows.
        migrate_with(&mut conn, &MIGRATIONS[..3]).unwrap();
        let v_before: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v_before, 104);

        conn.execute(
            "insert into workers (id, adapter_id, label, isolation_root, created_at)
             values ('w1', 'claude-code', 'Claude', '/tmp/w1', 1000)",
            [],
        )
        .unwrap();

        // 1. t1754 shape: active conversation missing opening prompt, has an existing run,
        //    later system:cancelled message, and later human follow-up.
        conn.execute(
            "insert into tasks (id, seq, title, status, kind, created_by_json, mandate_json, budget_json, created_at, updated_at)
             values ('t-1754', 1754, 'Check 2026 state return forms', 'awaiting_human', 'conversation',
                     '{\"kind\":\"human\"}', '{}', '{}', 10000, 50000)",
            [],
        )
        .unwrap();
        conn.execute(
            "insert into runs (id, worker_id, task_id, kind, started_at, ended_at)
             values ('r-1754', 'w1', 't-1754', 'work', 11000, 20000)",
            [],
        )
        .unwrap();
        conn.execute(
            "insert into task_messages (task_id, role, text, run_id, ts, delivered_at, event, queued, sort_order)
             values ('t-1754', 'system', 'Task paused', null, 40000, null, 'cancelled', 0, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "insert into task_messages (task_id, role, text, run_id, ts, delivered_at, event, queued, sort_order)
             values ('t-1754', 'human', 'Resume', null, 41000, 42000, null, 0, 2)",
            [],
        )
        .unwrap();

        // 2. Unrun ready task missing opening prompt -> backfilled with delivered_at NULL.
        conn.execute(
            "insert into tasks (id, seq, title, status, kind, created_by_json, mandate_json, budget_json, created_at, updated_at)
             values ('t-ready', 1755, 'Unrun task prompt', 'ready', 'work',
                     '{\"kind\":\"human\"}', '{}', '{}', 20000, 20000)",
            [],
        )
        .unwrap();

        // 3. Task whose opening message has role = 'user' -> normalized to 'human', no duplicate.
        conn.execute(
            "insert into tasks (id, seq, title, status, kind, created_by_json, mandate_json, budget_json, created_at, updated_at)
             values ('t-user', 1756, 'Reclaim loose end', 'completed', 'work',
                     '{\"kind\":\"human\"}', '{}', '{}', 30000, 35000)",
            [],
        )
        .unwrap();
        conn.execute(
            "insert into task_messages (task_id, role, text, run_id, ts, delivered_at, event, queued, sort_order)
             values ('t-user', 'user', 'Loose end reclaimed for review', null, 30000, null, null, 0, 1)",
            [],
        )
        .unwrap();

        // 4. Healthy task whose opening prompt exists even though title was renamed -> untouched.
        conn.execute(
            "insert into tasks (id, seq, title, status, kind, created_by_json, mandate_json, budget_json, created_at, updated_at)
             values ('t-renamed', 1757, 'Short renamed title', 'ready', 'work',
                     '{\"kind\":\"human\"}', '{}', '{}', 40000, 45000)",
            [],
        )
        .unwrap();
        conn.execute(
            "insert into task_messages (task_id, role, text, run_id, ts, delivered_at, event, queued, sort_order)
             values ('t-renamed', 'human', 'Original long opening prompt text', null, 40050, null, null, 0, 1)",
            [],
        )
        .unwrap();

        // Run Migration 105+.
        migrate_with(&mut conn, MIGRATIONS).unwrap();
        let v_after: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v_after, 108);

        // Verify t-1754 backfilled at sort_order = 0 with ts = delivered_at = created_at.
        let t1754_msgs: Vec<(String, String, i64, Option<i64>, i64)> = {
            let mut stmt = conn
                .prepare(
                    "select role, text, ts, delivered_at, coalesce(sort_order, id)
                       from task_messages
                      where task_id = 't-1754'
                      order by coalesce(sort_order, id) asc, id asc",
                )
                .unwrap();
            stmt.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        assert_eq!(t1754_msgs.len(), 3);
        assert_eq!(
            t1754_msgs[0],
            (
                "human".to_string(),
                "Check 2026 state return forms".to_string(),
                10000,
                Some(10000),
                0
            )
        );
        assert_eq!(t1754_msgs[1].1, "Task paused");
        assert_eq!(t1754_msgs[2].1, "Resume");

        // Verify unrun task backfilled with delivered_at = NULL.
        let t_ready_row: (String, String, i64, Option<i64>, i64) = conn
            .query_row(
                "select role, text, ts, delivered_at, coalesce(sort_order, id)
                   from task_messages
                  where task_id = 't-ready'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            t_ready_row,
            ("human".to_string(), "Unrun task prompt".to_string(), 20000, None, 0)
        );

        // Verify role='user' normalized to 'human' with no duplicate.
        let t_user_msgs: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare("select role, text from task_messages where task_id = 't-user' order by id")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(
            t_user_msgs,
            vec![("human".to_string(), "Loose end reclaimed for review".to_string())]
        );

        // Verify renamed healthy task untouched with no duplicate.
        let t_renamed_msgs: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare("select role, text from task_messages where task_id = 't-renamed' order by id")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(
            t_renamed_msgs,
            vec![("human".to_string(), "Original long opening prompt text".to_string())]
        );

        // Rewind to 104 and replay to prove Migration 105 is idempotent.
        let count_before: i64 = conn
            .query_row("select count(*) from task_messages", [], |r| r.get(0))
            .unwrap();
        conn.pragma_update(None, "user_version", 104).unwrap();
        migrate_with(&mut conn, MIGRATIONS).unwrap();
        let count_after: i64 = conn
            .query_row("select count(*) from task_messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count_after, count_before);
    }

    #[test]
    fn migration_107_runs_completed_tokens_index_covers_median_query() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate_with(&mut conn, MIGRATIONS).unwrap();
        let plan: String = conn
            .query_row(
                "explain query plan
                 select input_tokens + output_tokens from runs
                  where outcome = 'completed' and (input_tokens + output_tokens) > 0",
                [],
                |r| r.get(3),
            )
            .unwrap();
        assert!(
            plan.contains("runs_completed_tokens") && plan.contains("COVERING"),
            "expected covering index plan, got: {plan}"
        );
        // Rewind to 106 and replay to prove Migration 107 is idempotent.
        conn.pragma_update(None, "user_version", 106).unwrap();
        migrate_with(&mut conn, MIGRATIONS).unwrap();
        let v: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, 108);
    }

    #[test]
    fn migration_108_recurring_tasks_is_replay_safe() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate_with(&mut conn, MIGRATIONS).unwrap();
        let has_table: bool = conn
            .query_row(
                "select exists(select 1 from sqlite_schema where type = 'table' and name = 'recurring_tasks')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(has_table);
        let has_col: bool = conn
            .query_row(
                "select exists(select 1 from pragma_table_info('tasks') where name = 'recurring_task_id')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(has_col);

        conn.pragma_update(None, "user_version", 107).unwrap();
        migrate_with(&mut conn, MIGRATIONS).unwrap();
        let v: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, 108);
    }
}
