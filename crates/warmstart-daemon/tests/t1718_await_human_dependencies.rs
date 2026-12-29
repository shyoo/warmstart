//! Integration tests for task t1718:
//! Dependent tasks must NOT start when their prerequisite is `awaiting_human` (or reopened out of
//! `completed`); they only unblock when the prerequisite is fully completed.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;
use warmstart_adapters::AdapterRegistry;
use warmstart_cost::CostModelCatalog;
use warmstart_daemon::performance::TimingMetrics;
use warmstart_daemon::rpc::dispatch_rpc;
use warmstart_daemon::runtime::auto_land::{
    land_completed_task, spawn_land_completed_task, CheckPassCache,
};
use warmstart_daemon::runtime::prompt_dispatch::{dispatch_planned_task, DispatchOptions};
use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnOutcome, TurnTracker};
use warmstart_daemon::scheduler_loop::run_tick_once;
use warmstart_daemon::RpcState;
use warmstart_db::{Db, NewProject, NewWorker};
use warmstart_protocol::{RpcId, RpcRequest, TaskStatus};
use warmstart_runner::{AgentTokenStore, RunnerEvent, SessionRegistry};
use warmstart_vcs::git;
use warmstart_workflow::lifecycle::{
    add_dependency, create_task, set_status, DependencyRequirement, StatusExtra, TaskCreateInput,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-t1718-{tag}-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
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

struct TestEnv {
    tmp: TempDir,
    state: RpcState,
    events_rx: broadcast::Receiver<Arc<str>>,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        let tmp = TempDir::new(tag);
        let db = Arc::new(Db::open(tmp.0.join("warmstart.db")).expect("open db"));
        let cost_models = Arc::new(CostModelCatalog::default());
        let adapters = Arc::new(AdapterRegistry::builtin());
        let tokens = Arc::new(AgentTokenStore::new());
        let sessions = Arc::new(SessionRegistry::new(tokens, Some(Arc::clone(&db))));
        let timings = Arc::new(TimingMetrics::default());
        let (events_tx, events_rx) = broadcast::channel(256);
        let (shutdown_tx, _) = watch::channel(false);
        let state = RpcState::new(
            db,
            cost_models,
            adapters,
            sessions,
            timings,
            events_tx,
            "0.3.18-t1718".to_string(),
            1_000,
            shutdown_tx,
            tmp.0.clone(),
        );
        Self {
            tmp,
            state,
            events_rx,
        }
    }

    fn call(&self, method: &str, params: Option<Value>) -> Value {
        let req = RpcRequest {
            id: RpcId::Number(1),
            method: method.to_string(),
            params,
        };
        let (status, resp) = dispatch_rpc(&self.state, &req);
        let body = serde_json::to_value(&resp).expect("serialize RpcResponse");
        assert!(
            status == 200 && body.get("error").is_none(),
            "{method} failed (HTTP {status}): {body}"
        );
        body.get("result").cloned().unwrap_or(Value::Null)
    }

    fn drain_events(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(raw) = self.events_rx.try_recv() {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                out.push(v);
            }
        }
        out
    }

    fn init_repo(&self, name: &str, finish_policy: &str) -> (PathBuf, String) {
        let repo = self.tmp.0.join(name);
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        git(&repo, &["init", "-b", "main"]).expect("git init");
        git(&repo, &["config", "user.name", "Test"]).expect("git user.name");
        git(&repo, &["config", "user.email", "test@example.com"]).expect("git user.email");
        std::fs::write(repo.join("README.md"), "base\n").expect("write readme");
        git(&repo, &["add", "README.md"]).expect("git add");
        git(&repo, &["commit", "-m", "init"]).expect("git commit");

        let proj_id = format!("proj-{}", Uuid::new_v4().simple());
        let mut project = self
            .state
            .db
            .insert_project(&NewProject {
                id: proj_id.clone(),
                name: name.to_string(),
                root: repo.to_string_lossy().into_owned(),
                vcs: "git".to_string(),
                created_at: 1_000,
            })
            .expect("insert project");
        project.config_json = json!({
            "schema_version": 1,
            "landing": { "finish": finish_policy, "target": "main" },
            "check": [],
        })
        .to_string();
        self.state.db.update_project(&project).expect("update project");
        (repo, proj_id)
    }

    fn seed_worker(&self, id: &str, adapter_id: &str) {
        self.state
            .db
            .insert_worker(&NewWorker {
                id: id.to_string(),
                adapter_id: adapter_id.to_string(),
                label: id.to_string(),
                isolation_root: self.tmp.0.join(id).to_string_lossy().into_owned(),
                created_at: 1_000,
            })
            .expect("insert worker");
        // Keep disabled so scheduler ticks never attempt to spawn a real CLI binary on the host.
        self.state
            .db
            .write(|tx| {
                tx.execute("update workers set enabled = 0 where id = ?", (id,))?;
                Ok(())
            })
            .expect("disable worker");
    }

    fn seed_running_session_and_run(
        &self,
        task_id: &str,
        project_id: &str,
        worker_id: &str,
        session_id: &str,
        run_id: &str,
        repo: &Path,
    ) {
        let now = 2_000i64;
        self.state
            .db
            .write(|tx| {
                tx.execute(
                    "insert into sessions (id, worker_id, adapter_id, transport, project_id, cwd, state, started_at)
                     values (?, ?, 'antigravity-cli', 'stream', ?, ?, 'live', ?)",
                    (
                        session_id,
                        worker_id,
                        project_id,
                        repo.to_string_lossy().as_ref(),
                        now,
                    ),
                )?;
                tx.execute(
                    "insert into runs (id, task_id, project_id, session_id, worker_id, started_at, adapter_id)
                     values (?, ?, ?, ?, ?, ?, 'antigravity-cli')",
                    (run_id, task_id, project_id, session_id, worker_id, now),
                )?;
                Ok(())
            })
            .expect("insert session and run");
    }
}

#[test]
fn await_human_policy_and_open_conversation_keep_dependents_blocked() {
    let env = TestEnv::new("await-human-policy");
    let (repo_merge, proj_merge) = env.init_repo("merge-repo", "commit-and-merge");
    let (repo_ah, proj_ah) = env.init_repo("ah-repo", "await-human");
    env.seed_worker("w1", "antigravity-cli");

    let cases = [
        ("direct-policy", &proj_merge, &repo_merge, "work", "await-human", true),
        ("inherited-policy", &proj_ah, &repo_ah, "work", "inherit", true),
        ("open-conversation", &proj_merge, &repo_merge, "conversation", "inherit", true),
        ("turn-handler-contract", &proj_ah, &repo_ah, "work", "inherit", false),
    ];

    for (idx, (label, proj_id, repo, kind, finish_policy, via_rpc)) in cases.into_iter().enumerate() {
        let prereq = create_task(
            &env.state.db,
            TaskCreateInput {
                title: format!("Prereq {label}"),
                project_id: Some(proj_id.clone()),
                kind: kind.to_string(),
                finish_policy: finish_policy.to_string(),
                branch: Some(format!("warmstart/t{}-{}", idx + 1, label)),
                status: Some(TaskStatus::Running),
                ..Default::default()
            },
            1_000 + idx as i64,
        )
        .expect("create prereq");
        let dep = create_task(
            &env.state.db,
            TaskCreateInput {
                title: format!("Dep {label}"),
                project_id: Some(proj_id.clone()),
                kind: "work".to_string(),
                status: Some(TaskStatus::Blocked),
                ..Default::default()
            },
            2_000 + idx as i64,
        )
        .expect("create dep");
        add_dependency(
            &env.state.db,
            &dep.id,
            &prereq.id,
            DependencyRequirement::Completed,
        )
        .expect("add dep");

        let sid = format!("sess-{label}");
        let rid = format!("run-{label}");
        env.seed_running_session_and_run(&prereq.id, proj_id, "w1", &sid, &rid, repo);

        let expected = if kind == "conversation" {
            "idle"
        } else {
            "awaiting_human"
        };
        if via_rpc {
            let res = env.call(
                "agent.complete",
                Some(json!({ "sessionId": sid, "summary": format!("Done {label}") })),
            );
            assert_eq!(res["status"], expected, "case {label}");
        } else {
            let mut turns = TurnTracker::new();
            let outcome = handle_runner_event(
                &env.state,
                &env.state.runtime_tracker,
                &mut turns,
                &RunnerEvent::SessionStream {
                    session_id: sid.clone(),
                    event: json!({
                        "kind": "result",
                        "text": format!("Work ready.\nTASK COMPLETE: Done {label}")
                    }),
                },
                3_000,
            );
            assert_eq!(
                outcome,
                TurnOutcome::Parked {
                    task_id: prereq.id.clone(),
                    status: "awaiting_human".to_string()
                },
                "case {label}"
            );
        }

        let prereq_row = env.state.db.get_task(&prereq.id).unwrap().unwrap();
        assert_eq!(prereq_row.status, expected, "case {label}");
        assert_eq!(
            prereq_row.assignee.as_deref(),
            (kind != "conversation").then_some("human"),
            "case {label}"
        );

        let tick = run_tick_once(&env.state).expect("scheduler tick");
        assert_eq!(tick.dispatched, 0, "case {label}");
        assert_eq!(
            env.state.db.get_task(&dep.id).unwrap().unwrap().status,
            "blocked",
            "case {label} dependent must stay blocked while prereq awaits human"
        );

        // Resolving prereq completes it and unblocks the dependent.
        let resolved = env.call(
            "task.resolve",
            Some(json!({ "id": prereq.id, "note": "approved" })),
        );
        assert_eq!(resolved["status"], "completed", "case {label}");
        assert_eq!(
            env.state.db.get_task(&dep.id).unwrap().unwrap().status,
            "ready",
            "case {label} dependent should unblock once prereq is completed"
        );
    }
}

#[test]
fn agent_await_human_and_clean_exit_keep_dependents_blocked() {
    let env = TestEnv::new("await-and-exit");
    let (repo, proj_id) = env.init_repo("repo", "commit-and-merge");
    env.seed_worker("w1", "antigravity-cli");

    let prereq_ah = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Explicit await_human".to_string(),
            project_id: Some(proj_id.clone()),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1_000,
    )
    .unwrap();
    let dep_ah = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Waits on await_human".to_string(),
            project_id: Some(proj_id.clone()),
            status: Some(TaskStatus::Blocked),
            ..Default::default()
        },
        1_001,
    )
    .unwrap();
    add_dependency(&env.state.db, &dep_ah.id, &prereq_ah.id, DependencyRequirement::Completed)
        .unwrap();
    env.seed_running_session_and_run(&prereq_ah.id, &proj_id, "w1", "sess-ah", "run-ah", &repo);

    let res = env.call(
        "agent.awaitHuman",
        Some(json!({ "sessionId": "sess-ah", "reason": "need operator decision" })),
    );
    assert_eq!(res["status"], "awaiting_human");

    let prereq_exit = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Clean exit without signal".to_string(),
            project_id: Some(proj_id.clone()),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1_002,
    )
    .unwrap();
    let dep_exit = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Waits on clean exit".to_string(),
            project_id: Some(proj_id.clone()),
            status: Some(TaskStatus::Blocked),
            ..Default::default()
        },
        1_003,
    )
    .unwrap();
    add_dependency(&env.state.db, &dep_exit.id, &prereq_exit.id, DependencyRequirement::Completed)
        .unwrap();
    env.seed_running_session_and_run(&prereq_exit.id, &proj_id, "w1", "sess-exit", "run-exit", &repo);

    let mut turns = TurnTracker::new();
    let exit_out = handle_runner_event(
        &env.state,
        &env.state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: "sess-exit".to_string(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        3_000,
    );
    assert_eq!(
        exit_out,
        TurnOutcome::Parked {
            task_id: prereq_exit.id.clone(),
            status: "awaiting_human".to_string()
        }
    );

    let tick = run_tick_once(&env.state).expect("tick");
    assert_eq!(tick.dispatched, 0);
    assert_eq!(env.state.db.get_task(&dep_ah.id).unwrap().unwrap().status, "blocked");
    assert_eq!(env.state.db.get_task(&dep_exit.id).unwrap().unwrap().status, "blocked");
}

#[test]
fn reopening_or_holding_completed_prereq_reblocks_ready_dependent_and_broadcasts() {
    let mut env = TestEnv::new("reblock-broadcast");
    let (_repo, proj_id) = env.init_repo("repo", "commit-and-merge");
    env.seed_worker("w1", "antigravity-cli");

    let prereq = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Completed prereq".to_string(),
            project_id: Some(proj_id.clone()),
            status: Some(TaskStatus::Completed),
            ..Default::default()
        },
        1_000,
    )
    .unwrap();
    let dep = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Ready dep".to_string(),
            project_id: Some(proj_id),
            status: Some(TaskStatus::Ready),
            ..Default::default()
        },
        1_001,
    )
    .unwrap();
    add_dependency(&env.state.db, &dep.id, &prereq.id, DependencyRequirement::Completed).unwrap();

    // 1. task.update Completed -> awaiting_human re-blocks dep and emits task.changed.
    env.drain_events();
    env.call(
        "task.update",
        Some(json!({ "id": prereq.id, "status": "awaiting_human" })),
    );
    assert_eq!(env.state.db.get_task(&dep.id).unwrap().unwrap().status, "blocked");
    let evs = env.drain_events();
    assert!(
        evs.iter().any(|e| {
            e["type"] == "task.changed"
                && e["task"]["id"] == dep.id
                && e["task"]["status"] == "blocked"
        }),
        "expected task.changed(blocked) for dependent, got {evs:?}"
    );
    let tick = run_tick_once(&env.state).expect("tick");
    assert_eq!(tick.dispatched, 0);

    // Complete again -> dep returns to ready.
    env.call("task.resolve", Some(json!({ "id": prereq.id })));
    assert_eq!(env.state.db.get_task(&dep.id).unwrap().unwrap().status, "ready");

    // 2. task.message reopening Completed prereq re-blocks dep and emits task.changed.
    env.drain_events();
    let msg = env.call(
        "task.message",
        Some(json!({ "id": prereq.id, "text": "Please also fix edge case" })),
    );
    assert_eq!(msg["outcome"], "requeued");
    assert_eq!(env.state.db.get_task(&dep.id).unwrap().unwrap().status, "blocked");
    let evs2 = env.drain_events();
    assert!(
        evs2.iter().any(|e| {
            e["type"] == "task.changed"
                && e["task"]["id"] == dep.id
                && e["task"]["status"] == "blocked"
        }),
        "expected task.changed(blocked) on task.message reopen, got {evs2:?}"
    );
    let tick2 = run_tick_once(&env.state).expect("tick2");
    assert_eq!(tick2.dispatched, 0);
}

#[test]
fn scheduler_and_dispatch_backstop_reblock_forced_ready_dependent() {
    let mut env = TestEnv::new("forced-ready-backstop");
    let (_repo, proj_id) = env.init_repo("repo", "commit-and-merge");
    env.seed_worker("w1", "antigravity-cli");

    let prereq = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Awaiting human prereq".to_string(),
            project_id: Some(proj_id.clone()),
            status: Some(TaskStatus::AwaitingHuman),
            ..Default::default()
        },
        1_000,
    )
    .unwrap();
    let dep = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Forced ready dep".to_string(),
            project_id: Some(proj_id),
            status: Some(TaskStatus::Ready),
            ..Default::default()
        },
        1_001,
    )
    .unwrap();
    add_dependency(&env.state.db, &dep.id, &prereq.id, DependencyRequirement::Completed).unwrap();

    // 1. Scheduler tick catches stale 'ready' task and moves it back to 'blocked'.
    let tick = run_tick_once(&env.state).expect("scheduler tick");
    assert_eq!(tick.dispatched, 0);
    assert_eq!(env.state.db.get_task(&dep.id).unwrap().unwrap().status, "blocked");

    // 2. Force back to 'ready' directly in SQLite and verify dispatch_planned_task refuses and re-blocks
    //    even before checking worker enabled state.
    env.state
        .db
        .write(|tx| {
            tx.execute("update workers set enabled = 1 where id = 'w1'", ())?;
            tx.execute("update tasks set status = 'ready' where id = ?", (&dep.id,))?;
            Ok(())
        })
        .unwrap();
    env.drain_events();
    let err = dispatch_planned_task(
        &env.state,
        &env.state.runtime_tracker,
        &dep.id,
        "w1",
        None,
        None,
        DispatchOptions::default(),
    )
    .expect_err("dispatch_planned_task must refuse task with awaiting_human prereq");
    assert!(err.contains("blocked"), "unexpected error: {err}");
    assert_eq!(env.state.db.get_task(&dep.id).unwrap().unwrap().status, "blocked");
    let evs = env.drain_events();
    assert!(evs.iter().any(|e| {
        e["type"] == "task.changed"
            && e["task"]["id"] == dep.id
            && e["task"]["status"] == "blocked"
    }));
}

#[tokio::test]
async fn landing_queued_switched_to_await_human_rests_without_unblocking_dependent() {
    let env = TestEnv::new("queued-await-human");
    let (_repo, proj_id) = env.init_repo("repo", "commit-and-merge");
    let cache = CheckPassCache::new();

    // Case 1: land_completed_task
    let t1 = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Queued switched to await-human (direct)".to_string(),
            project_id: Some(proj_id.clone()),
            branch: Some("warmstart/t1-queued-ah".to_string()),
            finish_policy: "await-human".to_string(),
            status: Some(TaskStatus::LandingQueued),
            ..Default::default()
        },
        1_000,
    )
    .unwrap();
    let d1 = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Dep 1".to_string(),
            project_id: Some(proj_id.clone()),
            status: Some(TaskStatus::Blocked),
            ..Default::default()
        },
        1_001,
    )
    .unwrap();
    add_dependency(&env.state.db, &d1.id, &t1.id, DependencyRequirement::Completed).unwrap();

    let _ = land_completed_task(
        &env.state,
        &env.state.runtime_tracker,
        &cache,
        &t1.id,
        10_000,
        2_000,
    )
    .expect("land_completed_task");
    let t1_after = env.state.db.get_task(&t1.id).unwrap().unwrap();
    assert_eq!(t1_after.status, "awaiting_human");
    assert_eq!(t1_after.assignee.as_deref(), Some("human"));
    assert_eq!(env.state.db.get_task(&d1.id).unwrap().unwrap().status, "blocked");

    // Case 2: spawn_land_completed_task
    let t2 = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Queued switched to await-human (spawn)".to_string(),
            project_id: Some(proj_id.clone()),
            branch: Some("warmstart/t2-queued-ah".to_string()),
            finish_policy: "await-human".to_string(),
            status: Some(TaskStatus::LandingQueued),
            ..Default::default()
        },
        1_002,
    )
    .unwrap();
    let d2 = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Dep 2".to_string(),
            project_id: Some(proj_id),
            status: Some(TaskStatus::Blocked),
            ..Default::default()
        },
        1_003,
    )
    .unwrap();
    add_dependency(&env.state.db, &d2.id, &t2.id, DependencyRequirement::Completed).unwrap();

    assert!(!spawn_land_completed_task(
        &env.state,
        &env.state.runtime_tracker,
        &cache,
        t2.id.clone(),
        10_000,
        2_000,
    ));
    let t2_after = env.state.db.get_task(&t2.id).unwrap().unwrap();
    assert_eq!(t2_after.status, "awaiting_human");
    assert_eq!(t2_after.assignee.as_deref(), Some("human"));
    assert_eq!(env.state.db.get_task(&d2.id).unwrap().unwrap().status, "blocked");

    // Sanity check: explicitly completing t2 via set_status still unblocks d2.
    set_status(&env.state.db, &t2.id, TaskStatus::Completed, StatusExtra::default(), 3_000)
        .unwrap();
    assert_eq!(env.state.db.get_task(&d2.id).unwrap().unwrap().status, "ready");
}
