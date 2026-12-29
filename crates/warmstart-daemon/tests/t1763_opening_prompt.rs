//! Integration tests for t1763: every task creation path writes an opening prompt message
//! into `task_messages` (never leaving the thread empty), `task.debate` binds `attachmentIds`
//! and writes seat opening prompts, `task.update { title }` preserves the opening prompt while
//! `task.update { prompt }` updates it, `build_task_prompt` emits `## Request` without
//! duplication, and `looseend.reclaim` uses `role = "human"`.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::prompt_dispatch::build_task_prompt;
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::{NewProject, NewRun, NewSession, NewWorker};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let dir = warmstart_os::canonical_path(base.join(format!("t1763-{tag}-{short_id}")));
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

async fn start_test_daemon(tmp: &TempDir) -> RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("d")),
        port: 0,
        token: None,
        version: "0.3.18-t1763".to_string(),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
    })
    .await
    .expect("start daemon")
}

async fn rpc_ok(daemon: &RunningDaemon, method: &str, params: Option<Value>) -> Value {
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/rpc", daemon.port);
    let mut body = json!({
        "id": Uuid::new_v4().to_string(),
        "method": method,
    });
    if let Some(p) = params {
        body["params"] = p;
    }
    let resp = client
        .post(url)
        .bearer_auth(&daemon.token)
        .json(&body)
        .send()
        .await
        .expect("send rpc");
    let status = resp.status();
    let val: Value = resp.json().await.expect("parse rpc json");
    assert!(status.is_success(), "rpc {method} HTTP {status}: {val}");
    assert_eq!(val["ok"], true, "rpc {method} returned error: {val}");
    val["result"].clone()
}

fn seed_disabled_worker(daemon: &RunningDaemon, tmp: &TempDir, label: &str) -> warmstart_db::Worker {
    let now = now_ms();
    let mut w = daemon
        .db
        .insert_worker(&NewWorker {
            id: format!("w-{}", Uuid::new_v4().simple()),
            adapter_id: "claude-code".to_string(),
            label: label.to_string(),
            isolation_root: tmp.0.join(format!("iso-{label}")).to_string_lossy().into_owned(),
            created_at: now,
        })
        .expect("insert worker");
    // Keep synthetic workers disabled so the background scheduler never probes or launches CLIs.
    w.enabled = false;
    w.default_model = Some("claude-sonnet-4-6".to_string());
    daemon.db.update_worker(&w).expect("update worker");
    w
}

#[tokio::test]
async fn task_create_and_plan_always_record_opening_prompt() {
    let tmp = TempDir::new("create-plan");
    let daemon = start_test_daemon(&tmp).await;

    // 1. task.create without prompt or attachmentIds.
    let created = rpc_ok(
        &daemon,
        "task.create",
        Some(json!({
            "title": "Fix opening prompt regression",
        })),
    )
    .await;
    let task_id = created["id"].as_str().unwrap().to_string();
    let detail = rpc_ok(&daemon, "task.get", Some(json!({ "id": task_id }))).await;
    let msgs = detail["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1, "expected 1 opening message, got: {msgs:?}");
    assert_eq!(msgs[0]["role"], "human");
    assert_eq!(msgs[0]["text"], "Fix opening prompt regression");
    assert!(msgs[0]["runId"].is_null());
    assert!(msgs[0]["deliveredAt"].is_null());

    // 7. build_task_prompt emits `## Request\n<title>` once (no duplication).
    let task = daemon.db.get_task(&task_id).unwrap().unwrap();
    let built = build_task_prompt(&daemon.rpc_state, &task, None, &tmp.0, false, false);
    assert_eq!(
        built.matches("## Request\nFix opening prompt regression").count(),
        1,
        "unexpected prompt: {built}"
    );
    assert_eq!(
        built.matches("Fix opening prompt regression").count(),
        2,
        "expected title once in heading and once in ## Request: {built}"
    );

    // 2. task.create with explicit prompt records trimmed prompt (not title).
    let explicit = rpc_ok(
        &daemon,
        "task.create",
        Some(json!({
            "title": "Short title",
            "prompt": "  Detailed opening prompt body  ",
        })),
    )
    .await;
    let exp_detail = rpc_ok(
        &daemon,
        "task.get",
        Some(json!({ "id": explicit["id"].as_str().unwrap() })),
    )
    .await;
    let exp_msgs = exp_detail["messages"].as_array().unwrap();
    assert_eq!(exp_msgs.len(), 1);
    assert_eq!(exp_msgs[0]["role"], "human");
    assert_eq!(exp_msgs[0]["text"], "Detailed opening prompt body");

    // 3. task.plan without prompt records title as opening human message.
    let planned = rpc_ok(
        &daemon,
        "task.plan",
        Some(json!({
            "title": "Plan the migration work",
        })),
    )
    .await;
    let plan_detail = rpc_ok(
        &daemon,
        "task.get",
        Some(json!({ "id": planned["id"].as_str().unwrap() })),
    )
    .await;
    let plan_msgs = plan_detail["messages"].as_array().unwrap();
    assert_eq!(plan_msgs.len(), 1, "expected 1 opening message on plan task: {plan_msgs:?}");
    assert_eq!(plan_msgs[0]["role"], "human");
    assert_eq!(plan_msgs[0]["text"], "Plan the migration work");

    daemon.shutdown().await;
}

#[tokio::test]
async fn task_debate_records_opening_prompt_binds_attachments_and_seeds_seats() {
    let tmp = TempDir::new("debate");
    let daemon = start_test_daemon(&tmp).await;
    let w1 = seed_disabled_worker(&daemon, &tmp, "SeatA");
    let w2 = seed_disabled_worker(&daemon, &tmp, "SeatB");

    let att = rpc_ok(
        &daemon,
        "attachment.create",
        Some(json!({
            "name": "context.txt",
            "mediaType": "text/plain",
            "dataBase64": "aGVsbG8=",
        })),
    )
    .await;
    let att_id = att["id"].as_str().unwrap().to_string();

    let created = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "title": "Compare approach A vs approach B",
            "attachmentIds": [att_id],
            "rounds": 2,
            "exchange": "full",
            "seats": [
                { "workerId": w1.id },
                { "workerId": w2.id },
            ]
        })),
    )
    .await;
    assert_eq!(created["ok"], true, "task.debate failed: {created}");
    let parent_id = created["task"]["id"].as_str().unwrap().to_string();
    let seat_seqs = created["seatSeqs"].as_array().unwrap();
    assert_eq!(seat_seqs.len(), 2);

    let parent_detail = rpc_ok(&daemon, "task.get", Some(json!({ "id": parent_id }))).await;
    let parent_msgs = parent_detail["messages"].as_array().unwrap();
    assert!(
        parent_msgs.len() >= 2,
        "expected opening message before Round 1 system message: {parent_msgs:?}"
    );
    assert_eq!(parent_msgs[0]["role"], "human");
    assert_eq!(parent_msgs[0]["text"], "Compare approach A vs approach B");
    let bound_atts = parent_msgs[0]["attachments"].as_array().unwrap();
    assert_eq!(bound_atts.len(), 1, "expected attachment bound to opening message: {parent_msgs:?}");
    assert_eq!(bound_atts[0]["id"], att_id);
    assert_eq!(parent_msgs[1]["role"], "system");
    assert!(
        parent_msgs[1]["text"]
            .as_str()
            .unwrap_or("")
            .starts_with("Round 1"),
        "expected Round 1 message after opening prompt: {parent_msgs:?}"
    );

    for (idx, seq) in seat_seqs.iter().enumerate() {
        let s = seq.as_i64().unwrap();
        let seat_detail = rpc_ok(&daemon, "task.get", Some(json!({ "id": format!("t{s}") }))).await;
        let seat_msgs = seat_detail["messages"].as_array().unwrap();
        assert_eq!(seat_msgs.len(), 1, "expected opening message on seat t{s}: {seat_msgs:?}");
        assert_eq!(seat_msgs[0]["role"], "human");
        let seat_text = seat_msgs[0]["text"].as_str().unwrap_or("");
        assert!(
            seat_text.contains(&format!("you are seat {}", idx + 1)),
            "expected seat {} header in opening prompt: {seat_text}",
            idx + 1
        );
        assert!(
            seat_text.contains("Compare approach A vs approach B"),
            "expected parent question in seat opening prompt: {seat_text}"
        );
    }

    daemon.shutdown().await;
}

#[tokio::test]
async fn agent_create_task_update_and_looseend_reclaim_preserve_opening_prompt() {
    let tmp = TempDir::new("agent-update-looseend");
    let daemon = start_test_daemon(&tmp).await;
    let worker = seed_disabled_worker(&daemon, &tmp, "ParentWorker");
    let now = now_ms();

    let project_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&project_dir).unwrap();
    let project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "sample".to_string(),
            root: project_dir.to_string_lossy().into_owned(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .expect("insert project");

    let parent = rpc_ok(
        &daemon,
        "task.create",
        Some(json!({
            "projectId": project.id,
            "title": "Original opening prompt",
        })),
    )
    .await;
    let parent_id = parent["id"].as_str().unwrap().to_string();

    // 6. task.update { title } preserves opening message; task.update { prompt } updates it.
    let _ = rpc_ok(
        &daemon,
        "task.update",
        Some(json!({
            "id": parent_id,
            "title": "Renamed short title",
        })),
    )
    .await;
    let after_rename = rpc_ok(&daemon, "task.get", Some(json!({ "id": parent_id }))).await;
    assert_eq!(after_rename["task"]["title"], "Renamed short title");
    assert_eq!(
        after_rename["messages"][0]["text"],
        "Original opening prompt",
        "title rename must keep original opening prompt"
    );

    let _ = rpc_ok(
        &daemon,
        "task.update",
        Some(json!({
            "id": parent_id,
            "prompt": "  Updated opening prompt  ",
        })),
    )
    .await;
    let after_prompt = rpc_ok(&daemon, "task.get", Some(json!({ "id": parent_id }))).await;
    assert_eq!(after_prompt["messages"][0]["text"], "Updated opening prompt");

    // 5. agent.createTask without prompt records title as opening human message.
    let session_id = format!("sess-{}", Uuid::new_v4().simple());
    daemon
        .db
        .insert_session(&NewSession {
            id: session_id.clone(),
            worker_id: worker.id.clone(),
            adapter_id: "claude-code".to_string(),
            transport: "stream".to_string(),
            state: "live".to_string(),
            cwd: project_dir.to_string_lossy().into_owned(),
            project_id: Some(project.id.clone()),
            model: Some("claude-sonnet-4-6".to_string()),
            effort: None,
            started_at: now,
        })
        .expect("insert session");
    daemon
        .db
        .insert_run(&NewRun {
            id: format!("run-{}", Uuid::new_v4().simple()),
            worker_id: worker.id.clone(),
            session_id: Some(session_id.clone()),
            adapter_id: Some("claude-code".to_string()),
            model: Some("claude-sonnet-4-6".to_string()),
            task_id: Some(parent_id.clone()),
            project_id: Some(project.id.clone()),
            started_at: now,
        })
        .expect("insert run");

    let child_res = rpc_ok(
        &daemon,
        "agent.createTask",
        Some(json!({
            "sessionId": session_id,
            "title": "Follow-up task from agent",
        })),
    )
    .await;
    assert_eq!(child_res["ok"], true, "agent.createTask failed: {child_res}");
    let child_id = child_res["id"].as_str().unwrap().to_string();
    let child_detail = rpc_ok(&daemon, "task.get", Some(json!({ "id": child_id }))).await;
    let child_msgs = child_detail["messages"].as_array().unwrap();
    assert!(!child_msgs.is_empty(), "expected opening message on child task: {child_msgs:?}");
    assert_eq!(child_msgs[0]["role"], "human");
    assert_eq!(child_msgs[0]["text"], "Follow-up task from agent");

    // 8. looseend.reclaim writes role = "human" (not "user").
    let reclaimed = rpc_ok(
        &daemon,
        "looseend.reclaim",
        Some(json!({
            "projectId": project.id,
            "kind": "stash",
            "workspacePath": project_dir.to_string_lossy(),
            "summary": "Unapplied stash left behind",
        })),
    )
    .await;
    let reclaimed_id = reclaimed["id"].as_str().unwrap().to_string();
    let rec_detail = rpc_ok(&daemon, "task.get", Some(json!({ "id": reclaimed_id }))).await;
    let rec_msgs = rec_detail["messages"].as_array().unwrap();
    assert_eq!(rec_msgs.len(), 1, "expected opening message on reclaimed task: {rec_msgs:?}");
    assert_eq!(rec_msgs[0]["role"], "human");
    assert!(
        rec_msgs[0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("Loose end reclaimed for review")
    );

    daemon.shutdown().await;
}
