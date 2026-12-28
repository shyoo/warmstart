//! Regression tests for t1719:
//! - Startup reconciliation of orphaned sessions, resource claims, tasks, runs, consults, and reviews.
//! - Clean shutdown awaiting live session teardown and marking sessions `closed` in SQLite.
//! - Runtime orphaned-run watchdog parking `running` tasks whose open run has no live session.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::sync::{broadcast, watch};
use warmstart_adapters::{AdapterRegistry, StreamDecoder, StreamEvent};
use warmstart_cost::CostModelCatalog;
use warmstart_daemon::rpc::active_time::RESTART_REAP_NOTE;
use warmstart_daemon::runtime::watchdogs::{run_watchdogs_with_sampler, WatchdogState};
use warmstart_daemon::runtime::RuntimeTracker;
use warmstart_daemon::{start_daemon, DaemonConfig, RpcState, TimingMetrics};
use warmstart_db::{Db, NewRun, NewWorker};
use warmstart_protocol::TaskStatus;
use warmstart_runner::{OutputFraming, SessionRegistry, StreamSpawnSpec};
use warmstart_workflow::lifecycle::{append_task_message, create_task, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-t1719-{prefix}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct QuietDecoder;

impl StreamDecoder for QuietDecoder {
    fn decode(&mut self, _: &Map<String, Value>) -> Vec<StreamEvent> {
        Vec::new()
    }
}

fn seed_worker(db: &Db, data_dir: &std::path::Path, id: &str) {
    db.insert_worker(&NewWorker {
        id: id.into(),
        adapter_id: "antigravity-cli".into(),
        label: "Antigravity".into(),
        isolation_root: data_dir.to_string_lossy().into_owned(),
        created_at: 1,
    })
    .unwrap();
}

fn seed_task(db: &Db, id: &str, status: TaskStatus) {
    create_task(
        db,
        TaskCreateInput {
            id: Some(id.into()),
            title: id.into(),
            status: Some(status),
            ..TaskCreateInput::default()
        },
        1,
    )
    .unwrap();
}

fn seed_session(db: &Db, id: &str, worker_id: &str, state: &str, pid: Option<i64>) {
    db.write(|tx| {
        tx.execute(
            "insert into sessions (id, worker_id, adapter_id, transport, cwd, state, pid, started_at)
             values (?, ?, 'antigravity-cli', 'stream', '.', ?, ?, 1)",
            (id, worker_id, state, pid),
        )?;
        Ok(())
    })
    .unwrap();
}

fn seed_open_run(db: &Db, run_id: &str, task_id: Option<&str>, worker_id: &str, session_id: Option<&str>) {
    db.insert_run(&NewRun {
        id: run_id.into(),
        worker_id: worker_id.into(),
        started_at: 1,
        task_id: task_id.map(ToOwned::to_owned),
        project_id: None,
        session_id: session_id.map(ToOwned::to_owned),
        adapter_id: Some("antigravity-cli".into()),
        model: None,
    })
    .unwrap();
}

fn seed_claim(db: &Db, claim_id: &str, resource_id: &str, holder: &str) {
    db.write(|tx| {
        tx.execute(
            "insert or ignore into resources (id, project_id, kind, label, capacity)
             values (?, null, 'workspace', 'test pool', 1)",
            (resource_id,),
        )?;
        tx.execute(
            "insert into resource_claims (id, resource_id, member, holder, amount, acquired_at)
             values (?, ?, 'ws1', ?, 1, 1)",
            (claim_id, resource_id, holder),
        )?;
        Ok(())
    })
    .unwrap();
}

#[tokio::test]
async fn startup_reconciles_orphaned_sessions_runs_tasks_consults_and_reviews() {
    let tmp = TempDir::new("startup-reconcile");
    let db_path = tmp.0.join("warmstart.db");
    let mcp_dir = tmp.0.join("mcp");
    std::fs::create_dir_all(&mcp_dir).unwrap();
    let mcp_file = mcp_dir.join("sess-running.json");
    std::fs::write(&mcp_file, "{}").unwrap();

    // Seed pre-crash database state before starting the daemon.
    {
        let db = Db::open(&db_path).unwrap();
        seed_worker(&db, &tmp.0, "w1");

        // 1. running task + open run + live session (dead pid) + open claim + MCP config
        seed_task(&db, "task-running", TaskStatus::Running);
        seed_session(&db, "sess-running", "w1", "live", Some(999_999_999));
        seed_open_run(&db, "run-running", Some("task-running"), "w1", Some("sess-running"));
        seed_claim(&db, "claim-running", "res-ws", "sess-running");

        // 2. assigned task + open run + starting session
        seed_task(&db, "task-assigned", TaskStatus::Assigned);
        seed_session(&db, "sess-assigned", "w1", "starting", None);
        seed_open_run(&db, "run-assigned", Some("task-assigned"), "w1", Some("sess-assigned"));

        // 3. cancelling task + open run
        seed_task(&db, "task-cancelling", TaskStatus::Cancelling);
        seed_open_run(&db, "run-cancelling", Some("task-cancelling"), "w1", None);

        // 4. paused_user task with leftover open run (t658 shape)
        seed_task(&db, "task-paused", TaskStatus::PausedUser);
        seed_open_run(&db, "run-paused", Some("task-paused"), "w1", None);

        // 5. completed task with leftover open run
        seed_task(&db, "task-completed", TaskStatus::Completed);
        seed_open_run(&db, "run-completed", Some("task-completed"), "w1", None);

        // 6. landing_queued task with undelivered human follow-up
        seed_task(&db, "task-queued", TaskStatus::LandingQueued);
        append_task_message(&db, "task-queued", "human", "please land after fix", None, None, None, 2).unwrap();

        // 7. pending consult with non-null session_id
        db.write(|tx| {
            tx.execute(
                "insert into consults (id, kind, subject_id, status, question, worker_id, session_id, created_at, started_at)
                 values ('consult-1', 'triage', 'task-running', 'pending', 'q', 'w1', 'sess-running', 1, 2)",
                (),
            )?;
            Ok(())
        })
        .unwrap();

        // 8. pending quality_review with open review run
        seed_open_run(&db, "run-review", Some("task-completed"), "w1", None);
        db.write(|tx| {
            tx.execute(
                "insert into quality_reviews (
                    id, task_id, run_id, reviewer_worker_id, reviewer_adapter,
                    subject_adapter, status, rubric_version, created_at
                ) values (
                    'rev-1', 'task-completed', 'run-review', 'w1', 'claude-code',
                    'antigravity-cli', 'pending', 'v1', 1
                )",
                (),
            )?;
            Ok(())
        })
        .unwrap();
    }

    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        ..DaemonConfig::default()
    })
    .await
    .expect("start daemon");

    // Tasks
    let t_run = daemon.db.get_task("task-running").unwrap().unwrap();
    assert_eq!(t_run.status, "awaiting_human");
    assert_eq!(t_run.assignee.as_deref(), Some("human"));
    assert!(t_run.hold_reason.as_deref().unwrap_or("").contains("restarted"));

    let t_assigned = daemon.db.get_task("task-assigned").unwrap().unwrap();
    assert_eq!(t_assigned.status, "awaiting_human");
    assert_eq!(t_assigned.assignee.as_deref(), Some("human"));

    let t_cancel = daemon.db.get_task("task-cancelling").unwrap().unwrap();
    assert_eq!(t_cancel.status, "paused_user");

    let t_queued = daemon.db.get_task("task-queued").unwrap().unwrap();
    assert_eq!(t_queued.status, "ready");

    // Runs closed with expected outcome and note
    let run_row = |id: &str| -> (Option<i64>, Option<String>, Option<String>) {
        daemon
            .db
            .read(|conn| {
                Ok(conn.query_row(
                    "select ended_at, outcome, note from runs where id = ?",
                    (id,),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .unwrap()
    };
    for id in ["run-running", "run-assigned", "run-cancelling", "run-paused"] {
        let (ended, outcome, note) = run_row(id);
        assert!(ended.is_some(), "{id} should be closed");
        assert_eq!(outcome.as_deref(), Some("terminated"), "{id} outcome");
        assert_eq!(note.as_deref(), Some(RESTART_REAP_NOTE), "{id} note");
    }
    let (done_ended, done_outcome, done_note) = run_row("run-completed");
    assert!(done_ended.is_some());
    assert_eq!(done_outcome.as_deref(), Some("completed"));
    assert_eq!(done_note.as_deref(), Some(RESTART_REAP_NOTE));

    let (rev_ended, rev_outcome, _) = run_row("run-review");
    assert!(rev_ended.is_some());
    assert_eq!(rev_outcome.as_deref(), Some("terminated"));

    // Sessions abandoned and MCP config removed
    for sid in ["sess-running", "sess-assigned"] {
        let (state, closed_at): (String, Option<i64>) = daemon
            .db
            .read(|conn| {
                Ok(conn.query_row(
                    "select state, closed_at from sessions where id = ?",
                    (sid,),
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(state, "abandoned", "{sid} state");
        assert!(closed_at.is_some(), "{sid} closed_at");
    }
    assert!(!mcp_file.exists(), "orphaned MCP config should be deleted");

    // Claim released
    let claim_released: Option<i64> = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select released_at from resource_claims where id = 'claim-running'",
                (),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(claim_released.is_some(), "stale claim should be released");

    // Consult requeued
    let (c_sid, c_wid, c_started): (Option<String>, Option<String>, Option<i64>) = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select session_id, worker_id, started_at from consults where id = 'consult-1'",
                (),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .unwrap();
    assert!(c_sid.is_none());
    assert!(c_wid.is_none());
    assert!(c_started.is_none());

    // Review failed
    let (rev_status, rev_completed): (String, Option<i64>) = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select status, completed_at from quality_reviews where id = 'rev-1'",
                (),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(rev_status, "failed");
    assert!(rev_completed.is_some());

    daemon.shutdown().await;
}

#[tokio::test]
async fn clean_shutdown_closes_live_sessions_and_marks_db_closed() {
    let tmp = TempDir::new("clean-shutdown");
    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        ..DaemonConfig::default()
    })
    .await
    .expect("start daemon");

    seed_worker(&daemon.db, &tmp.0, "w1");
    let node_bin = warmstart_os::which("node").expect("node on PATH");
    let sid = daemon
        .rpc_state
        .sessions
        .spawn_stream(StreamSpawnSpec {
            session_id: Some("sess-shutdown".into()),
            worker_id: "w1".into(),
            adapter_id: "antigravity-cli".into(),
            command: node_bin,
            args: vec!["-e".into(), "setInterval(() => {}, 1000)".into()],
            cwd: tmp.0.clone(),
            env_overrides: BTreeMap::new(),
            task_id: None,
            run_id: None,
            output_framing: OutputFraming::Message,
            decoder: Box::new(QuietDecoder),
            agent_url: None,
        })
        .expect("spawn stream session");

    let pid = daemon.rpc_state.sessions.get(&sid).unwrap().pid;
    seed_session(&daemon.db, &sid, "w1", "live", pid.map(i64::from));

    daemon.shutdown().await;

    let db = Db::open(tmp.0.join("warmstart.db")).unwrap();
    let (state, closed_at): (String, Option<i64>) = db
        .read(|conn| {
            Ok(conn.query_row(
                "select state, closed_at from sessions where id = ?",
                (&sid,),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(state, "closed");
    assert!(closed_at.is_some());

    if let Some(p) = pid {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while warmstart_os::is_pid_alive(p) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !warmstart_os::is_pid_alive(p),
            "spawned session pid {p} should exit during clean shutdown"
        );
    }
}

#[test]
fn watchdog_parks_running_task_with_orphaned_open_run_and_skips_landing() {
    let tmp = TempDir::new("watchdog-orphaned");
    let db = Arc::new(Db::open(tmp.0.join("warmstart.db")).unwrap());
    let (events_tx, mut events_rx) = broadcast::channel(16);
    let (shutdown_tx, _) = watch::channel(false);
    let state = RpcState::new(
        db,
        Arc::new(CostModelCatalog::new()),
        Arc::new(AdapterRegistry::builtin()),
        Arc::new(SessionRegistry::default()),
        Arc::new(TimingMetrics::new(16, 16)),
        events_tx,
        "watchdog-test".into(),
        0,
        shutdown_tx,
        tmp.0.clone(),
    );

    seed_worker(&state.db, &tmp.0, "w1");
    seed_task(&state.db, "task-orphan", TaskStatus::Running);
    seed_session(&state.db, "sess-orphan", "w1", "live", Some(999_999_999));
    seed_open_run(&state.db, "run-orphan", Some("task-orphan"), "w1", Some("sess-orphan"));
    seed_claim(&state.db, "claim-orphan", "res-orphan", "sess-orphan");

    let tracker = RuntimeTracker::new();
    tracker.try_acquire_trunk("proj-1", "task-orphan").unwrap();
    let mut wd = WatchdogState::with_runless_after_ms(100);

    // Exempt while landing, even past the grace period.
    tracker.mark_landing("task-orphan");
    for now in [0, 150] {
        let report = run_watchdogs_with_sampler(&state, &tracker, &mut wd, now, |_| {
            panic!("no live session in registry")
        });
        assert!(report.parked_orphaned_run_tasks.is_empty());
        assert_eq!(state.db.get_task("task-orphan").unwrap().unwrap().status, "running");
    }

    // Once landing clears, a fresh grace period begins.
    tracker.clear_landing("task-orphan");
    assert!(run_watchdogs_with_sampler(&state, &tracker, &mut wd, 200, |_| {
        panic!("no live session in registry")
    })
    .parked_orphaned_run_tasks
    .is_empty());
    assert!(run_watchdogs_with_sampler(&state, &tracker, &mut wd, 299, |_| {
        panic!("no live session in registry")
    })
    .parked_orphaned_run_tasks
    .is_empty());

    // At grace expiry: park task, close run, abandon session, release claim & trunk, broadcast.
    let report = run_watchdogs_with_sampler(&state, &tracker, &mut wd, 300, |_| {
        panic!("no live session in registry")
    });
    assert_eq!(report.parked_orphaned_run_tasks, ["task-orphan"]);

    let task = state.db.get_task("task-orphan").unwrap().unwrap();
    assert_eq!(task.status, "awaiting_human");
    assert_eq!(task.assignee.as_deref(), Some("human"));
    assert!(task.hold_reason.as_deref().unwrap_or("").contains("orphaned run"));

    let (ended, outcome): (Option<i64>, Option<String>) = state
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select ended_at, outcome from runs where id = 'run-orphan'",
                (),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(ended, Some(300));
    assert_eq!(outcome.as_deref(), Some("terminated"));

    let sess_state: String = state
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select state from sessions where id = 'sess-orphan'",
                (),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(sess_state, "abandoned");

    let claim_released: Option<i64> = state
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select released_at from resource_claims where id = 'claim-orphan'",
                (),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(claim_released, Some(300));
    assert_eq!(tracker.trunk_holder("proj-1"), None);

    let msg_count: i64 = state
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select count(*) from task_messages where task_id = 'task-orphan' and role = 'system'",
                (),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(msg_count, 1);

    let ev: Value = serde_json::from_str(&events_rx.try_recv().unwrap()).unwrap();
    assert_eq!(ev["type"], "task.changed");
    assert_eq!(ev["task"]["id"], "task-orphan");
    assert_eq!(ev["task"]["status"], "awaiting_human");
}
