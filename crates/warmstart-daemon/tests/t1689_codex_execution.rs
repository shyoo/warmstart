//! End-to-end integration tests for `warmstart-daemon` running the Codex (`openai-compatible`) adapter:
//! 1. Spaced Windows `.CMD` shim + `-c mcp_servers.warmstart.*` quoting + stdin EOF + scrubbed env
//!    + Codex JSONL decoding + `agent.complete` + auto-land onto `main`.
//! 2. `sandboxed-only` worker receives `--sandbox workspace-write`, network access, and worktree `.git` grants.
//! 3. Non-zero exit records stderr diagnostics in `task_messages`, `hold_reason`, and `runs.note`.
//! 4. `worker.probe` preserves Codex `auth.json` identity and `models_cache.json` discovery.
//! 5. `probe_codex_cli_quota` works against a spaced `.CMD` `app-server` shim.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::prompt_dispatch::DispatchOptions;
use warmstart_daemon::runtime::quota_poller::probe_codex_cli_quota;
use warmstart_daemon::{start_daemon, DaemonConfig};
use warmstart_scheduler::eligibility::{check_eligibility, EligibilityPurpose};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        // Deliberately include spaces to mirror `C:\Users\First Last\...` paths on Windows.
        let dir = std::env::temp_dir().join(format!(
            "warmstart t1689 {tag} {}-{}",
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

fn init_project_repo(dir: &Path, name: &str) {
    std::fs::create_dir_all(dir).expect("create repo dir");
    git_in(dir, &["init", "-b", "main"]);
    git_in(dir, &["config", "user.email", "test@warmstart.local"]);
    git_in(dir, &["config", "user.name", "Warmstart Test"]);
    std::fs::write(dir.join("README.md"), "# Seed\n").expect("write README");
    std::fs::create_dir_all(dir.join(".warmstart")).expect("create .warmstart");
    std::fs::write(
        dir.join(".warmstart").join("project.json"),
        json!({
            "schema_version": 1,
            "name": name,
            "vcs": "git",
            "check": ["node --version"],
            "landing": { "target": "main", "finish": "commit-and-merge" },
            "workspaces": { "poolSize": 1 }
        })
        .to_string(),
    )
    .expect("write project.json");
    git_in(dir, &["add", "README.md", ".warmstart/project.json"]);
    git_in(dir, &["commit", "-m", "initial commit"]);
}

fn fake_jwt(payload: &Value) -> String {
    use std::fmt::Write;
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let bytes = serde_json::to_vec(payload).expect("serialize jwt payload");
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        let _ = write!(out, "{}", TABLE[((n >> 18) & 63) as usize] as char);
        let _ = write!(out, "{}", TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            let _ = write!(out, "{}", TABLE[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            let _ = write!(out, "{}", TABLE[(n & 63) as usize] as char);
        }
    }
    format!("hdr.{out}.sig")
}

fn seed_codex_home(iso_root: &Path) {
    std::fs::create_dir_all(iso_root).expect("create codex iso_root");
    let id_token = fake_jwt(&json!({
        "email": "codex-user@example.com",
        "https://api.openai.com/auth": {
            "chatgpt_plan_type": "plus",
            "chatgpt_subscription_active_until": "2027-02-01T00:00:00Z",
            "chatgpt_subscription_last_checked": "2026-12-26T00:00:00Z"
        }
    }));
    std::fs::write(
        iso_root.join("auth.json"),
        json!({ "tokens": { "id_token": id_token } }).to_string(),
    )
    .expect("write auth.json");
    std::fs::write(
        iso_root.join("models_cache.json"),
        json!({
            "models": [
                {
                    "slug": "gpt-6.2-sol",
                    "visibility": "list",
                    "display_name": "GPT-6.2-Sol",
                    "supported_reasoning_levels": [
                        { "effort": "low" },
                        { "effort": "medium" },
                        { "effort": "high" }
                    ]
                },
                {
                    "slug": "gpt-6-luna",
                    "visibility": "list",
                    "display_name": "GPT-6-Luna",
                    "supported_reasoning_levels": [
                        { "effort": "low" },
                        { "effort": "medium" }
                    ]
                },
                { "slug": "hidden-internal", "visibility": "hide" }
            ]
        })
        .to_string(),
    )
    .expect("write models_cache.json");
}

fn write_spaced_codex_shim(parent: &Path, js_path: &Path) -> PathBuf {
    let node_bin = warmstart_os::which("node").expect("node must be on PATH");
    let shim_dir = parent.join("User With Space").join("npm");
    std::fs::create_dir_all(&shim_dir).expect("create spaced shim dir");
    if cfg!(windows) {
        let shim = shim_dir.join("codex.CMD");
        std::fs::write(
            &shim,
            format!(
                "@ECHO off\r\n\"{}\" \"{}\" %*\r\n",
                node_bin.display(),
                js_path.display()
            ),
        )
        .expect("write codex.CMD");
        shim
    } else {
        let shim = shim_dir.join("codex");
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\nexec \"{}\" \"{}\" \"$@\"\n",
                node_bin.display(),
                js_path.display()
            ),
        )
        .expect("write codex sh shim");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&shim).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&shim, perms).unwrap();
        }
        shim
    }
}

async fn start_test_daemon(tmp: &TempDir) -> warmstart_daemon::RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data dir")),
        port: 0,
        token: None,
        version: "0.3.18-t1689".to_string(),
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

async fn create_codex_worker(
    daemon: &warmstart_daemon::RunningDaemon,
    client: &reqwest::Client,
    iso_root: &Path,
    authority: &str,
) -> String {
    seed_codex_home(iso_root);
    let worker = rpc_ok(
        client,
        daemon.port,
        &daemon.token,
        "worker.create",
        Some(json!({
            "adapterId": "openai-compatible",
            "label": "CodexTest",
            "enabled": true,
            "isolationRoot": iso_root.to_string_lossy(),
            "defaultModel": "gpt-6.2-sol",
            "defaultEffort": "medium",
        })),
    )
    .await;
    let worker_id = worker["id"].as_str().unwrap().to_string();
    rpc_ok(
        client,
        daemon.port,
        &daemon.token,
        "worker.update",
        Some(json!({
            "id": worker_id,
            "unattendedAuthority": authority,
        })),
    )
    .await;
    worker_id
}

#[tokio::test]
async fn codex_e2e_spaced_cmd_shim_stdin_eof_mcp_args_and_auto_land() {
    let tmp = TempDir::new("e2e");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let repo = tmp.0.join("repo");
    init_project_repo(&repo, "CodexE2E");

    let project = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy(), "name": "CodexE2E" })),
    )
    .await;
    let project_id = project["id"].as_str().unwrap().to_string();

    let iso_root = tmp.0.join("codex home");
    let worker_id = create_codex_worker(&daemon, &client, &iso_root, "full-user").await;

    let capture_path = tmp.0.join("captured-codex.json");
    let js_path = tmp.0.join("mock-codex.cjs");
    std::fs::write(
        &js_path,
        format!(
            r#"
const fs = require('node:fs');
const path = require('node:path');
const cp = require('node:child_process');

let prompt = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => {{ prompt += chunk; }});
process.stdin.on('end', async () => {{
  const leaks = Object.keys(process.env).filter((k) => /^(CLAUDE|ANTHROPIC_|OPENAI_API_KEY$|CODEX_API_KEY$)/i.test(k));
  const gitCfg = {{}};
  const count = Number(process.env.GIT_CONFIG_COUNT || 0);
  for (let i = 0; i < count; i++) {{
    gitCfg[process.env['GIT_CONFIG_KEY_' + i]] = process.env['GIT_CONFIG_VALUE_' + i];
  }}
  fs.writeFileSync({}, JSON.stringify({{
    argv: process.argv.slice(2),
    prompt,
    codexHome: process.env.CODEX_HOME,
    leaks,
    gitCfg,
    cwd: process.cwd(),
  }}, null, 2));

  if (leaks.length > 0) {{
    process.stderr.write('leaked env: ' + leaks.join(',') + '\n');
    process.exit(2);
  }}
  const agentUrl = process.env.WARMSTART_AGENT_URL;
  const agentToken = process.env.WARMSTART_AGENT_TOKEN;
  if (!agentUrl || !agentToken) {{
    process.stderr.write('missing agent auth env\n');
    process.exit(3);
  }}

  fs.writeFileSync(path.join(process.cwd(), 'codex-ok.txt'), 't1689 codex e2e ok\n');
  cp.execFileSync('git', ['add', 'codex-ok.txt'], {{ stdio: 'inherit' }});
  cp.execFileSync('git', ['commit', '-m', 'codex e2e work'], {{ stdio: 'inherit' }});

  process.stdout.write(JSON.stringify({{ type: 'thread.started', thread_id: 'thr-t1689' }}) + '\n');
  process.stdout.write(JSON.stringify({{ type: 'turn.started' }}) + '\n');
  process.stdout.write(JSON.stringify({{
    type: 'item.completed',
    item: {{ id: 'm1', type: 'agent_message', phase: 'final_answer', text: 'Codex finished and committed codex-ok.txt.' }}
  }}) + '\n');

  const res = await fetch(agentUrl, {{
    method: 'POST',
    headers: {{ 'Authorization': 'Bearer ' + agentToken, 'Content-Type': 'application/json' }},
    body: JSON.stringify({{ id: 'codex-complete-1', method: 'agent.complete', params: {{ summary: 'Added codex-ok.txt' }} }})
  }});
  const body = await res.json();
  if (!body.ok) {{
    process.stderr.write('agent.complete failed: ' + JSON.stringify(body) + '\n');
    process.exit(4);
  }}

  process.stdout.write(JSON.stringify({{
    type: 'turn.completed',
    usage: {{ input_tokens: 200, cached_input_tokens: 50, output_tokens: 30 }}
  }}) + '\n');
  process.exit(0);
}});
"#,
            serde_json::to_string(&capture_path.to_string_lossy().into_owned()).unwrap()
        ),
    )
    .expect("write mock-codex.cjs");

    let shim = write_spaced_codex_shim(&tmp.0, &js_path);
    *daemon.rpc_state.dispatch_override.lock().unwrap() = Some(DispatchOptions {
        binary_override: Some(shim),
        extra_args: Vec::new(),
        is_trunk_override: None,
    });

    let task = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.create",
        Some(json!({
            "projectId": project_id,
            "title": "Codex E2E task",
            "prompt": "Create codex-ok.txt and complete.",
            "constraints": { "workerId": worker_id, "model": "gpt-6.2-sol", "effort": "medium" },
        })),
    )
    .await;
    let task_id = task["id"].as_str().unwrap().to_string();

    let _ = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "scheduler.tick",
        None,
    )
    .await;

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut final_task = Value::Null;
    let mut last_fetched = Value::Null;
    while Instant::now() < deadline {
        let fetched = rpc_ok(
            &client,
            daemon.port,
            &daemon.token,
            "task.get",
            Some(json!({ "id": task_id })),
        )
        .await;
        last_fetched = fetched.clone();
        if fetched["task"]["status"] == "completed"
            && fetched["task"]["landedHeadSha"].is_string()
        {
            final_task = fetched;
            break;
        }
        if fetched["task"]["status"] == "awaiting_human" {
            panic!("codex task unexpectedly parked awaiting_human: {fetched}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        final_task["task"]["status"], "completed",
        "expected task completed and landed within timeout; last_fetched={last_fetched}"
    );
    assert!(repo.join("codex-ok.txt").is_file(), "expected auto-landed file");

    let captured: Value =
        serde_json::from_str(&std::fs::read_to_string(&capture_path).expect("read capture"))
            .expect("parse capture");
    let argv: Vec<&str> = captured["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(argv.starts_with(&["exec", "--json"]), "argv: {argv:?}");
    assert!(
        argv.contains(&"--dangerously-bypass-approvals-and-sandbox"),
        "expected full-user bypass flag, argv: {argv:?}"
    );
    assert!(!argv.contains(&"--sandbox"), "argv: {argv:?}");
    assert!(argv.contains(&"--skip-git-repo-check"), "argv: {argv:?}");
    assert!(argv.windows(2).any(|w| w == ["--model", "gpt-6.2-sol"]), "argv: {argv:?}");
    assert!(
        argv.windows(2)
            .any(|w| w == ["-c", "model_reasoning_effort=medium"]),
        "argv: {argv:?}"
    );
    assert!(
        argv.iter().any(|a| a.starts_with("mcp_servers.warmstart.command=")),
        "expected quoted MCP override preserved across spaced shim, argv: {argv:?}"
    );
    assert!(
        argv.iter().any(|a| a.contains("WARMSTART_DATA_DIR=") && a.contains("data dir")),
        "expected spaced WARMSTART_DATA_DIR preserved across shim, argv: {argv:?}"
    );
    assert_eq!(captured["leaks"].as_array().unwrap().len(), 0);
    assert!(warmstart_os::same_path(
        captured["codexHome"].as_str().unwrap(),
        &iso_root
    ));
    if cfg!(windows) {
        assert_eq!(captured["gitCfg"]["http.sslBackend"], "openssl");
    }
    let prompt = captured["prompt"].as_str().unwrap();
    assert!(prompt.contains("Create codex-ok.txt and complete."));
    assert!(!prompt.trim_start().starts_with('{'), "codex prompt must be raw text, not JSON envelope");

    // Usage recorded from turn.completed (input = 200 - 50 cached = 150).
    let run = &final_task["runs"][0];
    assert_eq!(run["inputTokens"], 150, "run: {run}");
    assert_eq!(run["cacheReadTokens"], 50, "run: {run}");
    assert_eq!(run["outputTokens"], 30, "run: {run}");

    let _ = worker_id;
    daemon.shutdown().await;
}

#[tokio::test]
async fn codex_sandboxed_only_passes_sandbox_network_and_worktree_git_grants() {
    let tmp = TempDir::new("sandboxed");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let repo = tmp.0.join("repo");
    init_project_repo(&repo, "CodexSandbox");

    let project = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy(), "name": "CodexSandbox" })),
    )
    .await;
    let project_id = project["id"].as_str().unwrap().to_string();

    let iso_root = tmp.0.join("codex sandbox home");
    let _worker_id = create_codex_worker(&daemon, &client, &iso_root, "sandboxed-only").await;

    let capture_path = tmp.0.join("captured-sandbox.json");
    let js_path = tmp.0.join("mock-sandbox.cjs");
    std::fs::write(
        &js_path,
        format!(
            r#"
const fs = require('node:fs');
process.stdin.resume();
process.stdin.on('end', () => {{
  fs.writeFileSync({}, JSON.stringify({{ argv: process.argv.slice(2), cwd: process.cwd() }}));
  process.exit(0);
}});
"#,
            serde_json::to_string(&capture_path.to_string_lossy().into_owned()).unwrap()
        ),
    )
    .expect("write mock-sandbox.cjs");
    let shim = write_spaced_codex_shim(&tmp.0, &js_path);
    *daemon.rpc_state.dispatch_override.lock().unwrap() = Some(DispatchOptions {
        binary_override: Some(shim),
        extra_args: Vec::new(),
        is_trunk_override: None,
    });

    let task = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.create",
        Some(json!({
            "projectId": project_id,
            "title": "Sandboxed codex task",
            "prompt": "Check sandbox flags.",
        })),
    )
    .await;
    let task_id = task["id"].as_str().unwrap().to_string();
    let _ = rpc_ok(&client, daemon.port, &daemon.token, "scheduler.tick", None).await;

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && !capture_path.is_file() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(capture_path.is_file(), "mock codex should have run and observed EOF");
    let captured: Value =
        serde_json::from_str(&std::fs::read_to_string(&capture_path).unwrap()).unwrap();
    let argv: Vec<&str> = captured["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        argv.windows(2).any(|w| w == ["--sandbox", "workspace-write"]),
        "expected workspace-write sandbox, argv: {argv:?}"
    );
    assert!(
        argv.windows(2)
            .any(|w| w == ["-c", "sandbox_workspace_write.network_access=true"]),
        "expected network access override, argv: {argv:?}"
    );
    assert!(
        !argv.contains(&"--dangerously-bypass-approvals-and-sandbox"),
        "sandboxed-only must never bypass sandbox, argv: {argv:?}"
    );

    let add_dirs: Vec<&str> = argv
        .windows(2)
        .filter(|w| w[0] == "--add-dir")
        .map(|w| w[1])
        .collect();
    let trunk_git = std::fs::canonicalize(repo.join(".git"))
        .map(warmstart_os::canonical_path)
        .unwrap_or_else(|_| repo.join(".git"));
    assert!(
        add_dirs.iter().any(|d| warmstart_os::same_path(d, &trunk_git)),
        "expected trunk .git grant ({}) in --add-dir, got: {add_dirs:?}",
        trunk_git.display()
    );
    assert!(
        add_dirs
            .iter()
            .any(|d| d.to_ascii_lowercase().contains("worktrees")),
        "expected worktree gitdir grant in --add-dir, got: {add_dirs:?}"
    );

    // Wait briefly for task to settle cleanly as awaiting_human (no task_complete).
    let settle_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < settle_deadline {
        let t = rpc_ok(
            &client,
            daemon.port,
            &daemon.token,
            "task.get",
            Some(json!({ "id": task_id })),
        )
        .await;
        if t["task"]["status"] == "awaiting_human" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    daemon.shutdown().await;
}

#[tokio::test]
async fn codex_nonzero_exit_records_stderr_diagnostics() {
    let tmp = TempDir::new("stderr");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let repo = tmp.0.join("repo");
    init_project_repo(&repo, "CodexDiag");

    let project = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy(), "name": "CodexDiag" })),
    )
    .await;
    let project_id = project["id"].as_str().unwrap().to_string();

    let iso_root = tmp.0.join("codex diag home");
    let _worker_id = create_codex_worker(&daemon, &client, &iso_root, "full-user").await;

    let js_path = tmp.0.join("mock-fail.cjs");
    std::fs::write(
        &js_path,
        r#"
process.stderr.write("codex boom: synthetic failure sentinel\n");
process.exit(1);
"#,
    )
    .expect("write mock-fail.cjs");
    let shim = write_spaced_codex_shim(&tmp.0, &js_path);
    *daemon.rpc_state.dispatch_override.lock().unwrap() = Some(DispatchOptions {
        binary_override: Some(shim),
        extra_args: Vec::new(),
        is_trunk_override: None,
    });

    let task = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.create",
        Some(json!({
            "projectId": project_id,
            "title": "Failing codex task",
            "prompt": "Trigger failure.",
        })),
    )
    .await;
    let task_id = task["id"].as_str().unwrap().to_string();
    let _ = rpc_ok(&client, daemon.port, &daemon.token, "scheduler.tick", None).await;

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut final_task = Value::Null;
    let mut last_fetched = Value::Null;
    while Instant::now() < deadline {
        let fetched = rpc_ok(
            &client,
            daemon.port,
            &daemon.token,
            "task.get",
            Some(json!({ "id": task_id })),
        )
        .await;
        last_fetched = fetched.clone();
        if fetched["task"]["status"] == "awaiting_human" {
            final_task = fetched;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert_eq!(
        final_task["task"]["status"], "awaiting_human",
        "last_fetched={last_fetched}"
    );
    let hold_reason = final_task["task"]["holdReason"].as_str().unwrap_or("");
    assert!(
        hold_reason.contains("synthetic failure sentinel"),
        "expected stderr diagnostic in holdReason, got: {hold_reason}"
    );
    let run_note = final_task["runs"][0]["note"].as_str().unwrap_or("");
    assert!(
        run_note.contains("synthetic failure sentinel"),
        "expected stderr diagnostic in runs.note, got: {run_note}"
    );
    let has_msg = final_task["messages"].as_array().unwrap().iter().any(|m| {
        m["role"] == "system"
            && m["text"]
                .as_str()
                .is_some_and(|t| t.contains("synthetic failure sentinel"))
    });
    assert!(has_msg, "expected stderr diagnostic in task_messages: {final_task}");

    daemon.shutdown().await;
}

#[tokio::test]
async fn codex_worker_probe_preserves_identity_and_models() {
    let tmp = TempDir::new("probe");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let iso_root = tmp.0.join("codex probe home");
    let worker_id = create_codex_worker(&daemon, &client, &iso_root, "full-user").await;

    let worker_before = daemon
        .db
        .get_worker(&worker_id)
        .unwrap()
        .expect("worker exists");
    let ident_before: Value =
        serde_json::from_str(worker_before.identity_json.as_deref().unwrap()).unwrap();
    assert_eq!(ident_before["loggedIn"], true);
    assert_eq!(ident_before["account"], "codex-user@example.com");
    assert_eq!(ident_before["subscriptionType"], "Plus");
    assert_eq!(ident_before["availableModels"], json!(["gpt-6.2-sol", "gpt-6-luna"]));
    assert_eq!(ident_before["discoveredModels"].as_array().unwrap().len(), 2);

    // `worker.probe` must refresh identity without wiping Codex auth or discovered models.
    let _ = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "worker.probe",
        Some(json!({ "id": worker_id })),
    )
    .await;

    let worker_after = daemon
        .db
        .get_worker(&worker_id)
        .unwrap()
        .expect("worker exists");
    let ident_after: Value =
        serde_json::from_str(worker_after.identity_json.as_deref().unwrap()).unwrap();
    assert_eq!(ident_after["loggedIn"], true, "identity: {ident_after}");
    assert_eq!(ident_after["account"], "codex-user@example.com");
    assert_eq!(ident_after["subscriptionType"], "Plus");
    // On hosts with `codex` installed, `worker.probe` runs `codex debug models` (force discovery)
    // and returns the live catalog; otherwise it falls back to `models_cache.json`.
    let after_avail: Vec<&str> = ident_after["availableModels"]
        .as_array()
        .expect("availableModels array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        after_avail.contains(&"gpt-6.2-sol") && after_avail.contains(&"gpt-6-luna"),
        "expected seeded models preserved or present in live discovery: {after_avail:?}"
    );
    assert!(
        ident_after["discoveredModels"]
            .as_array()
            .is_some_and(|arr| arr.len() >= 2),
        "expected discoveredModels preserved: {ident_after}"
    );

    let acc = warmstart_daemon::scheduler_loop::build_account_eligibility(
        &worker_after,
        &daemon.rpc_state.adapters,
    );
    if acc.adapter.installed {
        assert!(
            check_eligibility(&acc, EligibilityPurpose::Work).is_none(),
            "codex worker should remain eligible after worker.probe"
        );
    }

    daemon.shutdown().await;
}

#[test]
fn codex_quota_probe_via_spaced_cmd_shim() {
    let tmp = TempDir::new("quota");
    let js_path = tmp.0.join("mock-app-server.cjs");
    std::fs::write(
        &js_path,
        r#"
const readline = require('node:readline');
if (process.argv[2] !== 'app-server') {
  process.stderr.write('unexpected argv: ' + JSON.stringify(process.argv.slice(2)) + '\n');
  process.exit(2);
}
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: {} }) + '\n');
  } else if (msg.method === 'account/rateLimits/read') {
    process.stdout.write(JSON.stringify({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        rateLimits: {
          primary: { used_percent: 12, window_minutes: 300, resets_at: 1800000000 },
          secondary: { used_percent: 34, window_minutes: 10080, resets_at: 1800500000 }
        }
      }
    }) + '\n');
    process.exit(0);
  }
});
"#,
    )
    .expect("write mock-app-server.cjs");
    let shim = write_spaced_codex_shim(&tmp.0, &js_path);
    let iso_root = tmp.0.join("codex quota home");
    std::fs::create_dir_all(&iso_root).unwrap();

    let snap = probe_codex_cli_quota(&shim, &iso_root, "w-codex", Duration::from_secs(10), 1_798_000_000_000)
        .expect("probe_codex_cli_quota via spaced shim");
    assert_eq!(snap.windows.len(), 2);
    assert_eq!(snap.windows[0].id, "5h");
    assert_eq!(snap.windows[0].percent, 12.0);
    assert_eq!(snap.windows[1].id, "7d");
    assert_eq!(snap.windows[1].percent, 34.0);
}
