//! Integration tests for t1744 (fixing t1737 debate arbitration):
//! 1. Capability-aware prompt generation (`mcp`, `agent_cli`, neither) for arbitration, verdict,
//!    and ordinary tasks, plus `build_epoch_cold_start_prompt_for_caps`.
//! 2. Warm-resume prompts preserve `## Debate Arbitration` and `## Debate Verdict`.
//! 3. Seat position extraction picks the substantive critique per round (t1738 / t1739 shapes,
//!    critique inside `task_complete`, and shorter Round 2 after longer Round 1) across prompt
//!    assembly, `agent.debateRound` (`exchange: "full"`), and `task.debateState`.
//! 4. End-to-end `/agent` HTTP calls to `agent.debateRound` enforce non-empty `dissent`, close
//!    the organizer's run as `blocked`, and let `result` + `SessionExit` close cleanly without
//!    clobbering `blocked` -> `awaiting_human`.
//! 5. Non-MCP terminal fallback (`DEBATE ROUND CONTINUE:` / `DEBATE ROUND CONVERGED:`) works
//!    for both conversation-stream (`antigravity-cli`) and once-stream (`muse-code`) adapters.
//! 6. `task.debate` grants the standard root mandate (`spawn_tasks`, `maxChildren >= 5`), and
//!    the `discuss` verdict transitions cleanly with or without follow-up text.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::epoch::build_epoch_cold_start_prompt_for_caps;
use warmstart_daemon::runtime::prompt_dispatch::{build_task_prompt_for_caps, PromptToolCaps};
use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnOutcome, TurnTracker};
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::{NewProject, NewRun, NewSession, NewTaskEpoch, NewWorker};
use warmstart_protocol::TaskStatus;
use warmstart_runner::RunnerEvent;
use warmstart_workflow::lifecycle::{append_task_message, set_status, StatusExtra};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let dir = warmstart_os::canonical_path(base.join(format!("t1744-{tag}-{short_id}")));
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
        version: "0.3.18-t1744".to_string(),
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
    let run_id = format!("run-{}", Uuid::new_v4().simple());
    daemon
        .db
        .insert_session(&NewSession {
            id: session_id.to_string(),
            worker_id: worker.id.clone(),
            adapter_id: worker.adapter_id.clone(),
            transport: "stream".to_string(),
            state: "live".to_string(),
            project_id: Some(project_id.to_string()),
            cwd: cwd.to_string_lossy().into_owned(),
            started_at: now,
            model: worker.default_model.clone(),
            effort: worker.default_effort.clone(),
        })
        .expect("insert session");
    daemon
        .db
        .insert_run(&NewRun {
            id: run_id.clone(),
            worker_id: worker.id.clone(),
            task_id: Some(task_id.to_string()),
            project_id: Some(project_id.to_string()),
            session_id: Some(session_id.to_string()),
            adapter_id: Some(worker.adapter_id.clone()),
            model: worker.default_model.clone(),
            started_at: now,
        })
        .expect("insert run");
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
    run_id
}

fn task_id_by_seq(daemon: &RunningDaemon, seq: i64) -> String {
    daemon
        .db
        .read(|conn| {
            Ok(conn.query_row("select id from tasks where seq = ?", (seq,), |r| r.get(0))?)
        })
        .expect("task id by seq")
}

#[tokio::test]
async fn prompt_capability_matrix_and_warm_resume_preserve_debate_sections() {
    let tmp = TempDir::new("caps");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "caps-proj".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .unwrap();
    let w1 = seed_worker(&daemon, &tmp, "Agy", "antigravity-cli", "gemini-4-hydrogen");
    let w2 = seed_worker(&daemon, &tmp, "Codex", "openai-compatible", "gpt-6.3-astra");

    let created = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "projectId": project.id,
            "title": "Overlay FS architecture critique",
            "rounds": 3,
            "exchange": "full",
            "seats": [
                { "workerId": w1.id, "model": "gemini-4-hydrogen", "effort": "xhigh" },
                { "workerId": w2.id, "model": "gpt-6.3-astra", "effort": "medium" },
            ]
        })),
    )
    .await;
    let parent_id = created["task"]["id"].as_str().unwrap().to_string();
    let s1_id = task_id_by_seq(&daemon, created["seatSeqs"][0].as_i64().unwrap());
    let s2_id = task_id_by_seq(&daemon, created["seatSeqs"][1].as_i64().unwrap());

    append_task_message(
        &daemon.db,
        &s1_id,
        "agent",
        "Seat 1 full critique with WinFsp PagingIo analysis.",
        None,
        None,
        None,
        now + 1,
    )
    .unwrap();
    append_task_message(
        &daemon.db,
        &s2_id,
        "agent",
        "Seat 2 full critique recommending WAL + bounded RAM tier.",
        None,
        None,
        None,
        now + 2,
    )
    .unwrap();
    let parent = daemon.db.get_task(&parent_id).unwrap().unwrap();

    // 1. MCP-capable organizer.
    let mcp_prompt = build_task_prompt_for_caps(
        &daemon.rpc_state,
        &parent,
        Some(&project),
        &repo,
        false,
        false,
        PromptToolCaps {
            mcp: true,
            agent_cli: false,
        },
    );
    assert!(mcp_prompt.contains("Call `debate_round` ONCE"));
    assert!(mcp_prompt.contains("Worker tools `task_read`"));
    assert!(!mcp_prompt.contains("warmstart-agent"));

    // 2. Non-MCP + agent_cli (antigravity-cli shape).
    let cli_prompt = build_task_prompt_for_caps(
        &daemon.rpc_state,
        &parent,
        Some(&project),
        &repo,
        false,
        false,
        PromptToolCaps {
            mcp: false,
            agent_cli: true,
        },
    );
    assert!(cli_prompt.contains("warmstart-agent debate_round --args-file -"));
    assert!(cli_prompt.contains("DEBATE ROUND CONTINUE:"));
    assert!(cli_prompt.contains("DEBATE ROUND CONVERGED:"));
    assert!(cli_prompt.contains("Warmstart shell CLI `warmstart-agent` mirrors worker tools"));
    assert!(!cli_prompt.contains("Worker tools `task_read`, `task_list`, `task_create`"));

    // 3. Neither MCP nor agent_cli (muse-code shape).
    let bare_prompt = build_task_prompt_for_caps(
        &daemon.rpc_state,
        &parent,
        Some(&project),
        &repo,
        false,
        false,
        PromptToolCaps {
            mcp: false,
            agent_cli: false,
        },
    );
    assert!(bare_prompt.contains("You do not have an MCP tool or `warmstart-agent`"));
    assert!(bare_prompt.contains("DEBATE ROUND CONTINUE:"));
    assert!(bare_prompt.contains("DEBATE ROUND CONVERGED:"));
    assert!(!bare_prompt.contains("warmstart-agent debate_round"));

    // 4. Regular (non-arbitrating) seat prompt under each capability combo.
    let seat1 = daemon.db.get_task(&s1_id).unwrap().unwrap();
    let seat_cli = build_task_prompt_for_caps(
        &daemon.rpc_state,
        &seat1,
        Some(&project),
        &repo,
        false,
        false,
        PromptToolCaps {
            mcp: false,
            agent_cli: true,
        },
    );
    assert!(seat_cli.contains("warmstart-agent task_complete"));
    let seat_bare = build_task_prompt_for_caps(
        &daemon.rpc_state,
        &seat1,
        Some(&project),
        &repo,
        false,
        false,
        PromptToolCaps {
            mcp: false,
            agent_cli: false,
        },
    );
    assert!(seat_bare.contains("TASK COMPLETE:"));
    assert!(!seat_bare.contains("warmstart-agent"));

    // 5. Epoch cold-start prompt respects caps.
    let mut epoch = daemon
        .db
        .insert_task_epoch(&NewTaskEpoch {
            id: "ep-test-caps".to_string(),
            task_id: seat1.id.clone(),
            epoch_num: 2,
            status: "active".to_string(),
            trigger: "manual".to_string(),
            started_at: now,
        })
        .unwrap();
    epoch.handoff_brief = Some("Carry on".to_string());
    epoch.handoff_source = Some("daemon".to_string());
    let ep_cli = build_epoch_cold_start_prompt_for_caps(
        &daemon.rpc_state,
        &seat1,
        Some(&project),
        &repo,
        false,
        &epoch,
        &["Continue".to_string()],
        &[],
        &[],
        PromptToolCaps {
            mcp: false,
            agent_cli: true,
        },
    );
    assert!(ep_cli.contains("warmstart-agent task_complete"));
    let ep_bare = build_epoch_cold_start_prompt_for_caps(
        &daemon.rpc_state,
        &seat1,
        Some(&project),
        &repo,
        false,
        &epoch,
        &["Continue".to_string()],
        &[],
        &[],
        PromptToolCaps {
            mcp: false,
            agent_cli: false,
        },
    );
    assert!(!ep_bare.contains("warmstart-agent"));
    assert!(!ep_bare.contains("call `task_complete`"));

    // 6. Warm-resume during arbitration includes full seat positions + instructions.
    let warm_arb = build_task_prompt_for_caps(
        &daemon.rpc_state,
        &parent,
        Some(&project),
        &repo,
        false,
        true,
        PromptToolCaps {
            mcp: false,
            agent_cli: true,
        },
    );
    assert!(warm_arb.contains("## Debate Arbitration"), "got: {warm_arb}");
    assert!(warm_arb.contains("WinFsp PagingIo analysis"), "got: {warm_arb}");
    assert!(warm_arb.contains("warmstart-agent debate_round"), "got: {warm_arb}");

    // 7. Warm-resume after verdict includes `## Debate Verdict` with capability wording.
    let mut parent_verdict = parent.clone();
    let mut dj: Value = serde_json::from_str(parent_verdict.debate_json.as_deref().unwrap()).unwrap();
    dj["verdict"] = json!("execute");
    parent_verdict.debate_json = Some(dj.to_string());
    let warm_verdict = build_task_prompt_for_caps(
        &daemon.rpc_state,
        &parent_verdict,
        Some(&project),
        &repo,
        false,
        true,
        PromptToolCaps {
            mcp: false,
            agent_cli: true,
        },
    );
    assert!(warm_verdict.contains("## Debate Verdict"), "got: {warm_verdict}");
    assert!(warm_verdict.contains("EXECUTE AS AGREED"), "got: {warm_verdict}");
    assert!(warm_verdict.contains("warmstart-agent task_complete"), "got: {warm_verdict}");

    daemon.shutdown().await;
}

#[tokio::test]
async fn seat_position_extraction_picks_full_critique_across_all_shapes() {
    let tmp = TempDir::new("pos");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "pos-proj".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .unwrap();
    let w1 = seed_worker(&daemon, &tmp, "W1", "antigravity-cli", "gemini-4-neon");
    let w2 = seed_worker(&daemon, &tmp, "W2", "openai-compatible", "gpt-6.3-astra");
    let w3 = seed_worker(&daemon, &tmp, "W3", "claude-code", "claude-opus-5-5");

    let created = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "projectId": project.id,
            "title": "Position extraction test",
            "rounds": 2,
            "exchange": "full",
            "seats": [
                { "workerId": w1.id },
                { "workerId": w2.id },
                { "workerId": w3.id },
            ]
        })),
    )
    .await;
    let parent_id = created["task"]["id"].as_str().unwrap().to_string();
    let s1 = task_id_by_seq(&daemon, created["seatSeqs"][0].as_i64().unwrap());
    let s2 = task_id_by_seq(&daemon, created["seatSeqs"][1].as_i64().unwrap());
    let s3 = task_id_by_seq(&daemon, created["seatSeqs"][2].as_i64().unwrap());

    // The RPC records each opening prompt. Seed the first round after those prompts.
    let now = now_ms();
    // Seat 1 (t1738 shape): huge prose first, short task_complete summary second.
    let s1_full = format!(
        "# Seat 1 Critique\n\n**Confidence:** High (measured WinFsp docs)\n\n{}",
        "WinFsp PagingIo detail. ".repeat(1_000)
    );
    append_task_message(&daemon.db, &s1, "human", "Initial prompt", None, None, None, now + 1).unwrap();
    append_task_message(&daemon.db, &s1, "agent", &s1_full, None, None, None, now + 2).unwrap();
    append_task_message(
        &daemon.db,
        &s1,
        "agent",
        "Short one-sentence completion summary.",
        None,
        Some("task_complete"),
        None,
        now + 3,
    )
    .unwrap();

    // Seat 2 (t1739 shape): short task_complete first, huge prose second.
    let s2_full = format!(
        "# Seat 2 Critique\n\nConfidence: Medium\n\n{}",
        "WAL durability detail. ".repeat(1_000)
    );
    append_task_message(
        &daemon.db,
        &s2,
        "agent",
        "Report-only review finished.",
        None,
        Some("task_complete"),
        None,
        now + 4,
    )
    .unwrap();
    append_task_message(&daemon.db, &s2, "agent", &s2_full, None, None, None, now + 5).unwrap();

    // Seat 3: tiny closing prose beside a complete critique inside task_complete.
    let s3_full = "Complete architectural analysis delivered inside task_complete summary field covering durability, caching, and cross-platform crates.";
    append_task_message(&daemon.db, &s3, "agent", "Done.", None, None, None, now + 6).unwrap();
    append_task_message(
        &daemon.db,
        &s3,
        "agent",
        s3_full,
        None,
        Some("task_complete"),
        None,
        now + 7,
    )
    .unwrap();

    // Verify arbitration prompt contains all three full critiques.
    let parent = daemon.db.get_task(&parent_id).unwrap().unwrap();
    let arb = build_task_prompt_for_caps(
        &daemon.rpc_state,
        &parent,
        Some(&project),
        &repo,
        false,
        false,
        PromptToolCaps::mcp_only(),
    );
    assert!(arb.contains("WinFsp PagingIo detail."), "s1 full critique missing");
    assert!(arb.contains("WAL durability detail."), "s2 full critique missing");
    assert!(arb.contains(s3_full), "s3 full task_complete missing");

    // Verify task.debateState reports 1 round per seat (not 2) and extracts stated confidence.
    let board = rpc_ok(&daemon, "task.debateState", Some(json!({ "id": parent_id }))).await;
    let seats_arr = board["seats"].as_array().unwrap();
    assert_eq!(seats_arr[0]["rounds"].as_array().unwrap().len(), 1);
    assert_eq!(seats_arr[1]["rounds"].as_array().unwrap().len(), 1);
    assert_eq!(seats_arr[2]["rounds"].as_array().unwrap().len(), 1);
    assert_eq!(
        seats_arr[0]["rounds"][0]["confidence"],
        "High (measured WinFsp docs)"
    );
    assert_eq!(seats_arr[1]["rounds"][0]["confidence"], "Medium");

    // Continue to Round 2 -> full exchange delivers full critiques to peers.
    let org_sess = "sess-org-pos";
    seed_running_run(&daemon, &project.id, &parent_id, &w1, org_sess, &repo);
    let cont = rpc_ok(
        &daemon,
        "agent.debateRound",
        Some(json!({
            "sessionId": org_sess,
            "continue": true,
            "briefs": [
                { "seat": 1, "text": "Address WAL" },
                { "seat": 2, "text": "Address WinFsp" },
                { "seat": 3, "text": "Compare both" },
            ]
        })),
    )
    .await;
    assert_eq!(cont["ok"], true);
    let s2_brief: String = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select text from task_messages where task_id = ? and event = 'debate_brief' order by id desc limit 1",
                (&s2,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(s2_brief.contains("WinFsp PagingIo detail."));
    assert!(s2_brief.contains(s3_full));
    assert!(s2_brief.contains("WAL durability detail."));

    // Round 2 shorter reply on Seat 1 must remain Round 2 (not replaced by Round 1 longer reply).
    let brief_at: i64 = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select max(ts) from task_messages where task_id = ? and event = 'debate_brief'",
                (&s1,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    append_task_message(
        &daemon.db,
        &s1,
        "agent",
        "Round 2 concise rebuttal: I concede on bounded RAM tier.",
        None,
        None,
        None,
        brief_at + 1,
    )
    .unwrap();
    let board2 = rpc_ok(&daemon, "task.debateState", Some(json!({ "id": parent_id }))).await;
    let s1_rounds = board2["seats"][0]["rounds"].as_array().unwrap();
    assert_eq!(s1_rounds.len(), 2);
    assert_eq!(
        s1_rounds[1]["text"],
        "Round 2 concise rebuttal: I concede on bounded RAM tier."
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn agent_http_debate_round_enforces_dissent_closes_run_and_cleans_up_on_result() {
    let tmp = TempDir::new("http");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "http-proj".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .unwrap();
    let w_org = seed_worker(&daemon, &tmp, "AgyOrg", "antigravity-cli", "gemini-4-neon");
    let w_seat = seed_worker(&daemon, &tmp, "CodexSeat", "openai-compatible", "gpt-6.3-astra");

    let created = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "projectId": project.id,
            "title": "HTTP agent debate_round",
            "rounds": 2,
            "exchange": "digest",
            "seats": [
                { "workerId": w_org.id },
                { "workerId": w_seat.id },
            ]
        })),
    )
    .await;
    let parent_id = created["task"]["id"].as_str().unwrap().to_string();
    let s1 = task_id_by_seq(&daemon, created["seatSeqs"][0].as_i64().unwrap());
    let s2 = task_id_by_seq(&daemon, created["seatSeqs"][1].as_i64().unwrap());
    set_status(&daemon.db, &s1, TaskStatus::Completed, StatusExtra::default(), now + 1).unwrap();
    set_status(&daemon.db, &s2, TaskStatus::Completed, StatusExtra::default(), now + 2).unwrap();

    // Verify task.debate granted the root mandate with spawn_tasks and maxChildren >= 5.
    let parent_row = daemon.db.get_task(&parent_id).unwrap().unwrap();
    let mandate: Value = serde_json::from_str(&parent_row.mandate_json).unwrap();
    let allowed = mandate["allowed"].as_array().unwrap();
    assert!(allowed.iter().any(|v| v == "spawn_tasks"), "mandate missing spawn_tasks: {mandate}");
    assert!(mandate["maxChildren"].as_i64().unwrap() >= 5, "mandate maxChildren too small: {mandate}");

    // Round 1 organizer session with real `/agent` bearer token.
    let sess1 = "sess-http-r1";
    let run1 = seed_running_run(&daemon, &project.id, &parent_id, &w_org, sess1, &repo);
    let tok1 = daemon.rpc_state.sessions.agent_tokens.issue_agent_token(sess1);
    let client = reqwest::Client::new();
    let agent_url = format!("http://127.0.0.1:{}/agent", daemon.port);

    // 1. Empty dissent is refused and keeps run open.
    let bad_conv: Value = client
        .post(&agent_url)
        .bearer_auth(&tok1)
        .json(&json!({
            "id": "1",
            "method": "agent.debateRound",
            "params": {
                "converged": true,
                "agreement": "Use approach X.",
                "dissent": "   ",
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bad_conv["ok"], true);
    assert_eq!(bad_conv["result"]["ok"], false);
    assert!(bad_conv["result"]["reply"].as_str().unwrap().contains("dissent cannot be empty"));
    let run1_open: Option<i64> = daemon
        .db
        .read(|conn| Ok(conn.query_row("select ended_at from runs where id = ?", (&run1,), |r| r.get(0))?))
        .unwrap();
    assert!(run1_open.is_none(), "refused call must leave run open");

    // 2. Valid continue closes run1 as blocked and blocks parent.
    let cont: Value = client
        .post(&agent_url)
        .bearer_auth(&tok1)
        .json(&json!({
            "id": "2",
            "method": "agent.debateRound",
            "params": {
                "continue": true,
                "briefs": [
                    { "seat": 1, "text": "Focus on durability." },
                    { "seat": 2, "text": "Focus on latency." },
                ]
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cont["ok"], true);
    assert_eq!(cont["result"]["ok"], true);
    assert_eq!(cont["result"]["round"], 2);
    assert_eq!(daemon.db.get_task(&parent_id).unwrap().unwrap().status, "blocked");

    // Subsequent result + SessionExit must NOT overwrite blocked -> awaiting_human.
    let mut turns = TurnTracker::new();
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sess1.to_string(),
            event: json!({ "kind": "result", "text": "Round 2 dispatched." }),
        },
        now + 10,
    );
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: sess1.to_string(),
            exit_code: Some(0),
            deliberate_close: true,
        },
        now + 11,
    );
    assert_eq!(
        daemon.db.get_task(&parent_id).unwrap().unwrap().status,
        "blocked",
        "result + exit after continue must keep parent blocked"
    );

    // 3. Round 2 converge via /agent closes run2 as blocked, opens parked 5-choice card.
    let sess2 = "sess-http-r2";
    let run2 = seed_running_run(&daemon, &project.id, &parent_id, &w_org, sess2, &repo);
    let tok2 = daemon.rpc_state.sessions.agent_tokens.issue_agent_token(sess2);
    let conv: Value = client
        .post(&agent_url)
        .bearer_auth(&tok2)
        .json(&json!({
            "id": "3",
            "method": "agent.debateRound",
            "params": {
                "converged": true,
                "agreement": "Embed bounded RAM tier with WAL persistence.",
                "dissent": "Seat 2 preferred direct OS ramfs for simplicity.",
                "confidence": "high",
                "unresolved": "Benchmark WinFsp write latency.",
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(conv["ok"], true);
    assert_eq!(conv["result"]["ok"], true);
    assert_eq!(daemon.db.get_task(&parent_id).unwrap().unwrap().status, "awaiting_human");
    let run2_outcome: Option<String> = daemon
        .db
        .read(|conn| Ok(conn.query_row("select outcome from runs where id = ?", (&run2,), |r| r.get(0))?))
        .unwrap();
    assert_eq!(run2_outcome.as_deref(), Some("blocked"));

    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sess2.to_string(),
            event: json!({ "kind": "result", "text": "Converged and waiting for operator." }),
        },
        now + 20,
    );
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: sess2.to_string(),
            exit_code: Some(0),
            deliberate_close: true,
        },
        now + 21,
    );
    assert_eq!(daemon.db.get_task(&parent_id).unwrap().unwrap().status, "awaiting_human");

    // 4. Answer with `discuss` (no follow-up text -> conversation + paused_user).
    let qid = conv["result"]["questionId"].as_str().unwrap().to_string();
    let ans = rpc_ok(
        &daemon,
        "question.answer",
        Some(json!({ "id": qid, "optionIds": ["discuss"] })),
    )
    .await;
    assert_eq!(ans["ok"], true);
    let after_discuss = daemon.db.get_task(&parent_id).unwrap().unwrap();
    assert_eq!(after_discuss.kind, "conversation");
    assert_eq!(after_discuss.status, "paused_user");

    daemon.shutdown().await;
}

#[tokio::test]
async fn non_mcp_terminal_fallback_works_for_conversation_and_once_streams() {
    let tmp = TempDir::new("term");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "term-proj".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .unwrap();
    let w_agy = seed_worker(&daemon, &tmp, "Agy", "antigravity-cli", "gemini-4-neon");
    let w_muse = seed_worker(&daemon, &tmp, "Muse", "muse-code", "muse-spark-1.3");

    let created = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "projectId": project.id,
            "title": "Terminal fallback debate",
            "rounds": 2,
            "exchange": "digest",
            "seats": [
                { "workerId": w_agy.id },
                { "workerId": w_muse.id },
            ]
        })),
    )
    .await;
    let parent_id = created["task"]["id"].as_str().unwrap().to_string();
    let s1 = task_id_by_seq(&daemon, created["seatSeqs"][0].as_i64().unwrap());
    let s2 = task_id_by_seq(&daemon, created["seatSeqs"][1].as_i64().unwrap());
    set_status(&daemon.db, &s1, TaskStatus::Completed, StatusExtra::default(), now + 1).unwrap();
    set_status(&daemon.db, &s2, TaskStatus::Completed, StatusExtra::default(), now + 2).unwrap();

    // 1. Conversation-stream mcp_less (antigravity-cli): DEBATE ROUND CONTINUE:
    let sess_cont = "sess-term-cont";
    let _run_cont = seed_running_run(&daemon, &project.id, &parent_id, &w_agy, sess_cont, &repo);
    let mut turns = TurnTracker::new();
    let cont_reply = "\
Comparing round 1 positions reveals a real disagreement on durability.

DEBATE ROUND CONTINUE:
Seat 1: Address post-Cleanup PagingIo flushes.
Seat 2: Address Windows directory mount semantics.";
    let out = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sess_cont.to_string(),
            event: json!({ "kind": "result", "text": cont_reply }),
        },
        now + 10,
    );
    assert_eq!(
        out,
        TurnOutcome::Parked {
            task_id: parent_id.clone(),
            status: "blocked".to_string(),
        }
    );
    assert_eq!(daemon.db.get_task(&parent_id).unwrap().unwrap().status, "blocked");
    assert_eq!(daemon.db.get_task(&s1).unwrap().unwrap().status, "ready");
    assert_eq!(daemon.db.get_task(&s2).unwrap().unwrap().status, "ready");
    let dj: Value = serde_json::from_str(
        daemon.db.get_task(&parent_id).unwrap().unwrap().debate_json.as_deref().unwrap(),
    )
    .unwrap();
    assert_eq!(dj["round"], 2);

    // 2. Once-stream mcp_less (muse-code): DEBATE ROUND CONVERGED: on SessionExit.
    set_status(&daemon.db, &s1, TaskStatus::Completed, StatusExtra::default(), now + 15).unwrap();
    set_status(&daemon.db, &s2, TaskStatus::Completed, StatusExtra::default(), now + 16).unwrap();
    let sess_conv = "sess-term-conv";
    let _run_conv = seed_running_run(&daemon, &project.id, &parent_id, &w_muse, sess_conv, &repo);
    let conv_reply = "\
Both rounds weighed carefully.

DEBATE ROUND CONVERGED:
Agreed: Use WinFsp with Close-boundary sealing and embedded RAM tier.
Dissent: Seat 2 noted extra complexity over a simple OS ramfs.
Confidence: High — both seats verified Windows semantics.
Unresolved: Benchmark NTFS pack compaction throughput.";
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sess_conv.to_string(),
            event: json!({ "kind": "assistant_text", "text": conv_reply }),
        },
        now + 20,
    );
    let exit_out = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: sess_conv.to_string(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 21,
    );
    assert_eq!(
        exit_out,
        TurnOutcome::Parked {
            task_id: parent_id.clone(),
            status: "awaiting_human".to_string(),
        }
    );
    let qs = rpc_ok(&daemon, "question.list", Some(json!({ "taskId": parent_id }))).await;
    assert_eq!(qs.as_array().unwrap().len(), 1);
    assert_eq!(qs[0]["origin"], "debate");

    // Answer with `discuss` + follow-up text -> conversation + ready!
    let qid = qs[0]["id"].as_str().unwrap().to_string();
    let ans = rpc_ok(
        &daemon,
        "question.answer",
        Some(json!({
            "id": qid,
            "optionIds": ["discuss"],
            "text": "Can you elaborate on the pack compaction estimate?",
        })),
    )
    .await;
    assert_eq!(ans["ok"], true);
    let after = daemon.db.get_task(&parent_id).unwrap().unwrap();
    assert_eq!(after.kind, "conversation");
    assert_eq!(after.status, "ready");

    let _ = Duration::from_secs(0);
    daemon.shutdown().await;
}
