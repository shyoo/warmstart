//! Integration tests for t1761:
//! 1. Aggregate child on a `pull-request` project with unknown `origin` trust merges locally into
//!    the parent branch via `MergeBranch` without `origin_refusal` (the `t1757`/`awardtracker` case).
//! 2. Aggregate child lands cleanly via compare-and-swap `git update-ref` even when the trunk
//!    checkout is on detached HEAD or `main` (the `t1760`/`loomfs` case), auto-parks an idle pooled
//!    slot holding the parent branch, and queues when a live session holds the parent branch.
//! 3. Standalone task on a `pull-request` project still enforces `origin_refusal`.
//! 4. Manual `task.land` on a held aggregate child uses `MergeBranch` rather than requiring trunk
//!    checkout or `origin` approval.
//! 5. `agent.delegationStatus` returns token/tiers/reply and `agent.split` works asynchronously over
//!    `/agent` HTTP for both 1-piece and multi-piece delegations, persists `modelTags` & `summary`,
//!    creates `commit-and-verify` children, and fires `delegation.settled` exactly once to wake
//!    the parent.
//! 6. `task.update { delegationPolicy }` toggles `spawn_tasks` / `delegationToken` /
//!    `delegation.toggled`, and `build_task_prompt_for_caps` emits capability-driven delegation
//!    clauses and `command.delegate` wrapping.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Map, Value};
use uuid::Uuid;
use warmstart_adapters::{StreamDecoder, StreamEvent};
use warmstart_daemon::rpc::dispatch_rpc;
use warmstart_daemon::runtime::auto_land::{
    land_completed_task, spawn_land_completed_task, spawn_queued_landings, AutoLandResult,
};
use warmstart_daemon::runtime::prompt_dispatch::{build_task_prompt_for_caps, PromptToolCaps};
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::{NewProject, NewRun, NewSession, NewWorker};
use warmstart_protocol::{RpcId, RpcRequest, RpcResponse};
use warmstart_runner::{OutputFraming, StreamSpawnSpec};
use warmstart_vcs::{GitBackend, VcsBackend, WorktreePool};
use warmstart_workflow::lifecycle::{append_task_message, create_task, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let dir = warmstart_os::canonical_path(base.join(format!("t1761-{tag}-{short_id}")));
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
    fn decode(&mut self, _raw: &Map<String, Value>) -> Vec<StreamEvent> {
        Vec::new()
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

async fn start_test_daemon(tmp: &TempDir) -> RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        token: None,
        version: "0.3.18-t1761".to_string(),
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

async fn call_agent_http(
    daemon: &RunningDaemon,
    agent_token: &str,
    method: &str,
    params: Value,
) -> Value {
    let url = format!("http://127.0.0.1:{}/agent", daemon.port);
    let body = json!({
        "id": 1,
        "method": method,
        "params": params,
    });
    let client = reqwest::Client::new();
    let resp = client
        .post(url)
        .bearer_auth(agent_token)
        .json(&body)
        .send()
        .await
        .expect("send /agent request");
    let status = resp.status();
    let payload: Value = resp.json().await.expect("parse /agent json");
    assert_eq!(status, reqwest::StatusCode::OK, "agent HTTP {status}: {payload}");
    assert_eq!(payload["ok"], json!(true), "agent RPC {method} error: {payload}");
    payload["result"].clone()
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

fn make_branch_commit(repo: &Path, base: &str, branch: &str, file: &str, content: &str, msg: &str) -> String {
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
    let sha = run_git(&wt_dir, &["rev-parse", "HEAD"]);
    run_git(
        repo,
        &["worktree", "remove", "--force", &wt_dir.to_string_lossy()],
    );
    sha
}

fn register_live_agent_session(
    daemon: &RunningDaemon,
    worker: &warmstart_db::Worker,
    task: &warmstart_db::Task,
    cwd: &Path,
) -> (String, String) {
    let now = now_ms();
    let session_id = daemon
        .rpc_state
        .sessions
        .spawn_stream(StreamSpawnSpec {
            session_id: None,
            worker_id: worker.id.clone(),
            adapter_id: worker.adapter_id.clone(),
            command: PathBuf::from("node"),
            args: vec!["-e".to_string(), "setInterval(()=>{}, 1000);".to_string()],
            cwd: cwd.to_path_buf(),
            env_overrides: Default::default(),
            task_id: Some(task.id.clone()),
            run_id: None,
            output_framing: OutputFraming::Delta,
            decoder: Box::new(QuietDecoder),
            agent_url: None,
        })
        .expect("spawn mock stream session");
    let token = daemon
        .rpc_state
        .sessions
        .agent_tokens
        .issue_agent_token(&session_id);
    daemon
        .db
        .insert_session(&NewSession {
            id: session_id.clone(),
            worker_id: worker.id.clone(),
            adapter_id: worker.adapter_id.clone(),
            transport: "stream".to_string(),
            project_id: task.project_id.clone(),
            cwd: cwd.to_string_lossy().into_owned(),
            state: "live".to_string(),
            model: None,
            effort: None,
            started_at: now,
        })
        .expect("insert session");
    let run_id = format!("run-{}", Uuid::new_v4().simple());
    daemon
        .db
        .insert_run(&NewRun {
            id: run_id,
            task_id: Some(task.id.clone()),
            worker_id: worker.id.clone(),
            session_id: Some(session_id.clone()),
            project_id: task.project_id.clone(),
            adapter_id: Some(worker.adapter_id.clone()),
            model: None,
            started_at: now,
        })
        .expect("insert run");
    (session_id, token)
}

#[tokio::test]
async fn aggregate_child_on_pull_request_project_merges_into_parent_branch_without_origin_refusal() {
    let tmp = TempDir::new("pr-agg");
    let repo = tmp.0.join("awardtracker");
    init_git_repo(&repo);
    let main_before = run_git(&repo, &["rev-parse", "main"]);
    let parent_branch = "warmstart/t1747-parent-rewrite";
    run_git(&repo, &["branch", parent_branch, "main"]);

    let daemon = start_test_daemon(&tmp).await;
    let project = seed_project(
        &daemon,
        &repo,
        "awardtracker",
        json!({
            "landing": { "finish": "pull-request", "target": "main" },
            "check": [],
            "workspaces": { "poolSize": 2 }
        }),
    );

    let now = now_ms();
    let parent = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Parent rewrite".to_string(),
            project_id: Some(project.id.clone()),
            kind: "conversation".to_string(),
            branch: Some(parent_branch.to_string()),
            ..Default::default()
        },
        now,
    )
    .unwrap();

    let child_branch = "warmstart/t1757-intake-cli";
    let child_sha = make_branch_commit(
        &repo,
        parent_branch,
        child_branch,
        "intake.txt",
        "intake cli\n",
        "feat: intake cli",
    );
    let child = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Wave 1.3 intake CLI".to_string(),
            project_id: Some(project.id.clone()),
            parent_task_id: Some(parent.id.clone()),
            kind: "work".to_string(),
            branch: Some(child_branch.to_string()),
            landing_target: Some(parent_branch.to_string()),
            finish_policy: "inherit".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();

    let res = land_completed_task(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &daemon.rpc_state.check_cache,
        &child.id,
        30_000,
        now,
    )
    .expect("land_completed_task");

    match res {
        AutoLandResult::Landed {
            target, head_sha, ..
        } => {
            assert_eq!(target, parent_branch);
            assert_eq!(head_sha, child_sha);
        }
        other => panic!("expected Landed onto parent branch, got {other:?}"),
    }

    assert_eq!(run_git(&repo, &["rev-parse", "main"]), main_before);
    assert_eq!(run_git(&repo, &["rev-parse", parent_branch]), child_sha);
    let stored = daemon.db.get_task(&child.id).unwrap().unwrap();
    assert_eq!(stored.status, "completed");
    assert!(stored.hold_reason.is_none());

    daemon.shutdown().await;
}

#[tokio::test]
async fn aggregate_child_lands_without_trunk_checkout_and_parks_idle_pool_slot() {
    let tmp = TempDir::new("detached-agg");
    let repo = tmp.0.join("loomfs");
    init_git_repo(&repo);
    // Detach HEAD on the operator trunk checkout (exact t1760/loomfs condition).
    run_git(&repo, &["switch", "--detach", "HEAD"]);
    let parent_branch = "warmstart/t1755-orchestrator";
    run_git(&repo, &["branch", parent_branch, "main"]);

    let daemon = start_test_daemon(&tmp).await;
    let project = seed_project(
        &daemon,
        &repo,
        "loomfs",
        json!({
            "landing": { "finish": "commit-and-merge", "target": "main" },
            "check": [],
            "workspaces": { "poolSize": 2 }
        }),
    );

    // Put an idle pooled slot on parent_branch to verify Step 0 auto-parks it before update-ref.
    let pool_dir = PathBuf::from(format!("{}_workspaces", project.root));
    let backend = GitBackend;
    let mut pool = WorktreePool::new(&backend, &repo, &pool_dir).unwrap();
    let slots = pool.ensure(2, "main").unwrap();
    pool.prepare(1, parent_branch, "main").unwrap();
    let slot1 = &slots[0];
    assert_eq!(
        backend.current_branch(slot1).unwrap().as_deref(),
        Some(parent_branch)
    );

    let now = now_ms();
    let parent = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Phase 0A orchestrator".to_string(),
            project_id: Some(project.id.clone()),
            kind: "conversation".to_string(),
            branch: Some(parent_branch.to_string()),
            ..Default::default()
        },
        now,
    )
    .unwrap();

    let child_branch = "warmstart/t1760-foundation";
    let child_sha = make_branch_commit(
        &repo,
        parent_branch,
        child_branch,
        "Cargo.toml",
        "[workspace]\n",
        "feat: foundation",
    );
    let child = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Phase 0A Foundation".to_string(),
            project_id: Some(project.id.clone()),
            parent_task_id: Some(parent.id.clone()),
            kind: "work".to_string(),
            branch: Some(child_branch.to_string()),
            landing_target: Some(parent_branch.to_string()),
            finish_policy: "inherit".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();

    // First test: when a lease is held on slot1 (simulating a live parent turn), landing queues.
    let lease_guard = daemon
        .rpc_state
        .runtime_tracker
        .try_acquire_workspace_guard(slot1.clone(), "live-parent".to_string())
        .unwrap();
    let queued = land_completed_task(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &daemon.rpc_state.check_cache,
        &child.id,
        30_000,
        now,
    )
    .expect("queued landing");
    assert!(
        matches!(queued, AutoLandResult::Queued { .. }),
        "expected Queued while parent slot leased, got {queued:?}"
    );
    assert_eq!(
        daemon.db.get_task(&child.id).unwrap().unwrap().status,
        "landing_queued"
    );

    // Release the lease: Step 0 parks idle slot1 and compare-and-swap lands onto parent_branch.
    drop(lease_guard);
    let landed = land_completed_task(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &daemon.rpc_state.check_cache,
        &child.id,
        30_000,
        now + 100,
    )
    .expect("landed after release");
    assert!(
        matches!(landed, AutoLandResult::Landed { ref target, ref head_sha, .. } if target == parent_branch && head_sha == &child_sha),
        "expected Landed, got {landed:?}"
    );
    assert_eq!(run_git(&repo, &["rev-parse", parent_branch]), child_sha);
    assert_ne!(
        backend.current_branch(slot1).unwrap().as_deref(),
        Some(parent_branch),
        "idle pooled slot should have been parked off parent branch"
    );
    // Trunk checkout remains untouched on detached HEAD.
    assert!(backend.current_branch(&repo).unwrap().is_none());

    daemon.shutdown().await;
}

#[tokio::test]
async fn standalone_task_on_pull_request_project_still_enforces_origin_refusal() {
    let tmp = TempDir::new("standalone-pr");
    let repo = tmp.0.join("extrepo");
    init_git_repo(&repo);
    run_git(
        &repo,
        &["remote", "add", "origin", "https://github.com/example/extrepo.git"],
    );

    let daemon = start_test_daemon(&tmp).await;
    let project = seed_project(
        &daemon,
        &repo,
        "extrepo",
        json!({
            "landing": { "finish": "pull-request", "target": "main" },
            "check": []
        }),
    );
    let branch = "warmstart/t10-standalone";
    make_branch_commit(&repo, "main", branch, "a.txt", "a\n", "feat: a");
    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Standalone task".to_string(),
            project_id: Some(project.id.clone()),
            kind: "work".to_string(),
            branch: Some(branch.to_string()),
            finish_policy: "inherit".to_string(),
            ..Default::default()
        },
        now_ms(),
    )
    .unwrap();

    let res = land_completed_task(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &daemon.rpc_state.check_cache,
        &task.id,
        30_000,
        now_ms(),
    )
    .expect("land_completed_task");

    match res {
        AutoLandResult::Held { reason, .. } => {
            assert!(
                reason.contains("origin is unknown") || reason.contains("Explicit confirmation"),
                "unexpected hold reason: {reason}"
            );
        }
        other => panic!("expected Held with origin_refusal, got {other:?}"),
    }

    daemon.shutdown().await;
}

#[tokio::test]
async fn manual_task_land_on_aggregate_child_uses_merge_branch() {
    let tmp = TempDir::new("manual-land");
    let repo = tmp.0.join("proj");
    init_git_repo(&repo);
    let parent_branch = "warmstart/t100-parent";
    run_git(&repo, &["branch", parent_branch, "main"]);

    let daemon = start_test_daemon(&tmp).await;
    let project = seed_project(
        &daemon,
        &repo,
        "proj",
        json!({
            "landing": { "finish": "pull-request", "target": "main" },
            "check": []
        }),
    );
    let parent = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Parent".to_string(),
            project_id: Some(project.id.clone()),
            kind: "conversation".to_string(),
            branch: Some(parent_branch.to_string()),
            ..Default::default()
        },
        now_ms(),
    )
    .unwrap();
    let child_branch = "warmstart/t101-child";
    let child_sha = make_branch_commit(
        &repo,
        parent_branch,
        child_branch,
        "piece.txt",
        "piece\n",
        "feat: piece",
    );
    let child = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Child".to_string(),
            project_id: Some(project.id.clone()),
            parent_task_id: Some(parent.id.clone()),
            kind: "work".to_string(),
            branch: Some(child_branch.to_string()),
            landing_target: Some(parent_branch.to_string()),
            finish_policy: "inherit".to_string(),
            ..Default::default()
        },
        now_ms(),
    )
    .unwrap();

    let result = call_rpc(&daemon, "task.land", json!({ "id": child.id }));
    assert_eq!(result["landed"], json!(true), "task.land result: {result}");
    assert_eq!(run_git(&repo, &["rev-parse", parent_branch]), child_sha);
    assert_eq!(
        daemon.db.get_task(&child.id).unwrap().unwrap().status,
        "completed"
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn delegation_status_and_async_agent_split_work_with_single_fire_wakeup() {
    let tmp = TempDir::new("del-e2e");
    let repo = tmp.0.join("app");
    init_git_repo(&repo);
    let parent_branch = "warmstart/t200-orch";
    run_git(&repo, &["branch", parent_branch, "main"]);

    let daemon = start_test_daemon(&tmp).await;
    daemon
        .db
        .put_setting(
            "autoModelTiers",
            &json!([
                { "tag": "High", "entries": [{ "model": "claude-opus-5-5", "effort": "high" }] },
                { "tag": "Low", "entries": [{ "model": "gemini-helium", "effort": "high" }] }
            ]),
            now_ms(),
        )
        .unwrap();
    let project = seed_project(
        &daemon,
        &repo,
        "app",
        json!({
            "landing": { "finish": "pull-request", "target": "main" },
            "check": []
        }),
    );
    let worker = seed_worker(&daemon, &tmp, "antigravity-cli", "Antigravity");

    let parent = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Orchestrator".to_string(),
            project_id: Some(project.id.clone()),
            kind: "work".to_string(),
            branch: Some(parent_branch.to_string()),
            mandate_json: json!({
                "allowed": ["read", "write", "commit", "push", "spawn_tasks", "land"],
                "maxChildren": 5,
                "allowedTiers": ["Low", "Med"]
            })
            .to_string(),
            status: Some(warmstart_protocol::TaskStatus::Running),
            ..Default::default()
        },
        now_ms(),
    )
    .unwrap();
    let (sess_id, agent_tok) = register_live_agent_session(&daemon, &worker, &parent, &repo);

    // 1. Call `agent.delegationStatus` over `/agent` HTTP.
    let status = call_agent_http(&daemon, &agent_tok, "agent.delegationStatus", json!({})).await;
    assert_eq!(status["ok"], json!(true));
    assert_eq!(status["enabled"], json!(true));
    let del_token = status["token"].as_str().expect("delegation token").to_string();
    assert!(!del_token.is_empty());
    assert!(status["tiers"].as_array().unwrap().len() == 2);
    assert!(
        status["reply"].as_str().unwrap_or("").contains(&del_token),
        "reply must name token: {}",
        status["reply"]
    );

    // 2. Call `agent.split` over `/agent` HTTP with 1 piece (default delegation=true on work task)
    //    and wire-shape fields (`title` = instruction, `summary`, `modelTags`).
    let split_res = call_agent_http(
        &daemon,
        &agent_tok,
        "agent.split",
        json!({
            "token": del_token,
            "pieces": [{
                "title": "Implement the standalone CLI parser in crates/cli.",
                "summary": "CLI parser",
                "modelTags": ["tier:low"],
                "dependsOn": []
            }]
        }),
    )
    .await;
    assert_eq!(split_res["ok"], json!(true), "split_res: {split_res}");
    let child_ids = split_res["childIds"].as_array().unwrap();
    assert_eq!(child_ids.len(), 1);
    let child_id = child_ids[0].as_str().unwrap().to_string();
    assert!(split_res["delegationId"].as_str().is_some());
    assert!(split_res["reply"].as_str().unwrap_or("").contains("commit-and-verify"));

    let child = daemon.db.get_task(&child_id).unwrap().unwrap();
    assert_eq!(child.title, "CLI parser");
    assert_eq!(child.finish_policy, "commit-and-verify");
    assert_eq!(child.landing_target.as_deref(), Some(parent_branch));
    let constraints: Value = serde_json::from_str(&child.constraints_json).unwrap();
    assert_eq!(constraints["modelTags"], json!(["tier:low"]));

    // Parent enters the worker watch as soon as its piece is filed.
    let parent_after_split = daemon.db.get_task(&parent.id).unwrap().unwrap();
    // Close parent's run so the wakeup can transition it to ready.
    daemon.rpc_state.sessions.close_session(&sess_id);
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update runs set ended_at = ?, outcome = 'ended' where task_id = ? and ended_at is null",
                (now_ms(), &parent.id),
            )?;
            Ok(())
        })
        .unwrap();

    assert_eq!(parent_after_split.status, "waiting_workers");

    // 3. Give the child a branch commit and settle it via `land_completed_task` (commit-and-verify).
    let child_branch = "warmstart/t201-cli-parser";
    make_branch_commit(
        &repo,
        parent_branch,
        child_branch,
        "cli.rs",
        "fn main() {}\n",
        "feat: cli parser",
    );
    let mut child_mut = child.clone();
    child_mut.branch = Some(child_branch.to_string());
    daemon.db.update_task(&child_mut).unwrap();

    let land_res = land_completed_task(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &daemon.rpc_state.check_cache,
        &child.id,
        30_000,
        now_ms(),
    )
    .expect("commit-and-verify settle");
    assert!(matches!(land_res, AutoLandResult::LeftOnBranch { .. }));
    assert_eq!(
        daemon.db.get_task(&child.id).unwrap().unwrap().status,
        "completed"
    );

    // Parent should now be woken back to `ready` with a `delegation.settled` system message!
    let parent_woken = daemon.db.get_task(&parent.id).unwrap().unwrap();
    assert_eq!(parent_woken.status, "ready");
    let settled_count: i64 = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select count(*) from task_messages where task_id = ? and event = 'delegation.settled'",
                (&parent.id,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(settled_count, 1, "delegation.settled must fire exactly once");

    // Calling again (e.g. from task.update) must NOT duplicate the message.
    warmstart_daemon::runtime::delegation::maybe_report_settled_delegations(
        &daemon.rpc_state,
        &child.id,
        now_ms() + 100,
    );
    let settled_count_after: i64 = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select count(*) from task_messages where task_id = ? and event = 'delegation.settled'",
                (&parent.id,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(settled_count_after, 1);

    daemon.shutdown().await;
}

#[tokio::test]
async fn delegation_policy_update_and_prompt_dispatch_emit_delegation_instructions() {
    let tmp = TempDir::new("del-prompt");
    let repo = tmp.0.join("repo");
    init_git_repo(&repo);

    let daemon = start_test_daemon(&tmp).await;
    let project = seed_project(&daemon, &repo, "repo", json!({}));

    let task_val = call_rpc(
        &daemon,
        "task.create",
        json!({
            "title": "Build feature",
            "projectId": project.id,
            "kind": "conversation",
            "delegationPolicy": {
                "on": false
            }
        }),
    );
    let task_id = task_val["id"].as_str().unwrap().to_string();
    let task_off = daemon.db.get_task(&task_id).unwrap().unwrap();
    assert!(!task_off.mandate_json.contains("spawn_tasks"));

    let prompt_off = build_task_prompt_for_caps(
        &daemon.rpc_state,
        &task_off,
        Some(&project),
        &repo,
        false,
        false,
        PromptToolCaps {
            mcp: false,
            agent_cli: true,
        },
    );
    assert!(
        !prompt_off.contains("You may delegate:"),
        "prompt must omit delegation clause when spawn_tasks is off"
    );

    // Toggle delegation ON with allowedTiers via `task.update { delegationPolicy }`.
    call_rpc(
        &daemon,
        "task.update",
        json!({
            "id": task_id,
            "delegationPolicy": {
                "on": true,
                "allowedTiers": ["Low", "Med"],
                "allowedModels": [{ "model": "gemini-helium", "effort": "high" }]
            }
        }),
    );
    let task_on = daemon.db.get_task(&task_id).unwrap().unwrap();
    assert!(task_on.mandate_json.contains("spawn_tasks"));
    assert!(task_on.mandate_json.contains("delegationToken"));
    assert!(task_on.mandate_json.contains("allowedTiers"));

    // Send a `/delegate` message via `task.message { command: "delegate" }`.
    append_task_message(
        &daemon.db,
        &task_id,
        "human",
        "Split out the unit tests",
        None,
        Some("command.delegate"),
        None,
        now_ms(),
    )
    .unwrap();

    let prompt_cli = build_task_prompt_for_caps(
        &daemon.rpc_state,
        &task_on,
        Some(&project),
        &repo,
        false,
        false,
        PromptToolCaps {
            mcp: false,
            agent_cli: true,
        },
    );
    assert!(prompt_cli.contains("warmstart-agent delegation_status"));
    assert!(prompt_cli.contains("warmstart-agent task_split --token <token>"));
    assert!(prompt_cli.contains("You may delegate:"));
    assert!(prompt_cli.contains("The person used /delegate:"));
    assert!(prompt_cli.contains("subtask_brief"));

    let prompt_mcp = build_task_prompt_for_caps(
        &daemon.rpc_state,
        &task_on,
        Some(&project),
        &repo,
        false,
        false,
        PromptToolCaps {
            mcp: true,
            agent_cli: false,
        },
    );
    assert!(prompt_mcp.contains("`delegation_status`"));
    assert!(prompt_mcp.contains("`task_split`"));
    assert!(prompt_mcp.contains("The person used /delegate:"));

    let toggled_count: i64 = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select count(*) from task_messages where task_id = ? and event = 'delegation.toggled'",
                (&task_id,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(toggled_count, 1);

    daemon.shutdown().await;
}

#[tokio::test]
async fn merge_branch_waiting_on_leased_parent_does_not_flap_or_starve_siblings() {
    let tmp = TempDir::new("t1772-no-flap");
    let repo = tmp.0.join("loomfs");
    init_git_repo(&repo);

    let parent_branch = "warmstart/t1755-parent";
    run_git(&repo, &["branch", parent_branch, "main"]);

    let daemon = start_test_daemon(&tmp).await;
    let project = seed_project(
        &daemon,
        &repo,
        "loomfs",
        json!({
            "landing": { "finish": "commit-and-merge", "target": "main" },
            "check": [],
            "workspaces": { "poolSize": 2 }
        }),
    );

    let pool_dir = PathBuf::from(format!("{}_workspaces", project.root));
    let backend = GitBackend;
    let mut pool = WorktreePool::new(&backend, &repo, &pool_dir).unwrap();
    let slots = pool.ensure(2, "main").unwrap();
    pool.prepare(1, parent_branch, "main").unwrap();
    let slot1 = &slots[0];

    let now = now_ms();
    let parent = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Parent orchestrator".to_string(),
            project_id: Some(project.id.clone()),
            kind: "conversation".to_string(),
            branch: Some(parent_branch.to_string()),
            ..Default::default()
        },
        now,
    )
    .unwrap();

    let child_branch = "warmstart/t1765-metadata";
    let child_sha = make_branch_commit(
        &repo,
        parent_branch,
        child_branch,
        "meta.txt",
        "wal\n",
        "feat: metadata",
    );
    let child = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Phase 0A Metadata".to_string(),
            project_id: Some(project.id.clone()),
            parent_task_id: Some(parent.id.clone()),
            kind: "work".to_string(),
            branch: Some(child_branch.to_string()),
            landing_target: Some(parent_branch.to_string()),
            finish_policy: "inherit".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();

    let mut events_rx = daemon.rpc_state.events_tx.subscribe();
    let lease_guard = daemon
        .rpc_state
        .runtime_tracker
        .try_acquire_workspace_guard(slot1.clone(), "dispatch:t1755".to_string())
        .unwrap();

    // First attempt queues with landing=false and never emits landing=true.
    let spawned = spawn_land_completed_task(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &daemon.rpc_state.check_cache,
        child.id.clone(),
        30_000,
        now,
    );
    assert!(!spawned, "contended MergeBranch task must not spawn a landing worker");
    let queued_row = daemon.db.get_task(&child.id).unwrap().unwrap();
    assert_eq!(queued_row.status, "landing_queued");
    assert!(!daemon.rpc_state.runtime_tracker.is_task_landing(&child.id));

    let mut saw_true = false;
    while let Ok(raw) = events_rx.try_recv() {
        let ev: Value = serde_json::from_str(&raw).unwrap();
        if ev["type"] == "task.changed" && ev["task"]["id"] == child.id && ev["task"]["landing"] == true {
            saw_true = true;
        }
    }
    assert!(!saw_true, "contended MergeBranch must never broadcast landing=true");

    let initial_updated_at = queued_row.updated_at;

    // Repeated ticks and direct land_completed_task calls while leased emit zero events,
    // keep updated_at unchanged, and never flip landing=true.
    for tick in 1..=3 {
        let n = spawn_queued_landings(
            &daemon.rpc_state,
            &daemon.rpc_state.runtime_tracker,
            &daemon.rpc_state.check_cache,
            30_000,
            now + tick * 1_000,
        );
        assert_eq!(n, 0);
        let res = land_completed_task(
            &daemon.rpc_state,
            &daemon.rpc_state.runtime_tracker,
            &daemon.rpc_state.check_cache,
            &child.id,
            30_000,
            now + tick * 1_000 + 500,
        )
        .unwrap();
        assert!(matches!(res, AutoLandResult::Queued { .. }));
    }
    let after_row = daemon.db.get_task(&child.id).unwrap().unwrap();
    assert_eq!(after_row.updated_at, initial_updated_at);
    let mut repeat_events = Vec::new();
    while let Ok(raw) = events_rx.try_recv() {
        let ev: Value = serde_json::from_str(&raw).unwrap();
        if ev["type"] == "task.changed" && ev["task"]["id"] == child.id {
            repeat_events.push(ev);
        }
    }
    assert!(
        repeat_events.is_empty(),
        "expected no redundant task.changed events while contended, got {repeat_events:?}"
    );

    // A sibling queued MergeLocal task targeting `main` behind the contended child is not starved.
    let sibling_branch = "warmstart/t1766-sibling";
    make_branch_commit(
        &repo,
        "main",
        sibling_branch,
        "sibling.txt",
        "ok\n",
        "feat: sibling",
    );
    let sibling = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Uncontended sibling".to_string(),
            project_id: Some(project.id.clone()),
            kind: "work".to_string(),
            branch: Some(sibling_branch.to_string()),
            landing_target: Some("main".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            status: Some(warmstart_protocol::TaskStatus::LandingQueued),
            ..Default::default()
        },
        now + 5_000,
    )
    .unwrap();
    let spawned_sibling = spawn_queued_landings(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &daemon.rpc_state.check_cache,
        30_000,
        now + 6_000,
    );
    assert_eq!(spawned_sibling, 1, "contended child must not starve sibling");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if daemon.db.get_task(&sibling.id).unwrap().unwrap().status == "completed"
            && !daemon.rpc_state.runtime_tracker.is_task_landing(&sibling.id)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        daemon.db.get_task(&sibling.id).unwrap().unwrap().status,
        "completed"
    );

    // Releasing the parent slot lease lets the next tick (or the background scheduler woken by
    // sibling landing) spawn and land the child.
    drop(lease_guard);
    let spawned_child = spawn_queued_landings(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &daemon.rpc_state.check_cache,
        30_000,
        now + 7_000,
    );
    let child_now = daemon.db.get_task(&child.id).unwrap().unwrap();
    assert!(
        spawned_child == 1
            || child_now.status == "completed"
            || daemon.rpc_state.runtime_tracker.is_task_landing(&child.id),
        "expected child to spawn or already be landing/completed after lease release; spawned={spawned_child} status={} landing={} project_holder={:?} trunk_holder={:?} hold_reason={:?}",
        child_now.status,
        daemon.rpc_state.runtime_tracker.is_task_landing(&child.id),
        daemon.rpc_state.runtime_tracker.project_landing_holder(&project.id),
        daemon.rpc_state.runtime_tracker.trunk_holder(&project.id),
        child_now.hold_reason,
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if daemon.db.get_task(&child.id).unwrap().unwrap().status == "completed" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        daemon.db.get_task(&child.id).unwrap().unwrap().status,
        "completed"
    );
    assert_eq!(run_git(&repo, &["rev-parse", parent_branch]), child_sha);

    daemon.shutdown().await;
}

#[tokio::test]
async fn patch_equivalent_merge_branch_child_does_not_queue_behind_live_parent_slot() {
    let tmp = TempDir::new("patch-equiv");
    let repo = tmp.0.join("repo");
    init_git_repo(&repo);
    let pool_dir = tmp.0.join("repo_workspaces");
    let mut pool = WorktreePool::new(&GitBackend, &repo, &pool_dir).unwrap();
    let slots = pool.ensure(1, "main").unwrap();
    let slot1 = slots[0].clone();

    let parent_branch = "warmstart/t1792-parent";
    let child_branch = "warmstart/t1803-child";
    run_git(&repo, &["branch", parent_branch, "main"]);
    let child_sha = make_branch_commit(
        &repo,
        parent_branch,
        child_branch,
        "audit.txt",
        "ty2026 audit\n",
        "feat: ty2026 audit",
    );

    // Parent already cherry-picked the child's patch onto its branch (different SHA, same diff).
    pool.prepare(1, parent_branch, "main").unwrap();
    std::fs::write(slot1.join("parent-note.txt"), "parent work\n").unwrap();
    run_git(&slot1, &["add", "parent-note.txt"]);
    run_git(&slot1, &["commit", "-m", "chore: parent note"]);
    run_git(&slot1, &["cherry-pick", &child_sha]);
    assert_ne!(
        run_git(&repo, &["rev-parse", parent_branch]),
        child_sha,
        "cherry-pick creates a distinct SHA"
    );

    let daemon = start_test_daemon(&tmp).await;
    let project = seed_project(
        &daemon,
        &repo,
        "taxreturn4all-test",
        json!({
            "schema_version": 1,
            "landing": { "finish": "commit-and-merge", "target": "main" },
            "workspaces": { "poolSize": 1, "workspaceRoot": pool_dir.to_string_lossy() }
        }),
    );
    let now = now_ms();
    let parent = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Parent conversation".to_string(),
            project_id: Some(project.id.clone()),
            kind: "conversation".to_string(),
            branch: Some(parent_branch.to_string()),
            finish_policy: "inherit".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let child = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "TY2026 audit child".to_string(),
            project_id: Some(project.id.clone()),
            parent_task_id: Some(parent.id.clone()),
            kind: "work".to_string(),
            branch: Some(child_branch.to_string()),
            landing_target: Some(parent_branch.to_string()),
            finish_policy: "commit-and-merge".to_string(),
            status: Some(warmstart_protocol::TaskStatus::PausedUser),
            ..Default::default()
        },
        now,
    )
    .unwrap();

    // Parent slot is actively leased (simulating live session holding parent branch).
    let _lease_guard = daemon
        .rpc_state
        .runtime_tracker
        .try_acquire_workspace_guard(slot1.clone(), "dispatch:t1792".to_string())
        .unwrap();

    // 1. task.pendingWork reports 0 unlanded commits for the patch-equivalent child branch.
    let pending = call_rpc(&daemon, "task.pendingWork", json!({ "id": child.id }));
    assert_eq!(pending["unlandedCommits"], json!(0), "pendingWork: {pending}");

    // 2. Manual task.land does NOT queue behind the busy parent slot — it holds immediately
    // with empty_commit_guard explaining the matching patch.
    let land_res = call_rpc(&daemon, "task.land", json!({ "id": child.id }));
    assert_eq!(land_res["landed"], json!(false), "land_res: {land_res}");
    assert!(land_res.get("queued").is_none(), "must not queue: {land_res}");
    let after_land = daemon.db.get_task(&child.id).unwrap().unwrap();
    assert_eq!(after_land.status, "awaiting_human");
    assert!(
        after_land
            .hold_reason
            .as_deref()
            .unwrap_or("")
            .contains("already present on"),
        "unexpected hold_reason: {:?}",
        after_land.hold_reason
    );

    // 3. A child already stuck in `landing_queued` is still picked up by `spawn_queued_landings`
    // while the parent slot remains leased, and moves cleanly to `awaiting_human`.
    let mut stuck = after_land;
    stuck.status = "landing_queued".to_string();
    stuck.hold_reason = Some(format!(
        "waiting for workspace '{}' holding '{parent_branch}' to become free",
        slot1.display()
    ));
    stuck.updated_at = now + 1_000;
    daemon.db.update_task(&stuck).unwrap();

    let spawned = spawn_queued_landings(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &daemon.rpc_state.check_cache,
        30_000,
        now + 2_000,
    );
    assert_eq!(spawned, 1, "patch-equivalent queued child must bypass slot wait");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if daemon.db.get_task(&child.id).unwrap().unwrap().status == "awaiting_human"
            && !daemon.rpc_state.runtime_tracker.is_task_landing(&child.id)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let settled = daemon.db.get_task(&child.id).unwrap().unwrap();
    assert_eq!(settled.status, "awaiting_human");
    assert!(
        settled
            .hold_reason
            .as_deref()
            .unwrap_or("")
            .contains("already present on"),
        "unexpected hold_reason: {:?}",
        settled.hold_reason
    );

    daemon.shutdown().await;
}
