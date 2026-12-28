//! Integration tests for t1740: debate routing, unborn-HEAD colocated `jj` workspaces,
//! actionable unborn-Git holds, `report-only` / arbitration / verdict prompts, and `agent.debateRound`
//! round-cap / seat-index / full-exchange / verdict persistence.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::prompt_dispatch::{
    build_task_prompt, claim_task_workspace, dispatch_planned_task, DispatchOptions,
};
use warmstart_daemon::runtime::RuntimeTracker;
use warmstart_daemon::scheduler_loop::run_tick_once;
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::{NewProject, NewRun, NewSession, NewWorker};
use warmstart_workflow::lifecycle::{append_task_message, create_task, set_status, StatusExtra, TaskCreateInput};
use warmstart_protocol::TaskStatus;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let dir = warmstart_os::canonical_path(base.join(format!("t1740-{tag}-{short_id}")));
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

fn run_scrubbed(program: &str, cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap_or_else(|e| panic!("failed to run {program} {args:?}: {e}"))
}

async fn start_test_daemon(tmp: &TempDir) -> RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("d")),
        port: 0,
        token: None,
        version: "0.3.18-t1740".to_string(),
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
    assert!(
        status.is_success(),
        "rpc {method} HTTP {status}: {val}"
    );
    assert_eq!(
        val["ok"], true,
        "rpc {method} returned error: {val}"
    );
    val["result"].clone()
}

fn seed_worker(
    daemon: &RunningDaemon,
    tmp: &TempDir,
    label: &str,
    default_model: &str,
) -> warmstart_db::Worker {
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
    w.enabled = true;
    w.max_concurrent = 2;
    w.default_model = Some(default_model.to_string());
    w.default_effort = Some("high".to_string());
    w.identity_json = Some(json!({ "loggedIn": true, "setupComplete": true }).to_string());
    daemon.db.update_worker(&w).expect("update worker");
    w
}

fn seed_run(daemon: &RunningDaemon, project_id: &str, task_id: &str, worker_id: &str, session_id: &str, cwd: &Path) {
    let now = now_ms();
    let _ = daemon.db.insert_session(&NewSession {
        id: session_id.to_string(),
        worker_id: worker_id.to_string(),
        adapter_id: "claude-code".to_string(),
        transport: "stream".to_string(),
        project_id: Some(project_id.to_string()),
        cwd: cwd.to_string_lossy().into_owned(),
        started_at: now,
        model: Some("claude-sonnet-4-6".to_string()),
        effort: Some("medium".to_string()),
        state: "running".to_string(),
    });
    let _ = daemon.db.insert_run(&NewRun {
        id: format!("run-{}", Uuid::new_v4().simple()),
        task_id: Some(task_id.to_string()),
        project_id: Some(project_id.to_string()),
        worker_id: worker_id.to_string(),
        adapter_id: Some("claude-code".to_string()),
        session_id: Some(session_id.to_string()),
        started_at: now,
        model: Some("claude-sonnet-4-6".to_string()),
    });
}

fn write_mock_stream_cli(dir: &Path, dump_dir: &Path) -> (PathBuf, PathBuf) {
    std::fs::create_dir_all(dump_dir).expect("create dump dir");
    let node_bin = warmstart_os::which("node").expect("node must be on PATH");
    let script = dir.join("mock-debate-cli.cjs");
    std::fs::write(
        &script,
        r#"
const fs = require('node:fs');
const path = require('node:path');
const readline = require('node:readline');
const dumpDir = process.argv[2];
const rl = readline.createInterface({ input: process.stdin });
rl.once('line', (line) => {
  const sid = process.env.WARMSTART_SESSION_ID || ('s-' + Date.now() + '-' + Math.random().toString(16).slice(2));
  const payload = {
    cwd: process.cwd(),
    sessionId: sid,
    stdinLine: line,
  };
  fs.writeFileSync(path.join(dumpDir, sid + '.json'), JSON.stringify(payload, null, 2));
  // Keep alive briefly so daemon records session/run before test closes it.
  setTimeout(() => process.exit(0), 5000);
});
"#,
    )
    .expect("write mock CLI script");
    (node_bin, script)
}

#[tokio::test]
async fn debate_on_unborn_jj_repo_routes_and_dispatches_both_seats_and_arbitrates() {
    let jj_exe = if cfg!(windows) { "jj.exe" } else { "jj" };
    if warmstart_os::which(jj_exe).is_none() {
        eprintln!("skipping live jj test: jj 0.46+ is required");
        return;
    }

    let tmp = TempDir::new("jj");
    let repo = tmp.0.join("loom");
    std::fs::create_dir_all(repo.join("transient_docs")).expect("create repo");
    let out = run_scrubbed("git", &repo, &["init"]);
    assert!(out.status.success(), "git init failed: {}", String::from_utf8_lossy(&out.stderr));
    std::fs::write(
        repo.join("transient_docs/architecture_plan.md"),
        "# LoomFS Architecture Plan\nUse content-addressed overlay chunks.\n",
    )
    .expect("write plan");

    let jj_init = run_scrubbed(jj_exe, &repo, &["--no-pager", "--color=never", "git", "init", "--colocate", "."]);
    assert!(
        jj_init.status.success(),
        "jj init failed: {}",
        String::from_utf8_lossy(&jj_init.stderr)
    );
    let jj_status = run_scrubbed(jj_exe, &repo, &["--no-pager", "--color=never", "status"]);
    assert!(jj_status.status.success());

    let head_check = run_scrubbed("git", &repo, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]);
    assert!(!head_check.status.success(), "expected unborn git HEAD");

    let daemon = start_test_daemon(&tmp).await;
    let dump_dir = tmp.0.join("dumps");
    let (node_bin, script) = write_mock_stream_cli(&tmp.0, &dump_dir);
    *daemon.rpc_state.dispatch_override.lock().unwrap() = Some(DispatchOptions {
        binary_override: Some(node_bin),
        extra_args: vec![
            script.to_string_lossy().into_owned(),
            dump_dir.to_string_lossy().into_owned(),
        ],
        is_trunk_override: None,
    });

    let now = now_ms();
    let mut project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "loomfs".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "jj".to_string(),
            created_at: now,
        })
        .expect("insert project");
    project.config_json = json!({
        "landing": { "target": "main" },
        "poolSize": 3,
        "workspaces": { "location": "managed" }
    })
    .to_string();
    daemon.db.update_project(&project).expect("update project");

    let w1 = seed_worker(&daemon, &tmp, "SeatWorkerA", "claude-opus-5-5");
    let w2 = seed_worker(&daemon, &tmp, "SeatWorkerB", "claude-sonnet-5-5");

    let created = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "projectId": project.id,
            "title": "Critique the LoomFS overlay filesystem plan",
            "rounds": 2,
            "exchange": "full",
            "seats": [
                { "workerId": w1.id, "model": "claude-opus-5-5", "effort": "high" },
                { "workerId": w2.id, "model": "claude-sonnet-5-5", "effort": "medium" },
            ]
        })),
    )
    .await;
    assert_eq!(created["ok"], true, "task.debate failed: {created}");
    let parent_id = created["task"]["id"].as_str().unwrap().to_string();
    let seat_seqs = created["seatSeqs"].as_array().unwrap();
    assert_eq!(seat_seqs.len(), 2);

    // `task.debate` nudges the background `SchedulerLoop`, so it may dispatch one or both seats
    // before our explicit tick runs. Wait for both seats to be `running` and deliver their stdin.
    let _ = run_tick_once(&daemon.rpc_state).expect("run_tick_once");

    let load_seats = || -> Vec<warmstart_db::Task> {
        seat_seqs
            .iter()
            .map(|seq| {
                let s = seq.as_i64().unwrap();
                daemon
                    .db
                    .read(|conn| {
                        let id: String = conn.query_row(
                            "select id from tasks where seq = ?",
                            (s,),
                            |r| r.get(0),
                        )?;
                        Ok(id)
                    })
                    .map(|id| daemon.db.get_task(&id).unwrap().unwrap())
                    .unwrap()
            })
            .collect()
    };

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seat_tasks = load_seats();
    while Instant::now() < deadline {
        seat_tasks = load_seats();
        let both_running = seat_tasks.iter().all(|t| t.status == "running");
        let dump_count = std::fs::read_dir(&dump_dir).unwrap().count();
        if both_running && dump_count >= 2 {
            break;
        }
        if !both_running {
            let _ = run_tick_once(&daemon.rpc_state);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let parent_after_dispatch = daemon.db.get_task(&parent_id).unwrap().unwrap();
    assert_eq!(parent_after_dispatch.status, "blocked");

    assert_eq!(
        seat_tasks[0].status, "running",
        "seat 1 did not reach running (hold_reason={:?})",
        seat_tasks[0].hold_reason
    );
    assert_eq!(
        seat_tasks[1].status, "running",
        "seat 2 did not reach running (hold_reason={:?})",
        seat_tasks[1].hold_reason
    );
    assert_eq!(seat_tasks[0].assignee.as_deref(), Some(w1.id.as_str()));
    assert_eq!(seat_tasks[1].assignee.as_deref(), Some(w2.id.as_str()));

    let mut cwds = Vec::new();
    for (idx, seat) in seat_tasks.iter().enumerate() {
        let session = daemon
            .db
            .read(|conn| {
                let id: String = conn.query_row(
                    "select session_id from runs where task_id = ? order by started_at desc limit 1",
                    (&seat.id,),
                    |r| r.get(0),
                )?;
                Ok(id)
            })
            .map(|sid| daemon.db.get_session(&sid).unwrap().unwrap())
            .unwrap();

        let cwd = PathBuf::from(&session.cwd);
        assert!(
            cwd.join("transient_docs/architecture_plan.md").exists(),
            "seat {} workspace {} missing plan file",
            idx + 1,
            cwd.display()
        );
        cwds.push(cwd.clone());

        let expected_model = if idx == 0 { "claude-opus-5-5" } else { "claude-sonnet-5-5" };
        let expected_effort = if idx == 0 { "high" } else { "medium" };
        assert_eq!(session.model.as_deref(), Some(expected_model));
        assert_eq!(session.effort.as_deref(), Some(expected_effort));

        let dumps: Vec<Value> = std::fs::read_dir(&dump_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .filter_map(|raw| serde_json::from_str::<Value>(&raw).ok())
            .collect();
        let dump = dumps
            .iter()
            .find(|d| d["cwd"].as_str().is_some_and(|c| warmstart_os::same_path(c, &cwd)))
            .unwrap_or_else(|| {
                panic!(
                    "expected stdin dump for seat {} cwd {}, found {} dumps: {:?}",
                    idx + 1,
                    cwd.display(),
                    dumps.len(),
                    dumps.iter().map(|d| &d["cwd"]).collect::<Vec<_>>()
                )
            });
        let line = dump["stdinLine"].as_str().unwrap_or("");
        let msg_json: Value = serde_json::from_str(line).unwrap();
        let prompt_text = msg_json["message"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            prompt_text.contains("report-only"),
            "seat prompt must declare report-only: {prompt_text}"
        );
        assert!(
            prompt_text.contains("Do not edit, commit, or push files"),
            "seat prompt must forbid committing: {prompt_text}"
        );

        // Complete each seat via agent.complete RPC.
        let summary = if idx == 0 {
            "Seat 1: Prefer chunked CAS with bloom index; avoid RAMFS for durability."
        } else {
            "Seat 2: Use mmap write-ahead log and bounded RAM cache for build artifacts."
        };
        let done = rpc_ok(
            &daemon,
            "agent.complete",
            Some(json!({
                "sessionId": session.id,
                "summary": summary,
            })),
        )
        .await;
        assert_eq!(done["ok"], true);
        let _ = daemon
            .rpc_state
            .sessions
            .close_and_wait(&session.id, Duration::from_secs(5))
            .await;
    }

    assert!(
        !warmstart_os::same_path(&cwds[0], &cwds[1]),
        "seats must claim distinct worktrees: {:?}",
        cwds
    );

    let parent_ready = daemon.db.get_task(&parent_id).unwrap().unwrap();
    assert_eq!(parent_ready.status, "ready", "parent must unblock once both seats settle");

    let arb_prompt = build_task_prompt(
        &daemon.rpc_state,
        &parent_ready,
        Some(&project),
        &repo,
        false,
        false,
    );
    assert!(arb_prompt.contains("## Debate Arbitration"), "got: {arb_prompt}");
    assert!(arb_prompt.contains("Seat 1: Prefer chunked CAS"), "got: {arb_prompt}");
    assert!(arb_prompt.contains("Seat 2: Use mmap write-ahead log"), "got: {arb_prompt}");
    assert!(arb_prompt.contains("`debate_round`"), "got: {arb_prompt}");
    assert!(arb_prompt.contains("continue: true"), "got: {arb_prompt}");
    assert!(
        !arb_prompt.contains("Commit your work on this branch"),
        "arbitration turn must not tell organizer to commit: {arb_prompt}"
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn unborn_git_repo_holds_worktree_with_actionable_message_and_allows_trunk() {
    let tmp = TempDir::new("git");
    let repo = tmp.0.join("plain");
    std::fs::create_dir_all(&repo).expect("create repo");
    let out = run_scrubbed("git", &repo, &["init", "-b", "main"]);
    assert!(out.status.success());
    std::fs::write(repo.join("plan.md"), "# Plan\n").expect("write plan");

    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "plain-unborn".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "git".to_string(),
            created_at: now,
        })
        .expect("insert project");
    let worker = seed_worker(&daemon, &tmp, "PlainWorker", "claude-opus-5-5");

    let wt_task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Worktree task on unborn git".to_string(),
            project_id: Some(project.id.clone()),
            ..Default::default()
        },
        now,
    )
    .expect("create wt_task");

    let tracker = RuntimeTracker::new();
    let err = dispatch_planned_task(
        &daemon.rpc_state,
        &tracker,
        &wt_task.id,
        &worker.id,
        Some("claude-opus-5-5"),
        Some("high"),
        DispatchOptions::default(),
    )
    .expect_err("unborn git worktree dispatch must hold");
    assert!(err.contains("workspace held"), "unexpected error: {err}");
    assert!(err.contains("HEAD is unborn"), "unexpected error: {err}");
    assert!(err.contains("trunk"), "unexpected error: {err}");
    assert_eq!(daemon.db.get_task(&wt_task.id).unwrap().unwrap().status, "ready");
    assert_eq!(tracker.trunk_holder(&project.id), None, "must not silently fall back to trunk");

    let mut trunk_task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Trunk task on unborn git".to_string(),
            project_id: Some(project.id.clone()),
            ..Default::default()
        },
        now,
    )
    .expect("create trunk_task");
    trunk_task.workspace_mode = "trunk".to_string();
    daemon.db.update_task(&trunk_task).expect("update trunk_task");

    let claimed = claim_task_workspace(&daemon.rpc_state, &tracker, &trunk_task, &project)
        .expect("trunk claim must succeed on unborn git repo");
    assert!(claimed.is_trunk);
    assert!(warmstart_os::same_path(&claimed.path, &repo));

    daemon.shutdown().await;
}

#[tokio::test]
async fn debate_round_enforces_rounds_matches_seat_index_exchanges_full_and_persists_verdict() {
    let tmp = TempDir::new("rnd");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).expect("create repo");
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "debate-ops".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "none".to_string(),
            created_at: now,
        })
        .expect("insert project");
    let w1 = seed_worker(&daemon, &tmp, "W1", "claude-opus-5-5");
    let w2 = seed_worker(&daemon, &tmp, "W2", "claude-sonnet-5-5");

    let created = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "projectId": project.id,
            "title": "Pick storage engine",
            "rounds": 2,
            "exchange": "full",
            "seats": [
                { "workerId": w1.id, "model": "claude-opus-5-5", "effort": "high" },
                { "workerId": w2.id, "model": "claude-sonnet-5-5", "effort": "medium" },
            ]
        })),
    )
    .await;
    assert_eq!(created["ok"], true);
    let parent_id = created["task"]["id"].as_str().unwrap().to_string();
    let s1_seq = created["seatSeqs"][0].as_i64().unwrap();
    let s2_seq = created["seatSeqs"][1].as_i64().unwrap();

    let task_id_by_seq = |seq: i64| -> String {
        daemon
            .db
            .read(|conn| {
                Ok(conn.query_row("select id from tasks where seq = ?", (seq,), |r| r.get(0))?)
            })
            .unwrap()
    };
    let s1_id = task_id_by_seq(s1_seq);
    let s2_id = task_id_by_seq(s2_seq);

    // Extra non-seat child added later must NOT be treated as a debate seat.
    let extra_child = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Unrelated follow-up child".to_string(),
            project_id: Some(project.id.clone()),
            parent_task_id: Some(parent_id.clone()),
            ..Default::default()
        },
        now,
    )
    .expect("create extra child");

    append_task_message(&daemon.db, &s1_id, "agent", "Round 1 Seat Alpha position", None, None, None, now + 1)
        .unwrap();
    append_task_message(&daemon.db, &s2_id, "agent", "Round 1 Seat Beta position", None, None, None, now + 2)
        .unwrap();
    set_status(&daemon.db, &s1_id, TaskStatus::Completed, StatusExtra::default(), now + 3).unwrap();
    set_status(&daemon.db, &s2_id, TaskStatus::Completed, StatusExtra::default(), now + 4).unwrap();

    let org_sess = "sess-org-t1740";
    seed_run(&daemon, &project.id, &parent_id, &w1.id, org_sess, &repo);

    // Out-of-order briefs matched strictly by 1-based `seat`.
    let r2 = rpc_ok(
        &daemon,
        "agent.debateRound",
        Some(json!({
            "sessionId": org_sess,
            "continue": true,
            "briefs": [
                { "seat": 2, "text": "Brief specifically for seat two" },
                { "seat": 1, "text": "Brief specifically for seat one" },
            ]
        })),
    )
    .await;
    assert_eq!(r2["ok"], true, "round 2 continue failed: {r2}");
    assert_eq!(r2["round"], 2);

    let last_brief = |tid: &str| -> String {
        daemon
            .db
            .read(|conn| {
                Ok(conn.query_row(
                    "select text from task_messages where task_id = ? and event = 'debate_brief' order by id desc limit 1",
                    (tid,),
                    |r| r.get(0),
                )?)
            })
            .unwrap()
    };
    let s1_brief = last_brief(&s1_id);
    let s2_brief = last_brief(&s2_id);
    assert!(s1_brief.contains("Brief specifically for seat one"), "s1 got: {s1_brief}");
    assert!(s1_brief.contains("Round 1 Seat Alpha position"), "s1 missing own prior: {s1_brief}");
    assert!(s1_brief.contains("Round 1 Seat Beta position"), "s1 missing peer full exchange: {s1_brief}");
    assert!(s2_brief.contains("Brief specifically for seat two"), "s2 got: {s2_brief}");
    assert!(s2_brief.contains("Round 1 Seat Beta position"), "s2 missing own prior: {s2_brief}");
    assert!(s2_brief.contains("Round 1 Seat Alpha position"), "s2 missing peer full exchange: {s2_brief}");

    // Non-seat child must remain untouched with no debate_brief message.
    let extra_brief_count: i64 = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select count(*) from task_messages where task_id = ? and event = 'debate_brief'",
                (&extra_child.id,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(extra_brief_count, 0);

    // Round 1 organizer run must be closed as blocked after continuing to Round 2.
    let r1_outcome: Option<String> = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select outcome from runs where session_id = ? order by started_at desc limit 1",
                (org_sess,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(r1_outcome.as_deref(), Some("blocked"));

    // Seed a fresh Round 2 organizer session/run before checking the round cap and converging.
    let org_sess_r2 = "sess-org-t1740-r2";
    seed_run(&daemon, &project.id, &parent_id, &w1.id, org_sess_r2, &repo);

    // Round 2 hit `rounds: 2` cap — asking for a third round must be refused.
    let refused = rpc_ok(
        &daemon,
        "agent.debateRound",
        Some(json!({
            "sessionId": org_sess_r2,
            "continue": true,
            "briefs": [
                { "seat": 1, "text": "one more" },
                { "seat": 2, "text": "one more" },
            ]
        })),
    )
    .await;
    assert_eq!(refused["ok"], false);
    assert!(
        refused["reply"].as_str().unwrap_or("").contains("Maximum debate rounds (2) reached"),
        "unexpected refusal: {refused}"
    );

    // Converge and answer with "execute".
    let conv = rpc_ok(
        &daemon,
        "agent.debateRound",
        Some(json!({
            "sessionId": org_sess_r2,
            "converged": true,
            "agreement": "Adopt SQLite WAL with chunked blob store.",
            "dissent": "Seat 2 noted write amplification under small random updates.",
            "confidence": "high",
            "unresolved": "Benchmark exact fsync latency on Windows NTFS.",
        })),
    )
    .await;
    assert_eq!(conv["ok"], true, "converge failed: {conv}");

    let qs = rpc_ok(
        &daemon,
        "question.list",
        Some(json!({ "taskId": parent_id })),
    )
    .await;
    let qid = qs[0]["id"].as_str().unwrap().to_string();

    let answered = rpc_ok(
        &daemon,
        "question.answer",
        Some(json!({
            "id": qid,
            "optionIds": ["execute"],
        })),
    )
    .await;
    assert_eq!(answered["ok"], true, "question.answer failed: {answered}");

    let parent_final = daemon.db.get_task(&parent_id).unwrap().unwrap();
    let debate_json: Value = serde_json::from_str(parent_final.debate_json.as_deref().unwrap()).unwrap();
    assert_eq!(debate_json["verdict"], "execute", "verdict must be persisted: {debate_json}");

    let verdict_prompt = build_task_prompt(
        &daemon.rpc_state,
        &parent_final,
        Some(&project),
        &repo,
        false,
        false,
    );
    assert!(verdict_prompt.contains("## Debate Verdict"), "got: {verdict_prompt}");
    assert!(verdict_prompt.contains("EXECUTE AS AGREED"), "got: {verdict_prompt}");

    daemon.shutdown().await;
}

#[tokio::test]
async fn concurrent_jj_pool_claims_serialize_cleanly_without_race() {
    let jj_exe = if cfg!(windows) { "jj.exe" } else { "jj" };
    if warmstart_os::which(jj_exe).is_none() {
        eprintln!("skipping live jj test: jj 0.46+ is required");
        return;
    }

    let tmp = TempDir::new("jj-race");
    let repo = tmp.0.join("loom");
    std::fs::create_dir_all(repo.join("transient_docs")).expect("create repo");
    let out = run_scrubbed("git", &repo, &["init"]);
    assert!(out.status.success(), "git init failed: {}", String::from_utf8_lossy(&out.stderr));
    std::fs::write(
        repo.join("transient_docs/architecture_plan.md"),
        "# LoomFS Plan\nConcurrent pool claim check.\n",
    )
    .expect("write plan");
    let jj_init = run_scrubbed(
        jj_exe,
        &repo,
        &["--no-pager", "--color=never", "git", "init", "--colocate", "."],
    );
    assert!(
        jj_init.status.success(),
        "jj init failed: {}",
        String::from_utf8_lossy(&jj_init.stderr)
    );
    let jj_status = run_scrubbed(jj_exe, &repo, &["--no-pager", "--color=never", "status"]);
    assert!(jj_status.status.success());

    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();
    let mut project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: "loomfs-race".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "jj".to_string(),
            created_at: now,
        })
        .expect("insert project");
    project.config_json = json!({
        "landing": { "target": "main" },
        "poolSize": 2,
        "workspaces": { "location": "managed" }
    })
    .to_string();
    daemon.db.update_project(&project).expect("update project");

    let t1 = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Concurrent seat 1".to_string(),
            project_id: Some(project.id.clone()),
            ..Default::default()
        },
        now,
    )
    .expect("create t1");
    let t2 = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Concurrent seat 2".to_string(),
            project_id: Some(project.id.clone()),
            ..Default::default()
        },
        now,
    )
    .expect("create t2");

    let tracker = RuntimeTracker::new();
    let (s1, tr1, p1, task1) = (daemon.rpc_state.clone(), tracker.clone(), project.clone(), t1.clone());
    let (s2, tr2, p2, task2) = (daemon.rpc_state.clone(), tracker.clone(), project.clone(), t2.clone());

    let h1 = tokio::task::spawn_blocking(move || claim_task_workspace(&s1, &tr1, &task1, &p1));
    let h2 = tokio::task::spawn_blocking(move || claim_task_workspace(&s2, &tr2, &task2, &p2));

    let r1 = h1.await.expect("join h1").expect("concurrent claim 1 must succeed");
    let r2 = h2.await.expect("join h2").expect("concurrent claim 2 must succeed");

    assert!(r1.path.join("transient_docs/architecture_plan.md").exists());
    assert!(r2.path.join("transient_docs/architecture_plan.md").exists());
    assert_eq!(r1.pool_slots.len(), 2);
    assert_eq!(r2.pool_slots.len(), 2);
    for slot in &r1.pool_slots {
        assert!(
            slot.join("transient_docs/architecture_plan.md").exists(),
            "pool slot {} missing plan file",
            slot.display()
        );
    }
    assert!(
        !warmstart_os::same_path(&r1.pool_slots[0], &r1.pool_slots[1]),
        "pool slots must be distinct: {:?}",
        r1.pool_slots
    );

    daemon.shutdown().await;
}
