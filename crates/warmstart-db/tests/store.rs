mod common;

use common::TestDir;
use rusqlite::{Connection, ErrorCode};
use serde_json::{json, Value};
use warmstart_db::{
    Db, DbError, NewProject, NewRun, NewSession, NewTask, NewWorker, SCHEMA_BASELINE_VERSION,
};
use warmstart_protocol::{QuotaSnapshot, QuotaSource, QuotaWindow};

#[test]
fn creates_and_reopens_baseline_in_wal() {
    let dir = TestDir::new();
    let file = dir.path().join("test.db");
    let db = Db::open(&file).unwrap();
    db.read(|conn| {
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
            SCHEMA_BASELINE_VERSION + 2
        );
        let objects = |kind| {
            conn.query_row(
                "select count(*) from sqlite_schema where type = ? and name not like 'sqlite_%'",
                [kind],
                |r| r.get::<_, i64>(0),
            )
        };
        assert_eq!(objects("table")?, 41);
        assert_eq!(objects("index")?, 43);
        assert_eq!(
            conn.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))?,
            "wal"
        );
        assert!(conn.is_readonly(rusqlite::DatabaseName::Main)?);
        let write = conn.execute("delete from settings", []).unwrap_err();
        assert_eq!(write.sqlite_error_code(), Some(ErrorCode::ReadOnly));
        assert_connection_pragmas(conn)
    })
    .unwrap();
    db.write(|tx| assert_connection_pragmas(tx)).unwrap();
    db.put_setting("retained", &true, 1).unwrap();

    // In-place schema reuse also permits opening a v101 file created before WAL was enabled.
    drop(db);
    {
        let old = Connection::open(&file).unwrap();
        let mode: String = old
            .query_row("pragma journal_mode = delete", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
    }
    let reopened = Db::open(&file).unwrap();
    assert_eq!(
        reopened.get_setting::<bool>("retained").unwrap(),
        Some((true, 1))
    );
}

fn assert_connection_pragmas(conn: &Connection) -> Result<(), DbError> {
    for (pragma, expected) in [
        ("foreign_keys", 1),
        ("synchronous", 1),
        ("busy_timeout", 5000),
    ] {
        assert_eq!(
            conn.pragma_query_value(None, pragma, |r| r.get::<_, i64>(0))?,
            expected,
            "{pragma}"
        );
    }
    Ok(())
}

#[test]
fn refuses_older_newer_and_nonempty_unversioned_files() {
    let dir = TestDir::new();
    for version in [0, 50, 104] {
        let file = dir.path().join(format!("v{version}.db"));
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch("create table evidence (id integer); insert into evidence values (42);")
            .unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
        drop(conn);

        let error = Db::open(&file).err().unwrap();
        match version {
            0 => assert!(matches!(error, DbError::UnversionedDatabase)),
            50 => {
                assert!(matches!(
                    error,
                    DbError::UnsupportedSchemaVersion {
                        found: 50,
                        minimum: 101
                    }
                ));
                assert!(error
                    .to_string()
                    .contains("upgrade via Warmstart v0.3.18 first"));
            }
            104 => assert!(matches!(
                error,
                DbError::NewerSchemaVersion {
                    found: 104,
                    supported: 103
                }
            )),
            _ => unreachable!(),
        }

        let conn = Connection::open(&file).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            version
        );
        assert_eq!(
            conn.query_row("select id from evidence", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            42
        );
        assert_eq!(
            conn.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
                .unwrap(),
            "delete"
        );
    }
}

fn new_worker(id: &str, isolation_root: String) -> NewWorker {
    NewWorker {
        id: id.into(),
        adapter_id: "codex".into(),
        label: id.into(),
        isolation_root,
        created_at: 1,
    }
}

#[test]
fn repoints_descendants_of_both_legacy_roots_and_preserves_other_paths() {
    let dir = TestDir::new();
    let db = Db::open(dir.path().join("test.db")).unwrap();
    let old = dir.path().join("agentyard");
    let older = dir.path().join("old_%");
    let current = dir.path().join("warmstart");
    let profiles = [
        ("old", old.join("workers").join("one")),
        ("older", older.join("two")),
        ("custom", dir.path().join("agentyard-custom").join("three")),
        ("wildcard", dir.path().join("old_ab").join("four")),
        ("current", current.join("five")),
        ("root", old.clone()),
    ];
    for (id, path) in &profiles {
        db.insert_worker(&new_worker(id, path.to_str().unwrap().into()))
            .unwrap();
    }
    let legacy = [old, older, current.clone()];
    assert_eq!(db.repoint_isolation_roots(&current, &[]).unwrap(), 0);
    assert_eq!(db.repoint_isolation_roots(&current, &legacy).unwrap(), 2);
    assert_eq!(db.repoint_isolation_roots(&current, &legacy).unwrap(), 0);
    for (id, path) in profiles {
        let expected = match id {
            "old" => current.join("workers").join("one"),
            "older" => current.join("two"),
            _ => path,
        };
        assert_eq!(
            db.get_worker(id).unwrap().unwrap().isolation_root,
            expected.to_str().unwrap()
        );
    }
}

#[test]
fn typed_rows_round_trip_with_defaults_and_foreign_keys() {
    let dir = TestDir::new();
    let db = Db::open(dir.path().join("test.db")).unwrap();
    let mut project = db
        .insert_project(&NewProject {
            id: "p".into(),
            name: "Project".into(),
            root: "/project".into(),
            vcs: "git".into(),
            created_at: 1,
        })
        .unwrap();
    assert_eq!(project.config_json, "{}");

    let mut worker = db
        .insert_worker(&new_worker("w", "/worker".into()))
        .unwrap();
    assert!(worker.enabled);
    let mut session = db
        .insert_session(&NewSession {
            id: "s".into(),
            worker_id: worker.id.clone(),
            adapter_id: worker.adapter_id.clone(),
            transport: "pty".into(),
            cwd: project.root.clone(),
            state: "idle".into(),
            started_at: 2,
            project_id: Some(project.id.clone()),
            model: None,
            effort: None,
        })
        .unwrap();
    assert_eq!(session.purpose, "work");

    let mut new_task = NewTask {
        id: "t".into(),
        seq: 1,
        title: "Task".into(),
        status: "ready".into(),
        created_by_json: "{}".into(),
        mandate_json: "{}".into(),
        budget_json: "{}".into(),
        created_at: 1,
        updated_at: 1,
        project_id: Some("missing".into()),
        parent_task_id: None,
        not_before: None,
        deadline: None,
    };
    let error = db.insert_task(&new_task).unwrap_err();
    assert!(
        matches!(error, DbError::Sqlite(err) if err.sqlite_error_code() == Some(ErrorCode::ConstraintViolation))
    );
    new_task.project_id = Some(project.id.clone());
    let mut task = db.insert_task(&new_task).unwrap();
    assert_eq!(task.finish_policy, "inherit");

    let mut run = db
        .insert_run(&NewRun {
            id: "r".into(),
            task_id: Some(task.id.clone()),
            project_id: Some(project.id.clone()),
            session_id: Some(session.id.clone()),
            worker_id: worker.id.clone(),
            started_at: 3,
            adapter_id: Some(worker.adapter_id.clone()),
            model: None,
        })
        .unwrap();
    assert_eq!(run.input_tokens, 0);
    assert!(run.ended_at.is_none());

    project.deleted_at = Some(5);
    worker.orchestrator_presets_json = Some("[]".into());
    worker.quota_pacing_json = Some(r#"{"mode":"front_loaded"}"#.into());
    session.vendor_session_id = Some("native-id".into());
    task.status = "completed".into();
    task.title_summary = Some("Summary".into());
    run.outcome = Some("completed".into());
    run.input_tokens = 430;
    assert!(db.update_project(&project).unwrap());
    assert!(db.update_worker(&worker).unwrap());
    assert!(db.update_session(&session).unwrap());
    assert!(db.update_task(&task).unwrap());
    assert!(db.update_run(&run).unwrap());
    assert_eq!(db.get_project("p").unwrap(), Some(project));
    assert_eq!(db.get_worker("w").unwrap(), Some(worker));
    assert_eq!(db.get_session("s").unwrap(), Some(session));
    assert_eq!(db.get_task("t").unwrap(), Some(task));
    assert_eq!(db.get_run("r").unwrap(), Some(run));
    assert!(db.get_task("missing").unwrap().is_none());
}

#[test]
fn settings_and_quota_round_trip_and_upsert() {
    let dir = TestDir::new();
    let db = Db::open(dir.path().join("test.db")).unwrap();
    db.put_setting("policy", &true, 1).unwrap();
    assert_eq!(db.get_setting::<bool>("policy").unwrap(), Some((true, 1)));
    let policy = json!({"mode": "confirm"});
    db.put_setting("policy", &policy, 2).unwrap();
    assert_eq!(
        db.get_setting::<Value>("policy").unwrap(),
        Some((policy, 2))
    );
    assert!(db.delete_setting("policy").unwrap());
    assert!(db.get_setting::<Value>("policy").unwrap().is_none());
    assert!(!db.delete_setting("policy").unwrap());

    db.insert_worker(&new_worker("w", "/worker".into()))
        .unwrap();
    let mut sample = QuotaSnapshot {
        worker_id: "w".into(),
        windows: Vec::new(),
        sampled_at: 1,
        source: QuotaSource::Cli,
        error: Some("no reading".into()),
        vendor_silent: Some(true),
    };
    db.put_quota_snapshot(&sample).unwrap();
    assert_eq!(db.latest_quota_snapshot("w").unwrap(), Some(sample.clone()));

    sample.error = None;
    sample.vendor_silent = None;
    sample.windows = vec![
        QuotaWindow {
            id: "short".into(),
            label: "5h".into(),
            percent: 4.0,
            resets_at: Some(100),
            group: Some("pool".into()),
            duration_ms: None,
        },
        QuotaWindow {
            id: "long".into(),
            label: "Weekly".into(),
            percent: 2.0,
            resets_at: Some(200),
            group: None,
            duration_ms: None,
        },
    ];
    db.put_quota_snapshot(&sample).unwrap();
    assert_eq!(db.quota_snapshot("w", 1).unwrap(), Some(sample.clone()));
    sample.windows[0].percent = 6.0;
    sample.windows.pop();
    db.put_quota_snapshot(&sample).unwrap();
    assert_eq!(db.quota_snapshot("w", 1).unwrap(), Some(sample.clone()));
    sample.sampled_at = 2;
    db.put_quota_snapshot(&sample).unwrap();
    assert_eq!(db.latest_quota_snapshot("w").unwrap(), Some(sample));
    assert!(db.quota_snapshot("w", 9).unwrap().is_none());
    let count = db
        .read(|conn| {
            Ok(
                conn.query_row("select count(*) from quota_samples", [], |row| {
                    row.get::<_, i64>(0)
                })?,
            )
        })
        .unwrap();
    assert_eq!(count, 2);
}
