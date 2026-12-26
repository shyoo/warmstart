//! Wave 8 integration tests covering live prompt assembly, workspace claiming (worktree & trunk
//! contention holds), `dispatch_planned_task` with a mock CLI, env scrubbing (`CLAUDE*` /
//! `ANTHROPIC_*` absent, `WARMSTART_AGENT_TOKEN` & `WARMSTART_AGENT_URL` present), stdin prompt
//! delivery, and clean failure rollback.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;
use uuid::Uuid;
use warmstart_daemon::runtime::prompt_dispatch::{
    build_task_prompt, claim_task_workspace, dispatch_planned_task, DispatchOptions,
};
use warmstart_daemon::runtime::RuntimeTracker;
use warmstart_daemon::{start_daemon, DaemonConfig};
use warmstart_db::{NewProject, NewRun, NewWorker};
use warmstart_workflow::lifecycle::{append_task_message, create_task, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w8-{tag}-{}-{}",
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

async fn start_test_daemon(tmp: &TempDir) -> warmstart_daemon::RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        token: None,
        version: "0.3.18-w8".to_string(),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
    })
    .await
    .expect("start daemon")
}

fn seed_project_and_worker(
    daemon: &warmstart_daemon::RunningDaemon,
    tmp: &TempDir,
    repo_name: &str,
    workspace_mode: Option<&str>,
) -> (warmstart_db::Project, warmstart_db::Worker) {
    let repo_dir = tmp.0.join(repo_name);
    init_git_repo(&repo_dir);
    let now = now_ms();
    let mut project = daemon
        .db
        .insert_project(&NewProject {
            id: format!("proj-{}", Uuid::new_v4().simple()),
            name: repo_name.to_string(),
            root: repo_dir.to_string_lossy().into_owned(),
            vcs: "git".to_string(),
            created_at: now,
        })
        .expect("insert project");
    if let Some(mode) = workspace_mode {
        project.config_json = serde_json::json!({
            "name": repo_name,
            "vcs": "git",
            "workspaceMode": mode,
            "landing": { "target": "main" }
        })
        .to_string();
        daemon.db.update_project(&project).expect("update project");
    }

    let worker = daemon
        .db
        .insert_worker(&NewWorker {
            id: format!("w-{}", Uuid::new_v4().simple()),
            adapter_id: "claude-code".to_string(),
            label: "Mock Claude".to_string(),
            isolation_root: tmp.0.join("worker-iso").to_string_lossy().into_owned(),
            created_at: now,
        })
        .expect("insert worker");
    (project, worker)
}

#[tokio::test]
async fn dispatch_spawns_mock_cli_scrubs_env_delivers_prompt_and_records_run_session() {
    let tmp = TempDir::new("mock-dispatch");
    let daemon = start_test_daemon(&tmp).await;
    let (project, worker) = seed_project_and_worker(&daemon, &tmp, "repo-main", None);

    let now = now_ms();
    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Wire Wave 8 dispatch".to_string(),
            project_id: Some(project.id.clone()),
            ..Default::default()
        },
        now,
    )
    .expect("create task");
    let msg_id = append_task_message(
        &daemon.db,
        &task.id,
        "human",
        "Deliver this prompt body over stdin JSONL.",
        None,
        None,
        None,
        now,
    )
    .expect("append prompt message");

    let att_dir = daemon.paths.root.join("attachments").join(&task.id);
    std::fs::create_dir_all(&att_dir).expect("create attachment dir");
    let att_path = att_dir.join("spec.txt");
    std::fs::write(&att_path, "spec details\n").expect("write attachment");
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into attachments (id, message_id, task_id, kind, media_type, file, bytes, width, height, created_at)
                 values ('att-1', ?, ?, 'file', 'text/plain', 'spec.txt', 13, null, null, ?)",
                (msg_id, &task.id, now),
            )?;
            Ok(())
        })
        .expect("insert attachment row");

    let node_bin = warmstart_os::which("node").expect("node must be on PATH");
    let dump_path = tmp.0.join("mock-dump.json");
    let script_path = tmp.0.join("mock-cli.cjs");
    std::fs::write(
        &script_path,
        r#"
const fs = require('node:fs');
const readline = require('node:readline');
const outFile = process.argv[2];
const rl = readline.createInterface({ input: process.stdin });
rl.once('line', (line) => {
  const payload = {
    envKeys: Object.keys(process.env).sort(),
    agentUrl: process.env.WARMSTART_AGENT_URL || null,
    agentTokenPresent: Boolean(process.env.WARMSTART_AGENT_TOKEN && process.env.WARMSTART_AGENT_TOKEN.length > 0),
    stdinLine: line,
  };
  fs.writeFileSync(outFile, JSON.stringify(payload, null, 2));
  process.exit(0);
});
"#,
    )
    .expect("write mock CLI script");

    // Ensure leaked vendor env keys would be scrubbed by spawn_env().
    std::env::set_var("CLAUDE_CODE_TEST_LEAK", "must-not-appear");
    std::env::set_var("ANTHROPIC_TEST_LEAK", "must-not-appear");

    let tracker = RuntimeTracker::new();
    let outcome = dispatch_planned_task(
        &daemon.rpc_state,
        &tracker,
        &task.id,
        &worker.id,
        Some("claude-opus-5-5"),
        Some("high"),
        DispatchOptions {
            binary_override: Some(node_bin),
            extra_args: vec![
                script_path.to_string_lossy().into_owned(),
                dump_path.to_string_lossy().into_owned(),
            ],
            is_trunk_override: None,
        },
    )
    .expect("dispatch_planned_task");

    std::env::remove_var("CLAUDE_CODE_TEST_LEAK");
    std::env::remove_var("ANTHROPIC_TEST_LEAK");

    assert_eq!(outcome.task_id, task.id);
    assert_eq!(outcome.worker_id, worker.id);
    assert!(!outcome.is_trunk);
    assert!(!outcome.warm_resume);
    let branch = outcome.branch.as_deref().expect("worktree branch assigned");
    assert!(
        branch.starts_with(&format!("warmstart/t{}-", task.seq)),
        "unexpected branch: {branch}"
    );

    let stored_task = daemon.db.get_task(&task.id).unwrap().unwrap();
    assert_eq!(stored_task.status, "running");
    assert_eq!(stored_task.assignee.as_deref(), Some(worker.id.as_str()));

    let stored_run = daemon.db.get_run(&outcome.run_id).unwrap().unwrap();
    assert_eq!(stored_run.task_id.as_deref(), Some(task.id.as_str()));
    assert_eq!(stored_run.session_id.as_deref(), Some(outcome.session_id.as_str()));
    assert!(stored_run.outcome.is_none());
    assert!(stored_run.prompt.is_some());

    let stored_session = daemon.db.get_session(&outcome.session_id).unwrap().unwrap();
    assert_eq!(stored_session.worker_id, worker.id);
    assert_eq!(stored_session.transport, "stream");

    let deadline = Instant::now() + Duration::from_secs(10);
    while !dump_path.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(dump_path.exists(), "mock CLI did not write dump file");

    let dump: Value =
        serde_json::from_str(&std::fs::read_to_string(&dump_path).expect("read dump"))
            .expect("parse dump json");

    let env_keys = dump["envKeys"].as_array().expect("envKeys array");
    for key in env_keys {
        let k = key.as_str().unwrap_or("");
        let upper = k.to_ascii_uppercase();
        assert!(
            !upper.starts_with("CLAUDE") && !upper.starts_with("ANTHROPIC_"),
            "leaked forbidden env key into child CLI: {k}"
        );
    }
    assert_eq!(dump["agentTokenPresent"], true);
    assert_eq!(
        dump["agentUrl"].as_str(),
        daemon.rpc_state.agent_url().as_deref()
    );

    let stdin_line = dump["stdinLine"].as_str().expect("stdinLine string");
    let stdin_json: Value = serde_json::from_str(stdin_line).expect("stdin JSONL");
    let delivered_text = stdin_json["message"]["content"][0]["text"]
        .as_str()
        .expect("encoded prompt text");
    assert!(delivered_text.contains("Wire Wave 8 dispatch"));
    assert!(delivered_text.contains("Deliver this prompt body over stdin JSONL."));
    assert!(delivered_text.contains(branch));
    assert!(delivered_text.contains("spec.txt"));

    daemon
        .rpc_state
        .sessions
        .close_and_wait(&outcome.session_id, Duration::from_secs(5))
        .await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn trunk_mode_workspace_contention_returns_hold_and_recovers_after_release() {
    let tmp = TempDir::new("trunk-hold");
    let daemon = start_test_daemon(&tmp).await;
    let (project, worker) = seed_project_and_worker(&daemon, &tmp, "repo-trunk", Some("trunk"));
    let now = now_ms();

    let t1 = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "First trunk task".to_string(),
            project_id: Some(project.id.clone()),
            ..Default::default()
        },
        now,
    )
    .expect("create t1");
    let t2 = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Second trunk task".to_string(),
            project_id: Some(project.id.clone()),
            ..Default::default()
        },
        now,
    )
    .expect("create t2");

    let tracker = RuntimeTracker::new();
    let ws1 = claim_task_workspace(&daemon.rpc_state, &tracker, &t1, &project)
        .expect("first trunk claim should succeed");
    assert!(ws1.is_trunk);
    assert_eq!(tracker.trunk_holder(&project.id).as_deref(), Some(t1.id.as_str()));

    let hold = claim_task_workspace(&daemon.rpc_state, &tracker, &t2, &project)
        .expect_err("second trunk claim must hold");
    assert!(
        hold.reason.contains(&t1.id),
        "expected hold reason to mention holder '{}', got: {}",
        t1.id,
        hold.reason
    );

    let dispatch_err = dispatch_planned_task(
        &daemon.rpc_state,
        &tracker,
        &t2.id,
        &worker.id,
        None,
        None,
        DispatchOptions::default(),
    )
    .expect_err("dispatch while trunk held must return hold error");
    assert!(
        dispatch_err.contains("workspace held"),
        "unexpected error: {dispatch_err}"
    );
    assert_eq!(daemon.db.get_task(&t2.id).unwrap().unwrap().status, "ready");

    tracker.release_trunk(&project.id, &t1.id);
    let ws2 = claim_task_workspace(&daemon.rpc_state, &tracker, &t2, &project)
        .expect("trunk claim should succeed after release");
    assert!(ws2.is_trunk);
    assert_eq!(tracker.trunk_holder(&project.id).as_deref(), Some(t2.id.as_str()));

    daemon.shutdown().await;
}

#[tokio::test]
async fn spawn_failure_releases_trunk_lease_and_closes_run_cleanly() {
    let tmp = TempDir::new("spawn-fail");
    let daemon = start_test_daemon(&tmp).await;
    let (project, worker) = seed_project_and_worker(&daemon, &tmp, "repo-fail", Some("trunk"));
    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Will fail to spawn".to_string(),
            project_id: Some(project.id.clone()),
            ..Default::default()
        },
        now_ms(),
    )
    .expect("create task");

    let tracker = RuntimeTracker::new();
    let missing_bin = tmp.0.join("definitely-missing-cli-binary");
    let err = dispatch_planned_task(
        &daemon.rpc_state,
        &tracker,
        &task.id,
        &worker.id,
        None,
        None,
        DispatchOptions {
            binary_override: Some(missing_bin),
            extra_args: Vec::new(),
            is_trunk_override: Some(true),
        },
    )
    .expect_err("missing binary should fail spawn");
    assert!(err.contains("spawn failed"), "unexpected error: {err}");

    assert_eq!(tracker.trunk_holder(&project.id), None);
    let stored_task = daemon.db.get_task(&task.id).unwrap().unwrap();
    assert_eq!(stored_task.status, "ready");

    let run_outcomes: Vec<(Option<String>, Option<i64>)> = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select outcome, ended_at from runs where task_id = ?")?;
            let mut out = Vec::new();
            let mut rows = stmt.query((&task.id,))?;
            while let Some(r) = rows.next()? {
                out.push((r.get(0)?, r.get(1)?));
            }
            Ok(out)
        })
        .expect("query runs");
    assert_eq!(run_outcomes.len(), 1);
    assert_eq!(run_outcomes[0].0.as_deref(), Some("failed"));
    assert!(run_outcomes[0].1.is_some());

    daemon.shutdown().await;
}

#[tokio::test]
async fn build_task_prompt_handles_warm_resume_and_cold_successor() {
    let tmp = TempDir::new("prompt-modes");
    let daemon = start_test_daemon(&tmp).await;
    let (project, worker) = seed_project_and_worker(&daemon, &tmp, "repo-prompt", None);
    let now = now_ms();
    let mut task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Continue feature".to_string(),
            project_id: Some(project.id.clone()),
            ..Default::default()
        },
        now,
    )
    .expect("create task");
    task.handoff_note = Some("Tests pass except one edge case.".to_string());
    daemon.db.update_task(&task).expect("update handoff note");

    let delivered_id = append_task_message(
        &daemon.db,
        &task.id,
        "human",
        "Already delivered initial instruction.",
        None,
        None,
        None,
        now,
    )
    .expect("insert delivered human message");
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update task_messages set delivered_at = ? where id = ?",
                (now, delivered_id),
            )?;
            Ok(())
        })
        .expect("mark delivered");

    append_task_message(
        &daemon.db,
        &task.id,
        "assistant",
        "Implemented first pass.",
        None,
        None,
        None,
        now + 1,
    )
    .expect("insert assistant message");
    append_task_message(
        &daemon.db,
        &task.id,
        "human",
        "Please handle empty input too.",
        None,
        None,
        None,
        now + 2,
    )
    .expect("insert undelivered human message");

    let mut prior = daemon
        .db
        .insert_run(&NewRun {
            id: "prior-run-12345".to_string(),
            worker_id: worker.id.clone(),
            started_at: now,
            task_id: Some(task.id.clone()),
            project_id: Some(project.id.clone()),
            session_id: None,
            adapter_id: Some("claude-code".to_string()),
            model: None,
        })
        .expect("insert prior run");
    prior.outcome = Some("blocked".to_string());
    prior.note = Some("Paused after first pass".to_string());
    daemon.db.update_run(&prior).expect("update prior run");

    let ws_path = tmp.0.join("ws-slot");
    let warm = build_task_prompt(&daemon.rpc_state, &task, Some(&project), &ws_path, false, true);
    assert!(warm.contains("Please handle empty input too."));
    assert!(!warm.contains("Already delivered initial instruction."));

    let cold_succ =
        build_task_prompt(&daemon.rpc_state, &task, Some(&project), &ws_path, false, false);
    assert!(cold_succ.contains("## Prior run summary"));
    assert!(cold_succ.contains("Paused after first pass"));
    assert!(cold_succ.contains("Tests pass except one edge case."));
    assert!(cold_succ.contains("Implemented first pass."));

    daemon.shutdown().await;
}
