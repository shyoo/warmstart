//! Integration tests for task t1717:
//! 1. `worker.update` / `worker.create` persist `defaultModels` and sibling model/pricing fields
//!    and prune removed orchestrator preset IDs.
//! 2. Per-project landing serialization: `SessionExit` never steals an active landing's trunk lease,
//!    contended completions queue at `landing_queued` with `landing: false`, and
//!    `spawn_queued_landings` spawns at most one task per project.
//! 3. Dependent tasks stay `blocked` until their dependency's landing completes, and remain
//!    `blocked` when landing fails.
//! 4. `task.list` `completedLimit`, `resource.list` dead `session:*` filtering, and
//!    `Db::shrink_memory()`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;
use warmstart_adapters::AdapterRegistry;
use warmstart_cost::CostModelCatalog;
use warmstart_daemon::performance::TimingMetrics;
use warmstart_daemon::rpc::dispatch_rpc;
use warmstart_daemon::runtime::auto_land::{
    spawn_land_completed_task, spawn_queued_landings, CheckPassCache,
};
use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnTracker};
use warmstart_daemon::RpcState;
use warmstart_db::{Db, NewProject, NewWorker};
use warmstart_protocol::{RpcId, RpcRequest, TaskStatus};
use warmstart_runner::{AgentTokenStore, RunnerEvent, SessionRegistry};
use warmstart_vcs::git;
use warmstart_workflow::lifecycle::{
    add_dependency, create_task, DependencyRequirement, TaskCreateInput,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-t1717-{tag}-{}-{}",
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
            "0.3.18-t1717".to_string(),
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

    fn call_err(&self, method: &str, params: Option<Value>) -> String {
        let req = RpcRequest {
            id: RpcId::Number(1),
            method: method.to_string(),
            params,
        };
        let (_, resp) = dispatch_rpc(&self.state, &req);
        let body = serde_json::to_value(&resp).expect("serialize RpcResponse");
        body.get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .expect("expected RPC error response")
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

    fn init_repo(&self, name: &str, check_cmds: Vec<String>) -> (PathBuf, String) {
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
        let cfg = json!({
            "schema_version": 1,
            "landing": { "finish": "commit-and-merge", "target": "main" },
            "check": check_cmds,
        });
        project.config_json = cfg.to_string();
        self.state.db.update_project(&project).expect("update project");
        (repo, proj_id)
    }

    fn commit_branch(&self, repo: &Path, branch: &str, file: &str, content: &str) {
        git(repo, &["checkout", "-b", branch, "main"]).expect("checkout branch");
        std::fs::write(repo.join(file), content).expect("write file");
        git(repo, &["add", file]).expect("git add");
        git(repo, &["commit", "-m", &format!("add {file}")]).expect("git commit");
        git(repo, &["checkout", "main"]).expect("checkout main");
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

fn slow_gate_command(started_file: &Path, release_file: &Path) -> String {
    let s = started_file.to_string_lossy().replace('\\', "/");
    let r = release_file.to_string_lossy().replace('\\', "/");
    format!(
        "node -e \"const fs=require('fs');fs.writeFileSync('{s}','1');const end=Date.now()+15000;while(!fs.existsSync('{r}')&&Date.now()<end){{}}\""
    )
}

#[test]
fn worker_update_persists_default_models_and_prunes_removed_presets() {
    let mut env = TestEnv::new("worker-defaults");
    env.seed_worker("agy-1", "antigravity-cli");

    let updated = env.call(
        "worker.update",
        Some(json!({
            "id": "agy-1",
            "defaultModel": "gemini-4-neon",
            "defaultEffort": "medium",
            "defaultModels": {
                "gemini": "gemini-4-neon",
                "claude": "claude-opus-5-5"
            },
            "defaultEfforts": {
                "gemini": "high",
                "claude": "medium"
            },
            "modelRoutes": [
                { "model": "gemini-4-neon", "effort": "medium", "tags": ["tier:high"], "auto": true }
            ],
            "gradingModel": "claude-opus-5-5",
            "gradingEffort": "medium",
            "judgmentModel": "gemini-4-hydrogen",
            "judgmentEffort": "low",
            "summarisingModel": "gemini-3.8-flash",
            "summarisingEffort": "low",
            "pricingOverride": {
                "label": "Google AI Ultra",
                "monthlyUsd": 249.99
            }
        })),
    );
    assert_eq!(updated["defaultModel"], "gemini-4-neon");
    assert_eq!(updated["defaultEffort"], "medium");
    assert_eq!(
        updated["defaultModels"],
        json!({ "gemini": "gemini-4-neon", "claude": "claude-opus-5-5" })
    );
    assert_eq!(
        updated["defaultEfforts"],
        json!({ "gemini": "high", "claude": "medium" })
    );
    assert_eq!(updated["modelRoutes"].as_array().unwrap().len(), 1);
    assert_eq!(updated["gradingModel"], "claude-opus-5-5");
    assert_eq!(updated["gradingEffort"], "medium");
    assert_eq!(updated["judgmentModel"], "gemini-4-hydrogen");
    assert_eq!(updated["judgmentEffort"], "low");
    assert_eq!(updated["summarisingModel"], "gemini-3.8-flash");
    assert_eq!(updated["summarisingEffort"], "low");
    assert_eq!(
        updated["pricingOverride"],
        json!({ "label": "Google AI Ultra", "monthlyUsd": 249.99 })
    );

    // Confirm round-trip via worker.get and worker.changed event.
    let fetched = env.call("worker.get", Some(json!({ "id": "agy-1" })));
    assert_eq!(
        fetched["defaultModels"],
        json!({ "gemini": "gemini-4-neon", "claude": "claude-opus-5-5" })
    );
    assert_eq!(
        fetched["defaultEfforts"],
        json!({ "gemini": "high", "claude": "medium" })
    );
    let events = env.drain_events();
    assert!(events.iter().any(|e| {
        e["type"] == "worker.changed"
            && e["worker"]["defaultModels"]["gemini"] == "gemini-4-neon"
    }));

    // Invalid pricingOverride is rejected.
    let err = env.call_err(
        "worker.update",
        Some(json!({ "id": "agy-1", "pricingOverride": { "label": "Bad", "monthlyUsd": -5 } })),
    );
    assert!(err.contains("Custom pricing"));

    // Add a custom preset, assign it everywhere, then remove it -> references are pruned.
    let preset_id = "orchestrator:custom-neon";
    env.call(
        "worker.update",
        Some(json!({
            "id": "agy-1",
            "orchestratorPresets": [{
                "id": preset_id,
                "label": "Custom Neon",
                "plannerModel": "gemini-4-neon",
                "plannerEffort": "high",
                "executorModel": "gemini-4-helium",
                "executorEffort": "high"
            }],
            "defaultModel": preset_id,
            "defaultEffort": "high",
            "defaultModels": { "gemini": preset_id, "claude": "claude-opus-5-5" },
            "defaultEfforts": { "gemini": "high", "claude": "medium" },
            "modelRoutes": [
                { "model": preset_id, "effort": null, "tags": ["tier:high"], "auto": true },
                { "model": "claude-opus-5-5", "effort": "medium", "tags": ["tier:high"], "auto": true }
            ],
            "gradingModel": preset_id,
            "gradingEffort": "high",
            "judgmentModel": preset_id,
            "judgmentEffort": "high",
            "summarisingModel": preset_id,
            "summarisingEffort": "high"
        })),
    );
    let pruned = env.call(
        "worker.update",
        Some(json!({
            "id": "agy-1",
            "orchestratorPresets": null
        })),
    );
    assert!(pruned["defaultModel"].is_null());
    assert!(pruned["defaultEffort"].is_null());
    assert_eq!(pruned["defaultModels"], json!({ "claude": "claude-opus-5-5" }));
    assert_eq!(pruned["defaultEfforts"], json!({ "claude": "medium" }));
    assert_eq!(pruned["modelRoutes"].as_array().unwrap().len(), 1);
    assert_eq!(pruned["modelRoutes"][0]["model"], "claude-opus-5-5");
    assert!(pruned["gradingModel"].is_null());
    assert!(pruned["gradingEffort"].is_null());
    assert!(pruned["judgmentModel"].is_null());
    assert!(pruned["judgmentEffort"].is_null());
    assert!(pruned["summarisingModel"].is_null());
    assert!(pruned["summarisingEffort"].is_null());

    // Clearing defaultModels/defaultEfforts with null removes the remaining pool entries.
    let cleared = env.call(
        "worker.update",
        Some(json!({ "id": "agy-1", "defaultModels": null, "defaultEfforts": null })),
    );
    assert!(cleared["defaultModels"].is_null());
    assert!(cleared["defaultEfforts"].is_null());

    // Retire agy-1 (antigravity-cli allows 1 active account) and test worker.create with defaultModels/defaultEfforts.
    env.call("worker.retire", Some(json!({ "id": "agy-1" })));
    let created = env.call(
        "worker.create",
        Some(json!({
            "id": "agy-2",
            "adapterId": "antigravity-cli",
            "label": "Agy 2",
            "defaultModel": "gemini-4-neon",
            "defaultEffort": "medium",
            "defaultModels": { "gemini": "gemini-4-neon", "claude": null },
            "defaultEfforts": { "gemini": "high", "claude": null }
        })),
    );
    assert_eq!(created["defaultModels"], json!({ "gemini": "gemini-4-neon" }));
    assert_eq!(created["defaultEfforts"], json!({ "gemini": "high" }));
}

#[tokio::test]
async fn dependency_waits_for_landing_and_parallel_landing_serializes_without_lease_theft() {
    let mut env = TestEnv::new("landing-serial-and-deps");
    let started_file = env.tmp.0.join("check-started.flag");
    let release_file = env.tmp.0.join("check-release.flag");
    let (repo, proj_id) =
        env.init_repo("repo", vec![slow_gate_command(&started_file, &release_file)]);
    env.commit_branch(&repo, "warmstart/t1-a", "a.txt", "from A\n");
    env.commit_branch(&repo, "warmstart/t2-b", "b.txt", "from B\n");
    env.seed_worker("w1", "antigravity-cli");

    let mut task_a = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Task A".to_string(),
            project_id: Some(proj_id.clone()),
            kind: "work".to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1_000,
    )
    .expect("create A");
    task_a.branch = Some("warmstart/t1-a".to_string());
    env.state.db.update_task(&task_a).expect("update A");

    let mut task_b = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Task B".to_string(),
            project_id: Some(proj_id.clone()),
            kind: "work".to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1_001,
    )
    .expect("create B");
    task_b.branch = Some("warmstart/t2-b".to_string());
    env.state.db.update_task(&task_b).expect("update B");

    let task_c = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Dependent C".to_string(),
            project_id: Some(proj_id.clone()),
            kind: "work".to_string(),
            status: Some(TaskStatus::Blocked),
            ..Default::default()
        },
        1_002,
    )
    .expect("create C");
    add_dependency(
        &env.state.db,
        &task_c.id,
        &task_a.id,
        DependencyRequirement::Completed,
    )
    .expect("add dep C->A");

    env.seed_running_session_and_run(&task_a.id, &proj_id, "w1", "sess-a", "run-a", &repo);
    env.seed_running_session_and_run(&task_b.id, &proj_id, "w1", "sess-b", "run-b", &repo);

    // Complete A: A must enter landing_queued (NOT completed), and C must remain blocked.
    let res_a = env.call(
        "agent.complete",
        Some(json!({ "sessionId": "sess-a", "summary": "A finished" })),
    );
    assert_eq!(res_a["status"], "landing_queued");

    let deadline = Instant::now() + Duration::from_secs(10);
    while !started_file.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(started_file.exists(), "slow check for A did not start");
    assert!(env.state.runtime_tracker.is_task_landing(&task_a.id));
    assert_eq!(
        env.state.runtime_tracker.project_landing_holder(&proj_id).as_deref(),
        Some(task_a.id.as_str())
    );
    assert_eq!(
        env.state.runtime_tracker.trunk_holder(&proj_id).as_deref(),
        Some(task_a.id.as_str())
    );
    assert_eq!(
        env.state.db.get_task(&task_c.id).unwrap().unwrap().status,
        "blocked",
        "dependent C must wait while A is landing"
    );

    // Fire SessionExit for A while A is still landing: MUST NOT steal A's trunk or landing lease.
    let mut turns = TurnTracker::new();
    let _ = handle_runner_event(
        &env.state,
        &env.state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: "sess-a".to_string(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        3_000,
    );
    assert_eq!(
        env.state.runtime_tracker.project_landing_holder(&proj_id).as_deref(),
        Some(task_a.id.as_str()),
        "SessionExit must not release A's project landing lock"
    );
    assert_eq!(
        env.state.runtime_tracker.trunk_holder(&proj_id).as_deref(),
        Some(task_a.id.as_str()),
        "SessionExit must not release A's trunk lease"
    );

    // Complete B while A is still landing: B must queue as landing_queued with landing: false.
    let res_b = env.call(
        "agent.complete",
        Some(json!({ "sessionId": "sess-b", "summary": "B finished" })),
    );
    assert_eq!(res_b["status"], "landing_queued");
    assert!(
        !env.state.runtime_tracker.is_task_landing(&task_b.id),
        "B must never flash landing: true while A holds the project landing lock"
    );
    let b_row = env.state.db.get_task(&task_b.id).unwrap().unwrap();
    assert_eq!(b_row.status, "landing_queued");
    assert!(
        b_row
            .hold_reason
            .as_deref()
            .is_some_and(|r| r.contains(&format!("t{}", task_a.seq))),
        "expected hold_reason naming A (t{}), got {:?}",
        task_a.seq,
        b_row.hold_reason
    );

    // Verify no emitted event ever reported B with landing: true while A was landing.
    let events = env.drain_events();
    assert!(!events.iter().any(|e| {
        e["type"] == "task.changed"
            && e["task"]["id"] == task_b.id
            && e["task"]["landing"] == true
    }));

    // Release A's slow check -> A completes with landed_head_sha and C transitions to ready.
    std::fs::write(&release_file, "go").expect("release check");
    let finish_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < finish_deadline {
        let a_now = env.state.db.get_task(&task_a.id).unwrap().unwrap();
        let c_now = env.state.db.get_task(&task_c.id).unwrap().unwrap();
        if a_now.status == "completed"
            && c_now.status == "ready"
            && env.state.runtime_tracker.project_landing_holder(&proj_id).is_none()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let a_done = env.state.db.get_task(&task_a.id).unwrap().unwrap();
    assert_eq!(a_done.status, "completed");
    assert!(a_done.landed_head_sha.is_some());
    assert_eq!(
        env.state.db.get_task(&task_c.id).unwrap().unwrap().status,
        "ready",
        "dependent C should unblock once A's landing succeeds"
    );
    assert!(
        env.state.runtime_tracker.project_landing_holder(&proj_id).is_none(),
        "A's landing guard must release the project before B can be spawned"
    );

    // Now B can be spawned and lands cleanly onto main after A.
    let spawned = spawn_queued_landings(
        &env.state,
        &env.state.runtime_tracker,
        &env.state.check_cache,
        15_000,
        4_000,
    );
    assert_eq!(spawned, 1);
    let b_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < b_deadline {
        if env.state.db.get_task(&task_b.id).unwrap().unwrap().status == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let b_done = env.state.db.get_task(&task_b.id).unwrap().unwrap();
    assert_eq!(b_done.status, "completed");
    assert!(b_done.landed_head_sha.is_some());
}

#[tokio::test]
async fn dependent_stays_blocked_when_landing_fails() {
    let env = TestEnv::new("dep-blocked-on-fail");
    let (repo, proj_id) = env.init_repo("failrepo", vec![]);
    // Branch with zero commits beyond main triggers empty_commit_guard -> awaiting_human.
    git(&repo, &["branch", "warmstart/t1-empty", "main"]).expect("create empty branch");
    env.seed_worker("w1", "antigravity-cli");

    let mut task_a = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Empty Task A".to_string(),
            project_id: Some(proj_id.clone()),
            kind: "work".to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1_000,
    )
    .expect("create A");
    task_a.branch = Some("warmstart/t1-empty".to_string());
    env.state.db.update_task(&task_a).expect("update A");

    let task_b = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Dependent B".to_string(),
            project_id: Some(proj_id.clone()),
            kind: "work".to_string(),
            status: Some(TaskStatus::Blocked),
            ..Default::default()
        },
        1_001,
    )
    .expect("create B");
    add_dependency(
        &env.state.db,
        &task_b.id,
        &task_a.id,
        DependencyRequirement::Completed,
    )
    .expect("add dep B->A");

    env.seed_running_session_and_run(&task_a.id, &proj_id, "w1", "sess-fail", "run-fail", &repo);
    let res = env.call(
        "agent.complete",
        Some(json!({ "sessionId": "sess-fail", "summary": "Nothing committed" })),
    );
    assert_eq!(res["status"], "landing_queued");

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let a_now = env.state.db.get_task(&task_a.id).unwrap().unwrap();
        if a_now.status == "awaiting_human" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        env.state.db.get_task(&task_a.id).unwrap().unwrap().status,
        "awaiting_human"
    );
    assert_eq!(
        env.state.db.get_task(&task_b.id).unwrap().unwrap().status,
        "blocked",
        "dependent B must stay blocked when A's landing fails"
    );
}

#[tokio::test]
async fn spawn_queued_landings_spawns_at_most_one_per_project() {
    let env = TestEnv::new("one-queued-per-project");
    let started_file = env.tmp.0.join("q-started.flag");
    let release_file = env.tmp.0.join("q-release.flag");
    let (repo, proj_id) =
        env.init_repo("qrepo", vec![slow_gate_command(&started_file, &release_file)]);
    env.commit_branch(&repo, "warmstart/t1-q1", "q1.txt", "1\n");
    env.commit_branch(&repo, "warmstart/t2-q2", "q2.txt", "2\n");

    let mut q1 = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Queued 1".to_string(),
            project_id: Some(proj_id.clone()),
            kind: "work".to_string(),
            status: Some(TaskStatus::LandingQueued),
            ..Default::default()
        },
        1_000,
    )
    .expect("create q1");
    q1.branch = Some("warmstart/t1-q1".to_string());
    env.state.db.update_task(&q1).expect("update q1");

    let mut q2 = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Queued 2".to_string(),
            project_id: Some(proj_id.clone()),
            kind: "work".to_string(),
            status: Some(TaskStatus::LandingQueued),
            ..Default::default()
        },
        1_001,
    )
    .expect("create q2");
    q2.branch = Some("warmstart/t2-q2".to_string());
    env.state.db.update_task(&q2).expect("update q2");

    let tracker = env.state.runtime_tracker.clone();
    let cache = CheckPassCache::new();
    let spawned = spawn_queued_landings(&env.state, &tracker, &cache, 15_000, 2_000);
    assert_eq!(spawned, 1, "only the lowest-seq queued task should spawn");
    assert!(tracker.is_task_landing(&q1.id));
    assert!(!tracker.is_task_landing(&q2.id));

    // A duplicate call for q1 while it is running must not spawn a second thread.
    assert!(!spawn_land_completed_task(
        &env.state,
        &tracker,
        &cache,
        q1.id.clone(),
        15_000,
        2_100
    ));

    std::fs::write(&release_file, "go").expect("release check");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if env.state.db.get_task(&q1.id).unwrap().unwrap().status == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        env.state.db.get_task(&q1.id).unwrap().unwrap().status,
        "completed"
    );
    assert_eq!(
        env.state.db.get_task(&q2.id).unwrap().unwrap().status,
        "landing_queued"
    );
}

#[test]
fn task_list_completed_limit_resource_list_filter_and_shrink_memory() {
    let env = TestEnv::new("mem-filters");
    let (_, proj_id) = env.init_repo("memrepo", vec![]);

    let _open = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Open".to_string(),
            project_id: Some(proj_id.clone()),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1_000,
    )
    .unwrap();
    let _failed = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "Failed".to_string(),
            project_id: Some(proj_id.clone()),
            status: Some(TaskStatus::Failed),
            ..Default::default()
        },
        1_001,
    )
    .unwrap();
    for (i, status) in [
        (1, TaskStatus::Completed),
        (2, TaskStatus::Cancelled),
        (3, TaskStatus::Completed),
    ] {
        create_task(
            &env.state.db,
            TaskCreateInput {
                title: format!("Done {i}"),
                project_id: Some(proj_id.clone()),
                status: Some(status),
                ..Default::default()
            },
            2_000 + i * 10,
        )
        .unwrap();
    }

    let all = env.call("task.list", Some(json!({ "projectId": proj_id })));
    assert_eq!(all.as_array().unwrap().len(), 5);

    let zero = env.call(
        "task.list",
        Some(json!({ "projectId": proj_id, "completedLimit": 0 })),
    );
    let zero_titles: Vec<&str> = zero
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["title"].as_str().unwrap())
        .collect();
    assert_eq!(zero_titles, vec!["Open", "Failed"]);

    let two = env.call(
        "task.list",
        Some(json!({ "projectId": proj_id, "completedLimit": 2 })),
    );
    let two_titles: Vec<&str> = two
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["title"].as_str().unwrap())
        .collect();
    assert_eq!(two_titles, vec!["Open", "Failed", "Done 2", "Done 3"]);

    // Seed workspace, dead session:* (released claim), and active session:* (open claim).
    env.state
        .db
        .write(|tx| {
            tx.execute(
                "insert into resources (id, project_id, kind, label, capacity) values ('workspace:p', ?, 'workspace', 'ws', 1)",
                (&proj_id,),
            )?;
            tx.execute(
                "insert into resources (id, project_id, kind, label, capacity) values ('session:dead', ?, 'counted', 'dead', 1)",
                (&proj_id,),
            )?;
            tx.execute(
                "insert into resources (id, project_id, kind, label, capacity) values ('session:live', ?, 'counted', 'live', 1)",
                (&proj_id,),
            )?;
            tx.execute(
                "insert into resource_claims (id, resource_id, holder, amount, acquired_at, released_at)
                 values ('c-dead', 'session:dead', 'h1', 1, 100, 200)",
                [],
            )?;
            tx.execute(
                "insert into resource_claims (id, resource_id, holder, amount, acquired_at, released_at)
                 values ('c-live', 'session:live', 'h2', 1, 100, null)",
                [],
            )?;
            Ok(())
        })
        .unwrap();

    let resources = env.call("resource.list", None);
    let ids: Vec<&str> = resources
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["resource"]["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"workspace:p"));
    assert!(ids.contains(&"session:live"));
    assert!(!ids.contains(&"session:dead"));

    // shrink_memory must run cleanly on writer and idle readers.
    env.state.db.shrink_memory();
}
