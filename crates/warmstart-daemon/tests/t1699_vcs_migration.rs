//! Integration tests for `project.migrateVcs` in `warmstart-daemon` (t1699):
//! Windows junction auto-exclusion, partial `.jj` recovery, precondition checks,
//! resource metadata persistence, and rollback behavior.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::{start_daemon, DaemonConfig};
use warmstart_os::same_path;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "ws-mig-{tag}-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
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

async fn start_test_daemon(tmp: &TempDir) -> warmstart_daemon::RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        token: None,
        version: "0.3.18-t1699".to_string(),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
    })
    .await
    .expect("start daemon")
}

async fn rpc(
    client: &reqwest::Client,
    port: u16,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> Value {
    let mut body = json!({ "id": Uuid::new_v4().to_string(), "method": method });
    if let Some(p) = params {
        body["params"] = p;
    }
    let resp = client
        .post(format!("http://127.0.0.1:{port}/rpc"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("rpc send");
    assert_eq!(resp.status(), reqwest::StatusCode::OK, "rpc {method}");
    resp.json::<Value>().await.expect("rpc json")
}

async fn rpc_ok(
    client: &reqwest::Client,
    port: u16,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> Value {
    let val = rpc(client, port, token, method, params).await;
    assert_eq!(val["ok"], true, "expected ok for {method}, got: {val}");
    val["result"].clone()
}

fn git_cmd(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed in {}: {}",
        args,
        cwd.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    git_cmd(dir, &["init", "-b", "main"]);
    git_cmd(dir, &["config", "user.email", "test@warmstart.local"]);
    git_cmd(dir, &["config", "user.name", "Warmstart Test"]);
    fs::write(dir.join("README.md"), "# Test Repo\n").expect("write README");
    fs::write(dir.join(".gitignore"), ".agent/\n.agents/\n.warmstart/\n").expect("write .gitignore");
    git_cmd(dir, &["add", "README.md", ".gitignore"]);
    git_cmd(dir, &["commit", "-m", "initial"]);
}

#[cfg(windows)]
#[tokio::test]
async fn migrate_vcs_excludes_windows_junctions_recovers_partial_jj_and_persists_resource_meta() {
    if warmstart_os::which("jj.exe").is_none() {
        eprintln!("skipping live jj test: jj 0.46+ is required");
        return;
    }
    let tmp = TempDir::new("junc");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    let repo = tmp.0.join("r");
    init_git_repo(&repo);
    assert!(
        repo.to_string_lossy().chars().count() <= 106,
        "temp repo path too long for jj 0.46: {}",
        repo.display()
    );
    let claude_dir = repo.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(claude_dir.join("skill.md"), "skill\n").unwrap();
    git_cmd(&repo, &["add", ".claude/skill.md"]);
    git_cmd(&repo, &["commit", "-m", "add claude dir"]);

    let dead_target = tmp.0.join("dead");
    fs::create_dir_all(&dead_target).unwrap();
    let mk_junction = |link: &Path, target: &Path| {
        let out = Command::new("cmd")
            .args([
                "/d",
                "/c",
                "mklink",
                "/J",
                &link.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .output()
            .expect("mklink /J");
        assert!(out.status.success(), "mklink failed: {:?}", out);
    };
    mk_junction(&repo.join(".agent"), &claude_dir);
    mk_junction(&repo.join(".agents"), &dead_target);
    fs::remove_dir(&dead_target).unwrap();

    // First reproduce the exact failed `jj git init --colocate .` that leaves a partial `.jj` behind.
    let failed_init = Command::new("jj.exe")
        .args(["--no-pager", "git", "init", "--colocate", "."])
        .current_dir(&repo)
        .output()
        .expect("run jj init");
    assert!(!failed_init.status.success());
    assert!(repo.join(".jj").exists(), "partial .jj should remain");

    // Register project while `.jj` exists as leftover, then explicitly treat it as git (live state).
    let proj = rpc_ok(
        &client,
        port,
        &token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy() })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();
    // Simulate the live DB state where project.vcs remained 'git' after the failed switch.
    let db = warmstart_db::Db::open(tmp.0.join("warmstart.db")).expect("open db");
    db.write(|tx| {
        tx.execute("update projects set vcs = 'git' where id = ?", [&pid])?;
        Ok(())
    })
    .unwrap();
    drop(db);

    let _ = rpc_ok(
        &client,
        port,
        &token,
        "project.setPolicy",
        Some(json!({ "id": pid, "poolSize": 1 })),
    )
    .await;

    let migrated = rpc_ok(
        &client,
        port,
        &token,
        "project.migrateVcs",
        Some(json!({ "id": pid, "to": "jj" })),
    )
    .await;
    assert_eq!(migrated["project"]["vcs"], "jj");
    assert_eq!(migrated["keptJjDir"], true);
    assert_eq!(migrated["rebuiltWorkspaces"], 1);
    let warnings = migrated["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        warnings.contains("directory junction"),
        "expected junction warning, got: {warnings}"
    );
    assert!(
        warnings.contains("existing .jj"),
        "expected partial .jj import warning, got: {warnings}"
    );

    let exclude = fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
    assert!(exclude.contains("/.agent"), "missing /.agent in {exclude}");
    assert!(exclude.contains("/.agents"), "missing /.agents in {exclude}");
    assert!(git_cmd(&repo, &["status", "--porcelain"]).is_empty());

    let resources = rpc_ok(&client, port, &token, "resource.list", None).await;
    let ws_res = resources
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["resource"]["id"] == format!("workspace:{pid}"))
        .expect("workspace resource");
    assert_eq!(ws_res["resource"]["meta"]["vcs"], "jj");
    let expected_ws1 = PathBuf::from(format!("{}_workspaces", repo.to_string_lossy())).join("ws1");
    let members = ws_res["resource"]["members"].as_array().unwrap();
    assert_eq!(members.len(), 1);
    assert!(
        same_path(members[0].as_str().unwrap(), &expected_ws1),
        "expected full path {}, got {}",
        expected_ws1.display(),
        members[0]
    );

    let _ = fs::remove_dir(repo.join(".agent"));
    let _ = fs::remove_dir(repo.join(".agents"));
}

#[tokio::test]
async fn migrate_vcs_enforces_active_task_dirty_trunk_and_dirty_workspace_preconditions() {
    let tmp = TempDir::new("pre");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    let repo = tmp.0.join("r");
    init_git_repo(&repo);
    let proj = rpc_ok(
        &client,
        port,
        &token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy() })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();
    let _ = rpc_ok(
        &client,
        port,
        &token,
        "project.setPolicy",
        Some(json!({ "id": pid, "poolSize": 1 })),
    )
    .await;

    // 1. Active task blocks migration.
    let task = rpc_ok(
        &client,
        port,
        &token,
        "task.create",
        Some(json!({ "projectId": pid, "title": "active" })),
    )
    .await;
    let tid = task["id"].as_str().unwrap().to_string();
    let active_err = rpc(
        &client,
        port,
        &token,
        "project.migrateVcs",
        Some(json!({ "id": pid, "to": "jj" })),
    )
    .await;
    assert_eq!(active_err["ok"], false);
    assert!(
        active_err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("active or held"),
        "got: {active_err}"
    );
    let _ = rpc_ok(
        &client,
        port,
        &token,
        "task.cancel",
        Some(json!({ "id": tid, "restingState": "cancelled" })),
    )
    .await;

    if warmstart_os::which(if cfg!(windows) { "jj.exe" } else { "jj" }).is_none() {
        return;
    }

    // 2. Dirty trunk gives actionable hint mentioning the modal checkbox.
    fs::write(repo.join("dirty.txt"), "untracked\n").unwrap();
    let dirty_trunk_err = rpc(
        &client,
        port,
        &token,
        "project.migrateVcs",
        Some(json!({ "id": pid, "to": "jj" })),
    )
    .await;
    assert_eq!(dirty_trunk_err["ok"], false);
    let msg = dirty_trunk_err["error"]["message"].as_str().unwrap();
    assert!(msg.contains("uncommitted or untracked"), "got: {msg}");
    assert!(
        msg.contains("Allow uncommitted changes in the trunk"),
        "got: {msg}"
    );
    fs::remove_file(repo.join("dirty.txt")).unwrap();

    // 3. Dirty pool workspace blocks migration even when allowDirtyTrunk=true.
    let ws1 = PathBuf::from(format!("{}_workspaces", repo.to_string_lossy())).join("ws1");
    fs::write(ws1.join("ws-dirty.txt"), "dirty\n").unwrap();
    let dirty_ws_err = rpc(
        &client,
        port,
        &token,
        "project.migrateVcs",
        Some(json!({ "id": pid, "to": "jj", "allowDirtyTrunk": true })),
    )
    .await;
    assert_eq!(dirty_ws_err["ok"], false);
    assert!(
        dirty_ws_err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("workspace"),
        "got: {dirty_ws_err}"
    );
    fs::remove_file(ws1.join("ws-dirty.txt")).unwrap();
}

#[tokio::test]
async fn migrate_vcs_rolls_back_and_records_status_on_failure() {
    let exe = if cfg!(windows) { "jj.exe" } else { "jj" };
    if warmstart_os::which(exe).is_none() {
        eprintln!("skipping live jj test: jj 0.46+ is required");
        return;
    }
    let tmp = TempDir::new("rb");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    let repo = tmp.0.join("r");
    init_git_repo(&repo);
    let proj = rpc_ok(
        &client,
        port,
        &token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy() })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    // Point landingTarget at an invalid ref name so JjBackend::init_colocated fails after junction
    // check and triggers the rollback path + vcs_migrations 'rolled_back' record.
    let _ = rpc_ok(
        &client,
        port,
        &token,
        "project.setPolicy",
        Some(json!({ "id": pid, "landingTarget": "bad..branch" })),
    )
    .await;

    let err = rpc(
        &client,
        port,
        &token,
        "project.migrateVcs",
        Some(json!({ "id": pid, "to": "jj", "allowDirtyTrunk": true })),
    )
    .await;
    assert_eq!(err["ok"], false, "expected rollback error, got: {err}");
    let msg = err["error"]["message"].as_str().unwrap();
    assert!(msg.contains("rolled back cleanly"), "got: {msg}");
    assert!(!repo.join(".jj").exists(), ".jj must be removed on rollback");

    let db = warmstart_db::Db::open(tmp.0.join("warmstart.db")).expect("open db");
    let status: String = db
        .read(|conn| {
            Ok(conn.query_row(
                "select status from vcs_migrations where project_id = ? order by finished_at desc limit 1",
                [&pid],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(status, "rolled_back");
}

#[tokio::test]
async fn migrate_vcs_skips_unregistered_non_empty_slot_in_both_directions() {
    let exe = if cfg!(windows) { "jj.exe" } else { "jj" };
    if warmstart_os::which(exe).is_none() {
        eprintln!("skipping live jj test: jj 0.46+ is required");
        return;
    }
    let tmp = TempDir::new("skip");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    let repo = tmp.0.join("r");
    init_git_repo(&repo);
    assert!(
        repo.to_string_lossy().chars().count() <= 106,
        "temp repo path too long for jj 0.46: {}",
        repo.display()
    );

    // Pre-initialize colocated `.jj` to simulate a leftover `.jj` from a failed migration attempt
    // while `projects.vcs` remains `git` in the DB.
    let init_jj = Command::new(exe)
        .args(["--no-pager", "git", "init", "--colocate", "."])
        .current_dir(&repo)
        .output()
        .expect("run jj init");
    assert!(
        init_jj.status.success(),
        "jj init failed: {}",
        String::from_utf8_lossy(&init_jj.stderr)
    );
    assert!(repo.join(".jj").is_dir(), "pre-existing .jj should exist");

    let proj = rpc_ok(
        &client,
        port,
        &token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy() })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    // Simulate live DB state where project.vcs remained 'git'.
    let db = warmstart_db::Db::open(tmp.0.join("warmstart.db")).expect("open db");
    db.write(|tx| {
        tx.execute("update projects set vcs = 'git' where id = ?", [&pid])?;
        Ok(())
    })
    .unwrap();
    drop(db);

    // Create an unregistered non-empty ws1 directory containing sentinel.txt.
    let pool_dir = PathBuf::from(format!("{}_workspaces", repo.to_string_lossy()));
    let ws1 = pool_dir.join("ws1");
    let ws2 = pool_dir.join("ws2");
    let ws3 = pool_dir.join("ws3");
    fs::create_dir_all(&ws1).expect("create ws1");
    fs::write(ws1.join("sentinel.txt"), "do not touch\n").expect("write sentinel");

    // Set poolSize = 2 so git allocates ws2 and ws3 around the unregistered ws1.
    let _ = rpc_ok(
        &client,
        port,
        &token,
        "project.setPolicy",
        Some(json!({ "id": pid, "poolSize": 2 })),
    )
    .await;
    assert!(ws2.join(".git").exists(), "git should allocate ws2");
    assert!(ws3.join(".git").exists(), "git should allocate ws3");

    // 1. Migrate git -> jj.
    let to_jj = rpc_ok(
        &client,
        port,
        &token,
        "project.migrateVcs",
        Some(json!({ "id": pid, "to": "jj", "allowDirtyTrunk": true })),
    )
    .await;
    assert_eq!(to_jj["project"]["vcs"], "jj");
    assert_eq!(to_jj["rebuiltWorkspaces"], 2);
    assert_eq!(to_jj["keptJjDir"], true);
    assert_eq!(
        fs::read_to_string(ws1.join("sentinel.txt")).unwrap(),
        "do not touch\n"
    );
    assert!(!ws1.join(".jj").exists(), "ws1 must not become a jj workspace");
    assert!(ws2.join(".jj").is_dir(), "ws2 must be a jj workspace");
    assert!(ws3.join(".jj").is_dir(), "ws3 must be a jj workspace");
    let jj_warnings = to_jj["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        jj_warnings.contains("Skipped unregistered non-empty workspace slot ws1"),
        "expected skipped ws1 warning, got: {jj_warnings}"
    );

    let resources = rpc_ok(&client, port, &token, "resource.list", None).await;
    let ws_res = resources
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["resource"]["id"] == format!("workspace:{pid}"))
        .expect("workspace resource");
    assert_eq!(ws_res["resource"]["meta"]["vcs"], "jj");
    let members = ws_res["resource"]["members"].as_array().unwrap();
    assert_eq!(members.len(), 2, "expected 2 members, got {members:?}");
    assert!(same_path(members[0].as_str().unwrap(), &ws2));
    assert!(same_path(members[1].as_str().unwrap(), &ws3));

    // 2. Migrate jj -> git with ws1 still present.
    let to_git = rpc_ok(
        &client,
        port,
        &token,
        "project.migrateVcs",
        Some(json!({ "id": pid, "to": "git", "allowDirtyTrunk": true })),
    )
    .await;
    assert_eq!(to_git["project"]["vcs"], "git");
    assert_eq!(to_git["rebuiltWorkspaces"], 2);
    assert_eq!(
        fs::read_to_string(ws1.join("sentinel.txt")).unwrap(),
        "do not touch\n"
    );
    assert!(!ws1.join(".git").exists(), "ws1 must not become a git worktree");
    assert!(ws2.join(".git").exists(), "ws2 must be a git worktree");
    assert!(ws3.join(".git").exists(), "ws3 must be a git worktree");

    let resources = rpc_ok(&client, port, &token, "resource.list", None).await;
    let ws_res = resources
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["resource"]["id"] == format!("workspace:{pid}"))
        .expect("workspace resource");
    assert_eq!(ws_res["resource"]["meta"]["vcs"], "git");
    let members = ws_res["resource"]["members"].as_array().unwrap();
    assert_eq!(members.len(), 2, "expected 2 members, got {members:?}");
    assert!(same_path(members[0].as_str().unwrap(), &ws2));
    assert!(same_path(members[1].as_str().unwrap(), &ws3));
}

#[tokio::test]
async fn migrate_vcs_rolls_back_when_pool_rebuild_fails() {
    let exe = if cfg!(windows) { "jj.exe" } else { "jj" };
    if warmstart_os::which(exe).is_none() {
        eprintln!("skipping live jj test: jj 0.46+ is required");
        return;
    }
    let tmp = TempDir::new("poolfb");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    let repo = tmp.0.join("r");
    init_git_repo(&repo);
    assert!(
        repo.to_string_lossy().chars().count() <= 106,
        "temp repo path too long for jj 0.46: {}",
        repo.display()
    );
    let proj = rpc_ok(
        &client,
        port,
        &token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy() })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    let _ = rpc_ok(
        &client,
        port,
        &token,
        "project.setPolicy",
        Some(json!({ "id": pid, "poolSize": 1 })),
    )
    .await;

    // Remove the pool directory and place a regular file there so WorktreePool::ensure fails
    // after `init_colocated`.
    let pool_dir = PathBuf::from(format!("{}_workspaces", repo.to_string_lossy()));
    let ws1 = pool_dir.join("ws1");
    git_cmd(&repo, &["worktree", "remove", "--force", &ws1.to_string_lossy()]);
    fs::remove_dir_all(&pool_dir).expect("remove pool dir");
    fs::write(&pool_dir, "blocking file\n").expect("write blocking file");

    let err = rpc(
        &client,
        port,
        &token,
        "project.migrateVcs",
        Some(json!({ "id": pid, "to": "jj", "allowDirtyTrunk": true })),
    )
    .await;
    assert_eq!(err["ok"], false, "expected rollback error, got: {err}");
    let msg = err["error"]["message"].as_str().unwrap();
    assert!(msg.contains("rolled back cleanly"), "got: {msg}");
    assert!(!repo.join(".jj").exists(), ".jj must be removed on rollback");

    let proj_after = rpc_ok(&client, port, &token, "project.get", Some(json!({ "id": pid }))).await;
    assert_eq!(proj_after["vcs"], "git");

    let db = warmstart_db::Db::open(tmp.0.join("warmstart.db")).expect("open db");
    let status: String = db
        .read(|conn| {
            Ok(conn.query_row(
                "select status from vcs_migrations where project_id = ? order by finished_at desc limit 1",
                [&pid],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(status, "rolled_back");
}
