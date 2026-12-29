//! Integration tests for t1791:
//! 1. `agent.projectUpdateSettings` writes landing verify checks under `check` (singular), clears
//!    stale plural `checks`, writes `checkGroups`, `postLanding`, and full `policy` fields onto
//!    the real `.warmstart/project.json` schema, resizes workspace pools (including `0`), persists
//!    to disk + DB, returns non-empty `reply`/`updated`, and round-trips through `agent.projectSettings`.
//! 2. Landing verification actually executes the check configured via `agent.projectUpdateSettings`
//!    (failing check blocks `agent.land`, updating to a passing check unblocks it).
//! 3. `project.setChecks` writes `check` (singular) and clears stale `checks` on disk and in DB.
//! 4. `mandate.projectIds` restricts both `agent.projectSettings` and `agent.projectUpdateSettings`,
//!    and invalid updates fail atomically leaving disk & DB unchanged with non-empty `reply`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::rpc::dispatch_rpc;
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::{NewProject, NewRun, NewSession, NewWorker};
use warmstart_protocol::{RpcId, RpcRequest, RpcResponse};
use warmstart_vcs::{GitBackend, WorktreePool};
use warmstart_workflow::lifecycle::{create_task, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let dir = warmstart_os::canonical_path(base.join(format!("t1791-{tag}-{short_id}")));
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
        version: "0.3.18-t1791".to_string(),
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

fn write_config(root: &Path, cfg: &Value) -> PathBuf {
    let dir = root.join(".warmstart");
    fs::create_dir_all(&dir).expect("mkdir .warmstart");
    let path = dir.join("project.json");
    fs::write(&path, format!("{}\n", serde_json::to_string_pretty(cfg).unwrap()))
        .expect("write project.json");
    path
}

fn read_config(root: &Path) -> Value {
    let path = root.join(".warmstart").join("project.json");
    serde_json::from_str(&fs::read_to_string(path).expect("read project.json"))
        .expect("parse project.json")
}

fn insert_project(
    daemon: &RunningDaemon,
    name: &str,
    root: &Path,
    cfg: &Value,
) -> warmstart_db::Project {
    let cfg_path = write_config(root, cfg);
    let mut project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: name.to_string(),
            root: root.to_string_lossy().into_owned(),
            vcs: "git".to_string(),
            created_at: now_ms(),
        })
        .expect("insert project");
    project.config_json = cfg.to_string();
    project.config_path = Some(cfg_path.to_string_lossy().into_owned());
    daemon.db.update_project(&project).expect("update project");
    project
}

fn seed_session_task(
    daemon: &RunningDaemon,
    iso_dir: &Path,
    project_id: &str,
    kind: &str,
    mandate_json: &str,
    branch: Option<&str>,
    workspace_path: Option<&Path>,
) -> (String, String) {
    let now = now_ms();
    fs::create_dir_all(iso_dir).expect("create iso dir");
    let worker_id = format!("w-{}", Uuid::new_v4().simple());
    daemon
        .db
        .insert_worker(&NewWorker {
            id: worker_id.clone(),
            adapter_id: "claude-code".to_string(),
            label: format!("worker-{worker_id}"),
            isolation_root: iso_dir.to_string_lossy().into_owned(),
            created_at: now,
        })
        .expect("insert worker");

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            project_id: Some(project_id.to_string()),
            kind: kind.to_string(),
            title: "settings test task".to_string(),
            mandate_json: mandate_json.to_string(),
            ..Default::default()
        },
        now,
    )
    .expect("create task");

    let session_id = format!("sess-{}", Uuid::new_v4().simple());
    daemon
        .db
        .insert_session(&NewSession {
            id: session_id.clone(),
            worker_id: worker_id.clone(),
            adapter_id: "claude-code".to_string(),
            transport: "stream".to_string(),
            project_id: Some(project_id.to_string()),
            cwd: workspace_path
                .unwrap_or_else(|| Path::new("."))
                .to_string_lossy()
                .into_owned(),
            state: "live".to_string(),
            model: Some("claude-sonnet-4".to_string()),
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
            project_id: Some(project_id.to_string()),
            worker_id,
            session_id: Some(session_id.clone()),
            adapter_id: Some("claude-code".to_string()),
            model: Some("claude-sonnet-4".to_string()),
            started_at: now,
        })
        .expect("insert run");

    if branch.is_some() {
        let mut updated = daemon.db.get_task(&task.id).unwrap().unwrap();
        updated.branch = branch.map(ToOwned::to_owned);
        updated.status = "running".to_string();
        daemon.db.update_task(&updated).expect("update task");
    }

    (task.id, session_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_project_settings_update_persists_real_schema_clears_stale_checks_and_roundtrips() {
    let tmp = TempDir::new("schema");
    let daemon = start_test_daemon(&tmp).await;
    let repo = tmp.0.join("repo");
    let pool_dir = tmp.0.join("custom_pool");
    init_git_repo(&repo);
    run_git(&repo, &["branch", "release"]);

    // Seed with the old buggy plural `checks` key.
    let initial = json!({
        "schema_version": 1,
        "check": [],
        "checks": ["stale-cmd"]
    });
    let project = insert_project(&daemon, "loomfs", &repo, &initial);
    let (_task_id, session_id) = seed_session_task(&daemon, &tmp.0.join("iso"), &project.id, "conversation", "{}", None, None);

    let res = call_rpc(
        &daemon,
        "agent.projectUpdateSettings",
        json!({
            "sessionId": session_id,
            "check": ["cargo clippy", "cargo test"],
            "checkGroups": [["cargo clippy"], ["cargo test"]],
            "postLanding": ["echo done"],
            "policy": {
                "finish": "commit-and-verify",
                "landingTarget": "release",
                "pushRemote": "fork",
                "upstreamRemote": "upstream",
                "forkOnly": ["AGENTS.md", "fork/**"],
                "finishInstruction": "verify everything",
                "sessionShare": "off",
                "completion": "checkpointed",
                "epoch": { "mode": "epoch", "thresholdTokens": 400000 },
                "workspaceMode": "trunk",
                "poolSize": 2,
                "workspaceRoot": pool_dir.to_string_lossy(),
                "pruneOnRelease": ["target"],
                "prepare": ["npm ci"],
                "quotaAutoResume": false,
                "promptOrientation": "off",
                "promptSeed": "Read CLAUDE.md first.",
                "dependencyStore": { "mode": "pnpm" },
                "cow": { "enabled": true, "seedPaths": ["node_modules"] }
            }
        }),
    );

    assert_eq!(res["ok"], true, "{res}");
    assert!(res["reply"].as_str().is_some_and(|s| s.contains("project.json")), "{res}");

    let disk = read_config(&repo);
    assert_eq!(disk["check"], json!(["cargo clippy", "cargo test"]), "{disk}");
    assert!(disk.get("checks").is_none(), "stale plural checks must be removed: {disk}");
    assert_eq!(disk["checkGroups"], json!([["cargo clippy"], ["cargo test"]]), "{disk}");
    assert_eq!(disk["postLanding"], json!(["echo done"]), "{disk}");
    assert_eq!(disk["landing"]["finish"], "commit-and-verify", "{disk}");
    assert_eq!(disk["landing"]["target"], "release", "{disk}");
    assert_eq!(disk["landing"]["pushRemote"], "fork", "{disk}");
    assert_eq!(disk["landing"]["upstreamRemote"], "upstream", "{disk}");
    assert_eq!(disk["landing"]["forkOnly"], json!(["AGENTS.md", "fork/**"]), "{disk}");
    assert_eq!(disk["landing"]["finishInstruction"], "verify everything", "{disk}");
    assert_eq!(disk["session"]["share"], "off", "{disk}");
    assert_eq!(disk["session"]["completion"], "checkpointed", "{disk}");
    assert_eq!(disk["session"]["epoch"]["mode"], "epoch", "{disk}");
    assert_eq!(disk["session"]["epoch"]["thresholdTokens"], 400_000, "{disk}");
    assert_eq!(disk["workspaces"]["mode"], "trunk", "{disk}");
    assert_eq!(disk["workspaces"]["poolSize"], 2, "{disk}");
    assert_eq!(disk["workspaces"]["root"], "../custom_pool", "{disk}");
    assert_eq!(disk["workspaces"]["pruneOnRelease"], json!(["target"]), "{disk}");
    assert_eq!(disk["workspaces"]["dependencyStore"]["mode"], "pnpm", "{disk}");
    assert_eq!(disk["workspaces"]["cow"]["enabled"], true, "{disk}");
    assert_eq!(disk["prepare"], json!(["npm ci"]), "{disk}");
    assert_eq!(disk["quota"]["autoResume"], false, "{disk}");
    assert_eq!(disk["prompt"]["orientation"], "off", "{disk}");
    assert_eq!(disk["prompt"]["seed"], "Read CLAUDE.md first.", "{disk}");
    assert!(disk.get("policy").is_none(), "must not write bogus config.policy: {disk}");

    // Pool resource resized to 2.
    let resources = call_rpc(&daemon, "resource.list", json!({}));
    let ws_res = resources
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["resource"]["id"] == format!("workspace:{}", project.id))
        .expect("workspace resource");
    assert_eq!(ws_res["resource"]["capacity"], 2, "{ws_res}");

    // Round-trip via agent.projectSettings reflects on-disk config.
    let read_back = call_rpc(
        &daemon,
        "agent.projectSettings",
        json!({ "sessionId": session_id }),
    );
    assert_eq!(read_back["ok"], true, "{read_back}");
    assert_eq!(read_back["project"]["config"]["check"], json!(["cargo clippy", "cargo test"]));
    assert!(read_back["project"]["config"].get("checks").is_none());

    // poolSize: 0 (trunk-only) is allowed and sets resource capacity to 0.
    let trunk_only = call_rpc(
        &daemon,
        "agent.projectUpdateSettings",
        json!({
            "sessionId": session_id,
            "policy": { "poolSize": 0, "workspaceLocation": "managed" }
        }),
    );
    assert_eq!(trunk_only["ok"], true, "{trunk_only}");
    let disk_after = read_config(&repo);
    assert_eq!(disk_after["workspaces"]["poolSize"], 0, "{disk_after}");
    assert_eq!(disk_after["workspaces"]["location"], "managed", "{disk_after}");
    assert!(disk_after["workspaces"].get("root").is_none(), "{disk_after}");

    let resources_after = call_rpc(&daemon, "resource.list", json!({}));
    let ws_after = resources_after
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["resource"]["id"] == format!("workspace:{}", project.id))
        .expect("workspace resource");
    assert_eq!(ws_after["resource"]["capacity"], 0, "{ws_after}");

    // Name-only rename must NOT rewrite project.json contents.
    let cfg_path = repo.join(".warmstart").join("project.json");
    let before_bytes = fs::read(&cfg_path).unwrap();
    let renamed = call_rpc(
        &daemon,
        "agent.projectUpdateSettings",
        json!({ "sessionId": session_id, "name": "loomfs-renamed" }),
    );
    assert_eq!(renamed["ok"], true, "{renamed}");
    assert_eq!(renamed["project"]["name"], "loomfs-renamed");
    assert_eq!(fs::read(&cfg_path).unwrap(), before_bytes);

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn landing_runs_checks_set_via_agent_project_settings_update() {
    let tmp = TempDir::new("land-check");
    let daemon = start_test_daemon(&tmp).await;
    let repo = tmp.0.join("repo");
    let pool_dir = tmp.0.join("pool");
    init_git_repo(&repo);

    let cfg = json!({
        "schema_version": 1,
        "check": [],
        "landing": { "finish": "commit-and-merge", "target": "main" },
        "workspaces": { "root": "../pool", "poolSize": 1 }
    });
    // Keep `.warmstart/project.json` untracked/gitignored so updating it does not dirty `main`.
    fs::write(repo.join(".gitignore"), ".warmstart/project.json\n").unwrap();
    run_git(&repo, &["add", ".gitignore"]);
    run_git(&repo, &["commit", "-m", "gitignore project.json"]);
    let project = insert_project(&daemon, "check-land", &repo, &cfg);

    let mut pool = WorktreePool::new(&GitBackend, &repo, &pool_dir).expect("open pool");
    pool.ensure(1, "main").expect("ensure pool");
    let slot = pool_dir.join("ws1");
    let branch = "warmstart/t1-check-land";
    run_git(&slot, &["checkout", "-B", branch, "main"]);
    fs::write(slot.join("feature.txt"), "hi\n").unwrap();
    run_git(&slot, &["add", "feature.txt"]);
    run_git(&slot, &["commit", "-m", "feature"]);

    let (_task_id, session_id) = seed_session_task(
        &daemon,
        &tmp.0.join("iso"),
        &project.id,
        "conversation",
        "{}",
        Some(branch),
        Some(&slot),
    );

    // Configure a failing check via agent.projectUpdateSettings.
    let fail_cmd = "node -e \"process.exit(1)\"";
    let set_fail = call_rpc(
        &daemon,
        "agent.projectUpdateSettings",
        json!({ "sessionId": session_id, "checks": [fail_cmd] }),
    );
    assert_eq!(set_fail["ok"], true, "{set_fail}");

    let land_fail = call_rpc(
        &daemon,
        "agent.land",
        json!({ "sessionId": session_id, "policy": "commit-and-merge" }),
    );
    assert_eq!(land_fail["ok"], false, "failing check must block landing: {land_fail}");
    let fail_reason = land_fail["reason"].as_str().unwrap_or("");
    assert!(
        fail_reason.contains("process.exit(1)") || fail_reason.to_ascii_lowercase().contains("check"),
        "expected check failure reason, got: {land_fail}"
    );

    // Update check to passing command via `check` alias.
    let pass_cmd = "node -e \"process.exit(0)\"";
    let set_pass = call_rpc(
        &daemon,
        "agent.projectUpdateSettings",
        json!({ "sessionId": session_id, "check": [pass_cmd] }),
    );
    assert_eq!(set_pass["ok"], true, "{set_pass}");

    let land_ok = call_rpc(
        &daemon,
        "agent.land",
        json!({ "sessionId": session_id, "policy": "commit-and-merge" }),
    );
    assert_eq!(land_ok["ok"], true, "passing check must allow landing: {land_ok}");
    assert_eq!(land_ok["landed"], true, "expected landed=true: {land_ok}");

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_checks_clears_stale_plural_and_mandate_validation_is_atomic() {
    let tmp = TempDir::new("mandate");
    let daemon = start_test_daemon(&tmp).await;
    let repo_a = tmp.0.join("repo_a");
    let repo_b = tmp.0.join("repo_b");
    init_git_repo(&repo_a);
    init_git_repo(&repo_b);

    let cfg_a = json!({ "schema_version": 1, "check": [], "checks": ["old"] });
    let cfg_b = json!({ "schema_version": 1, "check": ["keep"] });
    let proj_a = insert_project(&daemon, "proj-a", &repo_a, &cfg_a);
    let _proj_b = insert_project(&daemon, "proj-b", &repo_b, &cfg_b);

    // project.setChecks writes `check` and removes stale `checks`.
    let sc = call_rpc(
        &daemon,
        "project.setChecks",
        json!({ "id": proj_a.id, "checks": ["  npm test  ", ""] }),
    );
    assert_eq!(sc["config"]["check"], json!(["npm test"]));
    assert!(sc["config"].get("checks").is_none());
    let disk_a = read_config(&repo_a);
    assert_eq!(disk_a["check"], json!(["npm test"]));
    assert!(disk_a.get("checks").is_none());

    // Mandate scoped to proj_a denies reading/updating proj_b.
    let mandate = json!({ "projectIds": [proj_a.id] }).to_string();
    let (_tid, session_id) = seed_session_task(&daemon, &tmp.0.join("iso"), &proj_a.id, "conversation", &mandate, None, None);

    let denied_read = call_rpc(
        &daemon,
        "agent.projectSettings",
        json!({ "sessionId": session_id, "project": "proj-b" }),
    );
    assert_eq!(denied_read["ok"], false, "{denied_read}");
    assert!(denied_read["reply"].as_str().unwrap().contains("mandate.projectIds"));

    let denied_write = call_rpc(
        &daemon,
        "agent.projectUpdateSettings",
        json!({ "sessionId": session_id, "project": "proj-b", "checks": ["hack"] }),
    );
    assert_eq!(denied_write["ok"], false, "{denied_write}");
    assert!(denied_write["reply"].as_str().unwrap().contains("mandate.projectIds"));
    assert_eq!(read_config(&repo_b)["check"], json!(["keep"]));

    // Allowed read of proj_a works.
    let allowed_read = call_rpc(
        &daemon,
        "agent.projectSettings",
        json!({ "sessionId": session_id, "project": "proj-a" }),
    );
    assert_eq!(allowed_read["ok"], true, "{allowed_read}");
    assert_eq!(allowed_read["project"]["config"]["check"], json!(["npm test"]));

    // Atomic validation failures leave disk & DB untouched and populate `reply`.
    let before = read_config(&repo_a);
    for bad_payload in [
        json!({ "sessionId": session_id, "name": "   " }),
        json!({ "sessionId": session_id, "checks": ["a"], "check": ["b"] }),
        json!({ "sessionId": session_id, "policy": { "poolSize": 33 } }),
        json!({ "sessionId": session_id, "policy": { "upstreamRemote": "origin" } }),
        json!({ "sessionId": session_id, "name": "no-stick", "policy": { "landingTarget": "nope-branch" } }),
        json!({ "sessionId": session_id }),
    ] {
        let res = call_rpc(&daemon, "agent.projectUpdateSettings", bad_payload.clone());
        assert_eq!(res["ok"], false, "expected refusal for {bad_payload}: {res}");
        assert!(
            res["reply"].as_str().is_some_and(|s| !s.is_empty()),
            "expected non-empty reply for {bad_payload}: {res}"
        );
    }
    assert_eq!(read_config(&repo_a), before);
    assert_eq!(daemon.db.get_project(&proj_a.id).unwrap().unwrap().name, "proj-a");

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_project_add_persists_custom_workspace_root_and_honors_pool_setup() {
    let tmp = TempDir::new("add-ws-root");
    let daemon = start_test_daemon(&tmp).await;
    let seed_repo = tmp.0.join("seed_repo");
    init_git_repo(&seed_repo);
    let seed_project = insert_project(
        &daemon,
        "seed",
        &seed_repo,
        &json!({ "schema_version": 1, "check": [] }),
    );
    let (_tid, session_id) = seed_session_task(
        &daemon,
        &tmp.0.join("iso"),
        &seed_project.id,
        "conversation",
        "{}",
        None,
        None,
    );

    // 1. Top-level workspaceLocation + workspaceRoot with nested policy.poolSize.
    let repo_top = tmp.0.join("repo_top");
    let custom_top = tmp.0.join("custom_top_ws");
    let default_top = PathBuf::from(format!("{}_workspaces", repo_top.to_string_lossy()));
    init_git_repo(&repo_top);

    let added_top = call_rpc(
        &daemon,
        "agent.projectAdd",
        json!({
            "sessionId": session_id,
            "root": repo_top.to_string_lossy(),
            "name": "custom-top",
            "workspaceLocation": "custom",
            "workspaceRoot": custom_top.to_string_lossy(),
            "policy": { "poolSize": 2 },
        }),
    );
    assert_eq!(added_top["ok"], true, "{added_top}");
    let top_id = added_top["project"]["id"].as_str().unwrap().to_string();

    let disk_top = read_config(&repo_top);
    assert_eq!(disk_top["workspaces"]["root"], "../custom_top_ws", "{disk_top}");
    assert_eq!(disk_top["workspaces"]["poolSize"], 2, "{disk_top}");
    assert!(
        disk_top["workspaces"].get("location").is_none(),
        "custom workspace must not keep location=managed: {disk_top}"
    );
    assert!(
        custom_top.join("ws1").is_dir() && custom_top.join("ws2").is_dir(),
        "expected materialized worktrees in {}",
        custom_top.display()
    );
    assert!(
        !default_top.exists(),
        "default pool dir {} must not be created",
        default_top.display()
    );

    let resources = call_rpc(&daemon, "resource.list", json!({}));
    let ws_top = resources
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["resource"]["id"] == format!("workspace:{top_id}"))
        .expect("workspace resource for custom-top");
    assert_eq!(ws_top["resource"]["capacity"], 2, "{ws_top}");
    let meta_root = ws_top["resource"]["meta"]["root"]
        .as_str()
        .expect("resource.meta.root");
    assert!(
        warmstart_os::same_path(meta_root, &custom_top),
        "expected meta.root={} to match {}",
        meta_root,
        custom_top.display()
    );

    // 2. Nested policy.workspaceLocation + policy.workspaceRoot also work.
    let repo_nested = tmp.0.join("repo_nested");
    let custom_nested = tmp.0.join("custom_nested_ws");
    init_git_repo(&repo_nested);

    let added_nested = call_rpc(
        &daemon,
        "agent.projectAdd",
        json!({
            "sessionId": session_id,
            "root": repo_nested.to_string_lossy(),
            "name": "custom-nested",
            "policy": {
                "workspaceLocation": "custom",
                "workspaceRoot": custom_nested.to_string_lossy(),
                "poolSize": 1,
            },
        }),
    );
    assert_eq!(added_nested["ok"], true, "{added_nested}");
    let disk_nested = read_config(&repo_nested);
    assert_eq!(
        disk_nested["workspaces"]["root"], "../custom_nested_ws",
        "{disk_nested}"
    );
    assert!(
        custom_nested.join("ws1").is_dir(),
        "expected materialized worktree in {}",
        custom_nested.display()
    );

    // 3. Top-level workspaceLocation: "managed" overrides nested policy.workspaceRoot.
    let repo_managed = tmp.0.join("repo_managed");
    let ignored_ws = tmp.0.join("ignored_ws");
    init_git_repo(&repo_managed);

    let added_managed = call_rpc(
        &daemon,
        "agent.projectAdd",
        json!({
            "sessionId": session_id,
            "root": repo_managed.to_string_lossy(),
            "name": "managed-override",
            "workspaceLocation": "managed",
            "policy": {
                "workspaceRoot": ignored_ws.to_string_lossy(),
                "poolSize": 0,
            },
        }),
    );
    assert_eq!(added_managed["ok"], true, "{added_managed}");
    let disk_managed = read_config(&repo_managed);
    assert_eq!(
        disk_managed["workspaces"]["location"], "managed",
        "{disk_managed}"
    );
    assert!(
        disk_managed["workspaces"].get("root").is_none(),
        "top-level managed must drop nested workspaceRoot: {disk_managed}"
    );

    // 4. Invalid top-level workspaceRoot (inside project dir) fails before registering project.
    let repo_bad = tmp.0.join("repo_bad");
    init_git_repo(&repo_bad);
    let inside = repo_bad.join("inside_ws");
    let bad = call_rpc(
        &daemon,
        "agent.projectAdd",
        json!({
            "sessionId": session_id,
            "root": repo_bad.to_string_lossy(),
            "name": "bad-root",
            "workspaceLocation": "custom",
            "workspaceRoot": inside.to_string_lossy(),
        }),
    );
    assert_eq!(bad["ok"], false, "{bad}");
    assert!(!repo_bad.join(".warmstart").join("project.json").exists());

    daemon.shutdown().await;
}
