//! Integration tests for t1762 (t1755/t1760):
//! 1. Aggregate child (`task_create --aggregate`) + armed `subtask_brief_alarm` end-to-end wakeup:
//!    landing via `MergeBranch` posts a `delegation.brief` ("Final subtask brief"), auto-disables
//!    the alarm, wakes the resting `awaiting_human` parent to `ready`, delivers the brief on warm
//!    resume, and marks it delivered so subsequent resumes do not repeat it.
//! 2. Early-on-settle (1 of 2 delegated pieces) + final `delegation.settled` deduplication:
//!    settling piece 1 fires an early `delegation.brief` and keeps the alarm enabled; settling
//!    piece 2 disables the alarm and defers to `delegation.settled` with zero duplicate brief.
//! 3. Periodic alarm tick + single-fire CAS + `paused_user` invariant.
//! 4. Upgrade/restart recovery for missed settlement (exact live `t1755`/`t1760` DB state).
//! 5. Open-question guard (never bypasses unanswered question) and mid-turn settlement race
//!    (child settles while parent turn is running without live stdin -> parent requeues at turn end).
//! 6. `task.resolve` triggers `on_task_settled` and wakes an armed parent.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::rpc::dispatch_rpc;
use warmstart_daemon::runtime::auto_land::{land_completed_task, AutoLandResult};
use warmstart_daemon::runtime::prompt_dispatch::{build_task_prompt_for_caps, PromptToolCaps};
use warmstart_daemon::runtime::subtask_brief::{
    check_subtask_brief_alarms, get_subtask_brief_alarm, on_subtask_settled_for_brief,
};
use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnOutcome, TurnTracker};
use warmstart_daemon::scheduler_loop::run_tick_once;
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::{NewProject, NewRun, NewSession, NewWorker};
use warmstart_protocol::{RpcId, RpcRequest, RpcResponse};
use warmstart_runner::RunnerEvent;
use warmstart_workflow::lifecycle::{
    append_task_message, create_task, mark_messages_delivered, set_status, StatusExtra,
    TaskCreateInput,
};
use warmstart_workflow::questions::{create_question, NewQuestionInput};
use warmstart_protocol::TaskStatus;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let dir = warmstart_os::canonical_path(base.join(format!("t1762-{tag}-{short_id}")));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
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

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("create git repo dir");
    run_git(dir, &["init", "-b", "main"]);
    run_git(dir, &["config", "user.email", "test@warmstart.local"]);
    run_git(dir, &["config", "user.name", "Warmstart Test"]);
    std::fs::write(dir.join("README.md"), "hello\n").expect("write README");
    run_git(dir, &["add", "README.md"]);
    run_git(dir, &["commit", "-m", "init"]);
}

fn make_branch_commit(repo: &Path, base: &str, branch: &str, file: &str, content: &str, msg: &str) {
    let wt_dir = repo
        .parent()
        .unwrap()
        .join(format!("wt-setup-{}", Uuid::new_v4().simple()));
    run_git(
        repo,
        &[
            "worktree",
            "add",
            "-b",
            branch,
            &wt_dir.to_string_lossy(),
            base,
        ],
    );
    std::fs::write(wt_dir.join(file), content).expect("write file");
    run_git(&wt_dir, &["add", file]);
    run_git(&wt_dir, &["commit", "-m", msg]);
    run_git(repo, &["worktree", "remove", "--force", &wt_dir.to_string_lossy()]);
}

async fn start_test_daemon(tmp: &TempDir) -> RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        token: None,
        version: "0.3.18-t1762".to_string(),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
    })
    .await
    .expect("start daemon")
}

fn call_rpc(daemon: &RunningDaemon, method: &str, params: Value) -> Value {
    let (status, resp) = dispatch_rpc(
        &daemon.rpc_state,
        &RpcRequest {
            id: RpcId::Number(1),
            method: method.to_string(),
            params: Some(params),
        },
    );
    assert_eq!(status, 200, "rpc {method} HTTP {status}");
    match resp {
        RpcResponse::Ok(ok) => ok.result,
        RpcResponse::Err(err) => panic!("rpc {method} failed: {err:?}"),
    }
}

fn seed_worker(daemon: &RunningDaemon, tmp: &TempDir, adapter_id: &str, label: &str) -> warmstart_db::Worker {
    let now = now_ms();
    let id = format!("w-{}", Uuid::new_v4().simple());
    let iso = tmp.0.join(format!("iso-{id}"));
    std::fs::create_dir_all(&iso).unwrap();
    daemon
        .db
        .insert_worker(&NewWorker {
            id: id.clone(),
            adapter_id: adapter_id.to_string(),
            label: label.to_string(),
            isolation_root: iso.to_string_lossy().into_owned(),
            created_at: now,
        })
        .expect("insert worker");
    let mut w = daemon.db.get_worker(&id).unwrap().unwrap();
    w.enabled = false;
    daemon.db.update_worker(&w).unwrap();
    w
}

fn seed_project(daemon: &RunningDaemon, root: &Path, name: &str, config_json: Value) -> warmstart_db::Project {
    let now = now_ms();
    let id = format!("proj-{}", Uuid::new_v4().simple());
    daemon
        .db
        .insert_project(&NewProject {
            id: id.clone(),
            name: name.to_string(),
            root: root.to_string_lossy().into_owned(),
            vcs: "git".to_string(),
            created_at: now,
        })
        .expect("insert project");
    let mut proj = daemon.db.get_project(&id).unwrap().unwrap();
    proj.config_json = config_json.to_string();
    daemon.db.update_project(&proj).expect("update project");
    proj
}

fn seed_open_run(
    daemon: &RunningDaemon,
    task_id: &str,
    worker_id: &str,
    adapter_id: &str,
    cwd: &Path,
    project_id: Option<&str>,
) -> (String, String) {
    let now = now_ms();
    let sid = format!("sess-{}", Uuid::new_v4().simple());
    let rid = format!("run-{}", Uuid::new_v4().simple());
    daemon
        .db
        .insert_session(&NewSession {
            id: sid.clone(),
            worker_id: worker_id.to_string(),
            adapter_id: adapter_id.to_string(),
            transport: "stream".to_string(),
            cwd: cwd.to_string_lossy().into_owned(),
            project_id: project_id.map(ToOwned::to_owned),
            model: Some("test-model".to_string()),
            effort: None,
            state: "live".to_string(),
            started_at: now,
        })
        .expect("insert session");
    daemon
        .db
        .insert_run(&NewRun {
            id: rid.clone(),
            task_id: Some(task_id.to_string()),
            worker_id: worker_id.to_string(),
            session_id: Some(sid.clone()),
            adapter_id: Some(adapter_id.to_string()),
            model: Some("test-model".to_string()),
            project_id: project_id.map(ToOwned::to_owned),
            started_at: now,
        })
        .expect("insert run");
    (sid, rid)
}

fn close_run(daemon: &RunningDaemon, run_id: &str, session_id: &str, outcome: &str) {
    let now = now_ms();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update runs set ended_at = ?, outcome = ? where id = ?",
                (now, outcome, run_id),
            )?;
            tx.execute(
                "update sessions set closed_at = ?, state = 'closed' where id = ?",
                (now, session_id),
            )?;
            Ok(())
        })
        .expect("close run");
}

fn brief_messages(daemon: &RunningDaemon, task_id: &str) -> Vec<(i64, String, Option<String>, Option<i64>)> {
    daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, text, detail, delivered_at
                   from task_messages
                  where task_id = ? and role = 'system' and event = 'delegation.brief'
                  order by id asc",
            )?;
            let mut rows = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ));
            }
            Ok(out)
        })
        .unwrap()
}

fn count_events(daemon: &RunningDaemon, task_id: &str, event: &str) -> i64 {
    daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select count(*) from task_messages where task_id = ? and event = ?",
                (task_id, event),
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

#[tokio::test]
async fn aggregate_child_completion_wakes_armed_parent_and_delivers_brief_once() {
    let tmp = TempDir::new("agg");
    let repo = tmp.0.join("repo");
    init_git_repo(&repo);
    let daemon = start_test_daemon(&tmp).await;
    let worker = seed_worker(&daemon, &tmp, "claude-code", "alpha");
    let project = seed_project(
        &daemon,
        &repo,
        "loomfs-test",
        json!({
            "landing": { "policy": "commit-and-merge", "target": "main" }
        }),
    );

    let parent_branch = "warmstart/t1755-parent";
    run_git(&repo, &["branch", parent_branch, "main"]);

    let parent = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Orchestrate Phase 0A".to_string(),
            project_id: Some(project.id.clone()),
            kind: "conversation".to_string(),
            mandate_json: json!({
                "allowed": ["read", "write", "commit", "spawn_tasks", "land"],
                "maxChildren": 5,
                "maxLineageDepth": 3,
                "projectIds": "creator"
            })
            .to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        now_ms(),
    )
    .expect("create parent");
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update tasks set branch = ? where id = ?",
                (parent_branch, &parent.id),
            )?;
            Ok(())
        })
        .unwrap();
    append_task_message(&daemon.db, &parent.id, "human", "Start Phase 0A.", None, None, None, now_ms())
        .unwrap();
    // Mark opening message delivered so warm_resume tests only the brief.
    let opening_id: i64 = daemon
        .db
        .read(|conn| Ok(conn.query_row("select id from task_messages where task_id = ?", (&parent.id,), |r| r.get(0))?))
        .unwrap();
    mark_messages_delivered(&daemon.db, &[opening_id], now_ms()).unwrap();

    let (parent_sid, parent_rid) =
        seed_open_run(&daemon, &parent.id, &worker.id, "claude-code", &repo, Some(&project.id));

    let child_res = call_rpc(
        &daemon,
        "agent.createTask",
        json!({
            "sessionId": parent_sid,
            "title": "Phase 0A Foundation",
            "aggregate": true,
        }),
    );
    assert_eq!(child_res["ok"], json!(true));
    let child_id = child_res["id"].as_str().unwrap().to_string();

    let alarm_res = call_rpc(
        &daemon,
        "agent.subtaskBriefAlarm",
        json!({
            "sessionId": parent_sid,
            "intervalMinutes": 15,
            "earlyOnSettle": true,
        }),
    );
    assert_eq!(alarm_res["ok"], json!(true));
    assert_eq!(alarm_res["alarm"]["enabled"], json!(true));
    assert_eq!(alarm_res["alarm"]["intervalMinutes"], json!(15));

    // Parent stops to wait for child.
    close_run(&daemon, &parent_rid, &parent_sid, "ended");
    set_status(
        &daemon.db,
        &parent.id,
        TaskStatus::AwaitingHuman,
        StatusExtra::default(),
        now_ms(),
    )
    .unwrap();

    // Child commits on its branch and lands via MergeBranch.
    let child_branch = format!("warmstart/t{}-foundation", child_res["seq"].as_i64().unwrap());
    make_branch_commit(&repo, parent_branch, &child_branch, "Cargo.toml", "[workspace]\n", "scaffold");
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update tasks set status = 'landing_queued', branch = ? where id = ?",
                (&child_branch, &child_id),
            )?;
            Ok(())
        })
        .unwrap();
    let (child_sid, child_rid) =
        seed_open_run(&daemon, &child_id, &worker.id, "claude-code", &repo, Some(&project.id));
    close_run(&daemon, &child_rid, &child_sid, "completed");

    let landed = land_completed_task(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &daemon.rpc_state.check_cache,
        &child_id,
        30_000,
        now_ms(),
    )
    .expect("land aggregate child");
    assert!(matches!(landed, AutoLandResult::Landed { .. }), "expected Landed, got {landed:?}");

    // Parent must be woken to ready with a Final subtask brief and disabled alarm.
    let fresh_parent = daemon.db.get_task(&parent.id).unwrap().unwrap();
    assert_eq!(fresh_parent.status, "ready", "armed parent should wake on aggregate child completion");
    let alarm = get_subtask_brief_alarm(&daemon.db, &parent.id).unwrap().unwrap();
    assert!(!alarm.enabled, "alarm should auto-disable when last subtask settles");
    assert!(alarm.reported_settled_ids.contains(&child_id));

    let briefs = brief_messages(&daemon, &parent.id);
    assert_eq!(briefs.len(), 1, "expected exactly 1 delegation.brief message");
    assert!(briefs[0].1.contains("Final subtask brief"), "headline: {}", briefs[0].1);
    assert!(briefs[0].2.as_deref().unwrap_or("").contains("Phase 0A Foundation"));
    assert!(briefs[0].3.is_none(), "brief should be undelivered until next dispatch");

    // Warm resume prompt includes the delegation.brief.
    let prompt1 = build_task_prompt_for_caps(
        &daemon.rpc_state,
        &fresh_parent,
        Some(&project),
        &repo,
        false,
        true,
        PromptToolCaps::mcp_only(),
    );
    assert!(prompt1.contains("Final subtask brief"), "warm prompt should contain brief: {prompt1}");
    assert!(prompt1.contains("Phase 0A Foundation"));

    // Once marked delivered (as dispatch_task_run does), subsequent warm resume does not repeat it.
    mark_messages_delivered(&daemon.db, &[briefs[0].0], now_ms()).unwrap();
    let prompt2 = build_task_prompt_for_caps(
        &daemon.rpc_state,
        &fresh_parent,
        Some(&project),
        &repo,
        false,
        true,
        PromptToolCaps::mcp_only(),
    );
    assert!(!prompt2.contains("Final subtask brief"), "delivered brief should not repeat: {prompt2}");

    daemon.shutdown().await;
}

#[tokio::test]
async fn early_settle_brief_and_final_delegation_settled_do_not_double_wake() {
    let tmp = TempDir::new("early");
    let repo = tmp.0.join("repo");
    init_git_repo(&repo);
    let daemon = start_test_daemon(&tmp).await;
    let worker = seed_worker(&daemon, &tmp, "claude-code", "alpha");
    let project = seed_project(&daemon, &repo, "proj", json!({ "landing": { "policy": "commit-and-merge", "target": "main" } }));

    let parent_branch = "warmstart/t1-parent";
    run_git(&repo, &["branch", parent_branch, "main"]);

    let parent = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Parent".to_string(),
            project_id: Some(project.id.clone()),
            kind: "conversation".to_string(),
            mandate_json: json!({
                "allowed": ["read", "write", "commit", "spawn_tasks", "land"],
                "maxChildren": 5,
                "maxLineageDepth": 3,
                "projectIds": "creator"
            })
            .to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        now_ms(),
    )
    .unwrap();
    daemon
        .db
        .write(|tx| {
            tx.execute("update tasks set branch = ? where id = ?", (parent_branch, &parent.id))?;
            Ok(())
        })
        .unwrap();
    let (parent_sid, parent_rid) =
        seed_open_run(&daemon, &parent.id, &worker.id, "claude-code", &repo, Some(&project.id));

    // Request delegation token and split 2 pieces.
    let ds = call_rpc(&daemon, "agent.delegationStatus", json!({ "sessionId": parent_sid }));
    let tok = ds["token"].as_str().unwrap().to_string();
    let split = call_rpc(
        &daemon,
        "agent.split",
        json!({
            "sessionId": parent_sid,
            "token": tok,
            "watchMode": "progressive",
            "intervalMinutes": 30,
            "pieces": [
                { "title": "Piece one", "instruction": "Build one" },
                { "title": "Piece two", "instruction": "Build two" }
            ]
        }),
    );
    assert_eq!(split["ok"], json!(true), "split failed: {split}");
    let p1 = split["childIds"][0].as_str().unwrap().to_string();
    let p2 = split["childIds"][1].as_str().unwrap().to_string();

    let detail_armed = call_rpc(&daemon, "task.get", json!({ "id": parent.id }));
    assert_eq!(detail_armed["task"]["status"], "waiting_workers");
    assert_eq!(detail_armed["subtaskBriefAlarm"]["enabled"], true);
    assert_eq!(
        detail_armed["subtaskBriefAlarm"]["watchMode"],
        "progressive"
    );
    assert_eq!(detail_armed["subtaskBriefAlarm"]["intervalMinutes"], 30);

    close_run(&daemon, &parent_rid, &parent_sid, "ended");

    // Piece 1 completes -> early brief fires and wakes parent; alarm stays enabled.
    call_rpc(&daemon, "task.update", json!({ "id": p1, "status": "completed" }));
    assert_eq!(daemon.db.get_task(&parent.id).unwrap().unwrap().status, "ready");
    assert_eq!(count_events(&daemon, &parent.id, "delegation.brief"), 1);
    assert!(brief_messages(&daemon, &parent.id)[0].1.contains("Early subtask brief"));
    assert_eq!(count_events(&daemon, &parent.id, "delegation.settled"), 0);
    assert!(get_subtask_brief_alarm(&daemon.db, &parent.id).unwrap().unwrap().enabled);

    // Parent rests again.
    set_status(
        &daemon.db,
        &parent.id,
        TaskStatus::WaitingWorkers,
        StatusExtra::default(),
        now_ms(),
    )
    .unwrap();

    // Piece 2 completes -> alarm auto-disables and defers to delegation.settled (no duplicate brief).
    call_rpc(&daemon, "task.update", json!({ "id": p2, "status": "completed" }));
    assert_eq!(daemon.db.get_task(&parent.id).unwrap().unwrap().status, "ready");
    assert_eq!(count_events(&daemon, &parent.id, "delegation.brief"), 1);
    assert_eq!(count_events(&daemon, &parent.id, "delegation.settled"), 1);
    assert!(!get_subtask_brief_alarm(&daemon.db, &parent.id).unwrap().unwrap().enabled);

    let detail_settled = call_rpc(&daemon, "task.get", json!({ "id": parent.id }));
    assert_eq!(detail_settled["subtaskBriefAlarm"]["enabled"], json!(false));

    daemon.shutdown().await;
}

#[tokio::test]
async fn periodic_alarm_cas_and_paused_user_invariant() {
    let tmp = TempDir::new("periodic");
    let daemon = start_test_daemon(&tmp).await;
    let worker = seed_worker(&daemon, &tmp, "claude-code", "alpha");

    let parent = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Coordinator".to_string(),
            kind: "conversation".to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        now_ms(),
    )
    .unwrap();
    let child = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Long running child".to_string(),
            parent_task_id: Some(parent.id.clone()),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        now_ms(),
    )
    .unwrap();
    let (sid, rid) = seed_open_run(&daemon, &parent.id, &worker.id, "claude-code", &tmp.0, None);
    let t0 = now_ms();
    warmstart_daemon::runtime::subtask_brief::set_subtask_brief_alarm(
        &daemon.db,
        &parent.id,
        warmstart_daemon::runtime::subtask_brief::SetSubtaskBriefAlarmOptions {
            enabled: Some(true),
            interval_minutes: Some(10),
            early_on_settle: Some(true),
        },
        t0,
    )
    .unwrap();
    close_run(&daemon, &rid, &sid, "ended");
    set_status(&daemon.db, &parent.id, TaskStatus::AwaitingHuman, StatusExtra::default(), t0).unwrap();

    // Before due -> 0 fired.
    assert_eq!(check_subtask_brief_alarms(&daemon.rpc_state, t0 + 9 * 60_000), 0);
    assert_eq!(daemon.db.get_task(&parent.id).unwrap().unwrap().status, "awaiting_human");

    // At due -> 1 fired, wakes parent, advances next_brief_at; repeat at same ts -> 0.
    let due_at = t0 + 10 * 60_000;
    assert_eq!(check_subtask_brief_alarms(&daemon.rpc_state, due_at), 1);
    assert_eq!(check_subtask_brief_alarms(&daemon.rpc_state, due_at), 0);
    assert_eq!(daemon.db.get_task(&parent.id).unwrap().unwrap().status, "ready");
    assert_eq!(count_events(&daemon, &parent.id, "delegation.brief"), 1);
    let alarm = get_subtask_brief_alarm(&daemon.db, &parent.id).unwrap().unwrap();
    assert_eq!(alarm.next_brief_at, due_at + 10 * 60_000);

    // paused_user parent must never be woken by periodic tick OR child settlement.
    set_status(&daemon.db, &parent.id, TaskStatus::PausedUser, StatusExtra::default(), due_at).unwrap();
    let due_at_2 = due_at + 10 * 60_000;
    assert_eq!(check_subtask_brief_alarms(&daemon.rpc_state, due_at_2), 0);
    let alarm2 = get_subtask_brief_alarm(&daemon.db, &parent.id).unwrap().unwrap();
    assert_eq!(alarm2.next_brief_at, due_at_2 + 10 * 60_000, "clock advances so tick never hot-loops");
    assert_eq!(daemon.db.get_task(&parent.id).unwrap().unwrap().status, "paused_user");

    set_status(&daemon.db, &child.id, TaskStatus::Completed, StatusExtra::default(), due_at_2 + 1000).unwrap();
    assert!(!on_subtask_settled_for_brief(&daemon.rpc_state, &child.id, due_at_2 + 1000));
    assert_eq!(daemon.db.get_task(&parent.id).unwrap().unwrap().status, "paused_user");
    assert_eq!(count_events(&daemon, &parent.id, "delegation.brief"), 1);

    daemon.shutdown().await;
}

#[tokio::test]
async fn scheduler_tick_recovers_missed_child_settlement_like_t1755() {
    let tmp = TempDir::new("recover");
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();

    let parent = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "t1755-like parent".to_string(),
            kind: "conversation".to_string(),
            status: Some(TaskStatus::AwaitingHuman),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let child = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "t1760-like child".to_string(),
            parent_task_id: Some(parent.id.clone()),
            status: Some(TaskStatus::Completed),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    // Simulate pre-upgrade DB state: alarm enabled with empty reported_settled_json while child already completed.
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into delegation_brief_alarms
                    (task_id, enabled, interval_minutes, early_on_settle, last_brief_at,
                     next_brief_at, reported_settled_json, created_at, updated_at)
                 values (?, 1, 15, 1, null, ?, '[]', ?, ?)",
                (&parent.id, now + 15 * 60_000, now, now),
            )?;
            Ok(())
        })
        .unwrap();

    run_tick_once(&daemon.rpc_state).expect("tick 1");
    assert_eq!(daemon.db.get_task(&parent.id).unwrap().unwrap().status, "ready");
    assert_eq!(count_events(&daemon, &parent.id, "delegation.brief"), 1);
    let alarm = get_subtask_brief_alarm(&daemon.db, &parent.id).unwrap().unwrap();
    assert!(!alarm.enabled);
    assert!(alarm.reported_settled_ids.contains(&child.id));

    // Second tick must not double-fire.
    run_tick_once(&daemon.rpc_state).expect("tick 2");
    assert_eq!(count_events(&daemon, &parent.id, "delegation.brief"), 1);

    daemon.shutdown().await;
}

#[tokio::test]
async fn open_question_guard_and_midturn_settlement_requeue() {
    let tmp = TempDir::new("guards");
    let daemon = start_test_daemon(&tmp).await;
    let worker = seed_worker(&daemon, &tmp, "claude-code", "alpha");
    let now = now_ms();

    // Case A: awaiting_human parent with an unanswered question must stay awaiting_human.
    let q_parent = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Parent asking human".to_string(),
            kind: "conversation".to_string(),
            status: Some(TaskStatus::AwaitingHuman),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let q_child = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Child under question parent".to_string(),
            parent_task_id: Some(q_parent.id.clone()),
            status: Some(TaskStatus::Ready),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    warmstart_daemon::runtime::subtask_brief::set_subtask_brief_alarm(
        &daemon.db,
        &q_parent.id,
        warmstart_daemon::runtime::subtask_brief::SetSubtaskBriefAlarmOptions {
            enabled: Some(true),
            interval_minutes: Some(15),
            early_on_settle: Some(true),
        },
        now,
    )
    .unwrap();
    let (q_sid, _) = seed_open_run(&daemon, &q_parent.id, &worker.id, "claude-code", &tmp.0, None);
    create_question(
        &daemon.db,
        NewQuestionInput {
            id: None,
            session_id: q_sid,
            run_id: None,
            task_id: Some(q_parent.id.clone()),
            project_id: None,
            origin: "agent".to_string(),
            kind: "question".to_string(),
            question: "Which approach?".to_string(),
            header: None,
            options_json: None,
            wait_ms: None,
            action_json: None,
        },
        now,
    )
    .unwrap();

    call_rpc(&daemon, "task.resolve", json!({ "id": q_child.id, "note": "done" }));
    assert_eq!(count_events(&daemon, &q_parent.id, "delegation.brief"), 1);
    assert!(!get_subtask_brief_alarm(&daemon.db, &q_parent.id).unwrap().unwrap().enabled);
    assert_eq!(
        daemon.db.get_task(&q_parent.id).unwrap().unwrap().status,
        "awaiting_human",
        "must not bypass unanswered human question"
    );

    // Case B: mid-turn settlement race while parent is running with no live stdin.
    let m_parent = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Running parent".to_string(),
            kind: "conversation".to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let m_child = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Fast child".to_string(),
            parent_task_id: Some(m_parent.id.clone()),
            status: Some(TaskStatus::Ready),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    warmstart_daemon::runtime::subtask_brief::set_subtask_brief_alarm(
        &daemon.db,
        &m_parent.id,
        warmstart_daemon::runtime::subtask_brief::SetSubtaskBriefAlarmOptions {
            enabled: Some(true),
            interval_minutes: Some(15),
            early_on_settle: Some(true),
        },
        now,
    )
    .unwrap();
    let (m_sid, _m_rid) = seed_open_run(&daemon, &m_parent.id, &worker.id, "claude-code", &tmp.0, None);

    // Child resolves via task.resolve while parent is still mid-turn (no writable live session).
    call_rpc(&daemon, "task.resolve", json!({ "id": m_child.id, "note": "fast finish" }));
    assert_eq!(count_events(&daemon, &m_parent.id, "delegation.brief"), 1);
    assert_eq!(daemon.db.get_task(&m_parent.id).unwrap().unwrap().status, "running");
    assert!(brief_messages(&daemon, &m_parent.id)[0].3.is_none());

    // When parent's turn ends, it must requeue to ready instead of parking at awaiting_human.
    let mut turns = TurnTracker::new();
    let outcome = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: m_sid,
            event: json!({
                "kind": "result",
                "text": "Stopping to wait for fast child.",
                "isError": false,
            }),
        },
        now_ms(),
    );
    assert!(matches!(outcome, TurnOutcome::Requeued { .. }), "expected Requeued, got {outcome:?}");
    assert_eq!(daemon.db.get_task(&m_parent.id).unwrap().unwrap().status, "ready");

    daemon.shutdown().await;
}

#[tokio::test]
async fn batch_watch_timers_and_stalls_wake_once_without_intermediate_settlement() {
    let tmp = TempDir::new("batch");
    let daemon = start_test_daemon(&tmp).await;
    let worker = seed_worker(&daemon, &tmp, "claude-code", "batch-worker");
    let now = now_ms();
    let parent = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Batch parent".to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let child = |title: &str| {
        create_task(
            &daemon.db,
            TaskCreateInput {
                title: title.to_string(),
                parent_task_id: Some(parent.id.clone()),
                status: Some(TaskStatus::Ready),
                ..Default::default()
            },
            now,
        )
        .unwrap()
    };
    let first = child("Fast subtask");
    let quiet = child("Quiet subtask");
    let (sid, _) = seed_open_run(&daemon, &parent.id, &worker.id, "claude-code", &tmp.0, None);
    let wait = call_rpc(
        &daemon,
        "agent.waitWorkers",
        json!({
            "sessionId": sid, "watchMode": "batch", "intervalMinutes": 20,
        }),
    );
    assert_eq!(wait["status"], "waiting_workers");
    let alarm = get_subtask_brief_alarm(&daemon.db, &parent.id)
        .unwrap()
        .unwrap();
    let mut turns = TurnTracker::new();
    let result = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sid,
            event: json!({ "kind": "result", "text": "Waiting for both subtasks." }),
        },
        alarm.updated_at + 1,
    );
    assert_eq!(
        result,
        TurnOutcome::Parked {
            task_id: parent.id.clone(),
            status: "waiting_workers".to_string(),
        }
    );
    call_rpc(
        &daemon,
        "task.resolve",
        json!({ "id": first.id, "note": "done" }),
    );
    assert_eq!(count_events(&daemon, &parent.id, "delegation.brief"), 0);
    assert_eq!(
        daemon.db.get_task(&parent.id).unwrap().unwrap().status,
        "waiting_workers"
    );

    assert_eq!(
        check_subtask_brief_alarms(&daemon.rpc_state, alarm.next_brief_at),
        1
    );
    assert_eq!(
        daemon.db.get_task(&parent.id).unwrap().unwrap().status,
        "ready"
    );
    assert_eq!(
        check_subtask_brief_alarms(&daemon.rpc_state, alarm.next_brief_at),
        0
    );

    // Disable periodic updates on a subsequent turn. The inactivity alarm still applies.
    let (sid, _) = seed_open_run(&daemon, &parent.id, &worker.id, "claude-code", &tmp.0, None);
    let wait = call_rpc(
        &daemon,
        "agent.waitWorkers",
        json!({ "sessionId": sid, "intervalMinutes": 0 }),
    );
    assert_eq!(wait["status"], "waiting_workers");
    let detail = call_rpc(&daemon, "task.get", json!({ "id": parent.id }));
    assert!(detail["subtaskBriefAlarm"]["nextBriefAt"].is_null());
    assert_eq!(detail["subtaskBriefAlarm"]["watchMode"], "batch");
    let end = call_rpc(&daemon, "agent.turnComplete", json!({ "sessionId": sid }));
    assert_eq!(end["status"], "waiting_workers");

    let stall = quiet.updated_at + 60 * 60_000;
    assert_eq!(check_subtask_brief_alarms(&daemon.rpc_state, stall - 1), 0);
    assert_eq!(check_subtask_brief_alarms(&daemon.rpc_state, stall), 1);
    assert_eq!(
        check_subtask_brief_alarms(&daemon.rpc_state, stall + 1000),
        0
    );
    assert!(brief_messages(&daemon, &parent.id)[1]
        .1
        .contains("Possible subtask stall"));

    call_rpc(
        &daemon,
        "task.resolve",
        json!({ "id": quiet.id, "note": "done" }),
    );
    assert_eq!(count_events(&daemon, &parent.id, "delegation.brief"), 3);
    assert!(
        !get_subtask_brief_alarm(&daemon.db, &parent.id)
            .unwrap()
            .unwrap()
            .enabled
    );
    daemon.shutdown().await;
}
