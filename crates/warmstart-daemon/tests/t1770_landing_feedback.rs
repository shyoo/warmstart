//! Integration tests for t1770:
//! 1. `task.landConversation` broadcasts live `landingProgress` transitions (`preparing`,
//!    `running_checks` with command/step/totalSteps, then cleared on finish), appends
//!    `landing.landed`, advances `branch_unit`, keeps the conversation open (`awaiting_human`),
//!    and reports `unlandedCommits: 0` in `task.pendingWork`.
//! 2. Manual `task.land` uses the unified `auto_land` pipeline: reads fresh `.warmstart/project.json`
//!    checks from disk, rebases cleanly over non-conflicting `main` movement, runs checks with live
//!    `landingProgress`, merges and pushes to `origin/main` under `commit-and-push`, deletes the
//!    branch, appends `landing.landed`, and completes the task. On failing check, it returns
//!    `{ landed: false, reason }`, records `landing.failed`, and stays `awaiting_human` (no
//!    automatic agent resolve-and-retry).
//! 3. Manual `task.land` on an open conversation (`kind: "conversation"`, `finishPolicy: "inherit"`)
//!    routes through `land_conversation_task`, appends `landing.landed`, advances `branch_unit`, and
//!    keeps `status == "awaiting_human"`.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::rpc::dispatch_rpc;
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::NewProject;
use warmstart_protocol::{RpcId, RpcRequest, RpcResponse, TaskStatus};
use warmstart_vcs::{GitBackend, WorktreePool};
use warmstart_workflow::lifecycle::{create_task, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let dir = warmstart_os::canonical_path(base.join(format!("t1770-{tag}-{short_id}")));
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
    std::fs::write(dir.join("README.md"), "hello\n").expect("write README.md");
    run_git(dir, &["add", "README.md"]);
    run_git(dir, &["commit", "-m", "init"]);
}

fn init_git_repo_with_origin(repo: &Path, origin: &Path) {
    std::fs::create_dir_all(origin).expect("create origin dir");
    run_git(origin, &["init", "--bare", "-b", "main"]);
    init_git_repo(repo);
    run_git(repo, &["remote", "add", "origin", &origin.to_string_lossy()]);
    run_git(repo, &["push", "-u", "origin", "main"]);
}

async fn start_test_daemon(tmp: &TempDir) -> RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        token: None,
        version: "0.3.18-t1770".to_string(),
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

fn insert_project(
    daemon: &RunningDaemon,
    name: &str,
    root: &Path,
    vcs: &str,
    config: Value,
) -> warmstart_db::Project {
    let mut project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: name.to_string(),
            root: root.to_string_lossy().into_owned(),
            vcs: vcs.to_string(),
            created_at: now_ms(),
        })
        .expect("insert project");
    project.config_json = config.to_string();
    daemon.db.update_project(&project).expect("update project");
    project
}

fn write_project_config(root: &Path, config: &Value) {
    let dir = root.join(".warmstart");
    std::fs::create_dir_all(&dir).expect("mkdir .warmstart");
    std::fs::write(
        dir.join("project.json"),
        serde_json::to_string_pretty(config).unwrap(),
    )
    .expect("write project.json");
}

fn collect_task_events(
    rx: &mut tokio::sync::broadcast::Receiver<std::sync::Arc<str>>,
    task_id: &str,
) -> Vec<Value> {
    let mut out = Vec::new();
    while let Ok(raw) = rx.try_recv() {
        let Ok(msg) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if msg["type"] == json!("task.changed") && msg["task"]["id"] == json!(task_id) {
            out.push(msg["task"].clone());
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversation_land_broadcasts_landing_progress_and_appends_landed_message() {
    let tmp = TempDir::new("conv-progress");
    let daemon = start_test_daemon(&tmp).await;
    let repo = tmp.0.join("repo");
    let pool_dir = tmp.0.join("pool");
    init_git_repo(&repo);

    let check_cmd = r#"node -e "setTimeout(() => console.log('ok'), 150)""#;
    let cfg = json!({
        "landing": { "finish": "commit-and-merge", "target": "main" },
        "workspaces": { "root": pool_dir.to_string_lossy(), "poolSize": 1 },
        "check": [check_cmd]
    });
    write_project_config(&repo, &cfg);
    run_git(&repo, &["add", ".warmstart/project.json"]);
    run_git(&repo, &["commit", "-m", "add project config"]);
    let project = insert_project(&daemon, "conv-progress", &repo, "git", cfg);

    let mut pool = WorktreePool::new(&GitBackend, &repo, &pool_dir).expect("open pool");
    pool.ensure(1, "main").expect("ensure pool");
    let slot_path = pool_dir.join("ws1");

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Conversation progress".to_string(),
            project_id: Some(project.id.clone()),
            kind: "conversation".to_string(),
            finish_policy: "inherit".to_string(),
            status: Some(TaskStatus::AwaitingHuman),
            ..Default::default()
        },
        now_ms(),
    )
    .expect("create task");
    let branch = format!("warmstart/t{}-conversation-progress", task.seq);
    let mut t = task.clone();
    t.branch = Some(branch.clone());
    daemon.db.update_task(&t).expect("set branch");

    run_git(&slot_path, &["switch", "-c", &branch, "main"]);
    std::fs::write(slot_path.join("feature.txt"), "hello\n").expect("write feature.txt");
    run_git(&slot_path, &["add", "feature.txt"]);
    run_git(&slot_path, &["commit", "-m", "add feature"]);

    let mut rx = daemon.rpc_state.events_tx.subscribe();
    let rpc_state = daemon.rpc_state.clone();
    let task_id = task.id.clone();
    let res = tokio::task::spawn_blocking(move || {
        let (status, resp) = dispatch_rpc(
            &rpc_state,
            &RpcRequest {
                id: RpcId::Number(1),
                method: "task.landConversation".to_string(),
                params: Some(json!({ "id": task_id, "finishPolicy": "commit-and-merge" })),
            },
        );
        assert_eq!(status, 200);
        match resp {
            RpcResponse::Ok(ok) => ok.result,
            RpcResponse::Err(err) => panic!("task.landConversation failed: {err:?}"),
        }
    })
    .await
    .expect("join landConversation");
    assert_eq!(res["ok"], json!(true), "land result: {res}");
    assert_eq!(res["landed"], json!(true), "land result: {res}");

    let events = collect_task_events(&mut rx, &task.id);
    assert!(
        events.iter().any(|e| {
            e["landing"] == json!(true) && e["landingProgress"]["phase"] == json!("preparing")
        }),
        "expected preparing landingProgress event, got: {events:?}"
    );
    assert!(
        events.iter().any(|e| {
            e["landing"] == json!(true)
                && e["landingProgress"]["phase"] == json!("running_checks")
                && e["landingProgress"]["command"] == json!(check_cmd)
                && e["landingProgress"]["step"] == json!(1)
                && e["landingProgress"]["totalSteps"] == json!(1)
        }),
        "expected running_checks landingProgress event, got: {events:?}"
    );
    let last = events.last().expect("at least one task.changed event");
    assert_eq!(last["landing"], json!(false), "final event: {last}");
    assert!(
        last.get("landingProgress").is_none(),
        "final event must omit landingProgress: {last}"
    );

    let detail = call_rpc(&daemon, "task.get", json!({ "id": task.id }));
    assert_eq!(detail["task"]["status"], json!("awaiting_human"));
    assert_eq!(detail["task"]["branchUnit"], json!(2));
    assert_eq!(
        detail["task"]["branch"],
        json!(format!("warmstart/t{}.2-conversation-progress", task.seq))
    );
    let msgs = detail["messages"].as_array().expect("messages");
    let landed_msg = msgs
        .iter()
        .find(|m| m["event"] == json!("landing.landed"))
        .expect("expected landing.landed message");
    assert!(
        !landed_msg["text"].as_str().unwrap_or("").is_empty(),
        "landing.landed text should be non-empty"
    );
    assert!(
        !landed_msg["detail"].as_str().unwrap_or("").is_empty(),
        "landing.landed detail should be non-empty"
    );

    let pending = call_rpc(&daemon, "task.pendingWork", json!({ "id": task.id }));
    assert_eq!(pending["unlandedCommits"], json!(0), "pending: {pending}");

    let _ = call_rpc(&daemon, "daemon.stop", Value::Null);
    daemon.wait_for_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_task_land_runs_checks_rebases_pushes_and_records_messages() {
    let tmp = TempDir::new("manual-land");
    let daemon = start_test_daemon(&tmp).await;
    let repo = tmp.0.join("repo");
    let origin = tmp.0.join("origin.git");
    init_git_repo_with_origin(&repo, &origin);

    let pass_cmd = r#"node -e "process.exit(0)""#;
    let disk_cfg = json!({
        "landing": { "finish": "commit-and-push", "target": "main", "repoTrust": "own" },
        "check": [pass_cmd]
    });
    write_project_config(&repo, &disk_cfg);
    run_git(&repo, &["add", ".warmstart/project.json"]);
    run_git(&repo, &["commit", "-m", "add config"]);
    run_git(&repo, &["push", "origin", "main"]);

    // Intentionally leave DB cache stale/empty to prove fresh on-disk config is read.
    let project = insert_project(
        &daemon,
        "manual-land",
        &repo,
        "git",
        json!({ "landing": { "finish": "commit-and-push", "target": "main" } }),
    );

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Manual push task".to_string(),
            project_id: Some(project.id.clone()),
            kind: "work".to_string(),
            finish_policy: "commit-and-push".to_string(),
            status: Some(TaskStatus::AwaitingHuman),
            ..Default::default()
        },
        now_ms(),
    )
    .expect("create task");
    let branch = format!("warmstart/t{}-manual-push", task.seq);
    let mut t = task.clone();
    t.branch = Some(branch.clone());
    daemon.db.update_task(&t).expect("set branch");

    // Branch adds feature.txt; main advances non-conflictingly with other.txt.
    run_git(&repo, &["checkout", "-b", &branch, "main"]);
    std::fs::write(repo.join("feature.txt"), "feature\n").expect("write feature.txt");
    run_git(&repo, &["add", "feature.txt"]);
    run_git(&repo, &["commit", "-m", "add feature"]);
    run_git(&repo, &["checkout", "main"]);
    std::fs::write(repo.join("other.txt"), "other\n").expect("write other.txt");
    run_git(&repo, &["add", "other.txt"]);
    run_git(&repo, &["commit", "-m", "advance main"]);

    let mut rx = daemon.rpc_state.events_tx.subscribe();
    let res = call_rpc(&daemon, "task.land", json!({ "id": task.id }));
    assert_eq!(res["landed"], json!(true), "manual task.land: {res}");
    assert_eq!(res["task"]["status"], json!("completed"));

    // Verify rebase, check progress, merge, push to origin, and branch deletion.
    let events = collect_task_events(&mut rx, &task.id);
    assert!(
        events
            .iter()
            .any(|e| e["landingProgress"]["phase"] == json!("rebasing")),
        "expected rebasing phase event: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["landingProgress"]["phase"] == json!("running_checks")
                && e["landingProgress"]["command"] == json!(pass_cmd)),
        "expected running_checks phase event: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["landingProgress"]["phase"] == json!("pushing")),
        "expected pushing phase event: {events:?}"
    );
    assert_eq!(
        run_git(&repo, &["rev-parse", "main"]),
        run_git(&origin, &["rev-parse", "main"]),
        "commit-and-push must push main to origin"
    );
    assert!(
        run_git(&repo, &["branch", "--list", &branch]).is_empty(),
        "landed branch should be deleted"
    );
    let detail = call_rpc(&daemon, "task.get", json!({ "id": task.id }));
    assert!(
        detail["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["event"] == json!("landing.landed")),
        "expected landing.landed message"
    );

    // Failing check on manual task.land must NOT auto-retry into ready.
    let fail_cmd = r#"node -e "console.error('boom'); process.exit(1)""#;
    write_project_config(
        &repo,
        &json!({
            "landing": { "finish": "commit-and-merge", "target": "main" },
            "check": [fail_cmd]
        }),
    );
    run_git(&repo, &["add", ".warmstart/project.json"]);
    run_git(&repo, &["commit", "-m", "failing check"]);

    let fail_task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Failing check manual task".to_string(),
            project_id: Some(project.id.clone()),
            kind: "work".to_string(),
            finish_policy: "commit-and-merge".to_string(),
            status: Some(TaskStatus::AwaitingHuman),
            ..Default::default()
        },
        now_ms(),
    )
    .expect("create fail task");
    let fail_branch = format!("warmstart/t{}-failing-check", fail_task.seq);
    let mut ft = fail_task.clone();
    ft.branch = Some(fail_branch.clone());
    daemon.db.update_task(&ft).expect("set fail branch");

    run_git(&repo, &["checkout", "-b", &fail_branch, "main"]);
    std::fs::write(repo.join("bad.txt"), "bad\n").expect("write bad.txt");
    run_git(&repo, &["add", "bad.txt"]);
    run_git(&repo, &["commit", "-m", "bad commit"]);
    run_git(&repo, &["checkout", "main"]);

    let fail_res = call_rpc(&daemon, "task.land", json!({ "id": fail_task.id }));
    assert_eq!(fail_res["landed"], json!(false), "expected refusal: {fail_res}");
    assert!(
        fail_res["reason"].as_str().unwrap_or("").contains("boom"),
        "expected check output in reason: {fail_res}"
    );
    assert_eq!(
        fail_res["task"]["status"],
        json!("awaiting_human"),
        "manual task.land must not auto-retry into ready: {fail_res}"
    );
    let fail_detail = call_rpc(&daemon, "task.get", json!({ "id": fail_task.id }));
    assert!(
        fail_detail["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["event"] == json!("landing.failed")),
        "expected landing.failed message"
    );

    let _ = call_rpc(&daemon, "daemon.stop", Value::Null);
    daemon.wait_for_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_task_land_on_open_conversation_keeps_conversation_open() {
    let tmp = TempDir::new("manual-open-conv");
    let daemon = start_test_daemon(&tmp).await;
    let repo = tmp.0.join("repo");
    init_git_repo(&repo);

    let cfg = json!({
        "landing": { "finish": "commit-and-merge", "target": "main" }
    });
    write_project_config(&repo, &cfg);
    run_git(&repo, &["add", ".warmstart/project.json"]);
    run_git(&repo, &["commit", "-m", "add config"]);
    let project = insert_project(&daemon, "open-conv", &repo, "git", cfg);

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Open conversation manual land".to_string(),
            project_id: Some(project.id.clone()),
            kind: "conversation".to_string(),
            finish_policy: "inherit".to_string(),
            status: Some(TaskStatus::AwaitingHuman),
            ..Default::default()
        },
        now_ms(),
    )
    .expect("create task");
    let branch = format!("warmstart/t{}-open-conv", task.seq);
    let mut t = task.clone();
    t.branch = Some(branch.clone());
    daemon.db.update_task(&t).expect("set branch");

    run_git(&repo, &["checkout", "-b", &branch, "main"]);
    std::fs::write(repo.join("notes.md"), "note\n").expect("write notes.md");
    run_git(&repo, &["add", "notes.md"]);
    run_git(&repo, &["commit", "-m", "add note"]);
    run_git(&repo, &["checkout", "main"]);

    let res = call_rpc(&daemon, "task.land", json!({ "id": task.id }));
    assert_eq!(res["landed"], json!(true), "open conv task.land: {res}");
    assert_eq!(res["task"]["status"], json!("awaiting_human"));
    assert_eq!(res["task"]["branchUnit"], json!(2));
    assert_eq!(
        res["task"]["branch"],
        json!(format!("warmstart/t{}.2-open-conv", task.seq))
    );
    let detail = call_rpc(&daemon, "task.get", json!({ "id": task.id }));
    assert!(
        detail["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["event"] == json!("landing.landed")),
        "expected landing.landed message"
    );

    let _ = call_rpc(&daemon, "daemon.stop", Value::Null);
    daemon.wait_for_shutdown().await;
}
