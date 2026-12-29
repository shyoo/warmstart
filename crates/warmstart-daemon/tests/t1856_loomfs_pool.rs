//! Integration tests for t1856:
//! 1. `workspaces.loomfs` persists through `agent.projectUpdateSettings` and `project.add`,
//!    validates `mode`/`passthroughDirs`/`readonlyGlobs`/`fsmonitor`/`cliPath`/`endpoint`,
//!    and strips `workspaces.loomfs` when disabled or `null`.
//! 2. `project.poolStorage` surfaces a read-only `loomfs` status block for unconfigured,
//!    disabled, and configured-with-missing-CLI states (degrading gracefully).
//! 3. Standard NTFS/POSIX worktree pools remain completely untouched when `workspaces.loomfs`
//!    is omitted or disabled.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::rpc::dispatch_rpc;
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::{NewProject, NewRun, NewSession, NewWorker};
use warmstart_protocol::{RpcId, RpcRequest, RpcResponse};
use warmstart_workflow::lifecycle::{create_task, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let dir = warmstart_os::canonical_path(base.join(format!("t1856-{tag}-{short_id}")));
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

fn run_git(dir: &Path, args: &[&str]) {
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
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("create repo dir");
    run_git(dir, &["init", "-b", "main"]);
    run_git(dir, &["config", "user.email", "test@warmstart.local"]);
    run_git(dir, &["config", "user.name", "Warmstart Test"]);
    fs::write(dir.join("README.md"), "hello\n").expect("write README.md");
    run_git(dir, &["add", "README.md"]);
    run_git(dir, &["commit", "-m", "init"]);
}

async fn start_test_daemon(tmp: &TempDir) -> RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        token: None,
        version: "0.3.18-t1856".to_string(),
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

fn read_config(root: &Path) -> Value {
    let path = root.join(".warmstart").join("project.json");
    serde_json::from_str(&fs::read_to_string(path).expect("read project.json"))
        .expect("parse project.json")
}

fn seed_session(daemon: &RunningDaemon, repo: &Path) -> (String, String) {
    let now = now_ms();
    let project_id = format!("proj-{}", Uuid::new_v4().simple());
    daemon
        .rpc_state
        .db
        .insert_project(&NewProject {
            id: project_id.clone(),
            name: "loomfs-test".to_string(),
            root: warmstart_os::canonical_path(repo)
                .to_string_lossy()
                .into_owned(),
            vcs: "git".to_string(),
            created_at: now,
        })
        .expect("insert project");
    let worker_id = format!("w-{}", Uuid::new_v4().simple());
    let iso_dir = repo.join(".iso");
    let _ = fs::create_dir_all(&iso_dir);
    daemon
        .rpc_state
        .db
        .insert_worker(&NewWorker {
            id: worker_id.clone(),
            label: "W1".to_string(),
            adapter_id: "claude-code".to_string(),
            isolation_root: iso_dir.to_string_lossy().into_owned(),
            created_at: now,
        })
        .expect("insert worker");
    let task = create_task(
        &daemon.rpc_state.db,
        TaskCreateInput {
            project_id: Some(project_id.clone()),
            title: "configure loomfs".to_string(),
            ..Default::default()
        },
        now,
    )
    .expect("create task");
    let session_id = format!("s-{}", Uuid::new_v4().simple());
    daemon
        .rpc_state
        .db
        .insert_session(&NewSession {
            id: session_id.clone(),
            worker_id: worker_id.clone(),
            adapter_id: "claude-code".to_string(),
            transport: "stream-json".to_string(),
            cwd: repo.to_string_lossy().into_owned(),
            project_id: Some(project_id.clone()),
            state: "live".to_string(),
            model: None,
            effort: None,
            started_at: now,
        })
        .expect("insert session");
    daemon
        .rpc_state
        .db
        .insert_run(&NewRun {
            id: format!("r-{}", Uuid::new_v4().simple()),
            session_id: Some(session_id.clone()),
            task_id: Some(task.id.clone()),
            project_id: Some(project_id.clone()),
            worker_id,
            adapter_id: Some("claude-code".to_string()),
            model: None,
            started_at: now,
        })
        .expect("insert run");
    (project_id, session_id)
}

#[tokio::test]
async fn loomfs_persists_validates_and_strips_via_settings_update() {
    let tmp = TempDir::new("settings");
    let repo = tmp.0.join("repo");
    init_git_repo(&repo);
    let daemon = start_test_daemon(&tmp).await;
    let (_project_id, session_id) = seed_session(&daemon, &repo);

    let enable = call_rpc(
        &daemon,
        "agent.projectUpdateSettings",
        json!({
            "sessionId": session_id,
            "loomfs": {
                "enabled": true,
                "mode": "slot",
                "cliPath": "  C:\\missing\\loomfs-cli.exe  ",
                "endpoint": "  \\\\.\\pipe\\loomfs-test  ",
                "passthroughDirs": ["target\\", "target/debug/incremental"],
                "readonlyGlobs": [" ws/.git/config ", ""],
                "fsmonitor": true
            }
        }),
    );
    assert_eq!(enable["ok"], true, "{enable}");

    let disk = read_config(&repo);
    let lf = &disk["workspaces"]["loomfs"];
    assert_eq!(lf["enabled"], true, "{disk}");
    assert_eq!(lf["mode"], "slot", "{disk}");
    assert_eq!(lf["cliPath"], "C:\\missing\\loomfs-cli.exe", "{disk}");
    assert_eq!(lf["endpoint"], "\\\\.\\pipe\\loomfs-test", "{disk}");
    assert_eq!(
        lf["passthroughDirs"],
        json!(["target", "target/debug/incremental"]),
        "{disk}"
    );
    assert_eq!(lf["readonlyGlobs"], json!(["ws/.git/config"]), "{disk}");
    assert_eq!(lf["fsmonitor"], true, "{disk}");

    // Invalid mode fails atomically leaving disk untouched.
    let bad_mode = call_rpc(
        &daemon,
        "agent.projectUpdateSettings",
        json!({
            "sessionId": session_id,
            "loomfs": { "enabled": true, "mode": "bogus" }
        }),
    );
    assert_eq!(bad_mode["ok"], false, "{bad_mode}");
    assert_eq!(read_config(&repo)["workspaces"]["loomfs"]["mode"], "slot");

    // Traversal in passthroughDirs fails atomically.
    let bad_dir = call_rpc(
        &daemon,
        "agent.projectUpdateSettings",
        json!({
            "sessionId": session_id,
            "loomfs": { "enabled": true, "passthroughDirs": ["../escape"] }
        }),
    );
    assert_eq!(bad_dir["ok"], false, "{bad_dir}");

    // Disabling strips workspaces.loomfs cleanly.
    let disable = call_rpc(
        &daemon,
        "agent.projectUpdateSettings",
        json!({
            "sessionId": session_id,
            "loomfs": { "enabled": false, "mode": "slot" }
        }),
    );
    assert_eq!(disable["ok"], true, "{disable}");
    let disk_after = read_config(&repo);
    assert!(
        disk_after
            .get("workspaces")
            .and_then(|w| w.get("loomfs"))
            .is_none(),
        "disabled loomfs must be stripped: {disk_after}"
    );

    // Null also succeeds cleanly.
    let clear = call_rpc(
        &daemon,
        "agent.projectUpdateSettings",
        json!({
            "sessionId": session_id,
            "loomfs": Value::Null
        }),
    );
    assert_eq!(clear["ok"], true, "{clear}");
    let _ = daemon.shutdown().await;
}

#[tokio::test]
async fn loomfs_persists_via_project_add_and_pool_storage_degrades_gracefully() {
    let tmp = TempDir::new("storage");
    let repo_unconfigured = tmp.0.join("repo-plain");
    let repo_loomfs = tmp.0.join("repo-loomfs");
    let repo_disabled = tmp.0.join("repo-disabled");
    init_git_repo(&repo_unconfigured);
    init_git_repo(&repo_loomfs);
    init_git_repo(&repo_disabled);
    let daemon = start_test_daemon(&tmp).await;

    // 1. Unconfigured project -> configured: false, enabled: false
    let plain = call_rpc(
        &daemon,
        "project.add",
        json!({
            "root": repo_unconfigured.to_string_lossy(),
            "name": "plain"
        }),
    );
    let plain_id = plain["id"].as_str().expect("plain id");
    let plain_storage = call_rpc(&daemon, "project.poolStorage", json!({ "id": plain_id }));
    assert_eq!(plain_storage["loomfs"]["configured"], false, "{plain_storage}");
    assert_eq!(plain_storage["loomfs"]["enabled"], false, "{plain_storage}");
    assert!(plain_storage["loomfs"]["mode"].is_null());
    assert_eq!(plain_storage["loomfs"]["daemonReachable"], false);
    assert_eq!(plain_storage["loomfs"]["mounted"], false);

    // 2. project.add with loomfs enabled & missing cliPath -> persists and degrades gracefully
    let missing_cli = tmp.0.join("definitely-missing-loomfs-cli.exe");
    let added = call_rpc(
        &daemon,
        "project.add",
        json!({
            "root": repo_loomfs.to_string_lossy(),
            "name": "loomfs-proj",
            "loomfs": {
                "enabled": true,
                "mode": "pool",
                "cliPath": missing_cli.to_string_lossy()
            }
        }),
    );
    let added_id = added["id"].as_str().expect("added id");
    let disk = read_config(&repo_loomfs);
    assert_eq!(disk["workspaces"]["loomfs"]["enabled"], true, "{disk}");
    assert_eq!(disk["workspaces"]["loomfs"]["mode"], "pool", "{disk}");
    assert_eq!(
        disk["workspaces"]["loomfs"]["passthroughDirs"],
        json!(["target"]),
        "{disk}"
    );

    let storage = call_rpc(&daemon, "project.poolStorage", json!({ "id": added_id }));
    let lf = &storage["loomfs"];
    assert_eq!(lf["configured"], true, "{lf}");
    assert_eq!(lf["enabled"], true, "{lf}");
    assert_eq!(lf["mode"], "pool", "{lf}");
    assert_eq!(lf["daemonReachable"], false, "{lf}");
    assert!(lf["mountMode"].is_null(), "{lf}");
    assert_eq!(lf["mounted"], false, "{lf}");
    assert!(lf["workspaceId"].is_null(), "{lf}");
    assert!(lf["writeStats"].is_null(), "{lf}");
    assert!(lf["casBytes"].is_null(), "{lf}");
    assert!(
        lf["reason"]
            .as_str()
            .is_some_and(|s| s.contains("not found")),
        "expected missing CLI reason: {lf}"
    );

    // 3. Explicit disabled entry on disk -> configured: true, enabled: false
    let cfg_dir = repo_disabled.join(".warmstart");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("project.json"),
        serde_json::to_string_pretty(&json!({
            "schema_version": 1,
            "workspaces": {
                "loomfs": { "enabled": false, "mode": "slot" }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let disabled = call_rpc(
        &daemon,
        "project.add",
        json!({
            "root": repo_disabled.to_string_lossy(),
            "name": "disabled-proj"
        }),
    );
    let disabled_id = disabled["id"].as_str().expect("disabled id");
    let disabled_storage = call_rpc(&daemon, "project.poolStorage", json!({ "id": disabled_id }));
    assert_eq!(disabled_storage["loomfs"]["configured"], true, "{disabled_storage}");
    assert_eq!(disabled_storage["loomfs"]["enabled"], false, "{disabled_storage}");
    assert_eq!(disabled_storage["loomfs"]["mode"], "slot", "{disabled_storage}");
    assert_eq!(disabled_storage["loomfs"]["reason"], "configured but disabled");

    let _ = daemon.shutdown().await;
}

#[tokio::test]
async fn standard_ntfs_pool_untouched_when_loomfs_absent_or_disabled() {
    let tmp = TempDir::new("ntfs");
    let repo = tmp.0.join("repo");
    let pool_dir = tmp.0.join("pool");
    init_git_repo(&repo);
    let daemon = start_test_daemon(&tmp).await;

    let added = call_rpc(
        &daemon,
        "project.add",
        json!({
            "root": repo.to_string_lossy(),
            "name": "ntfs-proj"
        }),
    );
    let pid = added["id"].as_str().expect("project id");

    let _ = call_rpc(
        &daemon,
        "project.setPolicy",
        json!({
            "id": pid,
            "workspaceRoot": pool_dir.to_string_lossy(),
            "poolSize": 2
        }),
    );
    assert!(pool_dir.join("ws1").is_dir(), "ws1 should be created on NTFS");
    assert!(pool_dir.join("ws2").is_dir(), "ws2 should be created on NTFS");
    assert!(!pool_dir.join("ws1").join("ws").exists(), "default pool must not nest /ws");

    // Disabled loomfs keeps standard NTFS pool intact.
    let _ = call_rpc(
        &daemon,
        "project.setPolicy",
        json!({
            "id": pid,
            "loomfs": { "enabled": false },
            "poolSize": 2
        }),
    );
    assert!(pool_dir.join("ws1").is_dir());
    assert!(pool_dir.join("ws2").is_dir());
    let storage = call_rpc(&daemon, "project.poolStorage", json!({ "id": pid }));
    assert_eq!(storage["loomfs"]["enabled"], false, "{storage}");

    let _ = daemon.shutdown().await;
}
