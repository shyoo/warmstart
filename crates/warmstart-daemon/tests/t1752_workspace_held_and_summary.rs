//! Integration tests for t1752:
//! 1. Ended conversation session closes and releases claims on `result` even when the task has
//!    already been requeued (`ready`) or moved to `landing_queued`.
//! 2. Replying to `await_human` closes a lingering ended session so re-claiming the workspace
//!    succeeds on the same slot without `workspace held: ... is already held by ...`.
//! 3. `claim_task_workspace` parks a free out-of-pool worktree holding the task branch (e.g. after
//!    `poolSize` shrank) and claims an active pool slot cleanly.
//! 4. `await_human` followed by a markdown closing reply saves `--state` into `handoff_note`,
//!    broadcasts `task.changed`, and strips the trailing closing reply from `runs.activity_json`.
//! 5. Substantive pre-tool markdown report is promoted on `await_human` and `task_complete`,
//!    while brief transition narration is not.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Map, Value};
use uuid::Uuid;
use warmstart_adapters::{StreamDecoder, StreamEvent};
use warmstart_daemon::rpc::dispatch_rpc;
use warmstart_daemon::runtime::prompt_dispatch::claim_task_workspace;
use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnOutcome, TurnTracker};
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::{NewProject, NewSession, NewWorker};
use warmstart_protocol::{RpcId, RpcRequest, RpcResponse, TaskStatus};
use warmstart_runner::{OutputFraming, RunnerEvent, StreamSpawnSpec};
use warmstart_vcs::{GitBackend, VcsBackend, WorktreePool};
use warmstart_workflow::lifecycle::{create_task, set_status, StatusExtra, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let dir = warmstart_os::canonical_path(base.join(format!("t1752-{tag}-{short_id}")));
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

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("create git repo dir");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "test@warmstart.local"]);
    run(&["config", "user.name", "Warmstart Test"]);
    std::fs::write(dir.join("README.md"), "hello\n").expect("write README");
    run(&["add", "README.md"]);
    run(&["commit", "-m", "init"]);
}

async fn start_test_daemon(tmp: &TempDir) -> RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        token: None,
        version: "0.3.18-t1752".to_string(),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
    })
    .await
    .expect("start daemon")
}

fn call_rpc(daemon: &RunningDaemon, method: &str, params: Value) -> Value {
    let (status, resp) = dispatch_rpc(
        &daemon.rpc_state,
        &RpcRequest {
            id: RpcId::Number(1),
            method: method.to_string(),
            params: Some(params),
        },
    );
    assert_eq!(status, 200, "rpc {method} HTTP {status}");
    match resp {
        RpcResponse::Ok(ok) => ok.result,
        RpcResponse::Err(err) => panic!("rpc {method} failed: {err:?}"),
    }
}

fn seed_worker(daemon: &RunningDaemon, tmp: &TempDir, adapter_id: &str) -> warmstart_db::Worker {
    let now = now_ms();
    let id = format!("w-{}", Uuid::new_v4().simple());
    let iso = tmp.0.join(format!("iso-{id}"));
    std::fs::create_dir_all(&iso).unwrap();
    let mut w = daemon
        .db
        .insert_worker(&NewWorker {
            id,
            adapter_id: adapter_id.to_string(),
            label: format!("Test {adapter_id}"),
            isolation_root: iso.to_string_lossy().into_owned(),
            created_at: now,
        })
        .unwrap();
    // Keep disabled so background scheduler ticks never spawn a real host CLI.
    w.enabled = false;
    daemon.db.update_worker(&w).unwrap();
    w
}

fn seed_git_project(daemon: &RunningDaemon, tmp: &TempDir, name: &str, pool_size: u64) -> warmstart_db::Project {
    let repo = tmp.0.join(name);
    init_git_repo(&repo);
    let now = now_ms();
    let mut p = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: name.to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "git".to_string(),
            created_at: now,
        })
        .unwrap();
    p.config_json = json!({
        "name": name,
        "vcs": "git",
        "workspaces": { "poolSize": pool_size },
        "landing": { "target": "main", "finish": "await-human" }
    })
    .to_string();
    daemon.db.update_project(&p).unwrap();
    p
}

fn spawn_mock_live_session(
    daemon: &RunningDaemon,
    worker: &warmstart_db::Worker,
    project_id: Option<&str>,
    task_id: &str,
    cwd: &Path,
    framing: OutputFraming,
) -> (String, String) {
    let now = now_ms();
    let sid = daemon
        .rpc_state
        .sessions
        .spawn_stream(StreamSpawnSpec {
            session_id: None,
            worker_id: worker.id.clone(),
            adapter_id: worker.adapter_id.clone(),
            command: PathBuf::from("node"),
            args: vec!["-e".to_string(), "setInterval(()=>{}, 1000);".to_string()],
            cwd: cwd.to_path_buf(),
            env_overrides: Default::default(),
            task_id: Some(task_id.to_string()),
            run_id: None,
            output_framing: framing,
            decoder: Box::new(QuietDecoder),
            agent_url: None,
        })
        .expect("spawn mock stream session");

    daemon
        .db
        .insert_session(&NewSession {
            id: sid.clone(),
            worker_id: worker.id.clone(),
            adapter_id: worker.adapter_id.clone(),
            transport: "stream".to_string(),
            cwd: cwd.to_string_lossy().into_owned(),
            state: "live".to_string(),
            started_at: now,
            project_id: project_id.map(ToOwned::to_owned),
            model: None,
            effort: None,
        })
        .unwrap();

    let run_id = format!("run-{}", Uuid::new_v4().simple());
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into runs (id, task_id, project_id, worker_id, session_id, adapter_id, started_at, kind, quota_unverified)
                 values (?, ?, ?, ?, ?, ?, ?, 'work', 1)",
                (&run_id, task_id, project_id, &worker.id, &sid, &worker.adapter_id, now),
            )?;
            Ok(())
        })
        .unwrap();

    (sid, run_id)
}

#[tokio::test]
async fn ended_conversation_session_closes_on_result_even_when_task_requeued_or_landing_queued() {
    let tmp = TempDir::new("close-on-result");
    let daemon = start_test_daemon(&tmp).await;
    let project = seed_git_project(&daemon, &tmp, "repo-close", 2);
    let worker = seed_worker(&daemon, &tmp, "antigravity-cli");
    let now = now_ms();

    for target_status in [TaskStatus::Ready, TaskStatus::LandingQueued] {
        let task = create_task(
            &daemon.db,
            TaskCreateInput {
                title: format!("Close ended session on {target_status:?}"),
                project_id: Some(project.id.clone()),
                status: Some(TaskStatus::Running),
                ..Default::default()
            },
            now,
        )
        .unwrap();

        let (sid, run_id) = spawn_mock_live_session(
            &daemon,
            &worker,
            Some(&project.id),
            &task.id,
            Path::new(&project.root),
            OutputFraming::Delta,
        );

        let resource_id = format!("workspace:{}", project.id);
        daemon
            .db
            .write(|tx| {
                tx.execute(
                    "insert into resources (id, project_id, kind, label, capacity, members_json, meta_json)
                     values (?, ?, 'workspace', 'test', 2, '[]', '{}')
                     on conflict(id) do nothing",
                    (&resource_id, &project.id),
                )?;
                tx.execute(
                    "insert into resource_claims (id, resource_id, member, holder, amount, acquired_at, released_at)
                     values (?, ?, ?, ?, 1, ?, null)",
                    (Uuid::new_v4().to_string(), &resource_id, &project.root, &sid, now),
                )?;
                // End the run before `result` arrives, simulating `await_human` / `agent.complete`.
                tx.execute(
                    "update runs set ended_at = ?, outcome = 'blocked' where id = ?",
                    (now, &run_id),
                )?;
                Ok(())
            })
            .unwrap();

        set_status(
            &daemon.db,
            &task.id,
            target_status,
            StatusExtra::default(),
            now,
        )
        .unwrap();

        let mut turns = TurnTracker::new();
        let outcome = handle_runner_event(
            &daemon.rpc_state,
            &daemon.rpc_state.runtime_tracker,
            &mut turns,
            &RunnerEvent::SessionStream {
                session_id: sid.clone(),
                event: json!({ "kind": "result", "text": "" }),
            },
            now + 50,
        );
        assert_eq!(outcome, TurnOutcome::Updated);

        let sess = daemon
            .rpc_state
            .sessions
            .get(&sid)
            .expect("session still tracked until exit");
        assert_eq!(
            sess.state,
            warmstart_runner::SessionState::Closing,
            "ended conversation session must close even when task is {target_status:?}"
        );

        let open_claims: i64 = daemon
            .db
            .read(|conn| {
                Ok(conn.query_row(
                    "select count(*) from resource_claims where holder = ? and released_at is null",
                    (&sid,),
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(open_claims, 0, "claims must be released on result");

        let _ = daemon
            .rpc_state
            .sessions
            .close_and_wait(&sid, std::time::Duration::from_secs(3))
            .await;
    }

    daemon.shutdown().await;
}

#[tokio::test]
async fn reply_to_await_human_closes_lingering_ended_session_and_avoids_workspace_held() {
    let tmp = TempDir::new("reply-reclaim");
    let daemon = start_test_daemon(&tmp).await;
    let project = seed_git_project(&daemon, &tmp, "repo-reclaim", 2);
    let worker = seed_worker(&daemon, &tmp, "antigravity-cli");
    let now = now_ms();

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Workspace held repro".to_string(),
            project_id: Some(project.id.clone()),
            status: Some(TaskStatus::Ready),
            kind: "conversation".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();

    let ws1 = claim_task_workspace(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &task,
        &project,
    )
    .expect("initial workspace claim");
    let task = daemon.db.get_task(&task.id).unwrap().unwrap();
    set_status(
        &daemon.db,
        &task.id,
        TaskStatus::Running,
        StatusExtra {
            assignee: Some(Some(worker.id.clone())),
            ..Default::default()
        },
        now,
    )
    .unwrap();

    let (sid, _run_id) = spawn_mock_live_session(
        &daemon,
        &worker,
        Some(&project.id),
        &task.id,
        &ws1.path,
        OutputFraming::Delta,
    );

    let await_res = call_rpc(
        &daemon,
        "agent.awaitHuman",
        json!({
            "sessionId": sid,
            "reason": "Need your architecture choices",
            "state": "Research complete on task branch"
        }),
    );
    assert_eq!(await_res["ok"], true);
    assert_eq!(await_res["status"], "awaiting_human");

    // Human replies while the ended run's conversation session is still alive in ws1.
    let msg_res = call_rpc(
        &daemon,
        "task.message",
        json!({
            "id": task.id,
            "text": "Proceed with option A"
        }),
    );
    assert_eq!(msg_res["outcome"], "requeued");

    let closed = daemon
        .rpc_state
        .sessions
        .close_and_wait(&sid, std::time::Duration::from_secs(3))
        .await;
    assert!(closed, "lingering ended session should close after reply");

    let refreshed = daemon.db.get_task(&task.id).unwrap().unwrap();
    let ws_next = claim_task_workspace(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &refreshed,
        &project,
    )
    .expect("second workspace claim must not fail with workspace held");
    assert_eq!(ws_next.branch, ws1.branch);

    daemon.shutdown().await;
}

#[tokio::test]
async fn claim_workspace_parks_free_out_of_pool_slot_holding_branch() {
    let tmp = TempDir::new("out-of-pool");
    let daemon = start_test_daemon(&tmp).await;
    let project = seed_git_project(&daemon, &tmp, "repo-pool", 2);
    let now = now_ms();

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Out of pool branch holder".to_string(),
            project_id: Some(project.id.clone()),
            status: Some(TaskStatus::Ready),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let branch = format!("warmstart/t{}-out-of-pool-branch-holder", task.seq);
    let mut stored = task.clone();
    stored.branch = Some(branch.clone());
    daemon.db.update_task(&stored).unwrap();

    let pool_dir = tmp.0.join("repo-pool_workspaces");
    let root = PathBuf::from(&project.root);
    let backend = GitBackend;
    let mut pool = WorktreePool::new(&backend, &root, &pool_dir).unwrap();
    let slots = pool.ensure(3, "main").unwrap();
    assert_eq!(slots.len(), 3);
    // Check out the task branch in ws3 (index 3), which is outside poolSize=2.
    pool.prepare(3, &branch, "main").unwrap();
    assert_eq!(
        backend.current_branch(&slots[2]).unwrap().as_deref(),
        Some(branch.as_str())
    );

    let claimed = claim_task_workspace(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &stored,
        &project,
    )
    .expect("claim must park free out-of-pool ws3 and claim ws1/ws2");
    assert!(
        claimed.path == slots[0] || claimed.path == slots[1],
        "expected ws1 or ws2, got {:?}",
        claimed.path
    );
    assert_eq!(claimed.branch.as_deref(), Some(branch.as_str()));
    assert_eq!(
        backend.current_branch(&slots[2]).unwrap(),
        None,
        "ws3 should have been detached/parked cleanly"
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn await_human_then_markdown_reply_broadcasts_task_changed_and_strips_reply_from_activity() {
    let tmp = TempDir::new("await-then-md");
    let daemon = start_test_daemon(&tmp).await;
    let project = seed_git_project(&daemon, &tmp, "repo-md", 2);
    let worker = seed_worker(&daemon, &tmp, "antigravity-cli");
    let now = now_ms();

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Design report".to_string(),
            project_id: Some(project.id.clone()),
            status: Some(TaskStatus::Running),
            kind: "conversation".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();

    let (sid, run_id) = spawn_mock_live_session(
        &daemon,
        &worker,
        Some(&project.id),
        &task.id,
        Path::new(&project.root),
        OutputFraming::Delta,
    );

    // Record a pre-await_human tool step.
    daemon.rpc_state.sessions.peephole.note_activity(
        &task.id,
        "[run: warmstart-agent await_human]\n",
        Some(&run_id),
        OutputFraming::Message,
        now + 10,
    );

    let await_res = call_rpc(
        &daemon,
        "agent.awaitHuman",
        json!({
            "sessionId": sid,
            "reason": "Feasibility complete; need 2 decisions",
            "state": "Read-only research done, no files edited"
        }),
    );
    assert_eq!(await_res["ok"], true);
    assert!(
        await_res["reply"].as_str().is_some_and(|r| !r.is_empty()),
        "await_human should return reply guidance"
    );

    let stored = daemon.db.get_task(&task.id).unwrap().unwrap();
    assert_eq!(
        stored.handoff_note.as_deref(),
        Some("Read-only research done, no files edited")
    );

    let mut events_rx = daemon.rpc_state.events_tx.subscribe();

    let markdown = "# Proposed Architecture\n\n## Decisions\n- Decision 1: Desktop shell\n- Decision 2: Scraper engine\n";
    daemon.rpc_state.sessions.peephole.note_reply_text(&run_id, markdown, OutputFraming::Delta);
    daemon.rpc_state.sessions.peephole.note_assistant_activity(
        &task.id,
        markdown,
        Some(&run_id),
        OutputFraming::Delta,
        now + 20,
    );

    let mut turns = TurnTracker::new();
    let outcome = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sid.clone(),
            event: json!({ "kind": "result", "text": markdown }),
        },
        now + 30,
    );
    assert_eq!(outcome, TurnOutcome::Updated);

    // Must have broadcast `task.changed` for the newly appended closing markdown reply.
    let mut saw_task_changed = false;
    while let Ok(raw) = events_rx.try_recv() {
        if let Ok(ev) = serde_json::from_str::<Value>(&raw) {
            if ev["type"] == "task.changed" && ev["task"]["id"] == task.id {
                saw_task_changed = true;
            }
        }
    }
    assert!(saw_task_changed, "closing markdown reply must broadcast task.changed");

    let msgs: Vec<(String, Option<String>)> = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text, event from task_messages where task_id = ? and role = 'agent' order by id asc",
            )?;
            let mut rows = stmt.query((&task.id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get(0)?, r.get(1)?));
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].1.as_deref(), Some("await_human"));
    assert_eq!(msgs[1].1, None);
    assert!(msgs[1].0.contains("# Proposed Architecture"));

    // Activity JSON should keep the tool call and omit the trailing closing markdown lines.
    let act_raw: Option<String> = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select activity_json from runs where id = ?",
                (&run_id,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let act: Value = serde_json::from_str(act_raw.as_deref().expect("activity_json")).unwrap();
    let texts: Vec<&str> = act
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["text"].as_str())
        .collect();
    assert!(texts.iter().any(|t| t.contains("warmstart-agent await_human")));
    assert!(
        !texts.iter().any(|t| t.contains("# Proposed Architecture")),
        "trailing closing reply must be stripped from activity_json: {texts:?}"
    );

    let _ = daemon
        .rpc_state
        .sessions
        .close_and_wait(&sid, std::time::Duration::from_secs(3))
        .await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn substantive_pre_tool_report_promoted_while_short_narration_is_not() {
    let tmp = TempDir::new("pre-tool-promote");
    let daemon = start_test_daemon(&tmp).await;
    let project = seed_git_project(&daemon, &tmp, "repo-promote", 2);
    let worker = seed_worker(&daemon, &tmp, "antigravity-cli");
    let now = now_ms();

    // Subcase A1: substantive markdown report BEFORE `await_human`.
    let task_a = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Pre-tool await_human report".to_string(),
            project_id: Some(project.id.clone()),
            status: Some(TaskStatus::Running),
            kind: "conversation".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let (sid_a, run_a) = spawn_mock_live_session(
        &daemon,
        &worker,
        Some(&project.id),
        &task_a.id,
        Path::new(&project.root),
        OutputFraming::Delta,
    );
    let report = "# Feasibility Summary\n\n## Architecture\n- Core library in Rust\n- Tauri v2 desktop wrapper\n";
    daemon.rpc_state.sessions.peephole.note_reply_text(&run_a, report, OutputFraming::Delta);
    daemon.rpc_state.sessions.peephole.note_assistant_activity(
        &task_a.id,
        report,
        Some(&run_a),
        OutputFraming::Delta,
        now + 1,
    );
    daemon.rpc_state.sessions.peephole.note_reply_boundary(&run_a);
    daemon.rpc_state.sessions.peephole.note_activity(
        &task_a.id,
        "[run: warmstart-agent await_human]\n",
        Some(&run_a),
        OutputFraming::Message,
        now + 2,
    );

    let res_a = call_rpc(
        &daemon,
        "agent.awaitHuman",
        json!({ "sessionId": sid_a, "reason": "Waiting on your choices" }),
    );
    assert_eq!(res_a["ok"], true);

    let msgs_a: Vec<(String, Option<String>)> = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text, event from task_messages where task_id = ? and role = 'agent' order by id asc",
            )?;
            let mut rows = stmt.query((&task_a.id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get(0)?, r.get(1)?));
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(msgs_a.len(), 2, "expected promoted report + await_human reason: {msgs_a:?}");
    assert_eq!(msgs_a[0].1, None);
    assert!(msgs_a[0].0.contains("# Feasibility Summary"));
    assert_eq!(msgs_a[1].1.as_deref(), Some("await_human"));

    // Subcase A2: substantive markdown report BEFORE `task_complete`.
    let task_c = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Pre-tool task_complete report".to_string(),
            project_id: Some(project.id.clone()),
            status: Some(TaskStatus::Running),
            kind: "conversation".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let (sid_c, run_c) = spawn_mock_live_session(
        &daemon,
        &worker,
        Some(&project.id),
        &task_c.id,
        Path::new(&project.root),
        OutputFraming::Delta,
    );
    daemon.rpc_state.sessions.peephole.note_reply_text(&run_c, report, OutputFraming::Delta);
    daemon.rpc_state.sessions.peephole.note_reply_boundary(&run_c);
    let res_c = call_rpc(
        &daemon,
        "agent.complete",
        json!({ "sessionId": sid_c, "summary": "Completed feasibility writeup" }),
    );
    assert_eq!(res_c["ok"], true);
    let msgs_c: Vec<(String, Option<String>)> = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text, event from task_messages where task_id = ? and role = 'agent' order by id asc",
            )?;
            let mut rows = stmt.query((&task_c.id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get(0)?, r.get(1)?));
            }
            Ok(out)
        })
        .unwrap();
    assert!(
        msgs_c.iter().any(|(t, e)| e.is_none() && t.contains("# Feasibility Summary")),
        "expected promoted report on task_complete: {msgs_c:?}"
    );

    // Subcase B: short narration before `await_human` must NOT be promoted.
    let task_b = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Short narration".to_string(),
            project_id: Some(project.id.clone()),
            status: Some(TaskStatus::Running),
            kind: "conversation".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let (sid_b, run_b) = spawn_mock_live_session(
        &daemon,
        &worker,
        Some(&project.id),
        &task_b.id,
        Path::new(&project.root),
        OutputFraming::Delta,
    );
    daemon.rpc_state.sessions.peephole.note_reply_text(
        &run_b,
        "Now I'll call await_human.",
        OutputFraming::Delta,
    );
    daemon.rpc_state.sessions.peephole.note_reply_boundary(&run_b);
    let res_b = call_rpc(
        &daemon,
        "agent.awaitHuman",
        json!({ "sessionId": sid_b, "reason": "Waiting on your choices" }),
    );
    assert_eq!(res_b["ok"], true);

    let msgs_b: Vec<(String, Option<String>)> = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text, event from task_messages where task_id = ? and role = 'agent' order by id asc",
            )?;
            let mut rows = stmt.query((&task_b.id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get(0)?, r.get(1)?));
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(msgs_b.len(), 1, "short narration must not be promoted: {msgs_b:?}");
    assert_eq!(msgs_b[0].1.as_deref(), Some("await_human"));

    for sid in [sid_a, sid_b, sid_c] {
        let _ = daemon
            .rpc_state
            .sessions
            .close_and_wait(&sid, std::time::Duration::from_secs(3))
            .await;
    }
    daemon.shutdown().await;
}
