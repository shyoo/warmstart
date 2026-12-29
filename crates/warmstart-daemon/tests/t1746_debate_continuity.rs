//! Integration tests for t1746 (fixing t1738 stall panic and t1739 terminal completion):
//! 1. UTF-8 multi-byte boundary safety & non-arbitrating prose preservation for debate seats.
//! 2. Codex `Once` stream `**TASK COMPLETE:**` completes seat and unblocks debate organizer.
//! 3. `Once` stream `muse-code` (`mcp: false`) & `openai-compatible` (`mcp: true`) handle
//!    markdown `TASK COMPLETE:` and `NEEDS DECISION:` on `SessionExit`.
//! 4. False-positive guards ignore contract lines inside code fences or mid-document prose,
//!    while `claude-code` (`Conversation`, `mcp: true`) accepts end-of-reply `**TASK COMPLETE:**`.
//! 5. Delta-framed `peephole.closing_reply` fallback is read before `consume_run_activity_json`.
//! 6. `apply_debate_continue` strips trailing `**TASK COMPLETE:**` from Round 1 peer positions
//!    and appends a completion reminder to Round 2+ briefs.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::debate::{apply_debate_continue, DebateBriefInput};
use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnOutcome, TurnTracker};
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::{NewProject, NewRun, NewSession, NewWorker};
use warmstart_protocol::TaskStatus;
use warmstart_runner::{OutputFraming, RunnerEvent};
use warmstart_workflow::lifecycle::{append_task_message, set_status, StatusExtra};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let dir = warmstart_os::canonical_path(base.join(format!("t1746-{tag}-{short_id}")));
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
        version: "0.3.18-t1746".to_string(),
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
    assert_eq!(val["ok"], true, "rpc {method} error: {val}");
    val["result"].clone()
}

fn seed_worker(
    daemon: &RunningDaemon,
    tmp: &TempDir,
    label: &str,
    adapter_id: &str,
    default_model: &str,
) -> warmstart_db::Worker {
    let now = now_ms();
    let mut w = daemon
        .db
        .insert_worker(&NewWorker {
            id: format!("w-{}", Uuid::new_v4().simple()),
            adapter_id: adapter_id.to_string(),
            label: label.to_string(),
            isolation_root: tmp.0.join(format!("iso-{label}")).to_string_lossy().into_owned(),
            created_at: now,
        })
        .expect("insert worker");
    // This fixture injects runner events. Keep the scheduler from launching host CLIs.
    w.enabled = false;
    w.max_concurrent = 2;
    w.default_model = Some(default_model.to_string());
    w.default_effort = Some("high".to_string());
    w.identity_json = Some(json!({ "loggedIn": true, "setupComplete": true }).to_string());
    daemon.db.update_worker(&w).expect("update worker");
    w
}

fn seed_running_run(
    daemon: &RunningDaemon,
    project_id: &str,
    task_id: &str,
    worker: &warmstart_db::Worker,
    session_id: &str,
    cwd: &Path,
) -> String {
    let now = now_ms();
    set_status(
        &daemon.db,
        task_id,
        TaskStatus::Running,
        StatusExtra {
            assignee: Some(Some(worker.id.clone())),
            ..Default::default()
        },
        now,
    )
    .expect("set running");
    daemon
        .db
        .insert_session(&NewSession {
            id: session_id.to_string(),
            worker_id: worker.id.clone(),
            adapter_id: worker.adapter_id.clone(),
            transport: "stream".to_string(),
            cwd: cwd.to_string_lossy().into_owned(),
            state: "live".to_string(),
            started_at: now,
            project_id: Some(project_id.to_string()),
            model: worker.default_model.clone(),
            effort: worker.default_effort.clone(),
        })
        .expect("insert session");
    let run_id = format!("run-{}", Uuid::new_v4().simple());
    daemon
        .db
        .insert_run(&NewRun {
            id: run_id.clone(),
            task_id: Some(task_id.to_string()),
            project_id: Some(project_id.to_string()),
            session_id: Some(session_id.to_string()),
            worker_id: worker.id.clone(),
            started_at: now,
            adapter_id: Some(worker.adapter_id.clone()),
            model: worker.default_model.clone(),
        })
        .expect("insert run");
    run_id
}

fn task_id_by_seq(daemon: &RunningDaemon, seq: i64) -> String {
    daemon
        .db
        .read(|conn| {
            Ok(conn.query_row("select id from tasks where seq = ?", (seq,), |r| r.get(0))?)
        })
        .expect("task_id_by_seq")
}

fn agent_messages(daemon: &RunningDaemon, task_id: &str) -> Vec<(String, Option<String>)> {
    daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text, event from task_messages where task_id = ? and role = 'agent' order by id asc",
            )?;
            let mut rows = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get(0)?, r.get(1)?));
            }
            Ok(out)
        })
        .expect("agent_messages")
}

#[tokio::test]
async fn t1738_multibyte_utf8_seat_reply_never_panics_and_preserves_full_prose() {
    let tmp = TempDir::new("utf8");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "loomfs-utf8".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .unwrap();
    let w_agy = seed_worker(&daemon, &tmp, "Agy", "antigravity-cli", "gemini-4-neon");
    let w_codex = seed_worker(&daemon, &tmp, "Codex", "openai-compatible", "gpt-6.3-astra");

    let created = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "projectId": project.id,
            "title": "UTF-8 seat regression",
            "rounds": 3,
            "exchange": "full",
            "seats": [
                { "workerId": w_agy.id },
                { "workerId": w_codex.id },
            ]
        })),
    )
    .await;
    let s1 = task_id_by_seq(&daemon, created["seatSeqs"][0].as_i64().unwrap());
    let run1 = seed_running_run(&daemon, &project.id, &s1, &w_agy, "sess-t1738-utf8", &repo);

    // Contains the exact lines that panicked debate.rs on byte offsets 4, 6, and 22,
    // plus Agreed/Dissent/Confidence/Unresolved headings that must NOT be stripped from a seat reply.
    let reply = "\
# Debate Seat 1/2 — Round 2 Rebuttal

| 1–4. Logical, CAS payload (+ compaction), Scratch/staging,
Windows (sole Phase 1–4 backend):** **Apache-2.0 dynamic-FFI shim**
| **4–5** | Monotonic-token `core.fsmonitor`, Warmstart IPC

Agreed: Adopt compressed immutable packs after benchmarking.
Dissent: Seat 2 wants strict Phase 1 minimality.
Confidence: High — verified against local git/jj.
Unresolved: WinFsp mount-point canonicalization latency.";

    let mut turns = TurnTracker::new();
    let outcome = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-t1738-utf8".to_string(),
            event: json!({ "kind": "result", "text": reply }),
        },
        now + 10,
    );
    assert_eq!(
        outcome,
        TurnOutcome::Parked {
            task_id: s1.clone(),
            status: "awaiting_human".to_string(),
        }
    );
    let run = daemon.db.get_run(&run1).unwrap().unwrap();
    assert_eq!(run.outcome.as_deref(), Some("ended"));
    assert!(run.ended_at.is_some());

    let msgs = agent_messages(&daemon, &s1);
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].1, None);
    assert!(msgs[0].0.contains("Windows (sole Phase 1–4 backend)"));
    assert!(msgs[0].0.contains("Agreed: Adopt compressed immutable packs"));
    assert!(msgs[0].0.contains("Dissent: Seat 2 wants strict Phase 1 minimality."));
    assert!(msgs[0].0.contains("Confidence: High — verified against local git/jj."));
    assert!(msgs[0].0.contains("Unresolved: WinFsp mount-point canonicalization latency."));

    daemon.shutdown().await;
}

#[tokio::test]
async fn t1739_codex_once_stream_bold_task_complete_settles_seat_and_unblocks_debate() {
    let tmp = TempDir::new("codex-complete");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "loomfs-codex".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .unwrap();
    let w_agy = seed_worker(&daemon, &tmp, "Agy", "antigravity-cli", "gemini-4-neon");
    let w_codex = seed_worker(&daemon, &tmp, "Codex", "openai-compatible", "gpt-6.3-astra");

    let created = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "projectId": project.id,
            "title": "Codex bold TASK COMPLETE regression",
            "rounds": 3,
            "exchange": "full",
            "seats": [
                { "workerId": w_agy.id },
                { "workerId": w_codex.id },
            ]
        })),
    )
    .await;
    let parent_id = created["task"]["id"].as_str().unwrap().to_string();
    let s1 = task_id_by_seq(&daemon, created["seatSeqs"][0].as_i64().unwrap());
    let s2 = task_id_by_seq(&daemon, created["seatSeqs"][1].as_i64().unwrap());

    // Complete seat 1 via conversation stream TASK COMPLETE.
    let _run1 = seed_running_run(&daemon, &project.id, &s1, &w_agy, "sess-s1-done", &repo);
    let mut turns = TurnTracker::new();
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-s1-done".to_string(),
            event: json!({
                "kind": "result",
                "text": "Seat 1 full critique.\n\nTASK COMPLETE: Seat 1 done."
            }),
        },
        now + 5,
    );
    assert_eq!(daemon.db.get_task(&s1).unwrap().unwrap().status, "completed");
    assert_eq!(daemon.db.get_task(&parent_id).unwrap().unwrap().status, "blocked");

    // Seat 2 (openai-compatible, Once, mcp: true) emits bold **TASK COMPLETE:** then exits 0.
    let run2 = seed_running_run(&daemon, &project.id, &s2, &w_codex, "sess-s2-codex", &repo);
    let full_reply = "# LoomFS Round 2\n\nDetailed engineering response.\n\n**TASK COMPLETE:** Round 2 critique delivered. No files edited.";
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-s2-codex".to_string(),
            event: json!({ "kind": "assistant_text", "text": full_reply }),
        },
        now + 10,
    );
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-s2-codex".to_string(),
            event: json!({ "kind": "result", "text": full_reply }),
        },
        now + 11,
    );
    let exit_out = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: "sess-s2-codex".to_string(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 12,
    );
    assert_eq!(exit_out, TurnOutcome::Updated);

    let s2_task = daemon.db.get_task(&s2).unwrap().unwrap();
    assert_eq!(s2_task.status, "completed");
    let r2 = daemon.db.get_run(&run2).unwrap().unwrap();
    assert_eq!(r2.outcome.as_deref(), Some("completed"));
    assert_eq!(
        r2.note.as_deref(),
        Some("Round 2 critique delivered. No files edited.")
    );

    let s2_msgs = agent_messages(&daemon, &s2);
    assert_eq!(s2_msgs.len(), 2);
    assert_eq!(s2_msgs[0].1, None);
    assert_eq!(s2_msgs[0].0, "# LoomFS Round 2\n\nDetailed engineering response.");
    assert!(!s2_msgs[0].0.contains("TASK COMPLETE"));
    assert_eq!(s2_msgs[1].1.as_deref(), Some("task_complete"));
    assert_eq!(s2_msgs[1].0, "Round 2 critique delivered. No files edited.");

    // Parent debate organizer must now be admitted from blocked -> ready!
    assert_eq!(daemon.db.get_task(&parent_id).unwrap().unwrap().status, "ready");

    daemon.shutdown().await;
}

#[tokio::test]
async fn once_stream_muse_and_codex_handle_complete_and_needs_decision() {
    let tmp = TempDir::new("once-contracts");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "once-proj".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .unwrap();
    let w_muse = seed_worker(&daemon, &tmp, "Muse", "muse-code", "muse-spark-1.3");
    let w_codex = seed_worker(&daemon, &tmp, "Codex", "openai-compatible", "gpt-6.3-astra");

    // 1. muse-code completes on SessionExit with TASK COMPLETE:
    let t_muse_done = rpc_ok(
        &daemon,
        "task.create",
        Some(json!({ "projectId": project.id, "title": "Muse complete" })),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r_muse_done = seed_running_run(&daemon, &project.id, &t_muse_done, &w_muse, "sess-muse-done", &repo);
    let mut turns = TurnTracker::new();
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-muse-done".to_string(),
            event: json!({ "kind": "result", "text": "Muse analysis.\nTASK COMPLETE: Muse summary" }),
        },
        now + 10,
    );
    let out = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: "sess-muse-done".to_string(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 11,
    );
    assert_eq!(out, TurnOutcome::Updated);
    assert_eq!(daemon.db.get_task(&t_muse_done).unwrap().unwrap().status, "completed");
    assert_eq!(daemon.db.get_run(&r_muse_done).unwrap().unwrap().outcome.as_deref(), Some("completed"));

    // 2. muse-code NEEDS DECISION creates parked question and sets run outcome = blocked.
    let t_muse_q = rpc_ok(
        &daemon,
        "task.create",
        Some(json!({ "projectId": project.id, "title": "Muse decision" })),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r_muse_q = seed_running_run(&daemon, &project.id, &t_muse_q, &w_muse, "sess-muse-q", &repo);
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-muse-q".to_string(),
            event: json!({
                "kind": "result",
                "text": "Found two options.\n**NEEDS DECISION:** Which choice?\n- A — fast\n- B — safe"
            }),
        },
        now + 20,
    );
    let out_q = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: "sess-muse-q".to_string(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 21,
    );
    assert_eq!(
        out_q,
        TurnOutcome::Parked {
            task_id: t_muse_q.clone(),
            status: "awaiting_human".to_string(),
        }
    );
    assert_eq!(daemon.db.get_run(&r_muse_q).unwrap().unwrap().outcome.as_deref(), Some("blocked"));
    let qs_muse = rpc_ok(&daemon, "question.list", Some(json!({ "taskId": t_muse_q }))).await;
    assert_eq!(qs_muse.as_array().unwrap().len(), 1);
    assert_eq!(qs_muse[0]["question"], "Which choice?");

    // 3. openai-compatible (mcp: true) NEEDS DECISION creates parked question and sets run outcome = blocked.
    let t_codex_q = rpc_ok(
        &daemon,
        "task.create",
        Some(json!({ "projectId": project.id, "title": "Codex decision" })),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r_codex_q = seed_running_run(&daemon, &project.id, &t_codex_q, &w_codex, "sess-codex-q", &repo);
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-codex-q".to_string(),
            event: json!({
                "kind": "result",
                "text": "Blocked on design.\n**NEEDS DECISION:** Which storage engine?\n- WAL — append-only\n- redb — CoW B-tree"
            }),
        },
        now + 30,
    );
    let out_cq = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: "sess-codex-q".to_string(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 31,
    );
    assert_eq!(
        out_cq,
        TurnOutcome::Parked {
            task_id: t_codex_q.clone(),
            status: "awaiting_human".to_string(),
        }
    );
    assert_eq!(daemon.db.get_run(&r_codex_q).unwrap().unwrap().outcome.as_deref(), Some("blocked"));
    let qs_codex = rpc_ok(&daemon, "question.list", Some(json!({ "taskId": t_codex_q }))).await;
    assert_eq!(qs_codex.as_array().unwrap().len(), 1);
    assert_eq!(qs_codex[0]["question"], "Which storage engine?");

    daemon.shutdown().await;
}

#[tokio::test]
async fn false_positive_guards_and_claude_conversation_contract() {
    let tmp = TempDir::new("guards");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "guards-proj".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .unwrap();
    let w_codex = seed_worker(&daemon, &tmp, "Codex", "openai-compatible", "gpt-6.3-astra");
    let w_claude = seed_worker(&daemon, &tmp, "Claude", "claude-code", "claude-sonnet-4-6");
    let w_agy = seed_worker(&daemon, &tmp, "Agy", "antigravity-cli", "gemini-4-neon");
    let mut turns = TurnTracker::new();

    // 1. TASK COMPLETE inside a fenced code block must NOT complete.
    let t_fence = rpc_ok(
        &daemon,
        "task.create",
        Some(json!({ "projectId": project.id, "title": "Fence guard" })),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let _r_fence = seed_running_run(&daemon, &project.id, &t_fence, &w_codex, "sess-fence", &repo);
    let fenced = "Example output:\n```text\nTASK COMPLETE: example\n```";
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-fence".to_string(),
            event: json!({ "kind": "result", "text": fenced }),
        },
        now + 10,
    );
    let out_f = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: "sess-fence".to_string(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 11,
    );
    assert_eq!(
        out_f,
        TurnOutcome::Parked {
            task_id: t_fence.clone(),
            status: "awaiting_human".to_string(),
        }
    );
    assert_ne!(daemon.db.get_task(&t_fence).unwrap().unwrap().status, "completed");

    // 2. Mid-document **TASK COMPLETE:** followed by another section must NOT complete.
    let t_mid = rpc_ok(
        &daemon,
        "task.create",
        Some(json!({ "projectId": project.id, "title": "Mid-doc guard" })),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let _r_mid = seed_running_run(&daemon, &project.id, &t_mid, &w_agy, "sess-mid", &repo);
    let mid_doc = "- **TASK COMPLETE:** is mentioned mid-report\n\n## Next steps\nMore work needed.";
    let out_m = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-mid".to_string(),
            event: json!({ "kind": "result", "text": mid_doc }),
        },
        now + 20,
    );
    assert_eq!(
        out_m,
        TurnOutcome::Parked {
            task_id: t_mid.clone(),
            status: "awaiting_human".to_string(),
        }
    );

    // 3. claude-code (Conversation, mcp: true) ending with **TASK COMPLETE:** completes cleanly.
    let t_claude_ok = rpc_ok(
        &daemon,
        "task.create",
        Some(json!({ "projectId": project.id, "title": "Claude contract ok" })),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let _r_cok = seed_running_run(&daemon, &project.id, &t_claude_ok, &w_claude, "sess-c-ok", &repo);
    let out_cok = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-c-ok".to_string(),
            event: json!({ "kind": "result", "text": "All checks green.\n\n**TASK COMPLETE:** Verified." }),
        },
        now + 30,
    );
    assert_eq!(out_cok, TurnOutcome::Updated);
    assert_eq!(daemon.db.get_task(&t_claude_ok).unwrap().unwrap().status, "completed");

    // 4. claude-code plain prose without TASK COMPLETE parks awaiting_human.
    let t_claude_plain = rpc_ok(
        &daemon,
        "task.create",
        Some(json!({ "projectId": project.id, "title": "Claude plain" })),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let _r_cp = seed_running_run(&daemon, &project.id, &t_claude_plain, &w_claude, "sess-c-plain", &repo);
    let out_cp = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-c-plain".to_string(),
            event: json!({ "kind": "result", "text": "Still reviewing edge cases." }),
        },
        now + 40,
    );
    assert_eq!(
        out_cp,
        TurnOutcome::Parked {
            task_id: t_claude_plain.clone(),
            status: "awaiting_human".to_string(),
        }
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn delta_peephole_closing_reply_survives_session_exit_before_activity_consume() {
    let tmp = TempDir::new("delta-exit");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "delta-proj".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .unwrap();
    let w_agy = seed_worker(&daemon, &tmp, "Agy", "antigravity-cli", "gemini-4-neon");
    let tid = rpc_ok(
        &daemon,
        "task.create",
        Some(json!({ "projectId": project.id, "title": "Delta fallback" })),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let run_id = seed_running_run(&daemon, &project.id, &tid, &w_agy, "sess-delta-exit", &repo);

    for chunk in ["First paragraph. ", "Second ", "paragraph complete."] {
        daemon.rpc_state.sessions.peephole.note_reply_text(&run_id, chunk, OutputFraming::Delta);
    }

    let mut turns = TurnTracker::new();
    let out = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: "sess-delta-exit".to_string(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 10,
    );
    assert_eq!(
        out,
        TurnOutcome::Parked {
            task_id: tid.clone(),
            status: "awaiting_human".to_string(),
        }
    );
    let msgs = agent_messages(&daemon, &tid);
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].0, "First paragraph. Second paragraph complete.");

    daemon.shutdown().await;
}

#[tokio::test]
async fn apply_debate_continue_strips_task_complete_trailer_and_adds_reminder() {
    let tmp = TempDir::new("brief-hygiene");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "hygiene-proj".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .unwrap();
    let w_agy = seed_worker(&daemon, &tmp, "Agy", "antigravity-cli", "gemini-4-neon");
    let w_codex = seed_worker(&daemon, &tmp, "Codex", "openai-compatible", "gpt-6.3-astra");

    let created = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "projectId": project.id,
            "title": "Round 2 brief hygiene",
            "rounds": 3,
            "exchange": "full",
            "seats": [
                { "workerId": w_agy.id },
                { "workerId": w_codex.id },
            ]
        })),
    )
    .await;
    let parent_id = created["task"]["id"].as_str().unwrap().to_string();
    let s1 = task_id_by_seq(&daemon, created["seatSeqs"][0].as_i64().unwrap());
    let s2 = task_id_by_seq(&daemon, created["seatSeqs"][1].as_i64().unwrap());

    append_task_message(&daemon.db, &s1, "agent", "Seat 1 round 1 critique.", None, None, None, now + 1).unwrap();
    append_task_message(
        &daemon.db,
        &s2,
        "agent",
        "Seat 2 round 1 critique.\n\n**TASK COMPLETE:** Leftover trailer.",
        None,
        None,
        None,
        now + 2,
    )
    .unwrap();
    set_status(&daemon.db, &s1, TaskStatus::Completed, StatusExtra::default(), now + 3).unwrap();
    set_status(&daemon.db, &s2, TaskStatus::Completed, StatusExtra::default(), now + 4).unwrap();

    let org_run = seed_running_run(&daemon, &project.id, &parent_id, &w_agy, "sess-org-r1", &repo);
    let res = apply_debate_continue(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        "sess-org-r1",
        &org_run,
        &parent_id,
        &[
            DebateBriefInput { seat: Some(1), task_id: None, seq: None, text: "Check durability.".to_string() },
            DebateBriefInput { seat: Some(2), task_id: None, seq: None, text: "Check latency.".to_string() },
        ],
        now + 10,
    )
    .unwrap();
    assert_eq!(res["ok"], true);

    let s1_brief: String = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select text from task_messages where task_id = ? and event = 'debate_brief' order by id desc limit 1",
                (&s1,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(s1_brief.contains("Seat 2 round 1 critique."));
    assert!(!s1_brief.contains("Leftover trailer."));
    assert!(s1_brief.contains("standalone `TASK COMPLETE: <one-line summary>` line"));

    daemon.shutdown().await;
}
