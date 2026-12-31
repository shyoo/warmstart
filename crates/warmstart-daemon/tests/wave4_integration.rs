//! Wave 4 integration tests covering:
//! - `POST /agent` wired to `warmstart_runner::AgentTokenStore` (constant-time auth, allowlist,
//!   origin validation, rate limit, no `task.delete`, no daemon token).
//! - Background zero-token scheduler loop (`scheduler.tick`, `Notify` wakeup, clean shutdown).
//! - Full L2 RPC surface (`adapter.*`, `fleet.list`, `model.options`, `costmodel.list`,
//!   `cost.report`, `resource.list`, `doctor.run`, `project.{setPolicy,reload,migrateVcs}`,
//!   `task.*`, `worker.probe`, `session.*`, `question.*`, `approval.*`, `agent.*`,
//!   `chat.*`, `controller.*`, `remote.*`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::{start_daemon, DaemonConfig};
use warmstart_runner::AGENT_CALLS_PER_MINUTE;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w4-{tag}-{}-{}",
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
        version: "0.3.18-w4".to_string(),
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

async fn agent_post(
    client: &reqwest::Client,
    port: u16,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> (reqwest::StatusCode, Value) {
    let mut body = json!({ "id": Uuid::new_v4().to_string(), "method": method });
    if let Some(p) = params {
        body["params"] = p;
    }
    let resp = client
        .post(format!("http://127.0.0.1:{port}/agent"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("agent post");
    let status = resp.status();
    let json = resp.json::<Value>().await.expect("agent json");
    (status, json)
}

fn seed_run(daemon: &warmstart_daemon::RunningDaemon, task_id: &str, worker_id: &str, session_id: &str) -> String {
    let run_id = format!("run-{}", Uuid::new_v4().simple());
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into runs (id, task_id, worker_id, session_id, started_at) values (?, ?, ?, ?, ?)",
                (&run_id, task_id, worker_id, session_id, now_ms()),
            )?;
            Ok(())
        })
        .expect("seed run");
    run_id
}

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mkdir repo");
    let warmstart_dir = dir.join(".warmstart");
    std::fs::create_dir_all(&warmstart_dir).expect("mkdir .warmstart");
    std::fs::write(
        warmstart_dir.join("project.json"),
        json!({ "name": "fixture", "poolSize": 1 }).to_string(),
    )
    .expect("write project.json");
    std::fs::write(dir.join("README.md"), "hello world\n").expect("write readme");

    for args in [
        vec!["init", "-b", "main"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test"],
        vec!["add", "."],
        vec!["commit", "-m", "initial"],
    ] {
        let out = Command::new("git")
            .current_dir(dir)
            .args(&args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[tokio::test]
async fn agent_endpoint_enforces_token_allowlist_origin_rate_limit_and_completion() {
    let tmp = TempDir::new("agent");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let dtok = daemon.token.clone();

    let proj_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj = rpc_ok(
        &client,
        port,
        &dtok,
        "project.add",
        Some(json!({ "root": proj_dir.to_string_lossy(), "name": "alpha" })),
    )
    .await;
    let project_id = proj["id"].as_str().unwrap().to_string();

    let worker = rpc_ok(
        &client,
        port,
        &dtok,
        "worker.create",
        Some(json!({ "adapterId": "claude-code", "label": "W1", "enabled": false })),
    )
    .await;
    let worker_id = worker["id"].as_str().unwrap().to_string();

    let t1 = rpc_ok(
        &client,
        port,
        &dtok,
        "task.create",
        Some(json!({ "title": "Main task", "projectId": project_id })),
    )
    .await;
    let t1_id = t1["id"].as_str().unwrap().to_string();
    let t2 = rpc_ok(
        &client,
        port,
        &dtok,
        "task.create",
        Some(json!({ "title": "Dependent task", "projectId": project_id, "dependsOn": [t1_id] })),
    )
    .await;
    let t2_id = t2["id"].as_str().unwrap().to_string();
    assert_eq!(t2["status"], "blocked");

    let session_id = "sess-agent-test";
    let agent_tok = daemon.rpc_state.sessions.agent_tokens.issue_agent_token(session_id);
    seed_run(&daemon, &t1_id, &worker_id, session_id);

    // Daemon master token MUST be refused with 401 on `/agent`.
    let (st_master, _) = agent_post(&client, port, &dtok, "agent.projectList", None).await;
    assert_eq!(st_master, reqwest::StatusCode::UNAUTHORIZED);

    // `task.delete` MUST never be reachable on `/agent`.
    let (_, del_refused) =
        agent_post(&client, port, &agent_tok, "task.delete", Some(json!({ "id": t1_id }))).await;
    assert_eq!(del_refused["ok"], false);
    assert!(del_refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not reachable"));

    // `question.ask` rejects disallowed origin and allows `ask_human`.
    let (_, bad_origin) = agent_post(
        &client,
        port,
        &agent_tok,
        "question.ask",
        Some(json!({ "origin": "request_directory", "question": "bad" })),
    )
    .await;
    assert_eq!(bad_origin["ok"], false);

    let (_, good_q) = agent_post(
        &client,
        port,
        &agent_tok,
        "question.ask",
        Some(json!({ "origin": "ask_human", "question": "Continue?" })),
    )
    .await;
    assert_eq!(good_q["ok"], true);
    assert_eq!(good_q["result"]["status"], "parked");
    assert!(good_q["result"]["reply"]
        .as_str()
        .unwrap()
        .contains("STOP HERE"));
    let q_id = good_q["result"]["id"].as_str().unwrap().to_string();

    let qs_for_task = rpc_ok(
        &client,
        port,
        &dtok,
        "question.forTask",
        Some(json!({ "taskId": t1_id })),
    )
    .await;
    assert!(qs_for_task
        .as_array()
        .unwrap()
        .iter()
        .any(|q| q["id"] == q_id && q["taskId"] == t1_id));

    let t1_waiting = rpc_ok(&client, port, &dtok, "task.get", Some(json!({ "id": t1_id }))).await;
    assert_eq!(t1_waiting["task"]["status"], "awaiting_human");

    // Answer the deferred question (returns task to ready), then seed a fresh open run to continue
    // exercising the remaining `/agent` tools.
    rpc_ok(
        &client,
        port,
        &dtok,
        "question.answer",
        Some(json!({ "id": q_id, "text": "Yes, continue" })),
    )
    .await;
    let t1_resumed = rpc_ok(&client, port, &dtok, "task.get", Some(json!({ "id": t1_id }))).await;
    assert_eq!(t1_resumed["task"]["status"], "ready");
    seed_run(&daemon, &t1_id, &worker_id, session_id);

    // `agent.projectList`, `agent.handoff`, `agent.createTask`.
    let (_, plist) = agent_post(&client, port, &agent_tok, "agent.projectList", None).await;
    assert_eq!(plist["ok"], true);
    assert!(plist["result"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["id"] == project_id && p["current"] == true));

    let (_, handoff) = agent_post(
        &client,
        port,
        &agent_tok,
        "agent.handoff",
        Some(json!({ "note": "halfway there" })),
    )
    .await;
    assert_eq!(handoff["ok"], true);

    let (_, child) = agent_post(
        &client,
        port,
        &agent_tok,
        "agent.createTask",
        Some(json!({ "title": "Follow-up", "prompt": "do next" })),
    )
    .await;
    assert_eq!(child["ok"], true);
    assert_eq!(child["result"]["ok"], true);

    // `agent.complete` completes t1 and admits blocked dependent t2 via `set_status`.
    let (_, done) = agent_post(
        &client,
        port,
        &agent_tok,
        "agent.complete",
        Some(json!({ "summary": "finished work" })),
    )
    .await;
    assert_eq!(done["ok"], true);
    assert_eq!(done["result"]["status"], "completed");

    let t2_after = rpc_ok(
        &client,
        port,
        &dtok,
        "task.get",
        Some(json!({ "id": t2_id })),
    )
    .await;
    assert_eq!(t2_after["task"]["status"], "ready");

    // Once the run closed on complete, further `/agent` calls are refused.
    let (_, closed_call) = agent_post(&client, port, &agent_tok, "agent.projectList", None).await;
    assert_eq!(closed_call["ok"], false);
    assert!(closed_call["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no open run"));

    // Rate-limit check on a fresh open run.
    let rl_session = "sess-rl";
    let rl_tok = daemon.rpc_state.sessions.agent_tokens.issue_agent_token(rl_session);
    let t3 = rpc_ok(&client, port, &dtok, "task.create", Some(json!({ "title": "RL task" }))).await;
    seed_run(&daemon, t3["id"].as_str().unwrap(), &worker_id, rl_session);
    for _ in 0..AGENT_CALLS_PER_MINUTE {
        let (_, ok_resp) = agent_post(&client, port, &rl_tok, "agent.projectList", None).await;
        assert_eq!(ok_resp["ok"], true);
    }
    let (_, limited) = agent_post(&client, port, &rl_tok, "agent.projectList", None).await;
    assert_eq!(limited["ok"], false);
    assert!(limited["error"]["message"]
        .as_str()
        .unwrap()
        .contains("limit is"));

    // Revoking token immediately yields 401.
    assert!(daemon.rpc_state.sessions.agent_tokens.revoke_agent_token(rl_session));
    let (st_revoked, _) = agent_post(&client, port, &rl_tok, "agent.projectList", None).await;
    assert_eq!(st_revoked, reqwest::StatusCode::UNAUTHORIZED);

    daemon.shutdown().await;
}

#[tokio::test]
async fn scheduler_tick_notify_wakeup_controller_and_shutdown() {
    let tmp = TempDir::new("sched");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let dtok = daemon.token.clone();

    let _worker = rpc_ok(
        &client,
        port,
        &dtok,
        "worker.create",
        Some(json!({ "adapterId": "claude-code", "label": "DisabledSeat", "enabled": false })),
    )
    .await;

    let _work = rpc_ok(
        &client,
        port,
        &dtok,
        "task.create",
        Some(json!({ "title": "Needs seat" })),
    )
    .await;

    let plan = rpc_ok(
        &client,
        port,
        &dtok,
        "task.plan",
        Some(json!({ "title": "Ship end-to-end" })),
    )
    .await;
    assert_eq!(plan["kind"], "plan");
    let plan_id = plan["id"].as_str().unwrap().to_string();

    // Explicit tick (or the Notify wakeup fired by task.plan) decomposes plan (queues consult,
    // spends 0 tokens) and holds the work task.
    let tick1 = rpc_ok(&client, port, &dtok, "scheduler.tick", None).await;
    assert_eq!(tick1["dispatched"], 0);
    let note = tick1["note"].as_str().unwrap();
    assert!(
        note.contains("disabled") || note.contains("not installed") || note.contains("not signed in"),
        "unexpected note: {note}"
    );

    let plan_after = rpc_ok(&client, port, &dtok, "task.get", Some(json!({ "id": plan_id }))).await;
    assert_eq!(plan_after["task"]["status"], "assigned");
    assert_eq!(plan_after["task"]["assignee"], "controller");

    // Second tick must not duplicate the pending consult.
    let tick2 = rpc_ok(&client, port, &dtok, "scheduler.tick", None).await;
    assert_eq!(tick2["decomposed"], 0);
    let report = rpc_ok(&client, port, &dtok, "controller.report", None).await;
    assert_eq!(report["pending"], 1);
    assert_eq!(report["spentTokens"], 0);
    assert!(report["controllers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["available"] == false));

    let drained = rpc_ok(&client, port, &dtok, "controller.drain", None).await;
    assert_eq!(drained["answered"], 0);
    assert!(drained["note"].as_str().unwrap().contains("no controller"));

    // Chat send refuses out loud and writes system message into history.
    let chat = rpc_ok(
        &client,
        port,
        &dtok,
        "chat.send",
        Some(json!({ "text": "status?" })),
    )
    .await;
    assert_eq!(chat["ok"], false);
    let hist = rpc_ok(&client, port, &dtok, "chat.history", None).await;
    assert!(hist.as_array().unwrap().iter().any(|m| m["role"] == "system"));

    // Notify wakeup runs a tick in the background without blocking shutdown.
    let scheduled = rpc_ok(
        &client,
        port,
        &dtok,
        "task.create",
        Some(json!({ "title": "Due now", "notBefore": now_ms() - 1000, "status": "scheduled" })),
    )
    .await;
    daemon.rpc_state.nudge_scheduler();
    let sched_id = scheduled["id"].as_str().unwrap().to_string();
    let mut became_ready = false;
    for _ in 0..30 {
        let got = rpc_ok(&client, port, &dtok, "task.get", Some(json!({ "id": sched_id }))).await;
        if got["task"]["status"] == "ready" {
            became_ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(became_ready, "Notify wakeup should admit due scheduled task");

    let endpoint_path = daemon.paths.endpoint();
    let lock_path = daemon.paths.lock();
    let _ = rpc_ok(&client, port, &dtok, "daemon.shutdown", None).await;
    tokio::time::timeout(Duration::from_secs(5), daemon.wait_for_shutdown())
        .await
        .expect("clean shutdown");
    assert!(!endpoint_path.exists());
    assert!(!lock_path.exists());
}

#[tokio::test]
async fn l2_rpc_surface_covers_projects_tasks_workers_sessions_workflow_split_and_remote() {
    let tmp = TempDir::new("l2");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let dtok = daemon.token.clone();

    // adapters, models, costmodels, cost.report, doctor, fleet
    let adapters = rpc_ok(&client, port, &dtok, "adapter.list", None).await;
    assert!(adapters.as_array().unwrap().len() >= 3);

    let detected = rpc_ok(&client, port, &dtok, "adapter.detect", None).await;
    for d in detected.as_array().unwrap() {
        assert!(d["found"].is_boolean());
        if d["found"] == true {
            assert!(d["path"].as_str().is_some());
        } else {
            assert!(d["error"].as_str().is_some());
        }
    }

    let models = rpc_ok(&client, port, &dtok, "model.options", None).await;
    let claude_models = models
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["adapterId"] == "claude-code")
        .unwrap();
    assert!(!claude_models["models"].as_array().unwrap().is_empty());

    let cms = rpc_ok(&client, port, &dtok, "costmodel.list", None).await;
    assert_eq!(cms.as_array().unwrap().len(), 5);

    // Worker account caps + probe
    let w_claude = rpc_ok(
        &client,
        port,
        &dtok,
        "worker.create",
        Some(json!({ "adapterId": "claude-code", "label": "Claude", "enabled": false })),
    )
    .await;
    let w_claude_id = w_claude["id"].as_str().unwrap().to_string();
    assert_eq!(w_claude["enabled"], false);

    let _agy1 = rpc_ok(
        &client,
        port,
        &dtok,
        "worker.create",
        Some(json!({ "adapterId": "antigravity-cli", "label": "Agy1", "enabled": false })),
    )
    .await;
    let agy2 = rpc(
        &client,
        port,
        &dtok,
        "worker.create",
        Some(json!({ "adapterId": "antigravity-cli", "label": "Agy2", "enabled": false })),
    )
    .await;
    assert_eq!(agy2["ok"], false);
    assert!(agy2["error"]["message"].as_str().unwrap().contains("only 1 account"));

    let probe = rpc_ok(&client, port, &dtok, "worker.probe", Some(json!({ "id": w_claude_id }))).await;
    assert!(probe["ageMs"].is_number());
    assert!(probe["stale"].is_boolean());

    let fleet = rpc_ok(&client, port, &dtok, "fleet.list", None).await;
    assert_eq!(fleet.as_array().unwrap().len(), 2);

    let cost_report = rpc_ok(&client, port, &dtok, "cost.report", None).await;
    let obj_sum = cost_report["objective"]["cost"].as_f64().unwrap()
        + cost_report["objective"]["velocity"].as_f64().unwrap()
        + cost_report["objective"]["quality"].as_f64().unwrap();
    assert!((obj_sum - 1.0).abs() < 0.001);
    assert_eq!(cost_report["reserves"].as_array().unwrap().len(), 2);
    assert!(cost_report["medianHumanLatencyMs"].as_i64().unwrap() > 0);

    let doctor = rpc_ok(&client, port, &dtok, "doctor.run", None).await;
    assert!(doctor["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap().contains("metered from its live stream")));

    // Project add (loads .warmstart/project.json), reload, setPolicy (worktree pool), migrateVcs
    let repo_dir = tmp.0.join("repo");
    init_git_repo(&repo_dir);
    let proj = rpc_ok(
        &client,
        port,
        &dtok,
        "project.add",
        Some(json!({ "root": repo_dir.to_string_lossy() })),
    )
    .await;
    assert_eq!(proj["name"], "fixture");
    assert_eq!(proj["vcs"], "git");
    let pid = proj["id"].as_str().unwrap().to_string();

    let _reloaded = rpc_ok(&client, port, &dtok, "project.reload", Some(json!({ "id": pid }))).await;
    let _policy = rpc_ok(
        &client,
        port,
        &dtok,
        "project.setPolicy",
        Some(json!({ "id": pid, "poolSize": 2 })),
    )
    .await;
    let resources = rpc_ok(&client, port, &dtok, "resource.list", None).await;
    let ws_res = resources
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["resource"]["id"] == format!("workspace:{pid}"))
        .expect("workspace resource created");
    assert_eq!(ws_res["resource"]["capacity"], 2);
    assert!(PathBuf::from(format!("{}_workspaces", repo_dir.to_string_lossy()))
        .join("ws2")
        .join(".git")
        .exists());

    let mig_dry = rpc_ok(
        &client,
        port,
        &dtok,
        "project.migrateVcs",
        Some(json!({ "id": pid, "toVcs": "jj", "dryRun": true })),
    )
    .await;
    assert_eq!(mig_dry["dryRun"], true);

    // Task constraints validation, DAG, resume, resolve, message, deleteCheck, estimate, diff/file
    let bad_worker = rpc(
        &client,
        port,
        &dtok,
        "task.create",
        Some(json!({ "title": "bad", "constraints": { "workerId": "nope" } })),
    )
    .await;
    assert_eq!(bad_worker["ok"], false);

    let bad_model = rpc(
        &client,
        port,
        &dtok,
        "task.create",
        Some(json!({ "title": "bad model", "constraints": { "workerId": w_claude_id, "model": "claude-imaginary-9" } })),
    )
    .await;
    assert_eq!(bad_model["ok"], false);
    assert!(bad_model["error"]["message"].as_str().unwrap().contains("not a model"));

    let t_main = rpc_ok(
        &client,
        port,
        &dtok,
        "task.create",
        Some(json!({ "title": "Main", "projectId": pid })),
    )
    .await;
    let t_main_id = t_main["id"].as_str().unwrap().to_string();

    let t_dep = rpc_ok(
        &client,
        port,
        &dtok,
        "task.create",
        Some(json!({ "title": "Dep", "projectId": pid, "dependsOn": [t_main_id] })),
    )
    .await;
    let t_dep_id = t_dep["id"].as_str().unwrap().to_string();
    assert_eq!(t_dep["status"], "blocked");

    let del_check = rpc_ok(
        &client,
        port,
        &dtok,
        "task.deleteCheck",
        Some(json!({ "id": t_main_id })),
    )
    .await;
    assert_eq!(del_check["ok"], false);

    let paused = rpc_ok(&client, port, &dtok, "task.cancel", Some(json!({ "id": t_main_id }))).await;
    assert_eq!(paused["status"], "paused_user");

    let requeued = rpc_ok(
        &client,
        port,
        &dtok,
        "task.message",
        Some(json!({ "id": t_main_id, "text": "continue please" })),
    )
    .await;
    assert_eq!(requeued["outcome"], "requeued");

    let resolved = rpc_ok(
        &client,
        port,
        &dtok,
        "task.resolve",
        Some(json!({ "id": t_main_id, "note": "checked" })),
    )
    .await;
    assert_eq!(resolved["status"], "completed");
    assert_ne!(resolved["assignee"], "human");

    let dep_after = rpc_ok(&client, port, &dtok, "task.get", Some(json!({ "id": t_dep_id }))).await;
    assert_eq!(dep_after["task"]["status"], "ready");

    let est = rpc_ok(&client, port, &dtok, "task.estimate", Some(json!({ "id": t_dep_id }))).await;
    assert!(est["basis"].as_str().unwrap().len() > 5);

    let file_ok = rpc_ok(
        &client,
        port,
        &dtok,
        "task.fileContent",
        Some(json!({ "id": t_dep_id, "path": "README.md" })),
    )
    .await;
    assert!(file_ok["content"].as_str().unwrap().contains("hello world"));

    let file_escape = rpc(
        &client,
        port,
        &dtok,
        "task.fileContent",
        Some(json!({ "id": t_dep_id, "path": "../secret.txt" })),
    )
    .await;
    assert_eq!(file_escape["ok"], false);

    let diff_sum = rpc_ok(
        &client,
        port,
        &dtok,
        "task.diffSummary",
        Some(json!({ "id": t_dep_id })),
    )
    .await;
    assert!(diff_sum["files"].is_array());

    let diff_file = rpc_ok(
        &client,
        port,
        &dtok,
        "task.diffFile",
        Some(json!({ "id": t_dep_id, "path": "README.md" })),
    )
    .await;
    assert!(diff_file["diff"].is_string());

    let land_none = rpc_ok(
        &client,
        port,
        &dtok,
        "task.landConversation",
        Some(json!({ "id": t_dep_id })),
    )
    .await;
    assert_eq!(land_none["ok"], false);

    // Session spawn refusal when human-occupied, then spawn, read and close a live session.
    let _occ = rpc_ok(
        &client,
        port,
        &dtok,
        "worker.update",
        Some(json!({ "id": w_claude_id, "humanOccupied": true })),
    )
    .await;
    let refused_spawn = rpc(
        &client,
        port,
        &dtok,
        "session.spawn",
        Some(json!({ "workerId": w_claude_id, "cwd": tmp.0.to_string_lossy(), "purpose": "login" })),
    )
    .await;
    assert_eq!(refused_spawn["ok"], false);
    assert!(refused_spawn["error"]["message"]
        .as_str()
        .unwrap()
        .contains("human-occupied"));

    let _unocc = rpc_ok(
        &client,
        port,
        &dtok,
        "worker.update",
        Some(json!({ "id": w_claude_id, "humanOccupied": false })),
    )
    .await;
    let argv = if cfg!(windows) {
        json!(["cmd.exe", "/d", "/c", "echo hi-from-rust-session & ping -n 10 127.0.0.1 >nul"])
    } else {
        json!(["sh", "-c", "echo hi-from-rust-session; exec sleep 10"])
    };
    let spawned = rpc_ok(
        &client,
        port,
        &dtok,
        "session.spawn",
        Some(json!({
            "workerId": w_claude_id,
            "cwd": tmp.0.to_string_lossy(),
            "transport": "stream",
            "purpose": "login",
            "argv": argv
        })),
    )
    .await;
    let sid = spawned["id"].as_str().unwrap().to_string();
    let mut saw_output = false;
    for _ in 0..40 {
        let bs = rpc_ok(&client, port, &dtok, "session.backscroll", Some(json!({ "id": sid }))).await;
        if bs["data"].as_str().unwrap().contains("hi-from-rust-session") {
            saw_output = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_output, "session backscroll should capture subprocess output");
    let _closed = rpc_ok(&client, port, &dtok, "session.close", Some(json!({ "id": sid }))).await;
    let live_list = rpc_ok(&client, port, &dtok, "session.list", None).await;
    assert!(!live_list.as_array().unwrap().iter().any(|s| s["id"] == sid));

    // Approvals
    let rule = rpc_ok(
        &client,
        port,
        &dtok,
        "approval.addRule",
        Some(json!({ "tool": "bash", "pattern": "git *", "effect": "allow", "projectId": pid })),
    )
    .await;
    assert_eq!(rule["effect"], "allow");
    let approvals = rpc_ok(&client, port, &dtok, "approval.list", None).await;
    assert!(approvals.is_array());

    // Async agent.split -> question.list -> question.answer -> agent.depend -> agent.awaitHuman
    let split_parent = rpc_ok(
        &client,
        port,
        &dtok,
        "task.create",
        Some(json!({ "title": "Split me", "projectId": pid, "branch": "warmstart/t-split" })),
    )
    .await;
    let sp_id = split_parent["id"].as_str().unwrap().to_string();
    let sp_sess = "sess-split-test";
    seed_run(&daemon, &sp_id, &w_claude_id, sp_sess);

    let split_client = client.clone();
    let split_tok = dtok.clone();
    let split_handle = tokio::spawn(async move {
        rpc_ok(
            &split_client,
            port,
            &split_tok,
            "agent.split",
            Some(json!({
                "sessionId": sp_sess,
                "pieces": [{ "title": "Part A" }, { "title": "Part B" }]
            })),
        )
        .await
    });

    let mut q_id = None;
    for _ in 0..50 {
        let qs = rpc_ok(&client, port, &dtok, "question.list", None).await;
        if let Some(q) = qs.as_array().unwrap().iter().find(|q| q["origin"] == "task_split") {
            q_id = q["id"].as_str().map(ToOwned::to_owned);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let q_id = q_id.expect("task_split question created");
    let _ans = rpc_ok(
        &client,
        port,
        &dtok,
        "question.answer",
        Some(json!({ "id": q_id, "optionIds": ["approve"] })),
    )
    .await;

    let split_res = split_handle.await.expect("split task join");
    assert_eq!(split_res["ok"], true);
    let seqs = split_res["seqs"].as_array().unwrap();
    assert_eq!(seqs.len(), 2);

    let dep_res = rpc_ok(
        &client,
        port,
        &dtok,
        "agent.depend",
        Some(json!({
            "sessionId": sp_sess,
            "taskSeq": seqs[1],
            "dependsOnSeq": seqs[0]
        })),
    )
    .await;
    assert_eq!(dep_res["ok"], true);

    let await_res = rpc_ok(
        &client,
        port,
        &dtok,
        "agent.awaitHuman",
        Some(json!({ "sessionId": sp_sess, "reason": "need review" })),
    )
    .await;
    assert_eq!(await_res["ok"], true);
    assert_eq!(await_res["status"], "awaiting_human");

    // Remote RPC surface
    let st0 = rpc_ok(&client, port, &dtok, "remote.status", None).await;
    assert_eq!(st0["enabled"], false);
    let _bind = rpc_ok(
        &client,
        port,
        &dtok,
        "remote.setBind",
        Some(json!({ "bind": "loopback", "port": 0 })),
    )
    .await;
    let st1 = rpc_ok(
        &client,
        port,
        &dtok,
        "remote.setEnabled",
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(st1["listening"], true);
    let _proj_on = rpc_ok(
        &client,
        port,
        &dtok,
        "remote.setProject",
        Some(json!({ "projectId": pid, "enabled": true })),
    )
    .await;
    let phone_code = rpc_ok(&client, port, &dtok, "remote.pairingCode", None).await;
    assert!(phone_code["url"]
        .as_str()
        .unwrap()
        .contains("/#/pair?code="));
    let desk_refused = rpc(
        &client,
        port,
        &dtok,
        "remote.pairingCode",
        Some(json!({ "kind": "desktop" })),
    )
    .await;
    assert_eq!(desk_refused["ok"], false);
    assert!(desk_refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Allow paired desktops"));
    let _desk_on = rpc_ok(
        &client,
        port,
        &dtok,
        "remote.setDesktopsEnabled",
        Some(json!({ "enabled": true })),
    )
    .await;
    let desk_no_https = rpc(
        &client,
        port,
        &dtok,
        "remote.pairingCode",
        Some(json!({ "kind": "desktop" })),
    )
    .await;
    assert_eq!(desk_no_https["ok"], false);
    assert!(desk_no_https["error"]["message"]
        .as_str()
        .unwrap()
        .contains("HTTPS address"));
    let rechecked = rpc_ok(&client, port, &dtok, "remote.recheck", None).await;
    assert_eq!(rechecked["listening"], true);
    let revoked = rpc_ok(
        &client,
        port,
        &dtok,
        "remote.revokeDevice",
        Some(json!({ "id": "nonexistent" })),
    )
    .await;
    assert_eq!(revoked["ok"], true);

    daemon.shutdown().await;
}
