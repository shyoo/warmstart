//! Wave 6 integration tests covering all 33 extended `project.*`, `looseend.*`,
//! `scratchpad.*`, and `attachment.*` RPC handlers in `warmstart-daemon`.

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
            "warmstart-w6-{tag}-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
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

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

async fn start_test_daemon(tmp: &TempDir) -> warmstart_daemon::RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        token: None,
        version: "0.3.18-w6".to_string(),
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
    git_cmd(dir, &["add", "README.md"]);
    git_cmd(dir, &["commit", "-m", "initial"]);
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[tokio::test]
async fn projects_ext_inspect_create_reorder_relocate_config_checks() {
    let tmp = TempDir::new("proj");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    let repo_a = tmp.0.join("repo_a");
    init_git_repo(&repo_a);
    fs::write(
        repo_a.join("package.json"),
        r#"{"name":"alpha","scripts":{"typecheck":"tsc","lint":"eslint","test":"vitest","build":"vite build"},"devDependencies":{"typescript":"5.0.0"}}"#,
    )
    .unwrap();
    fs::write(repo_a.join("CONTRIBUTING.md"), "# Contribute\n").unwrap();

    // project.inspect (before adding, no project.json)
    let insp = rpc_ok(
        &client,
        port,
        &token,
        "project.inspect",
        Some(json!({ "root": repo_a.to_string_lossy() })),
    )
    .await;
    assert_eq!(insp["exists"], true);
    assert_eq!(insp["isDirectory"], true);
    assert_eq!(insp["empty"], false);
    assert_eq!(insp["vcs"], "git");
    assert_eq!(insp["hasConfig"], false);
    assert!(insp["config"].is_null(), "config must be null when absent");
    assert_eq!(insp["suggestedName"], "alpha");
    assert_eq!(insp["contributing"], "CONTRIBUTING.md");
    assert_eq!(insp["docs"]["README.md"], true);
    assert_eq!(insp["docs"]["AGENTS.md"], false);
    assert_eq!(insp["workspace"]["state"], "free");
    assert_eq!(insp["workspace"]["usable"], true);
    let proposed = insp["proposedChecks"].as_array().unwrap();
    assert!(proposed.iter().any(|v| v == "npm run test"));

    // project.workspaceRoot rejects inside-project
    let inside = repo_a.join("nested_ws");
    let ws_inside = rpc_ok(
        &client,
        port,
        &token,
        "project.workspaceRoot",
        Some(json!({ "root": repo_a.to_string_lossy(), "workspaceRoot": inside.to_string_lossy() })),
    )
    .await;
    assert_eq!(ws_inside["state"], "inside-project");
    assert_eq!(ws_inside["usable"], false);

    // project.docTemplates only proposes missing docs
    let templates = rpc_ok(
        &client,
        port,
        &token,
        "project.docTemplates",
        Some(json!({ "root": repo_a.to_string_lossy(), "name": "Alpha", "checks": ["npm test"] })),
    )
    .await;
    let doc_names: Vec<&str> = templates["docs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["name"].as_str().unwrap())
        .collect();
    assert!(!doc_names.contains(&"README.md"));
    assert!(doc_names.contains(&"AGENTS.md"));
    assert!(doc_names.contains(&"HANDOFF.md"));

    // project.create on a brand-new dir with gitInit + scaffoldingGit: ignore + docs
    let repo_b = tmp.0.join("repo_b");
    let created = rpc_ok(
        &client,
        port,
        &token,
        "project.create",
        Some(json!({
            "root": repo_b.to_string_lossy(),
            "name": "Beta",
            "createDirectory": true,
            "gitInit": true,
            "scaffoldingGit": "ignore",
            "checks": ["cargo test"],
            "docs": [{ "name": "AGENTS.md", "content": "# Beta\n" }]
        })),
    )
    .await;
    let beta_id = created["project"]["id"].as_str().unwrap().to_string();
    assert!(repo_b.join(".git").exists());
    assert!(repo_b.join(".warmstart/project.json").is_file());
    assert!(repo_b.join("AGENTS.md").is_file());
    assert!(fs::read_to_string(repo_b.join(".gitignore"))
        .unwrap()
        .contains(".warmstart/project.json"));

    // project.create local mode writes .git/info/exclude and skips docs
    let repo_c = tmp.0.join("repo_c");
    let created_c = rpc_ok(
        &client,
        port,
        &token,
        "project.create",
        Some(json!({
            "root": repo_c.to_string_lossy(),
            "createDirectory": true,
            "gitInit": true,
            "scaffoldingGit": "local",
            "docs": [{ "name": "AGENTS.md", "content": "skip me" }]
        })),
    )
    .await;
    let gamma_id = created_c["project"]["id"].as_str().unwrap().to_string();
    assert!(!repo_c.join("AGENTS.md").exists());
    assert!(fs::read_to_string(repo_c.join(".git/info/exclude"))
        .unwrap()
        .contains(".warmstart/"));

    // Add repo_a and test alreadyAdded + taken workspace root
    let alpha = rpc_ok(
        &client,
        port,
        &token,
        "project.add",
        Some(json!({ "root": repo_a.to_string_lossy() })),
    )
    .await;
    let alpha_id = alpha["id"].as_str().unwrap().to_string();

    let insp_again = rpc_ok(
        &client,
        port,
        &token,
        "project.inspect",
        Some(json!({ "root": repo_a.to_string_lossy() })),
    )
    .await;
    assert_eq!(insp_again["alreadyAdded"]["id"], alpha_id);

    let ws_taken = rpc_ok(
        &client,
        port,
        &token,
        "project.workspaceRoot",
        Some(json!({
            "root": repo_b.to_string_lossy(),
            "workspaceRoot": format!("{}_workspaces", repo_a.to_string_lossy())
        })),
    )
    .await;
    assert_eq!(ws_taken["state"], "taken");
    assert_eq!(ws_taken["usable"], false);

    // project.reorder
    let reordered = rpc_ok(
        &client,
        port,
        &token,
        "project.reorder",
        Some(json!({ "ids": [gamma_id, alpha_id, beta_id] })),
    )
    .await;
    let order: Vec<&str> = reordered
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(order, vec![gamma_id.as_str(), alpha_id.as_str(), beta_id.as_str()]);

    // project.relocate
    let moved_c = tmp.0.join("repo_c_moved");
    fs::rename(&repo_c, &moved_c).unwrap();
    let relocated = rpc_ok(
        &client,
        port,
        &token,
        "project.relocate",
        Some(json!({ "id": gamma_id, "root": moved_c.to_string_lossy() })),
    )
    .await;
    assert!(same_path(
        relocated["root"].as_str().unwrap(),
        &moved_c
    ));

    // project.listArchived
    rpc_ok(
        &client,
        port,
        &token,
        "project.archive",
        Some(json!({ "id": gamma_id })),
    )
    .await;
    let archived = rpc_ok(&client, port, &token, "project.listArchived", None).await;
    assert_eq!(archived.as_array().unwrap().len(), 1);
    assert_eq!(archived[0]["id"], gamma_id);

    // project.proposeChecks, setChecks, setPostLanding, writeConfig
    let pc = rpc_ok(
        &client,
        port,
        &token,
        "project.proposeChecks",
        Some(json!({ "id": alpha_id })),
    )
    .await;
    assert!(pc["checks"].as_array().unwrap().len() >= 2);

    let sc = rpc_ok(
        &client,
        port,
        &token,
        "project.setChecks",
        Some(json!({ "id": alpha_id, "checks": ["npm test", "npm run lint"] })),
    )
    .await;
    assert_eq!(sc["config"]["check"], json!(["npm test", "npm run lint"]));
    assert!(sc["config"].get("checks").is_none());

    let sp = rpc_ok(
        &client,
        port,
        &token,
        "project.setPostLanding",
        Some(json!({ "id": alpha_id, "commands": ["echo landed"] })),
    )
    .await;
    assert_eq!(sp["config"]["postLanding"], json!(["echo landed"]));

    let wc = rpc_ok(
        &client,
        port,
        &token,
        "project.writeConfig",
        Some(json!({ "id": alpha_id })),
    )
    .await;
    let cfg_disk: Value =
        serde_json::from_str(&fs::read_to_string(wc["path"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(cfg_disk["check"], json!(["npm test", "npm run lint"]));
    assert!(cfg_disk.get("checks").is_none());
    assert_eq!(cfg_disk["postLanding"], json!(["echo landed"]));

    daemon.shutdown().await;
}

#[tokio::test]
async fn projects_ext_clone_fork_sync_flow_sizes_activity_prune() {
    let tmp = TempDir::new("git");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    // project.cloneReadiness
    let ready = rpc_ok(&client, port, &token, "project.cloneReadiness", None).await;
    assert_eq!(ready["git"], true);

    // Build a bare upstream repo + clone it with project.clone
    let seed = tmp.0.join("seed");
    init_git_repo(&seed);
    let bare_upstream = tmp.0.join("upstream.git");
    git_cmd(
        &tmp.0,
        &[
            "clone",
            "--bare",
            seed.to_str().unwrap(),
            bare_upstream.to_str().unwrap(),
        ],
    );

    let cloned_dir = tmp.0.join("cloned");
    let cloned = rpc_ok(
        &client,
        port,
        &token,
        "project.clone",
        Some(json!({
            "source": bare_upstream.to_string_lossy(),
            "root": cloned_dir.to_string_lossy(),
            "fork": false
        })),
    )
    .await;
    assert_eq!(cloned["defaultBranch"], "main");
    assert!(cloned["upstreamRemote"].is_null());

    // Register cloned project and add a second bare remote to exercise makeForkHome + syncUpstream
    let bare_fork = tmp.0.join("fork.git");
    git_cmd(
        &tmp.0,
        &[
            "clone",
            "--bare",
            seed.to_str().unwrap(),
            bare_fork.to_str().unwrap(),
        ],
    );
    git_cmd(
        &cloned_dir,
        &["remote", "add", "upstream", bare_fork.to_str().unwrap()],
    );

    let proj = rpc_ok(
        &client,
        port,
        &token,
        "project.add",
        Some(json!({ "root": cloned_dir.to_string_lossy(), "name": "Cloned" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    let swapped = rpc_ok(
        &client,
        port,
        &token,
        "project.makeForkHome",
        Some(json!({ "id": pid })),
    )
    .await;
    assert!(swapped["upstream"].as_str().unwrap().contains("upstream.git"));
    assert!(swapped["fork"].as_str().unwrap().contains("fork.git"));

    // Push a new commit to upstream.git and sync it into cloned_dir
    fs::write(seed.join("upstream_file.txt"), "hello upstream\n").unwrap();
    git_cmd(&seed, &["add", "upstream_file.txt"]);
    git_cmd(&seed, &["commit", "-m", "upstream commit"]);
    git_cmd(&seed, &["push", bare_upstream.to_str().unwrap(), "main"]);

    let synced = rpc_ok(
        &client,
        port,
        &token,
        "project.syncUpstream",
        Some(json!({ "id": pid })),
    )
    .await;
    assert_eq!(synced["incoming"], 1);
    assert_eq!(synced["fastForward"], true);
    assert!(cloned_dir.join("upstream_file.txt").is_file());

    // Configure poolSize=1 and create ws1 (kept), ws2 (clean extra -> removed), ws3 (dirty extra -> kept)
    rpc_ok(
        &client,
        port,
        &token,
        "project.setPolicy",
        Some(json!({ "id": pid, "poolSize": 1 })),
    )
    .await;
    let ws_root = PathBuf::from(format!("{}_workspaces", cloned_dir.to_string_lossy()));
    let ws2 = ws_root.join("ws2");
    let ws3 = ws_root.join("ws3");
    git_cmd(
        &cloned_dir,
        &["worktree", "add", "--detach", ws2.to_str().unwrap(), "HEAD"],
    );
    git_cmd(
        &cloned_dir,
        &["worktree", "add", "--detach", ws3.to_str().unwrap(), "HEAD"],
    );
    fs::write(ws3.join("dirty.txt"), "uncommitted\n").unwrap();

    // project.flow (read-only)
    let flow = rpc_ok(
        &client,
        port,
        &token,
        "project.flow",
        Some(json!({ "projectId": pid })),
    )
    .await;
    let flow_arr = flow.as_array().unwrap();
    assert!(flow_arr.iter().any(|r| r["kind"] == "trunk"));
    assert!(flow_arr.iter().any(|r| r["label"] == "ws1"));

    // project.poolSizes
    let sizes = rpc_ok(
        &client,
        port,
        &token,
        "project.poolSizes",
        Some(json!({ "id": pid })),
    )
    .await;
    assert!(sizes.as_array().unwrap().len() >= 3);

    // project.poolStorage
    let storage = rpc_ok(
        &client,
        port,
        &token,
        "project.poolStorage",
        Some(json!({ "id": pid })),
    )
    .await;
    assert!(storage["members"].is_array());
    assert!(storage["extraMembers"].is_array());
    assert!(storage["cow"]["supported"].is_boolean());
    assert!(storage["cow"]["filesystem"].is_string());
    assert!(storage["cow"]["mechanism"].is_string());
    assert!(storage["cow"]["probedPath"].is_string());
    assert_eq!(storage["dependencyStore"]["configured"], false);
    assert!(storage["dependencyStore"]["bytes"].is_null());

    // project.activity
    let task = rpc_ok(
        &client,
        port,
        &token,
        "task.create",
        Some(json!({ "projectId": pid, "title": "Activity task" })),
    )
    .await;
    let tid = task["id"].as_str().unwrap();
    let act = rpc_ok(
        &client,
        port,
        &token,
        "project.activity",
        Some(json!({ "projectId": pid, "limit": 10 })),
    )
    .await;
    assert!(act.as_array().unwrap().iter().any(|e| e["taskId"] == tid && e["kind"] == "filed"));

    // project.pruneWorktrees with extrasOnly: true removes clean ws2, keeps ws1 and dirty ws3
    let pruned = rpc_ok(
        &client,
        port,
        &token,
        "project.pruneWorktrees",
        Some(json!({ "id": pid, "extrasOnly": true })),
    )
    .await;
    let removed = pruned["removed"].as_array().unwrap();
    let kept = pruned["kept"].as_array().unwrap();
    assert!(
        removed.iter().any(|p| p.as_str().unwrap().ends_with("ws2")),
        "expected ws2 in removed, got pruned={pruned}"
    );
    assert!(kept.iter().any(|k| k["path"].as_str().unwrap().ends_with("ws1")));
    assert!(kept.iter().any(|k| k["path"].as_str().unwrap().ends_with("ws3")));

    daemon.shutdown().await;
}

#[tokio::test]
async fn looseend_full_lifecycle() {
    let tmp = TempDir::new("loose");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    let repo = tmp.0.join("repo");
    init_git_repo(&repo);
    let proj = rpc_ok(
        &client,
        port,
        &token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy(), "name": "LooseRepo" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    // 1. Unlanded task branch with 1 commit
    git_cmd(&repo, &["checkout", "-b", "warmstart/t101-unlanded"]);
    fs::write(repo.join("u.txt"), "unlanded\n").unwrap();
    git_cmd(&repo, &["add", "u.txt"]);
    git_cmd(&repo, &["commit", "-m", "unlanded work"]);

    // 2. Stranded zero-commit task branch
    git_cmd(&repo, &["checkout", "main"]);
    git_cmd(&repo, &["branch", "warmstart/t102-stranded"]);

    // 3. Merged PR branch recorded in task_deliveries
    git_cmd(&repo, &["checkout", "-b", "warmstart/t103-merged"]);
    fs::write(repo.join("m.txt"), "merged\n").unwrap();
    git_cmd(&repo, &["add", "m.txt"]);
    git_cmd(&repo, &["commit", "-m", "merged work"]);
    let merged_sha = git_cmd(&repo, &["rev-parse", "HEAD"]);
    git_cmd(&repo, &["checkout", "main"]);

    let task = rpc_ok(
        &client,
        port,
        &token,
        "task.create",
        Some(json!({ "projectId": pid, "title": "Merged delivery task" })),
    )
    .await;
    let tid = task["id"].as_str().unwrap().to_string();
    let now = now_ms();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into task_deliveries (id, task_id, project_id, provider, url, target, branch, head_sha, state, created_at, updated_at)
                 values ('del-1', ?, ?, 'github', 'https://example.com/pr/1', 'main', 'warmstart/t103-merged', ?, 'merged', ?, ?)",
                (&tid, &pid, &merged_sha, now, now),
            )?;
            Ok(())
        })
        .unwrap();

    // looseend.list finds all three
    let list = rpc_ok(&client, port, &token, "looseend.list", None).await;
    let items = list.as_array().unwrap();
    let unlanded = items
        .iter()
        .find(|i| i["branch"] == "warmstart/t101-unlanded")
        .expect("unlanded item")
        .clone();
    let stranded = items
        .iter()
        .find(|i| i["branch"] == "warmstart/t102-stranded")
        .expect("stranded item")
        .clone();
    assert!(items.iter().any(|i| i["branch"] == "warmstart/t103-merged" && i["kind"] == "merged"));

    // looseend.retire refuses unlanded commits, succeeds on zero-commit stranded
    let retire_fail = rpc_ok(
        &client,
        port,
        &token,
        "looseend.retire",
        Some(json!({ "projectId": pid, "branch": "warmstart/t101-unlanded" })),
    )
    .await;
    assert_eq!(retire_fail["deleted"], false);

    let retire_ok = rpc_ok(
        &client,
        port,
        &token,
        "looseend.retire",
        Some(json!({ "projectId": pid, "branch": "warmstart/t102-stranded" })),
    )
    .await;
    assert_eq!(retire_ok["deleted"], true);

    // looseend.delete requires confirmed: true when branch has unlanded commits
    let del_refused = rpc_ok(
        &client,
        port,
        &token,
        "looseend.delete",
        Some(json!({ "projectId": pid, "branch": "warmstart/t101-unlanded" })),
    )
    .await;
    assert_eq!(del_refused["deleted"], false);
    assert!(del_refused["reason"]
        .as_str()
        .unwrap()
        .contains("confirmation"));

    // looseend.reclaim files a task
    let reclaimed = rpc_ok(
        &client,
        port,
        &token,
        "looseend.reclaim",
        Some(unlanded.clone()),
    )
    .await;
    assert!(reclaimed["title"]
        .as_str()
        .unwrap()
        .contains("warmstart/t101-unlanded"));

    // looseend.delegateAll reports gone + files triage + skips duplicate
    let del_all = rpc_ok(
        &client,
        port,
        &token,
        "looseend.delegateAll",
        Some(json!({ "ids": [unlanded["id"], stranded["id"]] })),
    )
    .await;
    assert_eq!(del_all["gone"], 1);
    assert_eq!(del_all["filed"].as_array().unwrap().len(), 1);

    let del_all_dup = rpc_ok(
        &client,
        port,
        &token,
        "looseend.delegateAll",
        Some(json!({ "ids": [unlanded["id"]] })),
    )
    .await;
    assert_eq!(del_all_dup["skipped"].as_array().unwrap().len(), 1);

    // looseend.dismiss hides the item
    rpc_ok(
        &client,
        port,
        &token,
        "looseend.dismiss",
        Some(json!({ "id": unlanded["id"] })),
    )
    .await;
    let after_dismiss = rpc_ok(&client, port, &token, "looseend.list", None).await;
    assert!(!after_dismiss
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["id"] == unlanded["id"]));

    // looseend.delete succeeds once confirmed: true
    let del_ok = rpc_ok(
        &client,
        port,
        &token,
        "looseend.delete",
        Some(json!({ "projectId": pid, "branch": "warmstart/t101-unlanded", "confirmed": true })),
    )
    .await;
    assert_eq!(del_ok["deleted"], true);

    // looseend.cleanup deletes merged delivery branch and sets reconciled_at
    let cleaned = rpc_ok(
        &client,
        port,
        &token,
        "looseend.cleanup",
        Some(json!({ "projectId": pid, "branch": "warmstart/t103-merged" })),
    )
    .await;
    assert_eq!(cleaned["deleted"], true);

    // looseend.checkMerged runs cleanly
    let sweep = rpc_ok(&client, port, &token, "looseend.checkMerged", None).await;
    assert_eq!(sweep["ran"], true);
    assert_eq!(sweep["checked"], 0);

    daemon.shutdown().await;
}

#[tokio::test]
async fn scratchpad_optimistic_concurrency_crlf_and_path_guards() {
    let tmp = TempDir::new("pad");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    let repo = tmp.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let proj = rpc_ok(
        &client,
        port,
        &token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy(), "name": "PadRepo" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    // Global scratchpad get + save + conflict
    let g0 = rpc_ok(
        &client,
        port,
        &token,
        "scratchpad.get",
        Some(json!({ "projectId": null })),
    )
    .await;
    assert_eq!(g0["exists"], false);
    assert_eq!(g0["version"], "");

    let g1 = rpc_ok(
        &client,
        port,
        &token,
        "scratchpad.save",
        Some(json!({ "projectId": null, "text": "line1\nline2\n", "baseVersion": "" })),
    )
    .await;
    assert_eq!(g1["saved"], true);
    let v1 = g1["doc"]["version"].as_str().unwrap().to_string();

    let conflict = rpc_ok(
        &client,
        port,
        &token,
        "scratchpad.save",
        Some(json!({ "projectId": null, "text": "stale overwrite", "baseVersion": "" })),
    )
    .await;
    assert_eq!(conflict["saved"], false);
    assert_eq!(conflict["doc"]["version"], v1);
    assert_eq!(conflict["doc"]["text"], "line1\nline2\n");

    // Custom project scratchpad rejects traversal and bad extension
    let bad_ext = rpc(
        &client,
        port,
        &token,
        "scratchpad.setPath",
        Some(json!({ "projectId": pid, "path": "notes.exe" })),
    )
    .await;
    assert_eq!(bad_ext["ok"], false);

    let traversal = rpc(
        &client,
        port,
        &token,
        "scratchpad.setPath",
        Some(json!({ "projectId": pid, "path": "../escape.md" })),
    )
    .await;
    assert_eq!(traversal["ok"], false);

    // Valid custom path preserves CRLF on disk
    let crlf_path = repo.join("NOTES.md");
    fs::write(&crlf_path, "first\r\nsecond\r\n").unwrap();
    let set = rpc_ok(
        &client,
        port,
        &token,
        "scratchpad.setPath",
        Some(json!({ "projectId": pid, "path": "NOTES.md" })),
    )
    .await;
    assert_eq!(set["eol"], "\r\n");
    assert_eq!(set["text"], "first\nsecond\n");
    assert_eq!(set["relativePath"], "NOTES.md");

    let saved = rpc_ok(
        &client,
        port,
        &token,
        "scratchpad.save",
        Some(json!({
            "projectId": pid,
            "text": "updated\nlines\n",
            "baseVersion": set["version"]
        })),
    )
    .await;
    assert_eq!(saved["saved"], true);
    assert_eq!(saved["doc"]["eol"], "\r\n");
    let raw_bytes = fs::read_to_string(&crlf_path).unwrap();
    assert_eq!(raw_bytes, "updated\r\nlines\r\n");

    // Reset back to private default
    let reset = rpc_ok(
        &client,
        port,
        &token,
        "scratchpad.setPath",
        Some(json!({ "projectId": pid, "path": null })),
    )
    .await;
    assert!(reset["relativePath"].is_null());

    daemon.shutdown().await;
}

#[tokio::test]
async fn attachment_create_sniff_guards_folder_and_read() {
    let tmp = TempDir::new("att");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    // PNG magic bytes disguised with bogus declared MIME
    let png_bytes: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 1, 2, 3];
    let att = rpc_ok(
        &client,
        port,
        &token,
        "attachment.create",
        Some(json!({
            "dataBase64": base64_encode(&png_bytes),
            "mediaType": "text/plain",
            "name": "shot.txt",
            "width": 16,
            "height": 16
        })),
    )
    .await;
    assert_eq!(att["kind"], "image");
    assert_eq!(att["mediaType"], "image/png");
    let att_id = att["id"].as_str().unwrap().to_string();

    // attachment.read roundtrip
    let read_back = rpc_ok(
        &client,
        port,
        &token,
        "attachment.read",
        Some(json!({ "id": att_id })),
    )
    .await;
    assert_eq!(read_back["dataBase64"], base64_encode(&png_bytes));
    assert_eq!(read_back["attachment"]["id"], att_id);

    // Traversal filename refused
    let bad_name = rpc(
        &client,
        port,
        &token,
        "attachment.create",
        Some(json!({
            "dataBase64": base64_encode(b"hi"),
            "mediaType": "text/plain",
            "name": "../evil.txt"
        })),
    )
    .await;
    assert_eq!(bad_name["ok"], false);

    // > 10 MB refused
    let huge = vec![b'a'; 10 * 1024 * 1024 + 1];
    let too_big = rpc(
        &client,
        port,
        &token,
        "attachment.create",
        Some(json!({
            "dataBase64": base64_encode(&huge),
            "mediaType": "application/octet-stream",
            "name": "big.bin"
        })),
    )
    .await;
    assert_eq!(too_big["ok"], false);

    // attachment.folder existing vs missing
    let existing_dir = tmp.0.join("folder_ok");
    fs::create_dir_all(&existing_dir).unwrap();
    let folder = rpc_ok(
        &client,
        port,
        &token,
        "attachment.folder",
        Some(json!({ "path": existing_dir.to_string_lossy() })),
    )
    .await;
    assert_eq!(folder["kind"], "folder");
    assert_eq!(folder["mediaType"], "inode/directory");

    let missing_folder = rpc(
        &client,
        port,
        &token,
        "attachment.folder",
        Some(json!({ "path": tmp.0.join("does_not_exist").to_string_lossy() })),
    )
    .await;
    assert_eq!(missing_folder["ok"], false);

    daemon.shutdown().await;
}
