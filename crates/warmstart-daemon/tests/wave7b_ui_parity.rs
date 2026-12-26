//! Wave 7b integration tests pinning renderer-facing RPC and event contracts
//! aligned while driving the full L3 UI oracle (`WARMSTART_RUST_DAEMON=1 npm run test:ui`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use uuid::Uuid;
use warmstart_daemon::{start_daemon, DaemonConfig};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w7b-{tag}-{}-{}",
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

async fn start_test_daemon(tmp: &TempDir) -> warmstart_daemon::RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        token: None,
        version: "0.3.18-w7b".to_string(),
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

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Warmstart Test")
        .env("GIT_AUTHOR_EMAIL", "test@warmstart.local")
        .env("GIT_COMMITTER_NAME", "Warmstart Test")
        .env("GIT_COMMITTER_EMAIL", "test@warmstart.local")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("create repo dir");
    git_in(dir, &["init", "-b", "main"]);
    fs::write(dir.join("README.md"), "# Seed\n").expect("write readme");
    git_in(dir, &["add", "README.md"]);
    git_in(dir, &["commit", "-m", "initial commit"]);
}

async fn ws_connect(addr: std::net::SocketAddr, port: u16, token: &str) -> TcpStream {
    let mut ws = TcpStream::connect(addr).await.expect("ws connect");
    let req = format!(
        "GET /events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    ws.write_all(req.as_bytes()).await.expect("ws handshake write");
    let mut handshake = Vec::new();
    let mut byte = [0u8; 1];
    while !handshake.ends_with(b"\r\n\r\n") {
        ws.read_exact(&mut byte).await.expect("ws handshake read");
        handshake.push(byte[0]);
    }
    let hs = String::from_utf8_lossy(&handshake);
    assert!(hs.starts_with("HTTP/1.1 101"), "unexpected handshake: {hs}");
    ws
}

async fn read_ws_text_frame(ws: &mut TcpStream) -> Value {
    let mut hdr = [0u8; 2];
    ws.read_exact(&mut hdr).await.expect("ws header");
    let mut len = (hdr[1] & 0x7f) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        ws.read_exact(&mut ext).await.expect("ws len16");
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        ws.read_exact(&mut ext).await.expect("ws len64");
        len = u64::from_be_bytes(ext) as usize;
    }
    let mut payload = vec![0u8; len];
    ws.read_exact(&mut payload).await.expect("ws payload");
    serde_json::from_slice(&payload).expect("ws json")
}

async fn wait_for_event(ws: &mut TcpStream, event_type: &str) -> Value {
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for event '{event_type}'"),
            ev = read_ws_text_frame(ws) => {
                if ev.get("type").and_then(Value::as_str) == Some(event_type) {
                    return ev;
                }
            }
        }
    }
}

#[tokio::test]
async fn wave7b_system_settings_fleet_and_doctor_shapes() {
    let tmp = TempDir::new("sys");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let tok = daemon.token.clone();

    // controller.report full shape with limit/offset
    let ctrl = rpc_ok(
        &client,
        port,
        &tok,
        "controller.report",
        Some(json!({ "limit": 10, "offset": 0 })),
    )
    .await;
    assert!(ctrl["generatedAt"].is_number(), "{ctrl}");
    assert!(ctrl["controllers"].is_array(), "{ctrl}");
    assert!(ctrl["pending"].is_number(), "{ctrl}");
    assert!(ctrl["usedThisHour"].is_number(), "{ctrl}");
    assert_eq!(ctrl["hourlyCap"], 20, "{ctrl}");
    assert!(ctrl["recent"].is_array(), "{ctrl}");
    assert!(ctrl["total"].is_number(), "{ctrl}");
    assert!(ctrl["spentTokens"].is_number(), "{ctrl}");
    assert!(ctrl["fallbacks"].is_number(), "{ctrl}");

    // settings.get full merged defaults (no key) + legacy key/value + Partial<Settings> patch
    let defaults = rpc_ok(&client, port, &tok, "settings.get", None).await;
    assert!(defaults.is_object(), "{defaults}");
    assert!(defaults.get("directoryAccessMode").is_some(), "{defaults}");

    let patched = rpc_ok(
        &client,
        port,
        &tok,
        "settings.set",
        Some(json!({ "directoryAccessMode": "trust" })),
    )
    .await;
    assert_eq!(patched["directoryAccessMode"], "trust", "{patched}");

    let legacy_set = rpc_ok(
        &client,
        port,
        &tok,
        "settings.set",
        Some(json!({ "key": "directoryAccessMode", "value": "confirm" })),
    )
    .await;
    assert_eq!(legacy_set["key"], "directoryAccessMode", "{legacy_set}");
    assert_eq!(legacy_set["value"], "confirm", "{legacy_set}");
    assert!(legacy_set["updatedAt"].is_number(), "{legacy_set}");

    let legacy_get = rpc_ok(
        &client,
        port,
        &tok,
        "settings.get",
        Some(json!({ "key": "directoryAccessMode" })),
    )
    .await;
    assert_eq!(legacy_get["value"], "confirm", "{legacy_get}");

    // cost.report full shape
    let cost = rpc_ok(&client, port, &tok, "cost.report", None).await;
    assert!(cost["generatedAt"].is_number(), "{cost}");
    assert!(cost["objective"].is_object(), "{cost}");
    assert!(cost["reserves"].is_array(), "{cost}");
    assert!(cost["decisions"].is_array(), "{cost}");
    assert!(cost["recent"].is_array(), "{cost}");
    assert!(cost["settings"].is_object(), "{cost}");
    assert!(cost["costFactors"].is_object(), "{cost}");
    assert!(cost["spend"].is_array(), "{cost}");
    assert!(cost["workers"].is_array(), "{cost}");

    // adapter.list exposes declarative login metadata
    let adapters = rpc_ok(&client, port, &tok, "adapter.list", None).await;
    let adapter_arr = adapters.as_array().expect("adapter.list array");
    assert!(!adapter_arr.is_empty());
    for a in adapter_arr {
        assert!(a.get("login").is_some(), "missing login on adapter: {a}");
    }

    // worker.create + quota.record -> fleet.list flattens DatedQuota and exposes worker.credits
    let iso_root = tmp.0.join("iso-claude");
    fs::create_dir_all(&iso_root).unwrap();
    let worker = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({
            "adapterId": "claude-code",
            "label": "Wave7b Worker",
            "isolationRoot": iso_root.to_string_lossy(),
        })),
    )
    .await;
    let worker_id = worker["id"].as_str().unwrap().to_string();
    assert!(worker.get("credits").is_some(), "{worker}");
    assert!(worker.get("defaultModels").is_some(), "{worker}");

    let _ = rpc_ok(
        &client,
        port,
        &tok,
        "quota.record",
        Some(json!({
            "workerId": worker_id,
            "sampledAt": 1_899_999_000_000i64,
            "source": "cli",
            "windows": [{
                "id": "five_hour",
                "label": "5h",
                "percent": 25.0,
                "resetsAt": 1_900_000_000_000i64,
            }],
        })),
    )
    .await;

    let fleet = rpc_ok(&client, port, &tok, "fleet.list", None).await;
    let entry = fleet
        .as_array()
        .expect("fleet.list array")
        .iter()
        .find(|e| e["worker"]["id"] == worker_id)
        .expect("worker in fleet");
    assert!(entry["quota"]["windows"].is_array(), "flat quota windows: {entry}");
    assert!(entry["quota"]["ageMs"].is_number(), "flat quota ageMs: {entry}");
    assert!(entry["quota"].get("stale").is_some(), "flat quota stale: {entry}");

    // doctor.run full DoctorReport shape (retaining legacy eligible/issues/quota)
    let doc = rpc_ok(&client, port, &tok, "doctor.run", None).await;
    assert!(doc["generatedAt"].is_number(), "{doc}");
    assert!(doc["ok"].is_boolean(), "{doc}");
    assert!(doc["daemon"]["version"].is_string(), "{doc}");
    assert!(doc["daemon"]["pid"].is_number(), "{doc}");
    assert!(doc["daemon"]["port"].is_number(), "{doc}");
    assert!(doc["daemon"]["dbPath"].is_string(), "{doc}");
    assert!(doc["adapters"].is_array(), "{doc}");
    assert!(doc["tools"].is_array(), "{doc}");
    assert!(doc["projects"].is_array(), "{doc}");
    assert!(doc["costModels"].is_array(), "{doc}");
    assert!(doc["warnings"].is_array(), "{doc}");
    let doc_worker = doc["workers"]
        .as_array()
        .expect("doctor workers")
        .iter()
        .find(|w| w["workerId"] == worker_id)
        .expect("worker in doctor");
    assert!(doc_worker["isolationRootExists"].is_boolean(), "{doc_worker}");
    assert!(doc_worker.get("loggedIn").is_some(), "{doc_worker}");
    assert!(doc_worker.get("lastQuota").is_some(), "{doc_worker}");
    assert!(doc_worker["eligible"].is_boolean(), "{doc_worker}");
    assert!(doc_worker["issues"].is_array(), "{doc_worker}");

    // resource.list exposes free = max(0, capacity - inUse)
    let resources = rpc_ok(&client, port, &tok, "resource.list", None).await;
    for r in resources.as_array().expect("resource.list array") {
        let cap = r["capacity"].as_i64().unwrap_or(0);
        let in_use = r["inUse"].as_i64().unwrap_or(0);
        assert_eq!(r["free"].as_i64(), Some((cap - in_use).max(0)), "{r}");
    }

    daemon.shutdown().await;
}

#[tokio::test]
async fn wave7b_task_detail_filters_attachments_diff_and_land_commits() {
    let tmp = TempDir::new("tasks");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let tok = daemon.token.clone();

    let repo = tmp.0.join("repo");
    init_git_repo(&repo);
    let project = rpc_ok(
        &client,
        port,
        &tok,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy(), "name": "DiffProj" })),
    )
    .await;
    let project_id = project["id"].as_str().unwrap().to_string();

    // Create one project-less task and one project task to verify projectId: null filtering
    let orphan = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Orphan task", "prompt": "no project here" })),
    )
    .await;
    let orphan_id = orphan["id"].as_str().unwrap().to_string();
    assert!(orphan.get("createdBy").is_some(), "{orphan}");
    assert!(orphan["mandate"]["allowed"].is_array(), "{orphan}");
    assert_eq!(orphan["budget"]["grantedTokens"], 0, "{orphan}");
    assert_eq!(orphan["branchUnit"], 1, "{orphan}");

    // Upload attachment and bind via task.create
    let att = rpc_ok(
        &client,
        port,
        &tok,
        "attachment.create",
        Some(json!({
            "name": "note.txt",
            "mediaType": "text/plain",
            "dataBase64": "aGVsbG8=",
        })),
    )
    .await;
    let att_id = att["id"].as_str().unwrap().to_string();

    let proj_task = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({
            "projectId": project_id,
            "title": "Landed diff task",
            "prompt": "add edited.txt",
            "attachmentIds": [att_id],
        })),
    )
    .await;
    let task_id = proj_task["id"].as_str().unwrap().to_string();

    // projectId: null returns only tasks with null project_id
    let null_list = rpc_ok(
        &client,
        port,
        &tok,
        "task.list",
        Some(json!({ "projectId": Value::Null })),
    )
    .await;
    let null_ids: Vec<&str> = null_list
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["id"].as_str())
        .collect();
    assert!(null_ids.contains(&orphan_id.as_str()), "{null_list}");
    assert!(!null_ids.contains(&task_id.as_str()), "{null_list}");

    let null_page = rpc_ok(
        &client,
        port,
        &tok,
        "task.page",
        Some(json!({ "projectId": Value::Null, "limit": 20, "offset": 0 })),
    )
    .await;
    let page_items = null_page["tasks"].as_array().expect("task.page tasks");
    assert!(
        page_items.iter().any(|t| t["id"] == orphan_id),
        "{null_page}"
    );
    assert!(
        !page_items.iter().any(|t| t["id"] == task_id),
        "{null_page}"
    );

    // Seed a worker + run with a prompt to verify runs[].prompt in task.get
    let w = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "claude-code", "label": "Seed Worker" })),
    )
    .await;
    let wid = w["id"].as_str().unwrap().to_string();
    daemon
        .db
        .write(|tx| {
            let now = 1_700_000_000_000i64;
            tx.execute(
                "insert into runs (id, task_id, project_id, worker_id, adapter_id, prompt, started_at, outcome)
                 values ('run-w7b-1', ?, ?, ?, 'claude-code', 'seed prompt body', ?, 'completed')",
                (&task_id, &project_id, &wid, now),
            )?;
            Ok(())
        })
        .expect("seed run");

    let detail = rpc_ok(
        &client,
        port,
        &tok,
        "task.get",
        Some(json!({ "id": task_id })),
    )
    .await;
    assert_eq!(detail["runs"][0]["prompt"], "seed prompt body", "{detail}");
    assert_eq!(detail["runs"][0]["taskId"], task_id, "{detail}");
    let msg_atts = detail["messages"][0]["attachments"]
        .as_array()
        .expect("message attachments");
    assert_eq!(msg_atts.len(), 1, "{detail}");
    assert_eq!(msg_atts[0]["taskId"], task_id, "{detail}");
    let preview = detail["previewPrompt"].as_str().unwrap_or("");
    assert!(preview.contains("note.txt"), "previewPrompt missing attachment: {preview}");

    // Create a branch commit matching the task branch and verify diffSummary -> landConversation -> commits -> commitDiff -> post-landing diffSummary/diffFile
    let branch = format!("warmstart/t{}-landed-diff", proj_task["seq"].as_i64().unwrap());
    daemon
        .db
        .write(|tx| {
            tx.execute("update tasks set branch = ? where id = ?", (&branch, &task_id))?;
            Ok(())
        })
        .expect("set task branch");
    git_in(&repo, &["checkout", "-b", &branch]);
    fs::write(repo.join("edited.txt"), "hello wave7b\n").expect("write edited.txt");
    git_in(&repo, &["add", "edited.txt"]);
    git_in(&repo, &["commit", "-m", "add edited.txt"]);
    let commit_sha = git_in(&repo, &["rev-parse", "HEAD"]);
    git_in(&repo, &["checkout", "main"]);

    let sum_before = rpc_ok(
        &client,
        port,
        &tok,
        "task.diffSummary",
        Some(json!({ "id": task_id })),
    )
    .await;
    assert_eq!(sum_before["ok"], true, "{sum_before}");
    assert_eq!(sum_before["from"], "branch", "{sum_before}");
    assert_eq!(sum_before["insertions"], 1, "{sum_before}");
    assert_eq!(sum_before["deletions"], 0, "{sum_before}");
    assert_eq!(sum_before["filesTruncated"], false, "{sum_before}");
    let file_entry = &sum_before["files"][0];
    assert_eq!(file_entry["path"], "edited.txt", "{sum_before}");
    assert_eq!(file_entry["added"], 1, "{sum_before}");
    assert_eq!(file_entry["removed"], 0, "{sum_before}");
    assert_eq!(file_entry["binary"], false, "{sum_before}");
    assert_eq!(file_entry["generated"], false, "{sum_before}");

    // Land the conversation; must record the commit in task_commits
    let landed = rpc_ok(
        &client,
        port,
        &tok,
        "task.landConversation",
        Some(json!({ "id": task_id, "finishPolicy": "commit-and-merge" })),
    )
    .await;
    assert_eq!(landed["ok"], true, "{landed}");
    assert_eq!(landed["landed"], true, "{landed}");

    let after_detail = rpc_ok(
        &client,
        port,
        &tok,
        "task.get",
        Some(json!({ "id": task_id })),
    )
    .await;
    let commits = after_detail["commits"].as_array().expect("commits array");
    assert_eq!(commits.len(), 1, "{after_detail}");
    assert_eq!(commits[0]["sha"], commit_sha, "{commits:?}");
    assert_eq!(commits[0]["subject"], "add edited.txt", "{commits:?}");
    assert_eq!(commits[0]["target"], "main", "{commits:?}");
    assert_eq!(commits[0]["source"], "landing", "{commits:?}");
    assert!(commits[0]["recordedAt"].is_number(), "{commits:?}");

    // task.commitDiff works on the recorded commit
    let cdiff = rpc_ok(
        &client,
        port,
        &tok,
        "task.commitDiff",
        Some(json!({ "id": task_id, "sha": commit_sha })),
    )
    .await;
    assert_eq!(cdiff["ok"], true, "{cdiff}");
    assert_eq!(cdiff["from"], "commit", "{cdiff}");
    assert_eq!(cdiff["insertions"], 1, "{cdiff}");
    assert_eq!(cdiff["files"][0]["path"], "edited.txt", "{cdiff}");

    // Post-landing task.diffSummary and task.diffFile still resolve via task_commits even after branch deletion
    let sum_after = rpc_ok(
        &client,
        port,
        &tok,
        "task.diffSummary",
        Some(json!({ "id": task_id })),
    )
    .await;
    assert_eq!(sum_after["ok"], true, "{sum_after}");
    assert_eq!(sum_after["from"], "commits", "{sum_after}");
    assert_eq!(sum_after["files"][0]["path"], "edited.txt", "{sum_after}");

    let file_after = rpc_ok(
        &client,
        port,
        &tok,
        "task.diffFile",
        Some(json!({ "id": task_id, "path": "edited.txt" })),
    )
    .await;
    assert_eq!(file_after["ok"], true, "{file_after}");
    assert!(
        file_after["patch"].as_str().unwrap_or("").contains("+hello wave7b"),
        "{file_after}"
    );
    assert_eq!(file_after["diff"], file_after["patch"], "{file_after}");

    // project.archive refuses while an unfinished task exists
    let archive_refused = rpc(
        &client,
        port,
        &tok,
        "project.archive",
        Some(json!({ "id": project_id, "archived": true })),
    )
    .await;
    assert_eq!(archive_refused["ok"], false, "expected archive refusal: {archive_refused}");

    daemon.shutdown().await;
}

#[tokio::test]
async fn wave7b_project_wizard_policy_and_question_opened_event() {
    let tmp = TempDir::new("proj");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let tok = daemon.token.clone();

    let repo = tmp.0.join("wiz-proj");
    init_git_repo(&repo);
    fs::write(
        repo.join("package.json"),
        json!({ "name": "wiz-proj", "scripts": { "test": "node -v" } }).to_string(),
    )
    .unwrap();

    // project.inspect proposes `npm run test` and AGENTS.md template mentions landing target rule
    let inspect = rpc_ok(
        &client,
        port,
        &tok,
        "project.inspect",
        Some(json!({ "root": repo.to_string_lossy() })),
    )
    .await;
    let checks = inspect["proposedChecks"].as_array().expect("proposedChecks");
    assert!(
        checks.iter().any(|c| c.as_str() == Some("npm run test")),
        "{inspect}"
    );

    let templates = rpc_ok(
        &client,
        port,
        &tok,
        "project.docTemplates",
        Some(json!({ "name": "WizProj", "root": repo.to_string_lossy(), "checks": ["npm run test"] })),
    )
    .await;
    let agents_tpl = templates["docs"]
        .as_array()
        .expect("docs array")
        .iter()
        .find(|d| d["name"] == "AGENTS.md")
        .and_then(|d| d["content"].as_str())
        .expect("AGENTS.md template");
    assert!(
        agents_tpl.contains("never directly on `main`"),
        "{agents_tpl}"
    );

    let created = rpc_ok(
        &client,
        port,
        &tok,
        "project.create",
        Some(json!({
            "root": repo.to_string_lossy(),
            "name": "WizProj",
            "checks": ["npm run test"],
            "docs": [{ "name": "AGENTS.md", "content": agents_tpl }],
        })),
    )
    .await;
    let pid = created["project"]["id"].as_str().unwrap().to_string();

    let cfg_path = repo.join(".warmstart").join("project.json");
    assert!(cfg_path.is_file(), "expected .warmstart/project.json to be written");
    let cfg_before: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(cfg_before["workspaces"]["location"], "managed", "{cfg_before}");
    assert_eq!(cfg_before["check"], json!(["npm run test"]), "{cfg_before}");

    let agents_md = fs::read_to_string(repo.join("AGENTS.md")).expect("AGENTS.md generated");
    assert!(
        agents_md.contains("never directly on `main`"),
        "{agents_md}"
    );

    // project.setPolicy writes TS ProjectPolicyPatch fields to .warmstart/project.json
    let _ = rpc_ok(
        &client,
        port,
        &tok,
        "project.setPolicy",
        Some(json!({
            "id": pid,
            "finish": "commit-and-merge",
            "cow": { "enabled": true, "seedPaths": ["node_modules"] },
            "dependencyStore": { "mode": "shared" },
        })),
    )
    .await;
    let cfg_after: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(cfg_after["landing"]["finish"], "commit-and-merge", "{cfg_after}");
    assert_eq!(cfg_after["workspaces"]["cow"]["enabled"], true, "{cfg_after}");
    assert_eq!(
        cfg_after["workspaces"]["dependencyStore"]["mode"],
        "shared",
        "{cfg_after}"
    );

    // question.ask broadcasts `question.opened` (matching renderer listener)
    let mut ws = ws_connect(daemon.addr, port, &tok).await;
    let task = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Question task", "prompt": "ask something" })),
    )
    .await;
    let tid = task["id"].as_str().unwrap().to_string();

    let _ = rpc_ok(
        &client,
        port,
        &tok,
        "question.ask",
        Some(json!({
            "taskId": tid,
            "origin": "ask_human",
            "question": "Pick one?",
            "options": ["A", "B"],
        })),
    )
    .await;
    let ev = wait_for_event(&mut ws, "question.opened").await;
    assert_eq!(ev["type"], "question.opened", "{ev}");

    daemon.shutdown().await;
}
