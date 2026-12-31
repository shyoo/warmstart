//! Regression tests for `t1682` (← `t1680`):
//! - `/agent` `question.ask` without `taskId`/`runId`/`projectId` resolves context from
//!   `session_id`, defers as a parked question, appends the ask to `task_messages`, ends the open
//!   run `blocked`, transitions the task `running -> awaiting_human`, preserves `hold_reason` on
//!   subsequent `SessionExit` (and does not clobber `ready` once answered), and returns the task
//!   to `ready` with an undelivered human message when answered.
//! - Live MCP `/rpc` `question.ask` with `sessionId` (no `taskId`/`runId`/`projectId`) resolves
//!   context, sets a non-null `deadlineAt`, transitions `running -> awaiting_human` with the run
//!   still open, and `question.answer` wakes the live waiter, marks the human answer delivered,
//!   and transitions `awaiting_human -> running`.
//! - Startup `sweep_settled_task_questions` heals orphaned `task_id IS NULL` questions linked via
//!   `runs.session_id` (moving `running` tasks to `awaiting_human`) and voids settled/taskless
//!   parked questions.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnOutcome, TurnTracker};
use warmstart_daemon::runtime::RuntimeTracker;
use warmstart_daemon::{start_daemon, DaemonConfig};
use warmstart_runner::RunnerEvent;
use warmstart_workflow::questions::{
    create_question_with_timing, open_questions, sweep_settled_task_questions, NewQuestionInput,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-t1682-{tag}-{}-{}",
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
        version: "0.3.18-t1682".to_string(),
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
    let val: Value = resp.json().await.expect("rpc json");
    assert_eq!(val["ok"], true, "rpc {method} failed: {val}");
    val["result"].clone()
}

async fn agent_post(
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
        .post(format!("http://127.0.0.1:{port}/agent"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("agent post");
    assert_eq!(resp.status(), reqwest::StatusCode::OK, "agent {method}");
    resp.json::<Value>().await.expect("agent json")
}

fn seed_running_run(
    daemon: &warmstart_daemon::RunningDaemon,
    project_id: &str,
    task_id: &str,
    worker_id: &str,
    session_id: &str,
) -> String {
    let run_id = Uuid::new_v4().to_string();
    let now = now_ms();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert or ignore into sessions (id, worker_id, adapter_id, transport, cwd, state, started_at, project_id)
                 values (?, ?, 'antigravity-cli', 'stream', '.', 'live', ?, ?)",
                (session_id, worker_id, now, project_id),
            )?;
            tx.execute(
                "insert into runs (id, task_id, project_id, session_id, worker_id, started_at)
                 values (?, ?, ?, ?, ?, ?)",
                (&run_id, task_id, project_id, session_id, worker_id, now),
            )?;
            tx.execute(
                "update tasks set status = 'running', assignee = ?, updated_at = ? where id = ?",
                (worker_id, now, task_id),
            )?;
            Ok(())
        })
        .expect("seed run");
    run_id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn helper_question_ask_links_task_defers_and_preserves_state_on_exit() {
    let tmp = TempDir::new("helper");
    let proj_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&proj_dir).expect("create proj dir");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let dtok = daemon.token.clone();

    let proj = rpc_ok(
        &client,
        port,
        &dtok,
        "project.add",
        Some(json!({ "root": proj_dir.to_string_lossy(), "name": "demo" })),
    )
    .await;
    let project_id = proj["id"].as_str().unwrap().to_string();

    let worker = rpc_ok(
        &client,
        port,
        &dtok,
        "worker.create",
        Some(json!({
            "adapterId": "antigravity-cli",
            "label": "Antigravity"
        })),
    )
    .await;
    let worker_id = worker["id"].as_str().unwrap().to_string();

    let task = rpc_ok(
        &client,
        port,
        &dtok,
        "task.create",
        Some(json!({
            "title": "Fix deploy-local.ps1",
            "projectId": project_id,
            "prompt": "Fix deploy-local.ps1",
        })),
    )
    .await;
    let task_id = task["id"].as_str().unwrap().to_string();

    let session_id = "sess-t1680-helper";
    let run_id = seed_running_run(&daemon, &project_id, &task_id, &worker_id, session_id);
    let agent_tok = daemon
        .rpc_state
        .sessions
        .agent_tokens
        .issue_agent_token(session_id);

    // Exact t1680 call shape: no taskId, runId, or projectId supplied.
    let res = agent_post(
        &client,
        port,
        &agent_tok,
        "question.ask",
        Some(json!({
            "origin": "ask_human",
            "kind": "choice",
            "header": "deploy-local.ps1 is gitignored",
            "question": "How should the script files be handled?",
            "options": [
                { "label": "Track in git" },
                { "label": "Keep gitignored" }
            ]
        })),
    )
    .await;
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(res["result"]["status"], "parked", "{res}");
    let reply = res["result"]["reply"].as_str().unwrap();
    assert!(reply.contains("STOP HERE"), "reply={reply}");
    let q_id = res["result"]["id"].as_str().unwrap().to_string();
    assert_eq!(res["result"]["deferred"]["questionId"], q_id);

    // Visible in both question.list and question.forTask with full linkage and minted option ids.
    let q_list = rpc_ok(&client, port, &dtok, "question.list", None).await;
    let listed = q_list
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["id"] == q_id)
        .expect("question in question.list");
    assert_eq!(listed["taskId"], task_id);
    assert_eq!(listed["runId"], run_id);
    assert_eq!(listed["projectId"], project_id);
    assert!(listed["parkedAt"].is_i64());
    assert_eq!(listed["options"][0]["id"], "opt1");
    assert_eq!(listed["options"][0]["label"], "Track in git");

    let q_for_task = rpc_ok(
        &client,
        port,
        &dtok,
        "question.forTask",
        Some(json!({ "taskId": task_id })),
    )
    .await;
    assert_eq!(q_for_task.as_array().unwrap().len(), 1);
    assert_eq!(q_for_task[0]["id"], q_id);

    // Run ended blocked; task transitioned to awaiting_human with agent message on thread.
    let run_row: (Option<i64>, Option<String>) = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select ended_at, outcome from runs where id = ?",
                (&run_id,),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .expect("read run");
    assert!(run_row.0.is_some());
    assert_eq!(run_row.1.as_deref(), Some("blocked"));

    let detail = rpc_ok(
        &client,
        port,
        &dtok,
        "task.get",
        Some(json!({ "id": task_id })),
    )
    .await;
    assert_eq!(detail["task"]["status"], "awaiting_human");
    let expected_hold = detail["task"]["holdReason"].as_str().unwrap().to_string();
    assert!(expected_hold.contains("How should the script files be handled?"));
    let messages = detail["messages"].as_array().unwrap();
    assert!(
        messages.iter().any(|m| m["role"] == "agent"
            && m["text"]
                .as_str()
                .unwrap_or("")
                .contains("How should the script files be handled?")),
        "expected agent ask message in {messages:?}"
    );

    // Subsequent SessionExit must preserve the question hold_reason without duplicating system lines.
    let tracker = RuntimeTracker::new();
    let mut turns = TurnTracker::new();
    let exit_outcome = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: session_id.to_string(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        now_ms() + 1_000,
    );
    assert_eq!(
        exit_outcome,
        TurnOutcome::Parked {
            task_id: task_id.clone(),
            status: "awaiting_human".to_string(),
        }
    );
    let detail_after_exit = rpc_ok(
        &client,
        port,
        &dtok,
        "task.get",
        Some(json!({ "id": task_id })),
    )
    .await;
    assert_eq!(
        detail_after_exit["task"]["holdReason"].as_str().unwrap(),
        expected_hold
    );

    // Answering the parked question records an undelivered human message and transitions to ready.
    rpc_ok(
        &client,
        port,
        &dtok,
        "question.answer",
        Some(json!({
            "id": q_id,
            "optionIds": ["opt1"],
            "text": "Commit the fix on the branch"
        })),
    )
    .await;
    let detail_answered = rpc_ok(
        &client,
        port,
        &dtok,
        "task.get",
        Some(json!({ "id": task_id })),
    )
    .await;
    assert_eq!(detail_answered["task"]["status"], "ready");
    let answer_msg = detail_answered["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| {
            m["role"] == "human"
                && m["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("The operator chose: Track in git.")
        })
        .expect("human answer message");
    assert!(answer_msg["deliveredAt"].is_null());

    // A late SessionExit arriving after the operator already answered must not clobber ready.
    let late_exit = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: session_id.to_string(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        now_ms() + 2_000,
    );
    assert_eq!(late_exit, TurnOutcome::Updated);
    let detail_final = rpc_ok(
        &client,
        port,
        &dtok,
        "task.get",
        Some(json!({ "id": task_id })),
    )
    .await;
    assert_eq!(detail_final["task"]["status"], "ready");

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_mcp_question_ask_sets_deadline_waits_and_resumes_running_on_answer() {
    let tmp = TempDir::new("live-mcp");
    let proj_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&proj_dir).expect("create proj dir");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let dtok = daemon.token.clone();

    let proj = rpc_ok(
        &client,
        port,
        &dtok,
        "project.add",
        Some(json!({ "root": proj_dir.to_string_lossy(), "name": "mcp-demo" })),
    )
    .await;
    let project_id = proj["id"].as_str().unwrap().to_string();
    let worker = rpc_ok(
        &client,
        port,
        &dtok,
        "worker.create",
        Some(json!({
            "adapterId": "claude-code",
            "label": "Claude"
        })),
    )
    .await;
    let worker_id = worker["id"].as_str().unwrap().to_string();
    let task = rpc_ok(
        &client,
        port,
        &dtok,
        "task.create",
        Some(json!({
            "title": "Add auth",
            "projectId": project_id,
        })),
    )
    .await;
    let task_id = task["id"].as_str().unwrap().to_string();
    let session_id = "sess-mcp-live";
    let run_id = seed_running_run(&daemon, &project_id, &task_id, &worker_id, session_id);

    let mut events = daemon.rpc_state.events_tx.subscribe();
    let ask_client = client.clone();
    let ask_tok = dtok.clone();
    let ask_handle = tokio::spawn(async move {
        rpc_ok(
            &ask_client,
            port,
            &ask_tok,
            "question.ask",
            Some(json!({
                "sessionId": session_id,
                "origin": "ask_human",
                "kind": "choice",
                "header": "Auth",
                "question": "Which auth?",
                "options": [
                    { "label": "OAuth" },
                    { "label": "Cookies" }
                ],
                "waitTimeoutMs": 5_000,
            })),
        )
        .await
    });

    // The question row is visible before the task state and live waiter are ready.
    let opened = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let message = events.recv().await.expect("daemon event");
            let event: Value = serde_json::from_str(&message).expect("event JSON");
            if event["type"] == "question.opened" && event["question"]["taskId"] == task_id {
                break event;
            }
        }
    })
    .await
    .expect("live MCP question opened");
    let q_id = opened["question"]["id"].as_str().expect("question ID");
    let qs = rpc_ok(
        &client,
        port,
        &dtok,
        "question.forTask",
        Some(json!({ "taskId": task_id })),
    )
    .await;
    let q = qs
        .as_array()
        .and_then(|questions| questions.iter().find(|q| q["id"] == q_id))
        .expect("live MCP question linked to task");
    assert_eq!(q["taskId"], task_id);
    assert_eq!(q["runId"], run_id);
    assert_eq!(q["projectId"], project_id);
    assert!(
        q["deadlineAt"].is_i64(),
        "expected non-null deadlineAt: {q}"
    );
    assert!(q["parkedAt"].is_null());

    // Task is awaiting_human while run stays open.
    let detail_wait = rpc_ok(
        &client,
        port,
        &dtok,
        "task.get",
        Some(json!({ "id": task_id })),
    )
    .await;
    assert_eq!(detail_wait["task"]["status"], "awaiting_human");
    let run_ended: Option<i64> = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select ended_at from runs where id = ?",
                (&run_id,),
                |r| r.get(0),
            )?)
        })
        .expect("read run");
    assert!(run_ended.is_none());

    // Answer live question -> waiter wakes, answer message delivered, task returns to running.
    rpc_ok(
        &client,
        port,
        &dtok,
        "question.answer",
        Some(json!({
            "id": q_id,
            "optionIds": ["opt2"],
            "text": "Keep it simple",
        })),
    )
    .await;

    let resolution = ask_handle.await.expect("join ask");
    assert_eq!(resolution["status"], "answered");
    let reply = resolution["reply"].as_str().unwrap();
    assert!(reply.contains("Cookies"), "reply={reply}");
    assert!(reply.contains("Keep it simple"), "reply={reply}");

    let detail_resumed = rpc_ok(
        &client,
        port,
        &dtok,
        "task.get",
        Some(json!({ "id": task_id })),
    )
    .await;
    assert_eq!(detail_resumed["task"]["status"], "running");
    let answer_msg = detail_resumed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| {
            m["role"] == "human"
                && m["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("The operator chose: Cookies.")
        })
        .expect("delivered human answer message");
    assert!(answer_msg["deliveredAt"].is_i64());

    daemon.shutdown().await;
}

#[tokio::test]
async fn startup_sweep_relinks_orphaned_t1680_question_and_voids_dangling_rows() {
    let tmp = TempDir::new("sweep");
    let proj_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&proj_dir).expect("create proj dir");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let dtok = daemon.token.clone();
    let now = now_ms();

    let proj = rpc_ok(
        &client,
        port,
        &dtok,
        "project.add",
        Some(json!({ "root": proj_dir.to_string_lossy(), "name": "sweep-demo" })),
    )
    .await;
    let project_id = proj["id"].as_str().unwrap().to_string();
    let worker = rpc_ok(
        &client,
        port,
        &dtok,
        "worker.create",
        Some(json!({
            "adapterId": "antigravity-cli",
            "label": "Antigravity"
        })),
    )
    .await;
    let worker_id = worker["id"].as_str().unwrap().to_string();
    let task_open = rpc_ok(
        &client,
        port,
        &dtok,
        "task.create",
        Some(json!({ "title": "Orphaned task", "projectId": project_id })),
    )
    .await;
    let task_open_id = task_open["id"].as_str().unwrap().to_string();
    let run_open_id = seed_running_run(&daemon, &project_id, &task_open_id, &worker_id, "sess-orphan");

    let task_done = rpc_ok(
        &client,
        port,
        &dtok,
        "task.create",
        Some(json!({ "title": "Completed task", "projectId": project_id })),
    )
    .await;
    let task_done_id = task_done["id"].as_str().unwrap().to_string();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update tasks set status = 'completed' where id = ?",
                (&task_done_id,),
            )?;
            Ok(())
        })
        .unwrap();

    // 1. Exact t1680 orphan shape: task_id/run_id/project_id NULL, session_id matches a run.
    let q_orphan = create_question_with_timing(
        &daemon.db,
        NewQuestionInput {
            id: Some("q_orphan".to_string()),
            session_id: "sess-orphan".to_string(),
            run_id: None,
            task_id: None,
            project_id: None,
            origin: "ask_human".to_string(),
            kind: "choice".to_string(),
            question: "Should I track deploy-local.ps1?".to_string(),
            header: None,
            options_json: None,
            wait_ms: None,
            action_json: None,
        },
        None,
        None,
        now,
    )
    .unwrap();

    // 2. Open question on a completed task -> must be voided.
    create_question_with_timing(
        &daemon.db,
        NewQuestionInput {
            id: Some("q_done".to_string()),
            session_id: "sess-done".to_string(),
            run_id: None,
            task_id: Some(task_done_id),
            project_id: Some(project_id),
            origin: "ask_human".to_string(),
            kind: "text".to_string(),
            question: "Stale question".to_string(),
            header: None,
            options_json: None,
            wait_ms: None,
            action_json: None,
        },
        None,
        None,
        now,
    )
    .unwrap();

    // 3. Parked question with no matching run/task -> must be voided.
    create_question_with_timing(
        &daemon.db,
        NewQuestionInput {
            id: Some("q_taskless".to_string()),
            session_id: "sess-missing".to_string(),
            run_id: None,
            task_id: None,
            project_id: None,
            origin: "ask_human".to_string(),
            kind: "text".to_string(),
            question: "Ghost question".to_string(),
            header: None,
            options_json: None,
            wait_ms: None,
            action_json: None,
        },
        None,
        Some(now),
        now,
    )
    .unwrap();

    let (relinked, voided) = sweep_settled_task_questions(&daemon.db, now + 5_000).unwrap();
    assert_eq!(relinked, 1);
    assert_eq!(voided, 2);

    let open = open_questions(&daemon.db, None).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].id, q_orphan.id);
    assert_eq!(open[0].task_id.as_deref(), Some(task_open_id.as_str()));
    assert_eq!(open[0].run_id.as_deref(), Some(run_open_id.as_str()));
    assert!(open[0].parked_at.is_some());

    let healed_task = daemon.db.get_task(&task_open_id).unwrap().unwrap();
    assert_eq!(healed_task.status, "awaiting_human");

    daemon.shutdown().await;
}
