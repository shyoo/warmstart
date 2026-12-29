//! Integration tests for t1764:
//! 1. `task.landConversation` on a rebase conflict returns structured `{ ok: false, landed: false, reason }`
//!    naming conflicted files, leaves no stuck rebase/merge, records `holdReason` and `landing.failed`,
//!    and enables `task.resolveRetry` on the conversation.
//! 2. `task.landConversation` rebases cleanly over non-conflicting trunk movement, runs fresh project
//!    checks from disk, advances `branch_unit`/`branch`, records `task_commits` and `landing.landed`,
//!    keeps `task.status` open (`awaiting_human`), preserves untracked files in the pool worktree,
//!    refuses tracked modifications, and records check failures cleanly.
//! 3. On a colocated `jj` repository, `task.landConversation` keeps trunk Git `HEAD` attached to
//!    `main` and the Git index clean on both conflict and success (regression guard for `t1762`).
//! 4. `agent.land` accepts `inherit` and `commit-and-merge` (rebasing cleanly, advancing
//!    `branch_unit`, recording `task_commits`, and keeping the conversation open).

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::rpc::dispatch_rpc;
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::{NewProject, NewRun, NewSession, NewWorker};
use warmstart_protocol::{RpcId, RpcRequest, RpcResponse, TaskStatus};
use warmstart_vcs::{GitBackend, VcsBackend, WorktreePool};
use warmstart_workflow::lifecycle::{create_task, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let dir = warmstart_os::canonical_path(base.join(format!("t1764-{tag}-{short_id}")));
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

fn git_status_raw(dir: &Path) -> String {
    let out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output()
        .expect("run git status");
    assert!(out.status.success(), "git status failed in {}", dir.display());
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn run_jj(dir: &Path, args: &[&str]) {
    let out = Command::new("jj")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run jj");
    assert!(
        out.status.success(),
        "jj {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("create git repo dir");
    run_git(dir, &["init", "-b", "main"]);
    run_git(dir, &["config", "user.email", "test@warmstart.local"]);
    run_git(dir, &["config", "user.name", "Warmstart Test"]);
    std::fs::write(dir.join("HANDOFF.md"), "line 1\n").expect("write HANDOFF.md");
    std::fs::write(dir.join("README.md"), "hello\n").expect("write README.md");
    run_git(dir, &["add", "HANDOFF.md", "README.md"]);
    run_git(dir, &["commit", "-m", "init"]);
}

async fn start_test_daemon(tmp: &TempDir) -> RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        token: None,
        version: "0.3.18-t1764".to_string(),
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
    std::fs::write(dir.join("project.json"), serde_json::to_string_pretty(config).unwrap())
        .expect("write project.json");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn land_conversation_conflict_returns_structured_refusal_sets_hold_reason_and_enables_resolve_retry()
{
    let tmp = TempDir::new("conflict");
    let daemon = start_test_daemon(&tmp).await;
    let repo = tmp.0.join("repo");
    let pool_dir = tmp.0.join("pool");
    init_git_repo(&repo);

    let cfg = json!({
        "landing": { "finish": "commit-and-merge", "target": "main" },
        "workspaces": { "root": pool_dir.to_string_lossy(), "poolSize": 1 }
    });
    let project = insert_project(&daemon, "conv-conflict", &repo, "git", cfg);

    let mut pool = WorktreePool::new(&GitBackend, &repo, &pool_dir).expect("open pool");
    pool.ensure(1, "main").expect("ensure pool");
    let slot_path = pool_dir.join("ws1");

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Conversation conflict".to_string(),
            project_id: Some(project.id.clone()),
            kind: "conversation".to_string(),
            finish_policy: "inherit".to_string(),
            status: Some(TaskStatus::AwaitingHuman),
            ..Default::default()
        },
        now_ms(),
    )
    .expect("create task");
    let branch = format!("warmstart/t{}-conversation-conflict", task.seq);
    let mut t = task.clone();
    t.branch = Some(branch.clone());
    daemon.db.update_task(&t).expect("set branch");

    // Conversation modifies HANDOFF.md on its pooled branch.
    run_git(&slot_path, &["switch", "-c", &branch, "main"]);
    std::fs::write(slot_path.join("HANDOFF.md"), "conversation change\n").expect("write branch");
    run_git(&slot_path, &["add", "HANDOFF.md"]);
    run_git(&slot_path, &["commit", "-m", "conversation edit"]);

    // Main moves forward with a conflicting edit on HANDOFF.md.
    std::fs::write(repo.join("HANDOFF.md"), "trunk change\n").expect("write main");
    run_git(&repo, &["add", "HANDOFF.md"]);
    run_git(&repo, &["commit", "-m", "trunk edit"]);
    let main_sha_before = run_git(&repo, &["rev-parse", "main"]);

    let res = call_rpc(
        &daemon,
        "task.landConversation",
        json!({ "id": task.id, "finishPolicy": "commit-and-merge" }),
    );
    assert_eq!(res["ok"], json!(false), "expected refusal: {res}");
    assert_eq!(res["landed"], json!(false), "expected landed=false: {res}");
    let reason = res["reason"].as_str().unwrap_or("");
    assert!(reason.to_ascii_lowercase().contains("conflict"), "reason: {reason}");
    assert!(reason.contains("HANDOFF.md"), "reason should name HANDOFF.md: {reason}");

    assert!(git_status_raw(&repo).is_empty(), "trunk must stay clean");
    assert!(git_status_raw(&slot_path).is_empty(), "pool worktree must have rebase aborted");
    assert_eq!(run_git(&repo, &["rev-parse", "main"]), main_sha_before);

    let detail = call_rpc(&daemon, "task.get", json!({ "id": task.id }));
    assert_eq!(detail["task"]["status"], json!("awaiting_human"));
    assert_eq!(detail["task"]["branchUnit"], json!(1));
    assert!(
        detail["task"]["holdReason"]
            .as_str()
            .unwrap_or("")
            .contains("HANDOFF.md"),
        "holdReason should mention HANDOFF.md: {}",
        detail["task"]["holdReason"]
    );
    let msgs = detail["messages"].as_array().expect("messages");
    assert!(
        msgs.iter().any(|m| m["event"] == json!("landing.failed")
            && m["text"].as_str().unwrap_or("").contains("HANDOFF.md")),
        "expected landing.failed message mentioning HANDOFF.md: {msgs:?}"
    );

    let retry = call_rpc(&daemon, "task.resolveRetry", json!({ "id": task.id }));
    assert_eq!(retry["started"], json!(true), "resolveRetry: {retry}");
    assert_eq!(retry["task"]["status"], json!("ready"));
    let detail_after = call_rpc(&daemon, "task.get", json!({ "id": task.id }));
    let msgs_after = detail_after["messages"].as_array().expect("messages after");
    assert!(
        msgs_after.iter().any(|m| m["role"] == json!("human")
            && m["text"].as_str().unwrap_or("").contains("git rebase main")),
        "expected rebase instruction message: {msgs_after:?}"
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn land_conversation_rebases_cleanly_runs_checks_advances_branch_and_preserves_untracked() {
    let tmp = TempDir::new("rebase-ok");
    let daemon = start_test_daemon(&tmp).await;
    let repo = tmp.0.join("repo");
    let pool_dir = tmp.0.join("pool");
    init_git_repo(&repo);

    let pass_check = if cfg!(windows) {
        "cmd /d /c \"if exist feature.txt (exit 0) else (exit 1)\""
    } else {
        "test -f feature.txt"
    };
    let fail_check = if cfg!(windows) {
        "cmd /d /c \"echo intentional-check-failure && exit 1\""
    } else {
        "echo intentional-check-failure && exit 1"
    };
    let cfg = json!({
        "check": [pass_check],
        "landing": { "finish": "commit-and-merge", "target": "main" },
        "workspaces": { "root": pool_dir.to_string_lossy(), "poolSize": 1 }
    });
    let project = insert_project(&daemon, "conv-rebase", &repo, "git", cfg.clone());
    // Write on-disk project.json so fresh disk reload reads the check command.
    write_project_config(&repo, &cfg);
    run_git(&repo, &["add", ".warmstart/project.json"]);
    run_git(&repo, &["commit", "-m", "add project config"]);

    let mut pool = WorktreePool::new(&GitBackend, &repo, &pool_dir).expect("open pool");
    pool.ensure(1, "main").expect("ensure pool");
    let slot_path = pool_dir.join("ws1");

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Conversation rebase".to_string(),
            project_id: Some(project.id.clone()),
            kind: "conversation".to_string(),
            finish_policy: "inherit".to_string(),
            status: Some(TaskStatus::AwaitingHuman),
            ..Default::default()
        },
        now_ms(),
    )
    .expect("create task");
    let branch = format!("warmstart/t{}-conversation-rebase", task.seq);
    let mut t = task.clone();
    t.branch = Some(branch.clone());
    daemon.db.update_task(&t).expect("set branch");

    // Conversation commits feature.txt and keeps an untracked scratch file.
    run_git(&slot_path, &["switch", "-c", &branch, "main"]);
    std::fs::write(slot_path.join("feature.txt"), "feat\n").expect("write feature.txt");
    run_git(&slot_path, &["add", "feature.txt"]);
    run_git(&slot_path, &["commit", "-m", "add feature"]);
    std::fs::write(slot_path.join("notes.tmp"), "keep untracked\n").expect("write untracked");

    // Non-conflicting commit lands on main.
    std::fs::write(repo.join("trunk-only.txt"), "trunk\n").expect("write trunk-only.txt");
    run_git(&repo, &["add", "trunk-only.txt"]);
    run_git(&repo, &["commit", "-m", "trunk move"]);

    // 1. Tracked dirty file in pool worktree must be refused cleanly.
    std::fs::write(slot_path.join("README.md"), "dirty tracked\n").expect("dirty README");
    let dirty_res = call_rpc(
        &daemon,
        "task.landConversation",
        json!({ "id": task.id, "finishPolicy": "commit-and-merge" }),
    );
    assert_eq!(dirty_res["ok"], json!(false), "dirty tracked: {dirty_res}");
    assert!(
        dirty_res["reason"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("tracked"),
        "expected tracked-changes reason: {dirty_res}"
    );
    run_git(&slot_path, &["checkout", "--", "README.md"]);

    // 2. Failing on-disk check command refuses cleanly with checksFailed-classifiable holdReason.
    let mut failing_cfg = cfg.clone();
    failing_cfg["check"] = json!([fail_check]);
    write_project_config(&repo, &failing_cfg);
    run_git(&repo, &["add", ".warmstart/project.json"]);
    run_git(&repo, &["commit", "-m", "set failing check"]);
    let check_fail_res = call_rpc(
        &daemon,
        "task.landConversation",
        json!({ "id": task.id, "finishPolicy": "commit-and-merge" }),
    );
    assert_eq!(check_fail_res["ok"], json!(false), "check fail: {check_fail_res}");
    let check_reason = check_fail_res["reason"].as_str().unwrap_or("");
    assert!(
        check_reason.to_ascii_lowercase().contains("check failed"),
        "expected check failed reason: {check_reason}"
    );
    assert!(
        check_reason.contains("intentional-check-failure"),
        "expected check output tail: {check_reason}"
    );
    let detail_fail = call_rpc(&daemon, "task.get", json!({ "id": task.id }));
    assert!(
        detail_fail["task"]["holdReason"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("check failed"),
        "holdReason after check failure: {}",
        detail_fail["task"]["holdReason"]
    );

    // 3. Restore passing check command and land cleanly.
    write_project_config(&repo, &cfg);
    run_git(&repo, &["add", ".warmstart/project.json"]);
    run_git(&repo, &["commit", "-m", "restore passing check"]);
    let res = call_rpc(
        &daemon,
        "task.landConversation",
        json!({ "id": task.id, "finishPolicy": "commit-and-merge" }),
    );
    assert_eq!(res["ok"], json!(true), "land ok: {res}");
    assert_eq!(res["landed"], json!(true), "landed: {res}");
    assert_eq!(res["branchUnit"], json!(2), "branchUnit: {res}");
    let next_branch = res["branch"].as_str().expect("next branch").to_string();
    assert!(
        next_branch.starts_with(&format!("warmstart/t{}.2-", task.seq)),
        "next branch: {next_branch}"
    );

    assert!(repo.join("feature.txt").is_file(), "feature.txt must be on main");
    assert!(repo.join("trunk-only.txt").is_file(), "trunk-only.txt must remain on main");
    assert!(
        !GitBackend.branch_exists(&repo, &branch).expect("branch_exists"),
        "old branch should be deleted"
    );
    assert_eq!(
        run_git(&slot_path, &["symbolic-ref", "-q", "--short", "HEAD"]),
        next_branch,
        "pool worktree should advance to next numbered branch"
    );
    assert_eq!(
        std::fs::read_to_string(slot_path.join("notes.tmp")).expect("untracked preserved"),
        "keep untracked\n"
    );

    let detail = call_rpc(&daemon, "task.get", json!({ "id": task.id }));
    assert_eq!(detail["task"]["status"], json!("awaiting_human"));
    assert!(detail["task"]["holdReason"].is_null(), "holdReason must clear after landing");
    assert_eq!(detail["task"]["branch"], json!(next_branch));
    assert_eq!(detail["commits"].as_array().expect("commits").len(), 1);
    let msgs = detail["messages"].as_array().expect("messages");
    assert!(
        msgs.iter().any(|m| m["event"] == json!("landing.landed")),
        "expected landing.landed message: {msgs:?}"
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn land_conversation_colocated_jj_conflict_and_success_keep_trunk_on_main() {
    if warmstart_os::which("jj").is_none() {
        eprintln!("skipping jj test: jj not on PATH");
        return;
    }
    let tmp = TempDir::new("jj-conv");
    let daemon = start_test_daemon(&tmp).await;
    let repo = tmp.0.join("repo");
    let pool_dir = tmp.0.join("pool");
    init_git_repo(&repo);
    run_jj(&repo, &["git", "init", "--colocate", &repo.to_string_lossy()]);
    run_git(&repo, &["switch", "main"]);

    let cfg = json!({
        "landing": { "finish": "commit-and-merge", "target": "main" },
        "workspaces": { "root": pool_dir.to_string_lossy(), "poolSize": 1 }
    });
    let project = insert_project(&daemon, "conv-jj", &repo, "jj", cfg);

    let mut pool = WorktreePool::new(&GitBackend, &repo, &pool_dir).expect("open pool");
    pool.ensure(1, "main").expect("ensure pool");
    let slot_path = pool_dir.join("ws1");

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Colocated jj conversation".to_string(),
            project_id: Some(project.id.clone()),
            kind: "conversation".to_string(),
            finish_policy: "inherit".to_string(),
            status: Some(TaskStatus::AwaitingHuman),
            ..Default::default()
        },
        now_ms(),
    )
    .expect("create task");
    let branch = format!("warmstart/t{}-colocated-jj", task.seq);
    let mut t = task.clone();
    t.branch = Some(branch.clone());
    daemon.db.update_task(&t).expect("set branch");

    // 1. Conflicting edit on HANDOFF.md.
    run_git(&slot_path, &["switch", "-c", &branch, "main"]);
    std::fs::write(slot_path.join("HANDOFF.md"), "jj conv edit\n").expect("write branch");
    run_git(&slot_path, &["add", "HANDOFF.md"]);
    run_git(&slot_path, &["commit", "-m", "jj conv conflict"]);

    std::fs::write(repo.join("HANDOFF.md"), "jj trunk edit\n").expect("write main");
    run_git(&repo, &["add", "HANDOFF.md"]);
    run_git(&repo, &["commit", "-m", "jj trunk conflict"]);
    let main_before = run_git(&repo, &["rev-parse", "main"]);

    let conflict_res = call_rpc(
        &daemon,
        "task.landConversation",
        json!({ "id": task.id, "finishPolicy": "commit-and-merge" }),
    );
    assert_eq!(conflict_res["ok"], json!(false), "jj conflict: {conflict_res}");
    assert!(
        conflict_res["reason"].as_str().unwrap_or("").contains("HANDOFF.md"),
        "expected HANDOFF.md in reason: {conflict_res}"
    );
    assert_eq!(run_git(&repo, &["rev-parse", "main"]), main_before);
    assert_eq!(
        run_git(&repo, &["symbolic-ref", "-q", "--short", "HEAD"]),
        "main",
        "trunk HEAD must stay on main after conflict"
    );
    assert!(git_status_raw(&repo).is_empty(), "trunk must stay clean after conflict");

    // 2. Replace branch with a non-conflicting change and land cleanly.
    run_git(&slot_path, &["reset", "--hard", "main"]);
    std::fs::write(slot_path.join("jj-feature.txt"), "jj ok\n").expect("write jj feature");
    run_git(&slot_path, &["add", "jj-feature.txt"]);
    run_git(&slot_path, &["commit", "-m", "add jj feature"]);

    let ok_res = call_rpc(
        &daemon,
        "task.landConversation",
        json!({ "id": task.id, "finishPolicy": "commit-and-merge" }),
    );
    assert_eq!(ok_res["ok"], json!(true), "jj land ok: {ok_res}");
    assert_eq!(ok_res["landed"], json!(true), "jj landed: {ok_res}");
    assert_eq!(ok_res["branchUnit"], json!(2));
    assert!(repo.join("jj-feature.txt").is_file(), "jj-feature.txt must be on main");
    // Regression guard for t1762: trunk HEAD must stay attached to main and git index clean.
    assert_eq!(
        run_git(&repo, &["symbolic-ref", "-q", "--short", "HEAD"]),
        "main",
        "trunk HEAD must stay attached to main after jj conversation landing"
    );
    assert!(
        git_status_raw(&repo).is_empty(),
        "trunk git status must stay clean after jj conversation landing, got: {}",
        git_status_raw(&repo)
    );

    let detail = call_rpc(&daemon, "task.get", json!({ "id": task.id }));
    assert!(
        detail["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .any(|m| m["event"] == json!("landing.landed")),
        "expected landing.landed message"
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_land_accepts_inherit_and_commit_and_merge_and_rebases() {
    let tmp = TempDir::new("agent-land");
    let daemon = start_test_daemon(&tmp).await;
    let repo = tmp.0.join("repo");
    let pool_dir = tmp.0.join("pool");
    init_git_repo(&repo);

    let cfg = json!({
        "landing": { "finish": "commit-and-merge", "target": "main" },
        "workspaces": { "root": pool_dir.to_string_lossy(), "poolSize": 1 }
    });
    let project = insert_project(&daemon, "agent-land-proj", &repo, "git", cfg);

    let mut pool = WorktreePool::new(&GitBackend, &repo, &pool_dir).expect("open pool");
    pool.ensure(1, "main").expect("ensure pool");
    let slot_path = pool_dir.join("ws1");

    let iso = tmp.0.join("iso");
    std::fs::create_dir_all(&iso).unwrap();
    let now = now_ms();
    let worker = daemon
        .db
        .insert_worker(&NewWorker {
            id: "w-agent-land".to_string(),
            adapter_id: "claude-code".to_string(),
            label: "AgentLandWorker".to_string(),
            isolation_root: iso.to_string_lossy().into_owned(),
            created_at: now,
        })
        .expect("insert worker");

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Agent land inherit".to_string(),
            project_id: Some(project.id.clone()),
            kind: "conversation".to_string(),
            finish_policy: "inherit".to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        now,
    )
    .expect("create task");
    let branch = format!("warmstart/t{}-agent-land-inherit", task.seq);
    let mut t = task.clone();
    t.branch = Some(branch.clone());
    daemon.db.update_task(&t).expect("set branch");

    let sess_id = "sess-agent-land-1";
    daemon
        .db
        .insert_session(&NewSession {
            id: sess_id.to_string(),
            worker_id: worker.id.clone(),
            adapter_id: worker.adapter_id.clone(),
            transport: "stream".to_string(),
            project_id: Some(project.id.clone()),
            cwd: slot_path.to_string_lossy().into_owned(),
            state: "live".to_string(),
            model: Some("claude-sonnet-4".to_string()),
            effort: None,
            started_at: now,
        })
        .expect("insert session");
    daemon
        .db
        .insert_run(&NewRun {
            id: "run-agent-land-1".to_string(),
            task_id: Some(task.id.clone()),
            project_id: Some(project.id.clone()),
            worker_id: worker.id.clone(),
            session_id: Some(sess_id.to_string()),
            adapter_id: Some(worker.adapter_id.clone()),
            model: Some("claude-sonnet-4".to_string()),
            started_at: now,
        })
        .expect("insert run");

    // 1. Omitted finishPolicy (inherits project's commit-and-merge) over diverged main.
    run_git(&slot_path, &["switch", "-c", &branch, "main"]);
    std::fs::write(slot_path.join("first.txt"), "one\n").expect("write first");
    run_git(&slot_path, &["add", "first.txt"]);
    run_git(&slot_path, &["commit", "-m", "first commit"]);

    std::fs::write(repo.join("main-1.txt"), "m1\n").expect("write main-1");
    run_git(&repo, &["add", "main-1.txt"]);
    run_git(&repo, &["commit", "-m", "main move 1"]);

    let res1 = call_rpc(
        &daemon,
        "agent.land",
        json!({ "sessionId": sess_id, "summary": "First batch" }),
    );
    assert_eq!(res1["ok"], json!(true), "agent.land inherit (omitted): {res1}");
    assert_eq!(res1["landed"], json!(true), "agent.land landed: {res1}");
    assert_eq!(res1["finishPolicy"], json!("commit-and-merge"));
    assert_eq!(res1["branchUnit"], json!(2));
    assert!(repo.join("first.txt").is_file());

    // 2. Explicit finishPolicy: "inherit" also lands cleanly on the next numbered branch.
    let branch2 = res1["branch"].as_str().expect("branch2").to_string();
    assert_eq!(run_git(&slot_path, &["symbolic-ref", "-q", "--short", "HEAD"]), branch2);
    std::fs::write(slot_path.join("second.txt"), "two\n").expect("write second");
    run_git(&slot_path, &["add", "second.txt"]);
    run_git(&slot_path, &["commit", "-m", "second commit"]);

    let res2 = call_rpc(
        &daemon,
        "agent.land",
        json!({ "sessionId": sess_id, "finishPolicy": "inherit" }),
    );
    assert_eq!(res2["ok"], json!(true), "agent.land explicit inherit: {res2}");
    assert_eq!(res2["landed"], json!(true), "agent.land explicit inherit landed: {res2}");
    assert_eq!(res2["branchUnit"], json!(3));
    assert!(repo.join("second.txt").is_file());

    let detail = call_rpc(&daemon, "task.get", json!({ "id": task.id }));
    assert_eq!(detail["task"]["status"], json!("running"), "conversation stays open");
    assert_eq!(detail["commits"].as_array().expect("commits").len(), 2);

    daemon.shutdown().await;
}
