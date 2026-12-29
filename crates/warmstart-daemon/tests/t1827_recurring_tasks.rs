//! Integration tests for t1827: Recurring tasks (CRUD, scheduler firing,
//! overlap/missed/maxRuns policies, worker-tier agent.* RPCs & mandate scoping).

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::rpc::dispatch_rpc;
use warmstart_daemon::scheduler_loop::run_tick_once;
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::{NewProject, NewRun, NewSession, NewWorker};
use warmstart_protocol::{RpcId, RpcRequest, RpcResponse};
use warmstart_runner::is_agent_method;
use warmstart_workflow::lifecycle::{create_task, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let dir = warmstart_os::canonical_path(base.join(format!("t1827-{tag}-{short_id}")));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo_costmodels_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels")
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

async fn start_test_daemon(tmp: &TempDir) -> RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        token: None,
        version: "0.3.18-t1827".to_string(),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
    })
    .await
    .expect("start daemon")
}

fn call_ok(daemon: &RunningDaemon, method: &str, params: Value) -> Value {
    let req = RpcRequest {
        id: RpcId::Number(1),
        method: method.to_string(),
        params: Some(params),
    };
    let (status, resp) = dispatch_rpc(&daemon.rpc_state, &req);
    assert_eq!(status, 200, "method {method} returned HTTP {status}");
    match resp {
        RpcResponse::Ok(ok) => ok.result,
        RpcResponse::Err(err) => panic!("method {method} failed: {}", err.error.message),
    }
}

fn call_err(daemon: &RunningDaemon, method: &str, params: Value) -> String {
    let req = RpcRequest {
        id: RpcId::Number(1),
        method: method.to_string(),
        params: Some(params),
    };
    let (_status, resp) = dispatch_rpc(&daemon.rpc_state, &req);
    match resp {
        RpcResponse::Ok(ok) => panic!("expected {method} to fail, got: {}", ok.result),
        RpcResponse::Err(err) => err.error.message,
    }
}

fn seed_project_and_session(daemon: &RunningDaemon, root: &Path, name: &str, mandate_json: &str) -> (String, String, String) {
    let now = now_ms();
    let project_id = format!("proj-{}", Uuid::new_v4().simple());
    fs::create_dir_all(root).unwrap();
    daemon
        .rpc_state
        .db
        .insert_project(&NewProject {
            id: project_id.clone(),
            name: name.to_string(),
            root: root.to_string_lossy().to_string(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .unwrap();

    let worker_id = format!("wrk-{}", Uuid::new_v4().simple());
    daemon
        .rpc_state
        .db
        .insert_worker(&NewWorker {
            id: worker_id.clone(),
            label: "TestWorker".to_string(),
            adapter_id: "claude-code".to_string(),
            isolation_root: root.to_string_lossy().to_string(),
            created_at: now,
        })
        .unwrap();

    let session_id = format!("sess-{}", Uuid::new_v4().simple());
    daemon
        .rpc_state
        .db
        .insert_session(&NewSession {
            id: session_id.clone(),
            worker_id: worker_id.clone(),
            adapter_id: "claude-code".to_string(),
            transport: "stream".to_string(),
            cwd: root.to_string_lossy().to_string(),
            state: "live".to_string(),
            started_at: now,
            project_id: Some(project_id.clone()),
            model: None,
            effort: None,
        })
        .unwrap();

    let task = create_task(
        &daemon.rpc_state.db,
        TaskCreateInput {
            title: "Parent task".to_string(),
            project_id: Some(project_id.clone()),
            mandate_json: mandate_json.to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();

    let run_id = format!("run-{}", Uuid::new_v4().simple());
    daemon
        .rpc_state
        .db
        .insert_run(&NewRun {
            id: run_id,
            worker_id,
            started_at: now,
            task_id: Some(task.id.clone()),
            project_id: Some(project_id.clone()),
            session_id: Some(session_id.clone()),
            adapter_id: Some("claude-code".to_string()),
            model: None,
        })
        .unwrap();

    (project_id, session_id, task.id)
}

#[tokio::test]
async fn recurring_crud_scheduler_firing_and_policies() {
    let tmp = TempDir::new("crud");
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let project_id = format!("proj-{}", Uuid::new_v4().simple());
    let root = tmp.0.join("repo");
    fs::create_dir_all(&root).unwrap();
    daemon
        .rpc_state
        .db
        .insert_project(&NewProject {
            id: project_id.clone(),
            name: "Demo".to_string(),
            root: root.to_string_lossy().to_string(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .unwrap();

    // Create daily, weekly, monthly, interval, and cron schedules.
    let daily = call_ok(
        &daemon,
        "recurring.create",
        json!({
            "title": "Daily check",
            "prompt": "Run daily health check",
            "projectId": project_id,
            "schedule": "daily 09:00",
            "timezone": "UTC",
            "overlapPolicy": "skip_if_active",
            "maxRuns": 2
        }),
    );
    let rec_id = daily["id"].as_str().unwrap().to_string();
    assert_eq!(daily["seq"].as_i64(), Some(1));
    assert_eq!(daily["scheduleLabel"].as_str(), Some("Daily at 09:00 UTC"));
    assert!(daily["nextRunAt"].as_i64().unwrap() > now);

    let weekly = call_ok(
        &daemon,
        "recurring.create",
        json!({
            "title": "Weekly audit",
            "projectId": project_id,
            "schedule": { "kind": "weekly", "days": ["mon", "fri"], "time": "10:30" },
        }),
    );
    assert_eq!(weekly["seq"].as_i64(), Some(2));
    assert_eq!(weekly["scheduleLabel"].as_str(), Some("Weekly Mon, Fri at 10:30"));

    // Lookup by r<seq>.
    let fetched = call_ok(&daemon, "recurring.get", json!({ "id": "r1" }));
    assert_eq!(fetched["id"].as_str(), Some(rec_id.as_str()));

    // Force r1 due in the past and run tick twice -> spawns EXACTLY 1 task!
    let past_due = now - 60_000;
    daemon
        .rpc_state
        .db
        .write(|tx| {
            tx.execute(
                "update recurring_tasks set next_run_at = ? where id = ?",
                (past_due, &rec_id),
            )?;
            Ok(())
        })
        .unwrap();

    let _ = run_tick_once(&daemon.rpc_state).unwrap();
    let _ = run_tick_once(&daemon.rpc_state).unwrap();

    let after_first = call_ok(&daemon, "recurring.get", json!({ "id": rec_id }));
    assert_eq!(after_first["runCount"].as_i64(), Some(1));
    assert_eq!(after_first["lastStatus"].as_str(), Some("spawned"));
    assert!(after_first["enabled"].as_bool() == Some(true));
    let spawned_task_id = after_first["lastTaskId"].as_str().unwrap().to_string();
    let spawned_task = daemon.rpc_state.db.get_task(&spawned_task_id).unwrap().unwrap();
    assert_eq!(spawned_task.recurring_task_id.as_deref(), Some(rec_id.as_str()));

    // Overlap policy skip_if_active: force due again while spawned task is still ready -> skipped!
    daemon
        .rpc_state
        .db
        .write(|tx| {
            tx.execute(
                "update recurring_tasks set next_run_at = ? where id = ?",
                (now - 30_000, &rec_id),
            )?;
            Ok(())
        })
        .unwrap();
    let _ = run_tick_once(&daemon.rpc_state).unwrap();
    let after_skip = call_ok(&daemon, "recurring.get", json!({ "id": rec_id }));
    assert_eq!(after_skip["runCount"].as_i64(), Some(1));
    assert_eq!(after_skip["lastStatus"].as_str(), Some("skipped_active"));

    // Mark spawned task completed, force due again -> spawns run #2 and auto-disables at maxRuns=2!
    daemon
        .rpc_state
        .db
        .write(|tx| {
            tx.execute(
                "update tasks set status = 'completed' where id = ?",
                [&spawned_task_id],
            )?;
            tx.execute(
                "update recurring_tasks set next_run_at = ? where id = ?",
                (now - 10_000, &rec_id),
            )?;
            Ok(())
        })
        .unwrap();
    let _ = run_tick_once(&daemon.rpc_state).unwrap();
    let after_second = call_ok(&daemon, "recurring.get", json!({ "id": rec_id }));
    assert_eq!(after_second["runCount"].as_i64(), Some(2));
    assert_eq!(after_second["enabled"].as_bool(), Some(false));
    assert!(after_second["nextRunAt"].is_null());

    // Pause, resume, runNow, and delete.
    let paused = call_ok(&daemon, "recurring.pause", json!({ "id": "r2" }));
    assert_eq!(paused["enabled"].as_bool(), Some(false));
    let resumed = call_ok(&daemon, "recurring.resume", json!({ "id": "r2" }));
    assert_eq!(resumed["enabled"].as_bool(), Some(true));
    assert!(resumed["nextRunAt"].as_i64().unwrap() > now);

    let manual = call_ok(&daemon, "recurring.runNow", json!({ "id": "r2" }));
    assert_eq!(manual["recurring"]["runCount"].as_i64(), Some(1));
    assert!(manual["task"]["id"].as_str().is_some());

    call_ok(&daemon, "recurring.delete", json!({ "id": "r2" }));
    assert!(call_ok(&daemon, "recurring.get", json!({ "id": "r2" })).is_null());

    // Reject invalid schedule strings.
    let msg = call_err(
        &daemon,
        "recurring.create",
        json!({ "title": "Bad", "schedule": "every 0m" }),
    );
    assert!(msg.contains("at least 1 minute"), "unexpected error: {msg}");

    daemon.shutdown().await;
}

#[tokio::test]
async fn agent_recurring_rpcs_enforce_mandate_and_never_allow_delete() {
    assert!(is_agent_method("agent.recurringList"));
    assert!(is_agent_method("agent.recurringCreate"));
    assert!(is_agent_method("agent.recurringUpdate"));
    assert!(!is_agent_method("recurring.delete"));
    assert!(!is_agent_method("agent.recurringDelete"));

    let tmp = TempDir::new("agent");
    let daemon = start_test_daemon(&tmp).await;
    let (proj_a, sess_id, _task_id) = seed_project_and_session(
        &daemon,
        &tmp.0.join("proj-a"),
        "Alpha",
        &json!({ "allowed": ["read", "write"], "projectIds": [] }).to_string(),
    );
    let now = now_ms();
    let proj_b = format!("proj-{}", Uuid::new_v4().simple());
    fs::create_dir_all(tmp.0.join("proj-b")).unwrap();
    daemon
        .rpc_state
        .db
        .insert_project(&NewProject {
            id: proj_b.clone(),
            name: "Beta".to_string(),
            root: tmp.0.join("proj-b").to_string_lossy().to_string(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .unwrap();

    // Agent creates recurring task in its own project.
    let created = call_ok(
        &daemon,
        "agent.recurringCreate",
        json!({
            "sessionId": sess_id,
            "title": "Nightly deps check",
            "prompt": "Check outdated packages",
            "schedule": "weekdays 09:00",
        }),
    );
    assert_eq!(created["ok"].as_bool(), Some(true), "got: {created}");
    assert_eq!(created["projectId"].as_str(), Some(proj_a.as_str()));
    let rec_seq = format!("r{}", created["seq"].as_i64().unwrap());

    // Agent lists recurring tasks.
    let listed = call_ok(&daemon, "agent.recurringList", json!({ "sessionId": sess_id }));
    assert_eq!(listed["ok"].as_bool(), Some(true));
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);

    // Agent pauses and updates schedule.
    let updated = call_ok(
        &daemon,
        "agent.recurringUpdate",
        json!({
            "sessionId": sess_id,
            "id": rec_seq,
            "schedule": "every 6h",
            "enabled": false,
        }),
    );
    assert_eq!(updated["ok"].as_bool(), Some(true));
    assert_eq!(updated["enabled"].as_bool(), Some(false));
    assert_eq!(updated["scheduleLabel"].as_str(), Some("Every 6h"));

    // Cross-project create refused by mandate.projectIds.
    let refused = call_ok(
        &daemon,
        "agent.recurringCreate",
        json!({
            "sessionId": sess_id,
            "title": "Unauthorized beta check",
            "project": "Beta",
            "schedule": "daily 09:00",
        }),
    );
    assert_eq!(refused["ok"].as_bool(), Some(false));
    assert!(
        refused["reason"].as_str().unwrap_or("").contains("mandate.projectIds"),
        "unexpected refusal: {refused}"
    );

    // Invalid missed_policy returns structured refusal.
    let bad = call_ok(
        &daemon,
        "agent.recurringCreate",
        json!({
            "sessionId": sess_id,
            "title": "Bad policy",
            "schedule": "daily 09:00",
            "missedPolicy": "boom",
        }),
    );
    assert_eq!(bad["ok"].as_bool(), Some(false));

    daemon.shutdown().await;
}
