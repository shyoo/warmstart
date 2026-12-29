#![allow(dead_code)]
//! Shared zero-token integration-test harness for `warmstart-daemon` vertical-slice E2E suites.
//!
//! Provides:
//! - `TempDir`: canonical temp directory removed automatically on drop.
//! - `TestGitRepo`: bare `origin` remote + working checkout on `main` (always strips `GIT_DIR` /
//!   `GIT_WORK_TREE` so inherited Git env never leaks into fixtures).
//! - `MockCli`: cross-platform scriptable CLI queue (`.mjs` + `.cmd` / `.sh` wrapper) supporting
//!   `Conversation`, `Once`, and `AgentCli` stream shapes, real HTTP calls to `$WARMSTART_AGENT_URL`,
//!   file edits + git commits, controlled exit codes, and prompt capture for assertions.
//! - Daemon/RPC/DB seeding helpers matching project conventions (synthetic workers default to
//!   `enabled = false` unless paired with a `binary_override`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::prompt_dispatch::DispatchOptions;
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::{NewProject, NewWorker, Project, Worker};
use warmstart_protocol::{QuotaSnapshot, QuotaSource, QuotaWindow};

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let dir = warmstart_os::canonical_path(base.join(format!("ws-e2e-{tag}-{short_id}")));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

pub fn repo_costmodels_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels")
}

pub fn git_cmd(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed in {}: {}",
        args,
        cwd.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub struct TestGitRepo {
    pub bare_origin: PathBuf,
    pub work: PathBuf,
}

impl TestGitRepo {
    pub fn init(parent: &Path, name: &str) -> Self {
        let bare_origin = parent.join(format!("{name}-origin.git"));
        let work = parent.join(name);
        std::fs::create_dir_all(&bare_origin).expect("create bare origin");
        std::fs::create_dir_all(&work).expect("create work repo");

        git_cmd(&bare_origin, &["init", "--bare", "-b", "main"]);
        git_cmd(&work, &["init", "-b", "main"]);
        git_cmd(&work, &["config", "user.email", "e2e@warmstart.test"]);
        git_cmd(&work, &["config", "user.name", "Warmstart E2E"]);
        std::fs::write(work.join("README.md"), "# E2E fixture\n").expect("write README");
        std::fs::create_dir_all(work.join("src")).expect("mkdir src");
        std::fs::write(work.join("src/index.ts"), "export const ok = true\n").expect("write src");
        git_cmd(&work, &["add", "."]);
        git_cmd(&work, &["commit", "-m", "initial commit"]);
        git_cmd(
            &work,
            &["remote", "add", "origin", &bare_origin.to_string_lossy()],
        );
        git_cmd(&work, &["push", "-u", "origin", "main"]);
        Self { bare_origin, work }
    }
}

/// One scripted invocation consumed by the cross-platform `MockCli` queue.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MockCliScenario {
    /// Lines emitted to stdout (JSON strings or plain text).
    #[serde(default)]
    pub stdout_lines: Vec<String>,
    /// Optional agent HTTP calls executed against `$WARMSTART_AGENT_URL` using `$WARMSTART_AGENT_TOKEN`.
    #[serde(default)]
    pub agent_calls: Vec<MockAgentCall>,
    /// Optional file edits `(relative_path, content)` written in cwd before exiting.
    #[serde(default)]
    pub write_files: Vec<(String, String)>,
    /// When true, `git add` + `git commit` any written files in cwd.
    #[serde(default)]
    pub commit_message: Option<String>,
    /// Optional delay before exiting (ms).
    #[serde(default)]
    pub delay_ms: u64,
    /// Process exit code (default 0).
    #[serde(default)]
    pub exit_code: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MockAgentCall {
    pub method: String,
    pub params: Value,
}

pub struct MockCli {
    pub wrapper: PathBuf,
    pub queue_file: PathBuf,
    pub capture_dir: PathBuf,
}

impl MockCli {
    pub fn create(dir: &Path, name: &str, scenarios: &[MockCliScenario]) -> Self {
        let cli_dir = dir.join(format!("mock-cli-{name}"));
        let capture_dir = cli_dir.join("captures");
        std::fs::create_dir_all(&capture_dir).expect("create mock cli dir");
        let queue_file = cli_dir.join("queue.json");
        std::fs::write(
            &queue_file,
            serde_json::to_string_pretty(scenarios).expect("serialize scenarios"),
        )
        .expect("write queue.json");

        let script = cli_dir.join("mock.mjs");
        let script_body = r#"import { execFileSync } from 'node:child_process'
import { mkdirSync, readFileSync, writeFileSync, existsSync } from 'node:fs'
import { dirname, join } from 'node:path'

const queuePath = process.argv[2]
const captureDir = process.argv[3]
const cliArgs = process.argv.slice(4)

let stdinText = ''
try {
  stdinText = readFileSync(0, 'utf8')
} catch {}

mkdirSync(captureDir, { recursive: true })
const seqPath = join(captureDir, 'count.txt')
const idx = existsSync(seqPath) ? Number(readFileSync(seqPath, 'utf8').trim() || '0') : 0
writeFileSync(seqPath, String(idx + 1))
writeFileSync(
  join(captureDir, `call-${idx}.json`),
  JSON.stringify({ idx, args: cliArgs, stdin: stdinText, cwd: process.cwd(), envAgentUrl: process.env.WARMSTART_AGENT_URL ?? null }, null, 2)
)

const queue = JSON.parse(readFileSync(queuePath, 'utf8'))
const scenario = queue.shift() ?? { stdoutLines: [], agentCalls: [], writeFiles: [], exitCode: 0 }
writeFileSync(queuePath, JSON.stringify(queue, null, 2))

if (scenario.delayMs > 0) {
  await new Promise((r) => setTimeout(r, scenario.delayMs))
}

for (const [rel, content] of scenario.writeFiles ?? []) {
  const full = join(process.cwd(), rel)
  mkdirSync(dirname(full), { recursive: true })
  writeFileSync(full, content)
}
if (scenario.commitMessage) {
  const env = { ...process.env }
  delete env.GIT_DIR
  delete env.GIT_WORK_TREE
  execFileSync('git', ['config', 'user.email', 'mock@warmstart.test'], { env, stdio: 'ignore' })
  execFileSync('git', ['config', 'user.name', 'Mock CLI'], { env, stdio: 'ignore' })
  execFileSync('git', ['add', '.'], { env, stdio: 'ignore' })
  execFileSync('git', ['commit', '-m', scenario.commitMessage], { env, stdio: 'ignore' })
}

for (const call of scenario.agentCalls ?? []) {
  const url = process.env.WARMSTART_AGENT_URL
  const token = process.env.WARMSTART_AGENT_TOKEN
  if (url && token) {
    const res = await fetch(url, {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        authorization: `Bearer ${token}`
      },
      body: JSON.stringify({ id: String(idx), method: call.method, params: call.params })
    })
    const body = await res.text()
    writeFileSync(join(captureDir, `agent-${idx}-${call.method.replaceAll('.', '_')}.json`), body)
  }
}

for (const line of scenario.stdoutLines ?? []) {
  process.stdout.write(line + '\n')
}

process.exit(scenario.exitCode ?? 0)
"#;
        std::fs::write(&script, script_body).expect("write mock.mjs");

        let wrapper = if cfg!(windows) {
            let p = cli_dir.join(format!("{name}.cmd"));
            let body = format!(
                "@echo off\r\nnode \"{}\" \"{}\" \"{}\" %*\r\n",
                script.display(),
                queue_file.display(),
                capture_dir.display()
            );
            std::fs::write(&p, body).expect("write .cmd wrapper");
            p
        } else {
            let p = cli_dir.join(name);
            let body = format!(
                "#!/bin/sh\nexec node '{}' '{}' '{}' \"$@\"\n",
                script.display(),
                queue_file.display(),
                capture_dir.display()
            );
            std::fs::write(&p, body).expect("write .sh wrapper");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&p).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&p, perms).unwrap();
            }
            p
        };

        Self {
            wrapper,
            queue_file,
            capture_dir,
        }
    }

    pub fn push_scenarios(&self, extra: &[MockCliScenario]) {
        let mut queue: Vec<Value> = std::fs::read_to_string(&self.queue_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        for sc in extra {
            queue.push(serde_json::to_value(sc).expect("serialize scenario"));
        }
        std::fs::write(
            &self.queue_file,
            serde_json::to_string_pretty(&queue).expect("serialize queue"),
        )
        .expect("update queue.json");
    }

    pub fn read_captures(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for idx in 0..64 {
            let p = self.capture_dir.join(format!("call-{idx}.json"));
            if !p.exists() {
                break;
            }
            let raw = std::fs::read_to_string(p).expect("read capture");
            out.push(serde_json::from_str(&raw).expect("parse capture json"));
        }
        out
    }

    pub fn dispatch_options(&self) -> DispatchOptions {
        DispatchOptions {
            binary_override: Some(self.wrapper.clone()),
            ..Default::default()
        }
    }
}

pub async fn start_test_daemon(tmp: &TempDir, tag: &str) -> RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.path().join(format!("d-{tag}"))),
        port: 0,
        token: None,
        version: format!("0.3.18-{tag}"),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
    })
    .await
    .expect("start daemon")
}

pub async fn rpc_raw(daemon: &RunningDaemon, method: &str, params: Option<Value>) -> Value {
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/rpc", daemon.port);
    let mut body = json!({
        "id": Uuid::new_v4().to_string(),
        "method": method,
    });
    if let Some(p) = params {
        body["params"] = p;
    }
    client
        .post(url)
        .bearer_auth(&daemon.token)
        .json(&body)
        .send()
        .await
        .expect("send rpc")
        .json()
        .await
        .expect("parse rpc json")
}

pub async fn rpc_ok(daemon: &RunningDaemon, method: &str, params: Option<Value>) -> Value {
    let val = rpc_raw(daemon, method, params).await;
    assert_eq!(val["ok"], true, "rpc {method} failed: {val}");
    val["result"].clone()
}

pub fn seed_worker(
    daemon: &RunningDaemon,
    tmp: &TempDir,
    label: &str,
    adapter_id: &str,
    default_model: &str,
    enabled: bool,
) -> Worker {
    let now = now_ms();
    let mut w = daemon
        .db
        .insert_worker(&NewWorker {
            id: format!("w-{}", Uuid::new_v4().simple()),
            adapter_id: adapter_id.to_string(),
            label: label.to_string(),
            isolation_root: tmp
                .path()
                .join(format!("iso-{label}"))
                .to_string_lossy()
                .into_owned(),
            created_at: now,
        })
        .expect("insert worker");
    w.enabled = enabled;
    w.max_concurrent = 2;
    w.default_model = Some(default_model.to_string());
    w.identity_json = Some(json!({ "loggedIn": true, "setupComplete": true }).to_string());
    daemon.db.update_worker(&w).expect("update worker");
    w
}

pub fn seed_project(daemon: &RunningDaemon, name: &str, root: &Path) -> Project {
    let now = now_ms();
    let p = daemon
        .db
        .insert_project(&NewProject {
            id: format!("p-{}", Uuid::new_v4().simple()),
            name: name.to_string(),
            root: root.to_string_lossy().into_owned(),
            vcs: "git".to_string(),
            created_at: now,
        })
        .expect("insert project");
    p
}

pub fn seed_quota(daemon: &RunningDaemon, worker_id: &str, windows: Vec<QuotaWindow>, sampled_at: i64) {
    daemon
        .db
        .put_quota_snapshot(&QuotaSnapshot {
            worker_id: worker_id.to_string(),
            windows,
            sampled_at,
            source: QuotaSource::Cli,
            error: None,
            vendor_silent: None,
        })
        .expect("insert quota snapshot");
}

pub async fn wait_until<F>(timeout: Duration, desc: &str, mut pred: F)
where
    F: FnMut() -> bool,
{
    let start = Instant::now();
    while start.elapsed() < timeout {
        if pred() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out after {timeout:?} waiting for: {desc}");
}
