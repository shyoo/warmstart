//! Regression tests for `t1712`: mid-turn prompt delivery, queueing, paused-turn step
//! preservation, and warm-resume continuation framing in `warmstart-daemon`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use uuid::Uuid;
use warmstart_adapters::{StreamDecoder, StreamEvent};
use warmstart_daemon::runtime::prompt_dispatch::build_task_prompt;
use warmstart_daemon::runtime::turn_handler::{
    handle_runner_event, TurnOutcome, TurnTracker, PAUSED_FOR_REPLY_NOTE,
};
use warmstart_daemon::{start_daemon, DaemonConfig};
use warmstart_db::{NewSession, NewWorker};
use warmstart_protocol::{RpcRequest, TaskStatus};
use warmstart_runner::{OutputFraming, RunnerEvent, StreamSpawnSpec};
use warmstart_workflow::lifecycle::{create_task, mark_messages_delivered, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-t1712-{tag}-{}-{}",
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

struct QuietDecoder;
impl StreamDecoder for QuietDecoder {
    fn decode(&mut self, _raw: &Map<String, Value>) -> Vec<StreamEvent> {
        Vec::new()
    }
}

fn repo_costmodels_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels")
}

async fn start_test_daemon(tmp: &TempDir) -> warmstart_daemon::RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        token: None,
        version: "0.3.18-t1712".to_string(),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
    })
    .await
    .expect("start daemon")
}

async fn rpc_ok(
    client: &reqwest::Client,
    port: u16,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> Value {
    let mut body = json!({ "jsonrpc": "2.0", "id": 1, "method": method });
    if let Some(p) = params {
        body["params"] = p;
    }
    let resp = client
        .post(format!("http://127.0.0.1:{port}/rpc"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("rpc request");
    assert!(resp.status().is_success(), "{method} HTTP {}", resp.status());
    let v: Value = resp.json().await.expect("rpc json");
    assert!(v.get("error").is_none(), "{method} error: {v}");
    v["result"].clone()
}

fn seed_running_task_with_live_session(
    daemon: &warmstart_daemon::RunningDaemon,
    tmp: &TempDir,
    adapter_id: &str,
    stdin_capture_file: Option<&Path>,
) -> (String, String, String, String) {
    let now = 1_700_000_000_000i64;
    let worker_id = format!("w-{}", Uuid::new_v4().simple());
    let iso_root = tmp.0.join(format!("iso-{worker_id}"));
    std::fs::create_dir_all(&iso_root).unwrap();
    daemon
        .db
        .insert_worker(&NewWorker {
            id: worker_id.clone(),
            adapter_id: adapter_id.to_string(),
            label: format!("Test {adapter_id}"),
            isolation_root: iso_root.to_string_lossy().into_owned(),
            created_at: now,
        })
        .unwrap();
    // Keep the test worker disabled so the background scheduler loop never spawns a real host CLI.
    daemon
        .db
        .write(|tx| {
            tx.execute("update workers set enabled = 0 where id = ?", (&worker_id,))?;
            Ok(())
        })
        .unwrap();

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Active work".to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        now,
    )
    .unwrap();

    let opening_id = warmstart_workflow::lifecycle::append_task_message(
        &daemon.db,
        &task.id,
        "human",
        "Initial task request",
        None,
        None,
        None,
        now,
    )
    .unwrap();
    let _ = mark_messages_delivered(&daemon.db, &[opening_id], now).unwrap();
    daemon
        .rpc_state
        .sessions
        .peephole
        .mark_thread_message(&task.id, opening_id);

    let capture_js = match stdin_capture_file {
        Some(path) => format!(
            "const fs=require('fs'); process.stdin.on('data', d => fs.appendFileSync({}, d)); setInterval(()=>{{}}, 1000);",
            serde_json::to_string(&path.to_string_lossy().into_owned()).unwrap()
        ),
        None => "setInterval(()=>{}, 1000);".to_string(),
    };

    let sid = daemon
        .rpc_state
        .sessions
        .spawn_stream(StreamSpawnSpec {
            session_id: None,
            worker_id: worker_id.clone(),
            adapter_id: adapter_id.to_string(),
            command: PathBuf::from("node"),
            args: vec!["-e".to_string(), capture_js],
            cwd: tmp.0.clone(),
            env_overrides: Default::default(),
            task_id: Some(task.id.clone()),
            run_id: None,
            output_framing: OutputFraming::Message,
            decoder: Box::new(QuietDecoder),
            agent_url: None,
        })
        .expect("spawn mock stream session");

    daemon
        .db
        .insert_session(&NewSession {
            id: sid.clone(),
            worker_id: worker_id.clone(),
            adapter_id: adapter_id.to_string(),
            transport: "stream".to_string(),
            cwd: tmp.0.to_string_lossy().into_owned(),
            state: "live".to_string(),
            started_at: now,
            project_id: None,
            model: None,
            effort: None,
        })
        .unwrap();

    let run_id = format!("run-{}", Uuid::new_v4().simple());
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into runs (id, task_id, worker_id, session_id, adapter_id, started_at, kind, quota_unverified)
                 values (?, ?, ?, ?, ?, ?, 'work', 1)",
                (&run_id, &task.id, &worker_id, &sid, adapter_id, now),
            )?;
            Ok(())
        })
        .unwrap();

    (task.id, run_id, sid, worker_id)
}

#[tokio::test]
async fn queued_delivery_sets_queued_holds_completion_and_clears_on_dispatch() {
    let tmp = TempDir::new("queue");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let capture = tmp.0.join("stdin-queue.log");
    let (task_id, run_id, sid, _worker_id) =
        seed_running_task_with_live_session(&daemon, &tmp, "claude-code", Some(&capture));

    // Seed live peephole activity anchored to the opening message.
    let _ = daemon.rpc_state.sessions.peephole.note_activity(
        &task_id,
        "Turn 1 step",
        Some(&run_id),
        OutputFraming::Message,
        1_700_000_000_100,
    );

    let res = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.message",
        Some(json!({ "id": task_id, "text": "Do this next", "delivery": "queue" })),
    )
    .await;
    assert_eq!(res["outcome"], "queued");
    assert_eq!(res["task"]["status"], "running");
    assert!(!capture.exists(), "queued follow-up must not write to stdin");

    let (queued_flag, delivered_at): (i64, Option<i64>) = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select queued, delivered_at from task_messages where task_id = ? and text = 'Do this next'",
            )?;
            let mut rows = stmt.query((&task_id,))?;
            let r = rows.next()?.expect("queued row");
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(queued_flag, 1);
    assert!(delivered_at.is_none());

    // Simulate completion via agent.complete holding completion when queued follow-up exists.
    let (status, agent_resp) = warmstart_daemon::rpc::dispatch_rpc(
        &daemon.rpc_state,
        &RpcRequest {
            id: warmstart_protocol::RpcId::Number(1),
            method: "agent.complete".to_string(),
            params: Some(json!({ "sessionId": sid, "summary": "Finished turn 1" })),
        },
    );
    assert_eq!(status, 200);
    let agent_res = match agent_resp {
        warmstart_protocol::RpcResponse::Ok(ok) => ok.result,
        warmstart_protocol::RpcResponse::Err(err) => panic!("agent.complete error: {err:?}"),
    };
    assert_eq!(agent_res["requeued"], true);
    let task_after = daemon.db.get_task(&task_id).unwrap().unwrap();
    assert_eq!(task_after.status, "ready");

    // Verify runs.activity_json was persisted and task.get exposes it.
    let detail = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": task_id })),
    )
    .await;
    let run_act = detail["runs"][0]["activity"].as_array().expect("run activity");
    assert!(run_act.iter().any(|l| l["text"] == "Turn 1 step"));

    // Simulate delivery on next dispatch: clears queued=0 and advances sort_order behind Turn 1 reply.
    let queued_id: i64 = daemon
        .db
        .read(|conn| {
            let id: i64 = conn.query_row(
                "select id from task_messages where task_id = ? and text = 'Do this next'",
                (&task_id,),
                |r| r.get(0),
            )?;
            Ok(id)
        })
        .unwrap();
    let anchored = mark_messages_delivered(&daemon.db, &[queued_id], 1_700_000_001_000).unwrap();
    assert_eq!(anchored, vec![(task_id.clone(), queued_id)]);
    let detail2 = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": task_id })),
    )
    .await;
    let msgs = detail2["messages"].as_array().unwrap();
    let last_msg = msgs.last().unwrap();
    assert_eq!(last_msg["text"], "Do this next");
    assert_eq!(last_msg["queued"], false);
    assert!(last_msg["deliveredAt"].is_number());

    daemon.shutdown().await;
}

#[tokio::test]
async fn immediate_send_on_conversation_adapter_writes_stdin_and_drains_queued_without_cancelling() {
    let tmp = TempDir::new("conv");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let capture = tmp.0.join("stdin-conv.log");
    let (task_id, _run_id, sid, _worker_id) =
        seed_running_task_with_live_session(&daemon, &tmp, "claude-code", Some(&capture));

    // Queue one follow-up first.
    let q_res = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.message",
        Some(json!({ "id": task_id, "text": "Q1", "delivery": "queue" })),
    )
    .await;
    assert_eq!(q_res["outcome"], "queued");

    // Immediate send should deliver Q1 + M2 together down stdin without closing the session.
    let s_res = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.message",
        Some(json!({ "id": task_id, "text": "M2" })),
    )
    .await;
    assert_eq!(s_res["outcome"], "delivered");
    assert_eq!(s_res["task"]["status"], "running");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut raw = String::new();
    while Instant::now() < deadline {
        if let Ok(content) = std::fs::read_to_string(&capture) {
            if content.contains("Q1\\n\\nM2") {
                raw = content;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        raw.contains("Q1\\n\\nM2"),
        "expected drained JSON prompt on stdin, got: {raw:?}"
    );

    // Peephole message anchor should have advanced so subsequent lines follow M2.
    let evs = daemon.rpc_state.sessions.peephole.note_activity(
        &task_id,
        "After M2",
        None,
        OutputFraming::Message,
        1_700_000_002_000,
    );
    let m2_id: i64 = daemon
        .db
        .read(|conn| {
            let id: i64 = conn.query_row(
                "select id from task_messages where task_id = ? and text = 'M2'",
                (&task_id,),
                |r| r.get(0),
            )?;
            Ok(id)
        })
        .unwrap();
    assert_eq!(evs[0].after_message_id, Some(m2_id));

    daemon.rpc_state.sessions.close_session(&sid);
    daemon.shutdown().await;
}

#[tokio::test]
async fn immediate_send_on_queued_adapter_pauses_preserves_activity_and_adds_continuation_prompt() {
    let tmp = TempDir::new("agy");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let (task_id, run_id, sid, _worker_id) =
        seed_running_task_with_live_session(&daemon, &tmp, "antigravity-cli", None);

    let _ = daemon.rpc_state.sessions.peephole.note_activity(
        &task_id,
        "Working before pause",
        Some(&run_id),
        OutputFraming::Message,
        1_700_000_000_500,
    );

    let res = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.message",
        Some(json!({ "id": task_id, "text": "Also handle edge case" })),
    )
    .await;
    assert_eq!(res["outcome"], "queued");

    let task_mid = daemon.db.get_task(&task_id).unwrap().unwrap();
    assert!(
        task_mid.status == "cancelling" || task_mid.status == "ready",
        "unexpected status after pause: {}",
        task_mid.status
    );

    // Wait for SessionExit to settle via the daemon event bridge (or drive directly if event bridge didn't race yet).
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if daemon.db.get_task(&task_id).unwrap().unwrap().status == "ready" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if daemon.db.get_task(&task_id).unwrap().unwrap().status != "ready" {
        let mut turns = TurnTracker::new();
        let out = handle_runner_event(
            &daemon.rpc_state,
            &daemon.rpc_state.runtime_tracker,
            &mut turns,
            &RunnerEvent::SessionExit {
                session_id: sid.clone(),
                exit_code: Some(0),
                deliberate_close: true,
            },
            1_700_000_001_000,
        );
        assert!(matches!(out, TurnOutcome::Requeued { .. }));
    }

    let detail = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": task_id })),
    )
    .await;
    assert_eq!(detail["task"]["status"], "ready", "detail={detail}");
    let paused_run = detail["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == run_id)
        .unwrap_or_else(|| panic!("missing run {run_id} in {}", detail["runs"]));
    assert_eq!(paused_run["outcome"], "terminated", "runs={}", detail["runs"]);
    assert_eq!(paused_run["note"], PAUSED_FOR_REPLY_NOTE, "runs={}", detail["runs"]);

    let msgs = detail["messages"].as_array().unwrap();
    let paused_msg = msgs
        .iter()
        .find(|m| {
            m["role"] == "system"
                && m["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Paused current turn"))
        })
        .expect("paused system message");
    assert_eq!(paused_msg["runId"], run_id);

    let run_act = paused_run["activity"].as_array().expect("persisted activity");
    assert!(run_act.iter().any(|l| l["text"] == "Working before pause"));

    let task = daemon.db.get_task(&task_id).unwrap().unwrap();
    let prompt = build_task_prompt(&daemon.rpc_state, &task, None, &tmp.0, false, true);
    assert!(prompt.contains("Your previous turn was paused mid-flight to deliver this follow-up"));
    assert!(prompt.contains("Also handle edge case"));

    daemon.shutdown().await;
}

#[tokio::test]
async fn immediate_send_on_once_adapter_queues_without_cancelling() {
    let tmp = TempDir::new("once");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let (task_id, _run_id, sid, _worker_id) =
        seed_running_task_with_live_session(&daemon, &tmp, "openai-compatible", None);

    let res = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.message",
        Some(json!({ "id": task_id, "text": "Wait for next turn" })),
    )
    .await;
    assert_eq!(res["outcome"], "queued");
    assert_eq!(res["task"]["status"], "running");

    let queued_flag: i64 = daemon
        .db
        .read(|conn| {
            let q: i64 = conn.query_row(
                "select queued from task_messages where task_id = ? and text = 'Wait for next turn'",
                (&task_id,),
                |r| r.get(0),
            )?;
            Ok(q)
        })
        .unwrap();
    assert_eq!(queued_flag, 1);

    daemon.rpc_state.sessions.close_session(&sid);
    daemon.shutdown().await;
}

#[tokio::test]
async fn task_get_returns_full_activity_history_and_total_count_past_40_steps() {
    let tmp = TempDir::new("activity-history");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let (task_id, run_id, sid, _worker_id) =
        seed_running_task_with_live_session(&daemon, &tmp, "claude-code", None);

    for i in 0..85 {
        let evs = daemon.rpc_state.sessions.peephole.note_activity(
            &task_id,
            &format!("Step {i}"),
            Some(&run_id),
            OutputFraming::Message,
            1_700_000_000_000 + i,
        );
        assert_eq!(evs[0].total_count, Some((i + 1) as usize));
    }

    let detail = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": task_id })),
    )
    .await;
    let activity = detail["activity"].as_array().expect("task activity array");
    assert_eq!(activity.len(), 85);
    assert_eq!(activity[0]["text"], "Step 0");
    assert_eq!(activity[84]["text"], "Step 84");
    assert_eq!(detail["activityCount"], 85);

    daemon.rpc_state.sessions.close_session(&sid);
    daemon.shutdown().await;
}
