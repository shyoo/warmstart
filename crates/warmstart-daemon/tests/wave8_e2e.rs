//! Wave 8 end-to-end tests proving the wired live execution runtime inside `start_daemon`:
//! 1. `scheduler.tick` -> `prompt_dispatch` (worktree claim, scrubbed env, `/agent` token, stdin)
//!    -> mock CLI stream events + commit + `POST /agent` `agent.complete` -> `turn_handler`
//!    -> `auto_land` (checks + merge onto `main` + `task_commits` + branch cleanup).
//! 2. Clean exit (code 0) WITHOUT `agent.complete` parks work task as `awaiting_human` (never `completed`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::prompt_dispatch::DispatchOptions;
use warmstart_daemon::{start_daemon, DaemonConfig};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w8e2e-{tag}-{}-{}",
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

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Warmstart Test")
        .env("GIT_AUTHOR_EMAIL", "test@warmstart.local")
        .env("GIT_COMMITTER_NAME", "Warmstart Test")
        .env("GIT_COMMITTER_EMAIL", "test@warmstart.local")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("create repo dir");
    git_in(dir, &["init", "-b", "main"]);
    git_in(dir, &["config", "user.email", "test@warmstart.local"]);
    git_in(dir, &["config", "user.name", "Warmstart Test"]);
    std::fs::write(dir.join("README.md"), "# Seed\n").expect("write README");
    git_in(dir, &["add", "README.md"]);
    git_in(dir, &["commit", "-m", "initial commit"]);
}

async fn start_test_daemon(tmp: &TempDir) -> warmstart_daemon::RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        token: None,
        version: "0.3.18-w8e2e".to_string(),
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
    assert_eq!(val["ok"], true, "expected ok for {method}, got: {val}");
    val["result"].clone()
}

#[tokio::test]
async fn e2e_dispatch_stream_agent_complete_and_auto_land() {
    let tmp = TempDir::new("complete");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let tok = daemon.token.clone();

    let repo = tmp.0.join("repo");
    init_git_repo(&repo);
    std::fs::create_dir_all(repo.join(".warmstart")).unwrap();
    std::fs::write(
        repo.join(".warmstart").join("project.json"),
        json!({
            "schema_version": 1,
            "name": "E2EProj",
            "vcs": "git",
            "check": ["node --version"],
            "landing": { "target": "main", "finish": "commit-and-merge" },
            "workspaces": { "poolSize": 1 }
        })
        .to_string(),
    )
    .unwrap();
    git_in(&repo, &["add", ".warmstart/project.json"]);
    git_in(&repo, &["commit", "-m", "add project config"]);

    let project = rpc_ok(
        &client,
        port,
        &tok,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy(), "name": "E2EProj" })),
    )
    .await;
    let project_id = project["id"].as_str().unwrap().to_string();

    let iso_root = tmp.0.join("iso-claude");
    std::fs::create_dir_all(&iso_root).unwrap();
    let worker = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({
            "adapterId": "claude-code",
            "label": "E2E Claude",
            "enabled": true,
            "isolationRoot": iso_root.to_string_lossy(),
        })),
    )
    .await;
    let worker_id = worker["id"].as_str().unwrap().to_string();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update workers set identity_json = ? where id = ?",
                (r#"{"loggedIn":true}"#, &worker_id),
            )?;
            Ok(())
        })
        .expect("mark worker logged in");

    let node_bin = warmstart_os::which("node").expect("node must be on PATH");
    let script_path = tmp.0.join("mock-complete.cjs");
    std::fs::write(
        &script_path,
        r#"
const fs = require('node:fs');
const path = require('node:path');
const cp = require('node:child_process');
const readline = require('node:readline');

const rl = readline.createInterface({ input: process.stdin });
rl.once('line', async () => {
  const leaks = Object.keys(process.env).filter((k) => /^(CLAUDE|ANTHROPIC_)/i.test(k));
  if (leaks.length > 0) {
    process.stderr.write('leaked env: ' + leaks.join(',') + '\n');
    process.exit(2);
  }
  const agentUrl = process.env.WARMSTART_AGENT_URL;
  const agentToken = process.env.WARMSTART_AGENT_TOKEN;
  if (!agentUrl || !agentToken) {
    process.stderr.write('missing agent auth env\n');
    process.exit(3);
  }
  fs.writeFileSync(path.join(process.cwd(), 'e2e.txt'), 'wave8 end-to-end ok\n');
  cp.execFileSync('git', ['add', 'e2e.txt'], { stdio: 'inherit' });
  cp.execFileSync('git', ['commit', '-m', 'e2e work'], { stdio: 'inherit' });

  process.stdout.write(JSON.stringify({
    type: 'assistant',
    message: {
      model: 'claude-sonnet-5',
      content: [{ type: 'text', text: 'Implemented e2e.txt and committed it on the task branch.' }]
    }
  }) + '\n');

  const res = await fetch(agentUrl, {
    method: 'POST',
    headers: {
      'Authorization': 'Bearer ' + agentToken,
      'Content-Type': 'application/json'
    },
    body: JSON.stringify({
      id: 'e2e-complete-1',
      method: 'agent.complete',
      params: { summary: 'Added e2e.txt' }
    })
  });
  const body = await res.json();
  if (!body.ok) {
    process.stderr.write('agent.complete failed: ' + JSON.stringify(body) + '\n');
    process.exit(4);
  }

  process.stdout.write(JSON.stringify({
    type: 'result',
    is_error: false,
    result: 'Implemented e2e.txt and committed it on the task branch.',
    usage: { input_tokens: 120, output_tokens: 45, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 }
  }) + '\n');
  process.exit(0);
});
"#,
    )
    .expect("write mock-complete script");

    *daemon.rpc_state.dispatch_override.lock().unwrap() = Some(DispatchOptions {
        binary_override: Some(node_bin),
        extra_args: vec![script_path.to_string_lossy().into_owned()],
        is_trunk_override: None,
    });

    let task = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({
            "projectId": project_id,
            "title": "Wave 8 E2E task",
            "prompt": "Create e2e.txt and complete.",
        })),
    )
    .await;
    let task_id = task["id"].as_str().unwrap().to_string();

    let tick = rpc_ok(&client, port, &tok, "scheduler.tick", None).await;
    assert_eq!(tick["dispatched"], 1, "expected 1 dispatch: {tick}");

    // Poll until turn_handler finishes the run and auto_land merges onto main and records task_commits.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut detail = json!({});
    while Instant::now() < deadline {
        detail = rpc_ok(
            &client,
            port,
            &tok,
            "task.get",
            Some(json!({ "id": task_id })),
        )
        .await;
        let status = detail["task"]["status"].as_str().unwrap_or("");
        let commits = detail["commits"].as_array().map(Vec::len).unwrap_or(0);
        let run_ended = detail["runs"]
            .as_array()
            .and_then(|r| r.first())
            .and_then(|r| r["endedAt"].as_i64())
            .is_some();
        if status == "completed" && commits >= 1 && run_ended {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert_eq!(detail["task"]["status"], "completed", "{detail}");
    assert_eq!(
        detail["commits"].as_array().map(Vec::len),
        Some(1),
        "expected 1 landed commit: {detail}"
    );
    let e2e_path = repo.join("e2e.txt");
    assert!(e2e_path.is_file(), "expected e2e.txt on main after auto-land");
    assert_eq!(
        std::fs::read_to_string(&e2e_path).unwrap().replace("\r\n", "\n"),
        "wave8 end-to-end ok\n"
    );

    let run = &detail["runs"][0];
    assert!(run["endedAt"].is_number(), "expected endedAt on run: {run}");
    assert_eq!(run["outcome"], "completed", "{run}");
    assert_eq!(run["costModelId"], "anthropic.subscription.2026-08", "{run}");
    // Note: claude-code declares Metering::Transcript, so ClaudeDecoder emits Result without
    // StreamEvent::Usage; stream-metered adapters (antigravity-cli, openai-compatible) emit
    // cumulative StreamEvent::Usage (verified by `stream_usage_cumulative_replace_in_turn_handler`).

    let msgs = detail["messages"].as_array().expect("messages array");
    assert!(
        msgs.iter().any(|m| {
            m["role"] == "agent"
                && m["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Implemented e2e.txt")
        }),
        "expected closing assistant reply in task_messages: {msgs:?}"
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn stream_usage_cumulative_replace_in_turn_handler() {
    use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnTracker};
    use warmstart_db::{NewRun, NewSession, NewWorker};
    use warmstart_runner::RunnerEvent;
    use warmstart_workflow::lifecycle::{create_task, TaskCreateInput};

    let tmp = TempDir::new("stream-usage");
    let daemon = start_test_daemon(&tmp).await;
    let now = 1_700_000_000_000i64;
    let worker = daemon
        .db
        .insert_worker(&NewWorker {
            id: "w-stream".to_string(),
            adapter_id: "openai-compatible".to_string(),
            label: "Codex".to_string(),
            isolation_root: tmp.0.join("iso").to_string_lossy().into_owned(),
            created_at: now,
        })
        .unwrap();
    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Stream usage".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    daemon
        .db
        .insert_session(&NewSession {
            id: "s-stream".to_string(),
            worker_id: worker.id.clone(),
            adapter_id: "openai-compatible".to_string(),
            transport: "stream".to_string(),
            cwd: tmp.0.to_string_lossy().into_owned(),
            state: "live".to_string(),
            started_at: now,
            project_id: None,
            model: Some("gpt-5.6-luna".to_string()),
            effort: None,
        })
        .unwrap();
    daemon
        .db
        .insert_run(&NewRun {
            id: "r-stream".to_string(),
            worker_id: worker.id,
            started_at: now,
            task_id: Some(task.id.clone()),
            project_id: None,
            session_id: Some("s-stream".to_string()),
            adapter_id: Some("openai-compatible".to_string()),
            model: Some("gpt-5.6-luna".to_string()),
        })
        .unwrap();

    let mut turns = TurnTracker::default();
    // Matches warmstart_adapters::StreamEvent::Usage / AssistantText exact JSON wire shape.
    handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "s-stream".to_string(),
            event: json!({
                "kind": "usage",
                "usage": { "input": 50, "output": 10, "thinking": 0, "cacheRead": 5, "cacheWrite": 0 },
                "final": false
            }),
        },
        now + 100,
    );
    handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "s-stream".to_string(),
            event: json!({
                "kind": "usage",
                "usage": { "input": 120, "output": 45, "thinking": 0, "cacheRead": 15, "cacheWrite": 2 },
                "final": true
            }),
        },
        now + 200,
    );
    handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "s-stream".to_string(),
            event: json!({
                "kind": "assistant_text",
                "text": "Done via stream adapter.",
                "streamed": false
            }),
        },
        now + 250,
    );
    handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: "s-stream".to_string(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 300,
    );

    let run = daemon.db.get_run("r-stream").unwrap().unwrap();
    assert_eq!(run.input_tokens, 120);
    assert_eq!(run.output_tokens, 45);
    assert_eq!(run.cache_read_tokens, 15);
    assert_eq!(run.cache_write_tokens, 2);

    daemon.shutdown().await;
}

#[tokio::test]
async fn e2e_clean_exit_without_task_complete_parks_awaiting_human() {
    let tmp = TempDir::new("silent-exit");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let tok = daemon.token.clone();

    let repo = tmp.0.join("repo");
    init_git_repo(&repo);
    let initial_head = git_in(&repo, &["rev-parse", "HEAD"]);

    let project = rpc_ok(
        &client,
        port,
        &tok,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy(), "name": "SilentProj" })),
    )
    .await;
    let project_id = project["id"].as_str().unwrap().to_string();

    let iso_root = tmp.0.join("iso-claude");
    std::fs::create_dir_all(&iso_root).unwrap();
    let worker = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({
            "adapterId": "claude-code",
            "label": "Silent Claude",
            "enabled": true,
            "isolationRoot": iso_root.to_string_lossy(),
        })),
    )
    .await;
    let worker_id = worker["id"].as_str().unwrap().to_string();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update workers set identity_json = ? where id = ?",
                (r#"{"loggedIn":true}"#, &worker_id),
            )?;
            Ok(())
        })
        .expect("mark worker logged in");

    let node_bin = warmstart_os::which("node").expect("node must be on PATH");
    let script_path = tmp.0.join("mock-silent.cjs");
    std::fs::write(
        &script_path,
        r#"
const readline = require('node:readline');
const rl = readline.createInterface({ input: process.stdin });
rl.once('line', () => {
  process.stdout.write(JSON.stringify({
    type: 'assistant',
    message: { model: 'claude-sonnet-5', content: [{ type: 'text', text: 'Exited cleanly without signalling completion.' }] }
  }) + '\n');
  process.stdout.write(JSON.stringify({
    type: 'result',
    is_error: false,
    result: 'Exited cleanly without signalling completion.',
    usage: { input_tokens: 10, output_tokens: 5 }
  }) + '\n');
  process.exit(0);
});
"#,
    )
    .expect("write mock-silent script");

    *daemon.rpc_state.dispatch_override.lock().unwrap() = Some(DispatchOptions {
        binary_override: Some(node_bin),
        extra_args: vec![script_path.to_string_lossy().into_owned()],
        is_trunk_override: None,
    });

    let task = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({
            "projectId": project_id,
            "title": "Silent exit task",
            "prompt": "Do not call task_complete.",
        })),
    )
    .await;
    let task_id = task["id"].as_str().unwrap().to_string();

    let tick = rpc_ok(&client, port, &tok, "scheduler.tick", None).await;
    assert_eq!(tick["dispatched"], 1, "expected 1 dispatch: {tick}");

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut detail = json!({});
    while Instant::now() < deadline {
        detail = rpc_ok(
            &client,
            port,
            &tok,
            "task.get",
            Some(json!({ "id": task_id })),
        )
        .await;
        if detail["task"]["status"] == "awaiting_human" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert_eq!(detail["task"]["status"], "awaiting_human", "{detail}");
    assert_eq!(git_in(&repo, &["rev-parse", "HEAD"]), initial_head);

    daemon.shutdown().await;
}
