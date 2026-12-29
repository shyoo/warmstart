//! Wave 6 integration tests covering all 23 extended RPC methods in `rpc/ops_ext.rs`:
//! - `agent.*` (8): requestDirectory, addDirectory, projectAdd, projectUpdateSettings,
//!   subtaskBrief, subtaskBriefAlarm, debateRound, land
//! - `session.*` (4): write, resize, streamlog, attach
//! - `approval.*` (3): request, rules, removeRule
//! - `worker.*` (2): setCreditsIntent, reorder
//! - `log.*` (2): tail, files (including path-traversal rejection)
//! - Misc (4): question.forTask, tool.detect, conversation.list, delivery.pending

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::{start_daemon, DaemonConfig};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w6ops-{tag}-{}-{}",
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
        version: "0.3.18-w6ops".to_string(),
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

fn seed_run(
    daemon: &warmstart_daemon::RunningDaemon,
    task_id: &str,
    worker_id: &str,
    session_id: &str,
) -> String {
    let run_id = format!("run-{}", Uuid::new_v4().simple());
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into runs (id, task_id, worker_id, session_id, started_at)
                 values (?, ?, ?, ?, ?)",
                (&run_id, task_id, worker_id, session_id, now_ms()),
            )?;
            Ok(())
        })
        .expect("seed run");
    run_id
}

async fn seed_worker(
    client: &reqwest::Client,
    port: u16,
    token: &str,
    tmp: &TempDir,
    label: &str,
) -> String {
    let iso = tmp.0.join(format!("iso-{label}"));
    fs::create_dir_all(&iso).expect("create iso dir");
    let worker = rpc_ok(
        client,
        port,
        token,
        "worker.create",
        Some(json!({
            "adapterId": "claude",
            "label": label,
            "isolationRoot": iso.to_string_lossy(),
        })),
    )
    .await;
    worker["id"].as_str().expect("worker id").to_string()
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("create repo dir");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test User"]);
    fs::write(dir.join("README.md"), "# test\n").expect("write readme");
    run(&["add", "."]);
    run(&["commit", "-m", "initial"]);
}

#[tokio::test]
async fn agent_directory_grants_confirm_and_trust() {
    let tmp = TempDir::new("dirgrants");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    let worker_id = seed_worker(&client, port, &token, &tmp, "dir-w").await;
    let task = rpc_ok(
        &client,
        port,
        &token,
        "task.create",
        Some(json!({ "title": "Dir grants task" })),
    )
    .await;
    let task_id = task["id"].as_str().unwrap().to_string();
    let session_id = "sess-dir-1";
    seed_run(&daemon, &task_id, &worker_id, session_id);

    let existing_dir = tmp.0.join("existing_shared");
    fs::create_dir_all(&existing_dir).unwrap();
    let missing_dir = tmp.0.join("new_missing_confirm");

    // Relative path rejected cleanly.
    let rel = rpc_ok(
        &client,
        port,
        &token,
        "agent.requestDirectory",
        Some(json!({
            "sessionId": session_id,
            "path": "relative/dir",
            "reason": "test",
        })),
    )
    .await;
    assert_eq!(rel["ok"], false);

    // Default confirm mode: requestDirectory creates pending question.
    let req_res = rpc_ok(
        &client,
        port,
        &token,
        "agent.requestDirectory",
        Some(json!({
            "sessionId": session_id,
            "path": existing_dir.to_string_lossy(),
            "reason": "need shared fixtures",
        })),
    )
    .await;
    assert_eq!(req_res["ok"], true);
    assert!(req_res["questionId"].is_string());
    assert!(req_res["reply"].as_str().unwrap().contains("STOP HERE"));

    // Confirm mode: addDirectory on missing dir MUST NOT create it on disk.
    let add_confirm = rpc_ok(
        &client,
        port,
        &token,
        "agent.addDirectory",
        Some(json!({
            "sessionId": session_id,
            "path": missing_dir.to_string_lossy(),
            "reason": "create later after approval",
            "create": true,
        })),
    )
    .await;
    assert_eq!(add_confirm["ok"], true);
    assert_eq!(add_confirm["created"], false);
    assert!(add_confirm["questionId"].is_string());
    assert!(!missing_dir.exists(), "confirm mode must not create missing dir");

    let qs = rpc_ok(
        &client,
        port,
        &token,
        "question.forTask",
        Some(json!({ "taskId": task_id })),
    )
    .await;
    let qs_arr = qs.as_array().unwrap();
    assert_eq!(qs_arr.len(), 2);
    assert_eq!(qs_arr[0]["origin"], "request_directory");
    assert_eq!(qs_arr[1]["origin"], "request_directory");

    // Switch to trust mode.
    rpc_ok(
        &client,
        port,
        &token,
        "settings.set",
        Some(json!({ "key": "directoryAccessMode", "value": "trust" })),
    )
    .await;

    let trust_missing = tmp.0.join("new_missing_trust");
    let add_trust = rpc_ok(
        &client,
        port,
        &token,
        "agent.addDirectory",
        Some(json!({
            "sessionId": session_id,
            "path": trust_missing.to_string_lossy(),
            "reason": "auto create in trust mode",
            "create": true,
        })),
    )
    .await;
    assert_eq!(add_trust["ok"], true);
    assert_eq!(add_trust["created"], true);
    assert!(trust_missing.is_dir());

    // Second requestDirectory on now-attached dir hits alreadyGranted guard.
    let repeat = rpc_ok(
        &client,
        port,
        &token,
        "agent.requestDirectory",
        Some(json!({
            "sessionId": session_id,
            "path": trust_missing.to_string_lossy(),
            "reason": "already attached",
        })),
    )
    .await;
    assert_eq!(repeat["ok"], true);
    assert_eq!(repeat["alreadyGranted"], true);

    daemon.shutdown().await;
}

#[tokio::test]
async fn agent_project_add_and_update_settings() {
    let tmp = TempDir::new("proj");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    let worker_id = seed_worker(&client, port, &token, &tmp, "proj-w").await;
    let task = rpc_ok(
        &client,
        port,
        &token,
        "task.create",
        Some(json!({ "title": "Project management task" })),
    )
    .await;
    let task_id = task["id"].as_str().unwrap().to_string();
    let session_id = "sess-proj-1";
    seed_run(&daemon, &task_id, &worker_id, session_id);

    let new_root = tmp.0.join("managed_repo");
    let added = rpc_ok(
        &client,
        port,
        &token,
        "agent.projectAdd",
        Some(json!({
            "sessionId": session_id,
            "root": new_root.to_string_lossy(),
            "name": "managed_site",
            "createDirectory": true,
            "initGit": true,
        })),
    )
    .await;
    assert_eq!(added["ok"], true);
    assert_eq!(added["restored"], false);
    assert!(new_root.join(".git").exists());
    let project_id = added["project"]["id"].as_str().unwrap().to_string();

    // Ensure main branch exists for landingTarget verification.
    let status = Command::new("git")
        .args(["checkout", "-b", "main"])
        .current_dir(&new_root)
        .status()
        .unwrap();
    assert!(status.success());
    Command::new("git")
        .args(["config", "user.email", "test@example.com"])
        .current_dir(&new_root)
        .status()
        .unwrap();
    Command::new("git")
        .args(["config", "user.name", "Test User"])
        .current_dir(&new_root)
        .status()
        .unwrap();
    fs::write(new_root.join("README.md"), "hi\n").unwrap();
    Command::new("git")
        .args(["add", "."])
        .current_dir(&new_root)
        .status()
        .unwrap();
    Command::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(&new_root)
        .status()
        .unwrap();

    // Duplicate registration refused.
    let dup = rpc_ok(
        &client,
        port,
        &token,
        "agent.projectAdd",
        Some(json!({
            "sessionId": session_id,
            "root": new_root.to_string_lossy(),
            "name": "dup",
        })),
    )
    .await;
    assert_eq!(dup["ok"], false);
    assert!(dup["reason"].as_str().unwrap().contains("already registered"));

    // Invalid landingTarget rejects atomically without renaming.
    let bad = rpc_ok(
        &client,
        port,
        &token,
        "agent.projectUpdateSettings",
        Some(json!({
            "sessionId": session_id,
            "project": "managed_site",
            "name": "should-not-stick",
            "policy": { "landingTarget": "nonexistent-branch-xyz" },
        })),
    )
    .await;
    assert_eq!(bad["ok"], false);
    let unchanged = rpc_ok(
        &client,
        port,
        &token,
        "project.get",
        Some(json!({ "id": project_id })),
    )
    .await;
    assert_eq!(unchanged["name"], "managed_site");

    // Valid update succeeds.
    let updated = rpc_ok(
        &client,
        port,
        &token,
        "agent.projectUpdateSettings",
        Some(json!({
            "sessionId": session_id,
            "project": "managed_site",
            "name": "managed_site_v2",
            "checks": ["cargo test"],
            "policy": { "landingTarget": "main" },
        })),
    )
    .await;
    assert_eq!(updated["ok"], true);
    assert_eq!(updated["project"]["name"], "managed_site_v2");
    assert_eq!(updated["project"]["config"]["check"][0], "cargo test");
    assert!(updated["project"]["config"].get("checks").is_none());
    assert!(updated["reply"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(updated["updated"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|v| v == "check")));
    let cfg_disk: Value = serde_json::from_str(
        &fs::read_to_string(new_root.join(".warmstart").join("project.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(cfg_disk["check"], json!(["cargo test"]));
    assert!(cfg_disk.get("checks").is_none());
    assert_eq!(cfg_disk["landing"]["target"], "main");

    // Archive and restore via agent.projectAdd.
    rpc_ok(
        &client,
        port,
        &token,
        "project.archive",
        Some(json!({ "id": project_id })),
    )
    .await;
    let restored = rpc_ok(
        &client,
        port,
        &token,
        "agent.projectAdd",
        Some(json!({
            "sessionId": session_id,
            "root": new_root.to_string_lossy(),
            "name": "managed_site_restored",
        })),
    )
    .await;
    assert_eq!(restored["ok"], true);
    assert_eq!(restored["restored"], true);
    assert_eq!(restored["project"]["name"], "managed_site_restored");

    daemon.shutdown().await;
}

#[tokio::test]
async fn agent_subtask_brief_and_alarm_clamping() {
    let tmp = TempDir::new("brief");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    let worker_id = seed_worker(&client, port, &token, &tmp, "brief-w").await;
    let parent = rpc_ok(
        &client,
        port,
        &token,
        "task.create",
        Some(json!({ "title": "Parent coordinator" })),
    )
    .await;
    let parent_id = parent["id"].as_str().unwrap().to_string();
    let session_id = "sess-brief-1";
    seed_run(&daemon, &parent_id, &worker_id, session_id);

    for (title, status) in [
        ("child-q", "ready"),
        ("child-r", "running"),
        ("child-c", "completed"),
        ("child-f", "failed"),
    ] {
        let child = rpc_ok(
            &client,
            port,
            &token,
            "task.create",
            Some(json!({ "title": title, "parentTaskId": parent_id })),
        )
        .await;
        let cid = child["id"].as_str().unwrap();
        daemon
            .db
            .write(|tx| {
                tx.execute("update tasks set status = ? where id = ?", (status, cid))?;
                Ok(())
            })
            .unwrap();
    }

    let brief = rpc_ok(
        &client,
        port,
        &token,
        "agent.subtaskBrief",
        Some(json!({ "sessionId": session_id })),
    )
    .await;
    assert_eq!(brief["ok"], true);
    assert_eq!(brief["counts"]["total"], 4);
    assert_eq!(brief["counts"]["open"], 1);
    assert_eq!(brief["counts"]["running"], 1);
    assert_eq!(brief["counts"]["completed"], 1);
    assert_eq!(brief["counts"]["failed"], 1);
    assert_eq!(brief["children"].as_array().unwrap().len(), 2);

    // Clamp low -> 5.
    let low = rpc_ok(
        &client,
        port,
        &token,
        "agent.subtaskBriefAlarm",
        Some(json!({ "sessionId": session_id, "intervalMinutes": 1, "earlyOnSettle": true })),
    )
    .await;
    assert_eq!(low["ok"], true);
    assert_eq!(low["alarm"]["intervalMinutes"], 5);
    assert_eq!(low["alarm"]["enabled"], true);
    assert_eq!(low["alarm"]["reportedSettledIds"].as_array().unwrap().len(), 2);

    // Clamp high -> 1440.
    let high = rpc_ok(
        &client,
        port,
        &token,
        "agent.subtaskBriefAlarm",
        Some(json!({ "sessionId": session_id, "intervalMinutes": 9999, "enabled": false })),
    )
    .await;
    assert_eq!(high["ok"], true);
    assert_eq!(high["alarm"]["intervalMinutes"], 1440);
    assert_eq!(high["alarm"]["enabled"], false);

    let brief2 = rpc_ok(
        &client,
        port,
        &token,
        "agent.subtaskBrief",
        Some(json!({ "sessionId": session_id, "includeClosed": true })),
    )
    .await;
    assert_eq!(brief2["children"].as_array().unwrap().len(), 4);
    assert_eq!(brief2["alarm"]["intervalMinutes"], 1440);

    daemon.shutdown().await;
}

#[tokio::test]
async fn agent_debate_round_and_land() {
    let tmp = TempDir::new("debateland");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    let worker_id = seed_worker(&client, port, &token, &tmp, "dl-w").await;

    // 1. Debate round checks.
    let work_task = rpc_ok(
        &client,
        port,
        &token,
        "task.create",
        Some(json!({ "title": "Ordinary work" })),
    )
    .await;
    let work_id = work_task["id"].as_str().unwrap().to_string();
    let work_sess = "sess-work-1";
    seed_run(&daemon, &work_id, &worker_id, work_sess);

    let not_debate = rpc_ok(
        &client,
        port,
        &token,
        "agent.debateRound",
        Some(json!({ "sessionId": work_sess, "continue": true })),
    )
    .await;
    assert_eq!(not_debate["ok"], false);
    assert!(not_debate["reply"].as_str().unwrap().contains("not a Debate"));

    // Debate task + seat.
    let debate_task = rpc_ok(
        &client,
        port,
        &token,
        "task.create",
        Some(json!({ "title": "Design debate", "kind": "debate" })),
    )
    .await;
    let debate_id = debate_task["id"].as_str().unwrap().to_string();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update tasks set kind = 'debate', debate_json = ? where id = ?",
                (r#"{"round":1,"maxRounds":3}"#, &debate_id),
            )?;
            Ok(())
        })
        .unwrap();
    let seat = rpc_ok(
        &client,
        port,
        &token,
        "task.create",
        Some(json!({ "title": "Seat A", "parentTaskId": debate_id })),
    )
    .await;
    let seat_id = seat["id"].as_str().unwrap().to_string();
    daemon
        .db
        .write(|tx| {
            tx.execute("update tasks set status = 'completed' where id = ?", (&seat_id,))?;
            Ok(())
        })
        .unwrap();
    let debate_sess = "sess-debate-1";
    seed_run(&daemon, &debate_id, &worker_id, debate_sess);

    // Mutually exclusive check.
    let both = rpc_ok(
        &client,
        port,
        &token,
        "agent.debateRound",
        Some(json!({ "sessionId": debate_sess, "continue": true, "converged": true })),
    )
    .await;
    assert_eq!(both["ok"], false);

    // Continue round.
    let cont = rpc_ok(
        &client,
        port,
        &token,
        "agent.debateRound",
        Some(json!({
            "sessionId": debate_sess,
            "continue": true,
            "briefs": [{ "taskId": seat_id, "brief": "Re-check tradeoffs" }],
        })),
    )
    .await;
    assert_eq!(cont["ok"], true);
    assert_eq!(cont["round"], 2);
    let updated_debate = daemon.db.get_task(&debate_id).unwrap().unwrap();
    assert_eq!(updated_debate.status, "blocked");
    let updated_seat = daemon.db.get_task(&seat_id).unwrap().unwrap();
    assert_eq!(updated_seat.status, "ready");
    // Round 1 organizer run is closed as blocked when continue opens Round 2.
    let r1_outcome: Option<String> = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select outcome from runs where session_id = ? order by started_at desc limit 1",
                (debate_sess,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(r1_outcome.as_deref(), Some("blocked"));

    // Seed a fresh Round 2 organizer session/run before converging.
    let debate_sess_r2 = "sess-debate-2";
    seed_run(&daemon, &debate_id, &worker_id, debate_sess_r2);

    // Converge round.
    let conv = rpc_ok(
        &client,
        port,
        &token,
        "agent.debateRound",
        Some(json!({
            "sessionId": debate_sess_r2,
            "converged": true,
            "agreement": "Use approach B for clarity.",
            "dissent": "Seat A preferred approach A for micro-benchmark performance on tight loops.",
            "confidence": "high",
            "unresolved": "Measure real-world latency under concurrent load.",
        })),
    )
    .await;
    assert_eq!(conv["ok"], true);
    assert!(conv["questionId"].is_string());

    let debate_qs = rpc_ok(
        &client,
        port,
        &token,
        "question.forTask",
        Some(json!({ "taskId": debate_id })),
    )
    .await;
    assert_eq!(debate_qs.as_array().unwrap().len(), 1);
    assert_eq!(debate_qs[0]["origin"], "debate");

    // 2. agent.land checks.
    let missing_sess = rpc_ok(
        &client,
        port,
        &token,
        "agent.land",
        Some(json!({ "sessionId": "no-such-session" })),
    )
    .await;
    assert_eq!(missing_sess["ok"], false);

    let land_work = rpc_ok(
        &client,
        port,
        &token,
        "agent.land",
        Some(json!({ "sessionId": work_sess })),
    )
    .await;
    assert_eq!(land_work["ok"], false);
    assert!(land_work["reason"].as_str().unwrap().contains("not a conversation"));
    assert!(land_work["reason"].as_str().unwrap().contains("task_complete"));

    // Real git repo with a conversation branch.
    let repo_dir = tmp.0.join("conv_repo");
    init_git_repo(&repo_dir);
    let project = rpc_ok(
        &client,
        port,
        &token,
        "project.add",
        Some(json!({ "root": repo_dir.to_string_lossy(), "name": "conv_repo" })),
    )
    .await;
    let project_id = project["id"].as_str().unwrap().to_string();

    let conv_task = rpc_ok(
        &client,
        port,
        &token,
        "task.create",
        Some(json!({ "title": "Conv land task", "projectId": project_id, "kind": "conversation" })),
    )
    .await;
    let conv_id = conv_task["id"].as_str().unwrap().to_string();
    let branch = "warmstart/conv-land-test";
    Command::new("git")
        .args(["checkout", "-b", branch])
        .current_dir(&repo_dir)
        .status()
        .unwrap();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update tasks set kind = 'conversation', branch = ?, finish_policy = 'branch-only' where id = ?",
                (branch, &conv_id),
            )?;
            Ok(())
        })
        .unwrap();
    let conv_sess = "sess-conv-land";
    seed_run(&daemon, &conv_id, &worker_id, conv_sess);

    // Empty branch refused.
    let empty_land = rpc_ok(
        &client,
        port,
        &token,
        "agent.land",
        Some(json!({ "sessionId": conv_sess })),
    )
    .await;
    assert_eq!(empty_land["ok"], false);
    assert!(empty_land["reason"].as_str().unwrap().contains("no commits ahead"));

    // Add a real commit on the branch and land (branch-only).
    fs::write(repo_dir.join("feature.txt"), "hello\n").unwrap();
    Command::new("git")
        .args(["add", "feature.txt"])
        .current_dir(&repo_dir)
        .status()
        .unwrap();
    Command::new("git")
        .args(["commit", "-m", "add feature"])
        .current_dir(&repo_dir)
        .status()
        .unwrap();

    let landed = rpc_ok(
        &client,
        port,
        &token,
        "agent.land",
        Some(json!({ "sessionId": conv_sess, "summary": "Added feature.txt" })),
    )
    .await;
    assert_eq!(landed["ok"], true, "landed: {landed}");
    assert_eq!(landed["commitsAhead"], 1);
    assert_eq!(landed["branch"], branch);
    assert!(landed["headSha"].is_string());

    // local-merge lands onto main.
    let merged = rpc_ok(
        &client,
        port,
        &token,
        "agent.land",
        Some(json!({ "sessionId": conv_sess, "finishPolicy": "local-merge" })),
    )
    .await;
    assert_eq!(merged["ok"], true, "merged: {merged}");
    assert!(repo_dir.join("feature.txt").exists());

    daemon.shutdown().await;
}

#[tokio::test]
async fn sessions_write_resize_streamlog_and_attach() {
    let tmp = TempDir::new("sess");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    let worker_id = seed_worker(&client, port, &token, &tmp, "sess-w").await;
    let shell_argv: Vec<&str> = if cfg!(windows) {
        vec!["cmd.exe"]
    } else {
        vec!["sh"]
    };

    let spawned = rpc_ok(
        &client,
        port,
        &token,
        "session.spawn",
        Some(json!({
            "workerId": worker_id,
            "cwd": tmp.0.to_string_lossy(),
            "transport": "pty",
            "cols": 80,
            "rows": 24,
            "argv": shell_argv,
        })),
    )
    .await;
    let sid = spawned["id"].as_str().unwrap().to_string();

    let attached = rpc_ok(
        &client,
        port,
        &token,
        "session.attach",
        Some(json!({ "id": sid })),
    )
    .await;
    assert_eq!(attached["id"], sid);
    assert_eq!(attached["attached"], true);

    let resized = rpc_ok(
        &client,
        port,
        &token,
        "session.resize",
        Some(json!({ "id": sid, "cols": 120, "rows": 40 })),
    )
    .await;
    assert_eq!(resized["ok"], true);
    assert_eq!(resized["cols"], 120);
    assert_eq!(resized["rows"], 40);

    let written = rpc_ok(
        &client,
        port,
        &token,
        "session.write",
        Some(json!({ "id": sid, "data": "echo hi\r\n" })),
    )
    .await;
    assert_eq!(written["ok"], true);

    let streamlog = rpc_ok(
        &client,
        port,
        &token,
        "session.streamlog",
        Some(json!({ "id": sid })),
    )
    .await;
    assert_eq!(streamlog["id"], sid);
    assert!(streamlog["lines"].is_array());

    rpc_ok(
        &client,
        port,
        &token,
        "session.close",
        Some(json!({ "id": sid })),
    )
    .await;

    // Missing and closed sessions refused cleanly.
    let missing_attach = rpc(
        &client,
        port,
        &token,
        "session.attach",
        Some(json!({ "id": "does-not-exist" })),
    )
    .await;
    assert_eq!(missing_attach["ok"], false);

    let closed_attach = rpc(
        &client,
        port,
        &token,
        "session.attach",
        Some(json!({ "id": sid })),
    )
    .await;
    assert_eq!(closed_attach["ok"], false);

    let bad_resize = rpc(
        &client,
        port,
        &token,
        "session.resize",
        Some(json!({ "id": sid, "cols": 0, "rows": 24 })),
    )
    .await;
    assert_eq!(bad_resize["ok"], false);

    daemon.shutdown().await;
}

#[tokio::test]
async fn approvals_workers_logs_and_misc() {
    let tmp = TempDir::new("misc");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let token = daemon.token.clone();

    // ---- approval.request / approval.rules / approval.removeRule
    let ask_res = rpc_ok(
        &client,
        port,
        &token,
        "approval.request",
        Some(json!({
            "sessionId": "s-appr",
            "tool": "bash",
            "target": "scripts/build.sh",
            "summary": "Run build script",
        })),
    )
    .await;
    assert_eq!(ask_res["decision"], "ask");
    assert_eq!(ask_res["pending"], true);

    let allow_rule = rpc_ok(
        &client,
        port,
        &token,
        "approval.addRule",
        Some(json!({ "tool": "bash", "pattern": "scripts/**", "effect": "allow" })),
    )
    .await;
    let allow_rule_id = allow_rule["id"].as_str().unwrap().to_string();

    let rules = rpc_ok(&client, port, &token, "approval.rules", None).await;
    assert_eq!(rules.as_array().unwrap().len(), 1);

    let allow_res = rpc_ok(
        &client,
        port,
        &token,
        "approval.request",
        Some(json!({
            "sessionId": "s-appr",
            "tool": "bash",
            "target": "scripts/build.sh",
        })),
    )
    .await;
    assert_eq!(allow_res["decision"], "allow");

    // Deny overrides allow.
    let deny_rule = rpc_ok(
        &client,
        port,
        &token,
        "approval.addRule",
        Some(json!({ "tool": "bash", "pattern": "scripts/build.sh", "effect": "deny" })),
    )
    .await;
    let deny_rule_id = deny_rule["id"].as_str().unwrap().to_string();
    let deny_res = rpc_ok(
        &client,
        port,
        &token,
        "approval.request",
        Some(json!({
            "sessionId": "s-appr",
            "tool": "bash",
            "target": "scripts/build.sh",
        })),
    )
    .await;
    assert_eq!(deny_res["decision"], "deny");

    let rem = rpc_ok(
        &client,
        port,
        &token,
        "approval.removeRule",
        Some(json!({ "id": deny_rule_id })),
    )
    .await;
    assert_eq!(rem["removed"], true);
    let rem_again = rpc(
        &client,
        port,
        &token,
        "approval.removeRule",
        Some(json!({ "id": deny_rule_id })),
    )
    .await;
    assert_eq!(rem_again["ok"], false);
    rpc_ok(
        &client,
        port,
        &token,
        "approval.removeRule",
        Some(json!({ "id": allow_rule_id })),
    )
    .await;

    // ---- worker.setCreditsIntent / worker.reorder
    let w1 = seed_worker(&client, port, &token, &tmp, "w1").await;
    let w2 = seed_worker(&client, port, &token, &tmp, "w2").await;
    let w3 = seed_worker(&client, port, &token, &tmp, "w3").await;

    let intent_on = rpc_ok(
        &client,
        port,
        &token,
        "worker.setCreditsIntent",
        Some(json!({ "id": w1, "asked": true })),
    )
    .await;
    assert_eq!(intent_on["creditsIntent"]["asked"], true);
    let stored_w1 = daemon.db.get_worker(&w1).unwrap().unwrap();
    assert!(stored_w1.credits_intent_json.as_deref().unwrap().contains("true"));

    let intent_off = rpc_ok(
        &client,
        port,
        &token,
        "worker.setCreditsIntent",
        Some(json!({ "id": w1, "asked": false })),
    )
    .await;
    assert_eq!(intent_off["creditsIntent"]["asked"], false);

    let reordered = rpc_ok(
        &client,
        port,
        &token,
        "worker.reorder",
        Some(json!({ "ids": [w3, w1, w2] })),
    )
    .await;
    let got_ids: Vec<&str> = reordered
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].as_str().unwrap())
        .collect();
    assert_eq!(got_ids, vec![w3.as_str(), w1.as_str(), w2.as_str()]);

    let listed = rpc_ok(&client, port, &token, "worker.list", None).await;
    let listed_ids: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].as_str().unwrap())
        .collect();
    assert_eq!(listed_ids, vec![w3.as_str(), w1.as_str(), w2.as_str()]);

    // ---- log.files / log.tail (empty, filtered, path traversal rejected)
    let empty_files = rpc_ok(&client, port, &token, "log.files", None).await;
    assert_eq!(empty_files["files"].as_array().unwrap().len(), 0);
    let empty_tail = rpc_ok(&client, port, &token, "log.tail", None).await;
    assert_eq!(empty_tail.as_array().unwrap().len(), 0);

    let logs_dir = tmp.0.join("logs");
    fs::create_dir_all(&logs_dir).unwrap();
    fs::write(
        logs_dir.join("orchestratord.log"),
        "2026-09-01T12:00:00Z [DEBUG] dbg line\n\
         2026-09-01T12:00:01Z [INFO] info line\n\
         2026-09-01T12:00:02Z [WARN] warn line\n\
         2026-09-01T12:00:03Z [ERROR] err line\n",
    )
    .unwrap();
    fs::write(logs_dir.join("orchestratord-old.log"), "plain old line\n").unwrap();

    let files = rpc_ok(&client, port, &token, "log.files", None).await;
    assert_eq!(files["files"].as_array().unwrap().len(), 2);
    assert!(files["files"][0].get("contents").is_none());

    let warned = rpc_ok(
        &client,
        port,
        &token,
        "log.tail",
        Some(json!({ "level": "warn", "limit": 10 })),
    )
    .await;
    let warned_arr = warned.as_array().unwrap();
    assert_eq!(warned_arr.len(), 2);
    assert_eq!(warned_arr[0]["level"], "warn");
    assert_eq!(warned_arr[1]["level"], "error");

    let limited = rpc_ok(
        &client,
        port,
        &token,
        "log.tail",
        Some(json!({ "limit": 1 })),
    )
    .await;
    assert_eq!(limited.as_array().unwrap().len(), 1);
    assert_eq!(limited[0]["level"], "error");

    for bad_path in ["../warmstart.db", "..\\orchestratord.json", "sub/a.log"] {
        let trav = rpc(
            &client,
            port,
            &token,
            "log.tail",
            Some(json!({ "file": bad_path })),
        )
        .await;
        assert_eq!(trav["ok"], false, "expected traversal rejection for {bad_path}");
    }

    // ---- question.forTask (returns both open and answered)
    let qtask = rpc_ok(
        &client,
        port,
        &token,
        "task.create",
        Some(json!({ "title": "Questions task" })),
    )
    .await;
    let qtask_id = qtask["id"].as_str().unwrap().to_string();
    let q1 = rpc_ok(
        &client,
        port,
        &token,
        "question.ask",
        Some(json!({ "taskId": qtask_id, "question": "First?" })),
    )
    .await;
    rpc_ok(
        &client,
        port,
        &token,
        "question.ask",
        Some(json!({ "taskId": qtask_id, "question": "Second?" })),
    )
    .await;
    rpc_ok(
        &client,
        port,
        &token,
        "question.answer",
        Some(json!({ "id": q1["id"], "text": "Yes" })),
    )
    .await;
    let all_qs = rpc_ok(
        &client,
        port,
        &token,
        "question.forTask",
        Some(json!({ "taskId": qtask_id })),
    )
    .await;
    let all_qs_arr = all_qs.as_array().unwrap();
    assert_eq!(all_qs_arr.len(), 2);
    let q1_row = all_qs_arr.iter().find(|q| q["id"] == q1["id"]).unwrap();
    let q2_row = all_qs_arr.iter().find(|q| q["id"] != q1["id"]).unwrap();
    assert!(q1_row["answeredAt"].is_i64());
    assert!(q2_row["answeredAt"].is_null());

    // ---- tool.detect
    let tools = rpc_ok(&client, port, &token, "tool.detect", None).await;
    let tools_arr = tools.as_array().unwrap();
    let tool_ids: Vec<&str> = tools_arr.iter().map(|t| t["id"].as_str().unwrap()).collect();
    assert_eq!(tool_ids, vec!["git", "gh", "tailscale"]);
    for t in tools_arr {
        assert!(t["label"].is_string());
        assert!(t["need"].is_string());
        assert!(t["found"].is_boolean());
    }

    // ---- conversation.list
    let p_a = tmp.0.join("proj_a");
    let p_b = tmp.0.join("proj_b");
    fs::create_dir_all(&p_a).unwrap();
    fs::create_dir_all(&p_b).unwrap();
    let proj_a = rpc_ok(
        &client,
        port,
        &token,
        "project.add",
        Some(json!({ "root": p_a.to_string_lossy(), "name": "proj_a" })),
    )
    .await;
    let proj_b = rpc_ok(
        &client,
        port,
        &token,
        "project.add",
        Some(json!({ "root": p_b.to_string_lossy(), "name": "proj_b" })),
    )
    .await;
    let pa_id = proj_a["id"].as_str().unwrap().to_string();
    let pb_id = proj_b["id"].as_str().unwrap().to_string();

    let conv1 = rpc_ok(
        &client,
        port,
        &token,
        "task.create",
        Some(json!({ "title": "Conv 1", "projectId": pa_id })),
    )
    .await;
    let conv2 = rpc_ok(
        &client,
        port,
        &token,
        "task.create",
        Some(json!({ "title": "Conv 2", "projectId": pb_id })),
    )
    .await;
    let worker = seed_worker(&client, port, &token, &tmp, "History worker").await;
    let task_a = conv1["id"].as_str().unwrap();
    let task_b = conv2["id"].as_str().unwrap();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update tasks set kind = 'conversation' where id in (?, ?)",
                (task_a, task_b),
            )?;
            tx.execute(
                "update tasks set title_summary = 'Short title' where id = ?",
                [task_a],
            )?;
            for (id, project, purpose, started) in [
                ("session-a", &pa_id, "work", 1),
                ("session-b", &pb_id, "work", 2),
                ("usage-session", &pa_id, "usage", 3),
            ] {
                tx.execute(
                    "insert into sessions
                        (id, worker_id, adapter_id, transport, project_id, cwd, state, purpose, started_at)
                     values (?, ?, 'claude', 'stream', ?, '.', 'closed', ?, ?)",
                    (id, &worker, project, purpose, started),
                )?;
            }
            tx.execute(
                "update sessions set vendor_session_id = 'vendor-a' where id = 'session-a'",
                [],
            )?;
            for (id, started, outcome, warm) in [
                ("later", 30, "completed", Some(true)),
                ("earlier", 10, "failed", None),
            ] {
                tx.execute(
                    "insert into runs
                        (id, task_id, worker_id, session_id, started_at, ended_at, outcome, started_warm,
                         input_tokens, output_tokens, cache_read_tokens, cache_write_tokens)
                     values (?, ?, ?, 'session-a', ?, 40, ?, ?, 1, 2, 3, 4)",
                    (id, task_a, &worker, started, outcome, warm),
                )?;
            }
            tx.execute(
                "insert into runs (id, task_id, worker_id, session_id, started_at)
                 values ('shared', ?, ?, 'session-a', 20)",
                (task_b, &worker),
            )?;
            Ok(())
        })
        .unwrap();

    let all_convs = rpc_ok(&client, port, &token, "conversation.list", None).await;
    assert_eq!(all_convs.as_array().unwrap().len(), 2);
    assert_eq!(all_convs[0]["sessionId"], "session-b");
    assert_eq!(all_convs[0]["conversationId"], "session-b");
    assert_eq!(all_convs[0]["tasks"], json!([]));
    assert_eq!(all_convs[0]["runCount"], 0);
    assert_eq!(all_convs[0]["outcome"], Value::Null);
    assert_eq!(all_convs[1]["taskCount"], 2);
    assert_eq!(all_convs[1]["runCount"], 3);
    assert_eq!(all_convs[1]["tasks"][0]["taskId"], task_a);
    assert_eq!(all_convs[1]["tasks"][1]["taskId"], task_b);
    let filtered_convs = rpc_ok(
        &client,
        port,
        &token,
        "conversation.list",
        Some(json!({ "projectId": pa_id, "limit": 1 })),
    )
    .await;
    assert_eq!(filtered_convs.as_array().unwrap().len(), 1);
    let history = &filtered_convs[0];
    assert_eq!(history["sessionId"], "session-a");
    assert_eq!(history["conversationId"], "vendor-a");
    assert_eq!(history["workerLabel"], "History worker");
    assert_eq!(history["projectName"], "proj_a");
    assert_eq!(history["state"], "closed");
    assert_eq!(history["outcome"], "failed");
    assert_eq!(history["taskCount"], 1);
    assert_eq!(history["runCount"], 2);
    assert_eq!(history["tokens"], 20);
    let task_history = &history["tasks"][0];
    assert_eq!(task_history["taskId"], task_a);
    assert_eq!(task_history["title"], "Short title");
    assert_eq!(task_history["startedWarm"], true);
    assert_eq!(task_history["timeline"][0]["runId"], "earlier");
    assert_eq!(task_history["timeline"][0]["startedWarm"], Value::Null);
    assert_eq!(task_history["timeline"][1]["runId"], "later");

    // ---- delivery.pending
    let now = now_ms();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into task_deliveries
                    (id, task_id, project_id, provider, url, target, branch, head_sha, state, created_at, updated_at)
                 values (?, ?, ?, 'github', 'https://github.com/org/repo/pull/1', 'main', 'warmstart/t1', 'abc123', 'open', ?, ?)",
                ("del-open", conv1["id"].as_str().unwrap(), &pa_id, now, now),
            )?;
            tx.execute(
                "insert into task_deliveries
                    (id, task_id, project_id, provider, url, target, branch, head_sha, state, created_at, updated_at)
                 values (?, ?, ?, 'github', 'https://github.com/org/repo/pull/2', 'main', 'warmstart/t2', 'def456', 'merged', ?, ?)",
                ("del-merged", conv2["id"].as_str().unwrap(), &pb_id, now, now),
            )?;
            Ok(())
        })
        .unwrap();

    let pending = rpc_ok(&client, port, &token, "delivery.pending", None).await;
    let pending_arr = pending.as_array().unwrap();
    assert_eq!(pending_arr.len(), 1);
    assert_eq!(pending_arr[0]["id"], "del-open");
    assert_eq!(pending_arr[0]["state"], "open");
    assert_eq!(pending_arr[0]["headSha"], "abc123");

    daemon.shutdown().await;
}
