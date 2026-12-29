//! Wave 10 live vendor quota probing and periodic zero-token `QuotaPoller`.
//!
//! Mirrors `src/daemon/quota.ts` and vendor readers in
//! `src/daemon/adapters/{claude-code,openai-compatible,antigravity-cli,muse-code}.ts` (v0.3.18):
//! - Zero-token probes only — NEVER invokes `claude -p /usage`.
//! - Tracks per-worker attempt timestamps so failing workers back off without starving siblings.
//! - Empty/failed probes NEVER overwrite an existing unexpired DB snapshot (t1548).
//! - Routes strictly by adapter capabilities (`quota_probe` / `spend_probe`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::DateTime;
use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_adapters::capabilities::{QuotaProbe, SpendProbe, Transport};
use warmstart_adapters::{Adapter, PlanContext, SpawnRequest, UsageRefresh, UsageRefreshAnswer};
use warmstart_cost::{stamp_quota_freshness, window_expired};
use warmstart_os::{hide_window, launchable, spawn_env, which};
use warmstart_protocol::{QuotaSnapshot, QuotaSource, QuotaWindow};
use warmstart_pty::{PtyConfig, PtyEvent, PtySession, QueryConfig};

pub use warmstart_adapters::adapters::antigravity::{
    detect_agy_usage_unavailable, parse_agy_usage_screen,
};
pub use warmstart_adapters::adapters::muse::parse_muse_usage_screen;

use crate::rpc::workers::dated_quota_to_flat_json;
use crate::rpc::RpcState;

/// Shortest gap between automatic refresh attempts for one worker (10 minutes).
pub const REFRESH_BACKOFF_MS: i64 = 10 * 60 * 1000;

/// Floor between forced manual probe attempts for one worker (60 seconds).
pub const MIN_FORCED_GAP_MS: i64 = 60_000;

/// Poll cadence while waiting for a screen-answered `/usage` panel to draw.
const SCREEN_PROBE_POLL_MS: u64 = 500;

/// Minimum interval between re-sending a screen-answered `/usage` command.
const SCREEN_PROBE_RETRY_MS: u64 = 5_000;

/// Default timeout for `codex app-server` `account/rateLimits/read`.
const CODEX_APP_SERVER_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, Default)]
struct AttemptState {
    at: i64,
    in_flight: bool,
}

#[derive(Default)]
struct PollerInner {
    attempts: HashMap<String, AttemptState>,
}

/// Thread-safe tracker of per-worker quota probe attempt timestamps and in-flight state.
#[derive(Clone, Default)]
pub struct QuotaPoller {
    inner: Arc<Mutex<PollerInner>>,
}

impl QuotaPoller {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn last_attempt(&self, worker_id: &str) -> Option<i64> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.attempts.get(worker_id).map(|s| s.at)
    }

    pub fn note_attempt(&self, worker_id: &str, at: i64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.attempts.insert(
            worker_id.to_string(),
            AttemptState {
                at,
                in_flight: false,
            },
        );
    }

    pub fn clear(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.attempts.clear();
    }

    fn try_claim(&self, worker_id: &str, min_gap_ms: i64, now: i64) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(prev) = inner.attempts.get(worker_id) {
            if prev.in_flight {
                return false;
            }
            if now.saturating_sub(prev.at) < min_gap_ms {
                return false;
            }
        }
        inner.attempts.insert(
            worker_id.to_string(),
            AttemptState {
                at: now,
                in_flight: true,
            },
        );
        true
    }

    fn finish_attempt(&self, worker_id: &str, now: i64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.attempts.insert(
            worker_id.to_string(),
            AttemptState {
                at: now,
                in_flight: false,
            },
        );
    }
}

struct AttemptGuard<'a> {
    poller: &'a QuotaPoller,
    worker_id: String,
    now: i64,
}

impl Drop for AttemptGuard<'_> {
    fn drop(&mut self) {
        self.poller.finish_attempt(&self.worker_id, self.now);
    }
}

/// Result returned by [`drive_screen_probe`].
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenProbeResult {
    pub screen: String,
    pub windows: Option<Vec<QuotaWindow>>,
    pub attempts: usize,
    pub unavailable: Option<String>,
}

// --------------------------------------------------------------------------- ANSI stripping

/// Strip ANSI CSI, OSC, DCS/APC/PM/SOS, and 2-byte escape sequences while keeping UTF-8 text.
fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI: ESC [ params intermediates final(0x40..=0x7e)
                    i += 1;
                    while i < bytes.len() {
                        let b = bytes[i];
                        i += 1;
                        if (0x40..=0x7e).contains(&b) {
                            break;
                        }
                    }
                }
                b']' | b'P' | b'_' | b'^' | b'X' => {
                    // OSC / DCS / APC / PM / SOS terminated by BEL (0x07) or ST (ESC \)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    // Single intermediate / 2-byte escape sequence.
                    i += 1;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// --------------------------------------------------------------------------- Claude disk reader

fn claude_usage_candidates(isolation_root: &Path) -> [PathBuf; 2] {
    let trimmed = isolation_root
        .to_string_lossy()
        .trim_end_matches(['/', '\\'])
        .to_string();
    [
        isolation_root.join(".claude.json"),
        PathBuf::from(format!("{trimmed}.json")),
    ]
}

fn find_claude_usage_file(isolation_root: &Path) -> Option<PathBuf> {
    let candidates = claude_usage_candidates(isolation_root);
    for path in &candidates {
        if path.is_file() {
            if let Ok(text) = std::fs::read_to_string(path) {
                if text.contains("cachedUsageUtilization") {
                    return Some(path.clone());
                }
            }
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn claude_window_rank(kind: &str, group: Option<&str>) -> u8 {
    match group.unwrap_or(kind).to_ascii_lowercase().as_str() {
        "session" | "5h" => 0,
        "weekly" | "7d" | "weekly_all" => 1,
        "weekly_opus" | "7d_opus" => 2,
        _ => 3,
    }
}

fn format_claude_label(kind: &str, group: Option<&str>) -> String {
    let key = group.unwrap_or(kind);
    match key.to_ascii_lowercase().as_str() {
        "session" | "5h" => "Claude 5h".to_string(),
        "weekly" | "7d" | "weekly_all" => "Claude 7d".to_string(),
        "weekly_opus" | "7d_opus" => "Claude 7d Opus".to_string(),
        _ => format!("Claude {key}"),
    }
}

fn parse_reset_value(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            DateTime::parse_from_rfc3339(trimmed)
                .ok()
                .map(|dt| dt.timestamp_millis())
        }
        Value::Number(n) => {
            let v = n.as_f64()?;
            if !v.is_finite() || v <= 0.0 {
                return None;
            }
            if v > 1e11 {
                Some(v.round() as i64)
            } else {
                Some((v * 1000.0).round() as i64)
            }
        }
        _ => None,
    }
}

/// Read `<isolationRoot>/.claude.json` `cachedUsageUtilization` without spawning any CLI or
/// spending any tokens. Preserves the file's real `fetchedAtMs` timestamp as `sampled_at`.
pub fn read_claude_disk_quota(
    isolation_root: &Path,
    worker_id: &str,
    now: i64,
) -> QuotaSnapshot {
    let Some(file) = find_claude_usage_file(isolation_root) else {
        return QuotaSnapshot {
            worker_id: worker_id.to_string(),
            windows: Vec::new(),
            sampled_at: now,
            source: QuotaSource::Unknown,
            error: Some("no .claude.json yet".to_string()),
            vendor_silent: None,
        };
    };

    let raw = match std::fs::read_to_string(&file) {
        Ok(content) => content,
        Err(err) => {
            return QuotaSnapshot {
                worker_id: worker_id.to_string(),
                windows: Vec::new(),
                sampled_at: now,
                source: QuotaSource::Unknown,
                error: Some(format!("failed to read {}: {err}", file.display())),
                vendor_silent: None,
            };
        }
    };

    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(val) => val,
        Err(err) => {
            return QuotaSnapshot {
                worker_id: worker_id.to_string(),
                windows: Vec::new(),
                sampled_at: now,
                source: QuotaSource::Unknown,
                error: Some(format!("malformed .claude.json: {err}")),
                vendor_silent: None,
            };
        }
    };

    if parsed
        .get("oauthAccount")
        .and_then(|o| o.get("billingType"))
        .and_then(Value::as_str)
        == Some("none")
    {
        return QuotaSnapshot {
            worker_id: worker_id.to_string(),
            windows: Vec::new(),
            sampled_at: now,
            source: QuotaSource::ConfigCache,
            error: Some("Subscription expired".to_string()),
            vendor_silent: None,
        };
    }

    let cached = parsed.get("cachedUsageUtilization");
    let fetched_at = cached.and_then(|c| {
        c.get("fetchedAtMs")
            .and_then(Value::as_i64)
            .or_else(|| c.get("sampledAt").and_then(Value::as_i64))
            .or_else(|| {
                c.get("fetchedAtMs")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
                    .map(|v| v.round() as i64)
            })
    });
    let limits = cached
        .and_then(|c| c.get("utilization"))
        .and_then(|u| u.get("limits"))
        .and_then(Value::as_array);

    let (Some(sampled_at), Some(limits)) = (fetched_at.filter(|&ts| ts > 0), limits) else {
        return QuotaSnapshot {
            worker_id: worker_id.to_string(),
            windows: Vec::new(),
            sampled_at: now,
            source: QuotaSource::Unknown,
            error: Some("no cachedUsageUtilization in .claude.json".to_string()),
            vendor_silent: None,
        };
    };

    let mut entries: Vec<(u8, QuotaWindow)> = Vec::with_capacity(limits.len());
    for item in limits {
        let Some(kind) = item.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let Some(percent) = item.get("percent").and_then(Value::as_f64) else {
            continue;
        };
        if !percent.is_finite() {
            continue;
        }
        let group = item.get("group").and_then(Value::as_str);
        let rank = claude_window_rank(kind, group);
        entries.push((
            rank,
            QuotaWindow {
                id: kind.to_string(),
                label: format_claude_label(kind, group),
                percent,
                resets_at: parse_reset_value(item.get("resets_at")),
                group: None,
                duration_ms: None,
            },
        ));
    }

    if entries.is_empty() {
        return QuotaSnapshot {
            worker_id: worker_id.to_string(),
            windows: Vec::new(),
            sampled_at: now,
            source: QuotaSource::Unknown,
            error: Some("no cachedUsageUtilization in .claude.json".to_string()),
            vendor_silent: None,
        };
    }

    entries.sort_by_key(|(rank, _)| *rank);
    let windows = entries.into_iter().map(|(_, w)| w).collect();

    QuotaSnapshot {
        worker_id: worker_id.to_string(),
        windows,
        sampled_at,
        source: QuotaSource::ConfigCache,
        error: None,
        vendor_silent: None,
    }
}

// --------------------------------------------------------------------------- Codex rate limits

fn codex_window_id_for(minutes: f64) -> String {
    if minutes <= 300.0 {
        return "5h".to_string();
    }
    let days = (minutes / 1440.0).round() as i64;
    if days >= 1 {
        format!("{days}d")
    } else {
        let hours = (minutes / 60.0).round().max(1.0) as i64;
        format!("{hours}h")
    }
}

fn codex_window_label_for(id: &str) -> String {
    if id == "5h" || id == "7d" {
        format!("GPT {id}")
    } else {
        id.to_string()
    }
}

/// Parse a `codex app-server` `account/rateLimits/read` message (or raw `result` object).
///
/// Supports both `rateLimits` and `rateLimitsByLimitId.codex` fallback, accepting both
/// snake_case (`used_percent`, `window_minutes`, `resets_at`) and camelCase (`usedPercent`,
/// `windowDurationMins`, `windowMinutes`, `resetsAt`).
pub fn parse_codex_rate_limits(msg: &Value, worker_id: &str, now: i64) -> Option<QuotaSnapshot> {
    if msg.get("error").is_some_and(|e| !e.is_null()) {
        return None;
    }

    let root = msg.get("result").unwrap_or(msg);
    let limits = root
        .get("rateLimits")
        .and_then(Value::as_object)
        .or_else(|| {
            root.get("rateLimitsByLimitId")
                .and_then(|m| m.get("codex"))
                .and_then(Value::as_object)
        })
        .or_else(|| {
            let obj = root.as_object()?;
            if obj.contains_key("primary") || obj.contains_key("secondary") {
                Some(obj)
            } else {
                None
            }
        })?;

    let mut windows: Vec<QuotaWindow> = Vec::new();
    for slot in ["primary", "secondary"] {
        let Some(w) = limits.get(slot).and_then(Value::as_object) else {
            continue;
        };
        let percent = w
            .get("used_percent")
            .or_else(|| w.get("usedPercent"))
            .and_then(Value::as_f64);
        let minutes = w
            .get("window_minutes")
            .or_else(|| w.get("windowDurationMins"))
            .or_else(|| w.get("windowMinutes"))
            .and_then(Value::as_f64);
        let (Some(percent), Some(minutes)) = (percent, minutes) else {
            continue;
        };
        if !percent.is_finite() || !minutes.is_finite() {
            continue;
        }
        let id = codex_window_id_for(minutes);
        if windows.iter().any(|existing| existing.id == id) {
            continue;
        }
        let resets_at = w
            .get("resets_at")
            .or_else(|| w.get("resetsAt"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .map(|v| {
                if v > 1e11 {
                    v.round() as i64
                } else {
                    (v * 1000.0).round() as i64
                }
            });
        let duration_ms = if minutes > 0.0 {
            Some((minutes * 60_000.0).round() as i64)
        } else {
            None
        };
        windows.push(QuotaWindow {
            label: codex_window_label_for(&id),
            id,
            percent,
            resets_at,
            group: None,
            duration_ms,
        });
    }

    if windows.is_empty() {
        return None;
    }

    Some(QuotaSnapshot {
        worker_id: worker_id.to_string(),
        windows,
        sampled_at: now,
        source: QuotaSource::Cli,
        error: None,
        vendor_silent: None,
    })
}

#[cfg(windows)]
fn kill_child_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    let mut cmd = Command::new("taskkill");
    cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    hide_window(&mut cmd);
    let _ = cmd.status();
}

#[cfg(not(windows))]
fn kill_child_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    let _ = Command::new("kill")
        .args(["-KILL", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

struct ChildGuard {
    child: Child,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.stdin.take();
        if let Ok(None) = self.child.try_wait() {
            kill_child_tree(self.child.id());
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Probe Codex quota live via `<binary> app-server` stdio JSON-RPC (`initialize` +
/// `account/rateLimits/read`), bounded by `timeout`. Cleanly terminates only the spawned child.
pub fn probe_codex_cli_quota(
    binary: &Path,
    isolation_root: &Path,
    worker_id: &str,
    timeout: Duration,
    now: i64,
) -> Result<QuotaSnapshot, String> {
    let launch = launchable(binary);
    let mut all_args = launch.prefix_args;
    all_args.push("app-server".to_string());
    let mut cmd = warmstart_os::std_command_for(&launch.command, &all_args);
    #[cfg(not(windows))]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut env = spawn_env();
    let codex_home = isolation_root.to_string_lossy().into_owned();
    env.insert("CODEX_HOME".to_string(), codex_home);

    cmd.env_clear()
        .envs(&env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_window(&mut cmd);

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn codex app-server: {e}"))?;
    let mut guard = ChildGuard { child };

    let mut stdin = guard
        .child
        .stdin
        .take()
        .ok_or_else(|| "codex app-server stdin unavailable".to_string())?;
    let stdout = guard
        .child
        .stdout
        .take()
        .ok_or_else(|| "codex app-server stdout unavailable".to_string())?;
    let stderr = guard.child.stderr.take();

    // Drain stderr so the child cannot block on a full pipe.
    if let Some(mut err_pipe) = stderr {
        thread::spawn(move || {
            let mut sink = [0u8; 4096];
            while let Ok(n) = err_pipe.read(&mut sink) {
                if n == 0 {
                    break;
                }
            }
        });
    }

    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "clientInfo": { "name": "warmstart", "title": "quota probe", "version": "1" } }
    });
    writeln!(stdin, "{init_req}")
        .and_then(|_| stdin.flush())
        .map_err(|e| format!("failed writing initialize to codex app-server: {e}"))?;

    let deadline = Instant::now() + timeout;
    let mut requested_limits = false;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "codex app-server did not answer account/rateLimits/read within {}ms",
                timeout.as_millis()
            ));
        }
        let line = match rx.recv_timeout(remaining) {
            Ok(l) => l,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(format!(
                    "codex app-server did not answer account/rateLimits/read within {}ms",
                    timeout.as_millis()
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("codex app-server exited before answering".to_string());
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let id = msg.get("id").and_then(Value::as_i64);
        if id == Some(1) && !requested_limits {
            requested_limits = true;
            let initialized = json!({ "jsonrpc": "2.0", "method": "initialized" });
            let read_req = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "account/rateLimits/read"
            });
            writeln!(stdin, "{initialized}")
                .and_then(|_| writeln!(stdin, "{read_req}"))
                .and_then(|_| stdin.flush())
                .map_err(|e| format!("failed querying codex account/rateLimits/read: {e}"))?;
        } else if id == Some(2) {
            if let Some(err) = msg.get("error").filter(|e| !e.is_null()) {
                return Err(format!("codex account/rateLimits/read error: {err}"));
            }
            return parse_codex_rate_limits(&msg, worker_id, now)
                .ok_or_else(|| "codex account/rateLimits/read returned no windows".to_string());
        }
    }
}

// --------------------------------------------------------------------------- Screen probe driver

struct PtyCleanupGuard(Option<PtySession>);

impl Drop for PtyCleanupGuard {
    fn drop(&mut self) {
        if let Some(mut pty) = self.0.take() {
            if let Some(pid) = pty.pid() {
                warmstart_os::kill_process_tree(pid);
            }
            let _ = pty.kill();
        }
    }
}

/// Drain `pty_rx` for up to `duration`, returning `true` if EOF or channel disconnect occurred.
fn drain_pty_for(pty_rx: &mpsc::Receiver<PtyEvent>, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let slice = (deadline - now).min(Duration::from_millis(100));
        match pty_rx.recv_timeout(slice) {
            Ok(PtyEvent::Output(_)) => continue,
            Ok(PtyEvent::Eof) => return true,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return true,
        }
    }
}

fn send_screen_command(
    pty: &PtySession,
    pty_rx: &mpsc::Receiver<PtyEvent>,
    command: &str,
    submit_delay_ms: Option<u64>,
) -> bool {
    if let Some(delay) = submit_delay_ms.filter(|&d| d > 0) {
        let _ = pty.write(command.as_bytes());
        if drain_pty_for(pty_rx, Duration::from_millis(delay)) {
            return true;
        }
        let _ = pty.write(b"\r");
        false
    } else {
        let payload = format!("{command}\r");
        let _ = pty.write(payload.as_bytes());
        false
    }
}

/// Drive a screen-answered slash command against a live PTY with `ready_ms`, `settle_ms`,
/// `500ms` polling, and `5_000ms` retry spacing.
pub fn drive_screen_probe_timed(
    pty: &PtySession,
    pty_rx: &mpsc::Receiver<PtyEvent>,
    refresh: &UsageRefresh,
    adapter: &dyn Adapter,
    base_now_ms: i64,
) -> ScreenProbeResult {
    let started = Instant::now();
    let mut eof = drain_pty_for(pty_rx, Duration::from_millis(refresh.ready_ms));

    let settle_deadline = Instant::now() + Duration::from_millis(refresh.settle_ms);
    let mut next_attempt_at = Instant::now();
    let mut attempts = 0usize;
    let mut screen = String::new();
    let mut windows: Option<Vec<QuotaWindow>> = None;
    let mut unavailable: Option<String> = None;

    while Instant::now() < settle_deadline {
        if eof {
            break;
        }
        let now_inst = Instant::now();
        if now_inst >= next_attempt_at {
            eof = send_screen_command(pty, pty_rx, &refresh.command, refresh.submit_delay_ms);
            attempts += 1;
            next_attempt_at = Instant::now() + Duration::from_millis(SCREEN_PROBE_RETRY_MS);
            if eof {
                break;
            }
        }
        let remaining = settle_deadline.saturating_duration_since(Instant::now());
        let wait = remaining.min(Duration::from_millis(SCREEN_PROBE_POLL_MS));
        if !wait.is_zero() {
            eof = drain_pty_for(pty_rx, wait);
        }

        screen = strip_ansi(&pty.backscroll_text());
        let sample_now = base_now_ms.saturating_add(started.elapsed().as_millis() as i64);
        if let Some(parsed) = adapter
            .parse_usage_screen(&screen, sample_now)
            .filter(|w| !w.is_empty())
        {
            windows = Some(parsed);
            break;
        }
        if let Some(reason) = adapter.usage_unavailable(&screen) {
            unavailable = Some(reason);
            break;
        }
    }

    if windows.is_none() && unavailable.is_none() {
        screen = strip_ansi(&pty.backscroll_text());
        let sample_now = base_now_ms.saturating_add(started.elapsed().as_millis() as i64);
        if let Some(parsed) = adapter
            .parse_usage_screen(&screen, sample_now)
            .filter(|w| !w.is_empty())
        {
            windows = Some(parsed);
        } else if let Some(reason) = adapter.usage_unavailable(&screen) {
            unavailable = Some(reason);
        }
    }

    ScreenProbeResult {
        screen,
        windows,
        attempts,
        unavailable,
    }
}

/// Spawn a throwaway interactive PTY for a screen-answered adapter (`usageRefresh.answer = screen`),
/// drive its usage command, parse the panel, and cleanly tear down the process tree.
#[allow(clippy::too_many_arguments)]
pub fn probe_screen_quota(
    adapter: &dyn Adapter,
    refresh: &UsageRefresh,
    isolation_root: &Path,
    scratch_dir: &Path,
    worker_id: &str,
    worker_label: &str,
    plan_ctx: &PlanContext,
    trust_scratch: bool,
    now: i64,
) -> QuotaSnapshot {
    if let Some(reason) = adapter.usage_probe_refusal(isolation_root) {
        return unknown_snapshot(worker_id, now, reason);
    }
    let started = Instant::now();
    let _ = std::fs::create_dir_all(scratch_dir);
    let _ = std::fs::create_dir_all(isolation_root);

    if trust_scratch {
        adapter.trust_directory(isolation_root, scratch_dir);
    }

    let req = SpawnRequest::new(
        format!("probe-{}", Uuid::new_v4().simple()),
        isolation_root,
        scratch_dir,
        Transport::Pty,
    );
    let mut plan = match warmstart_adapters::plan(adapter, &req, plan_ctx) {
        Ok(p) => p,
        Err(err) => {
            return unknown_snapshot(worker_id, now, format!("failed to plan usage probe: {err}"));
        }
    };
    for dir in &plan.prepare_dirs {
        let _ = std::fs::create_dir_all(dir);
    }
    if !plan.env.keys().any(|k| k.eq_ignore_ascii_case("TERM")) {
        plan.env
            .insert("TERM".to_string(), "xterm-256color".to_string());
    }

    let cfg = PtyConfig::new(plan.command.to_string_lossy().into_owned())
        .with_args(plan.args)
        .with_cwd(scratch_dir)
        .with_size(refresh.cols.unwrap_or(100), refresh.rows.unwrap_or(30))
        .with_env(plan.env)
        .with_query_responder(QueryConfig::cpr_only());

    let (pty, pty_rx) = match PtySession::spawn(cfg) {
        Ok(pair) => pair,
        Err(err) => {
            return unknown_snapshot(
                worker_id,
                now,
                format!("failed to spawn usage probe PTY: {err}"),
            );
        }
    };
    let guard = PtyCleanupGuard(Some(pty));
    let result = match guard.0.as_ref() {
        Some(session) => drive_screen_probe_timed(session, &pty_rx, refresh, adapter, now),
        None => unreachable!(),
    };
    drop(guard);

    let sampled_at = now.saturating_add(started.elapsed().as_millis() as i64);
    if let Some(windows) = result.windows {
        QuotaSnapshot {
            worker_id: worker_id.to_string(),
            windows,
            sampled_at,
            source: QuotaSource::Cli,
            error: None,
            vendor_silent: None,
        }
    } else if let Some(reason) = result.unavailable {
        QuotaSnapshot {
            worker_id: worker_id.to_string(),
            windows: Vec::new(),
            sampled_at,
            source: QuotaSource::Unknown,
            error: Some(reason),
            vendor_silent: Some(true),
        }
    } else {
        unknown_snapshot(
            worker_id,
            sampled_at,
            format!(
                "`{}` was typed into {} but its usage panel did not appear",
                refresh.command, worker_label
            ),
        )
    }
}

/// Drive a screen-answered slash command (e.g. `/usage`) until `parse` succeeds, `unavailable`
/// returns a reason (early exit), or `max_attempts` is exhausted.
pub fn drive_screen_probe<W, R, P, U>(
    command: &str,
    max_attempts: usize,
    submit_delay_ms: u64,
    mut write: W,
    mut read: R,
    mut parse: P,
    mut unavailable: U,
) -> ScreenProbeResult
where
    W: FnMut(&str),
    R: FnMut() -> String,
    P: FnMut(&str) -> Option<Vec<QuotaWindow>>,
    U: FnMut(&str) -> Option<String>,
{
    let limit = max_attempts.max(1);
    let mut screen = String::new();
    let mut attempts = 0usize;

    for _ in 0..limit {
        if submit_delay_ms > 0 {
            write(command);
            thread::sleep(Duration::from_millis(submit_delay_ms));
            write("\r");
        } else {
            write(&format!("{command}\r"));
        }
        attempts += 1;

        screen = strip_ansi(&read());
        if let Some(windows) = parse(&screen) {
            return ScreenProbeResult {
                screen,
                windows: Some(windows),
                attempts,
                unavailable: None,
            };
        }
        if let Some(reason) = unavailable(&screen) {
            return ScreenProbeResult {
                screen,
                windows: None,
                attempts,
                unavailable: Some(reason),
            };
        }
    }

    ScreenProbeResult {
        screen,
        windows: None,
        attempts,
        unavailable: None,
    }
}

// --------------------------------------------------------------------------- Live probe & sweep

fn existing_has_unexpired_windows(snapshot: &QuotaSnapshot, now: i64) -> bool {
    !snapshot.windows.is_empty() && snapshot.windows.iter().any(|w| !window_expired(w, now))
}

fn unknown_snapshot(worker_id: &str, now: i64, error: impl Into<String>) -> QuotaSnapshot {
    QuotaSnapshot {
        worker_id: worker_id.to_string(),
        windows: Vec::new(),
        sampled_at: now,
        source: QuotaSource::Unknown,
        error: Some(error.into()),
        vendor_silent: None,
    }
}

fn format_existing_or_unknown(
    state: &RpcState,
    worker_id: &str,
    now: i64,
    fallback_error: &str,
) -> Result<Value, String> {
    let existing = state
        .db
        .latest_quota_snapshot(worker_id)
        .map_err(|e| e.to_string())?;
    let (snap, force_stale) = match existing {
        Some(s) => (s, false),
        None => (unknown_snapshot(worker_id, now, fallback_error), true),
    };
    let dated = stamp_quota_freshness(snap, force_stale, now);
    Ok(dated_quota_to_flat_json(&dated))
}

/// Probe one worker live according to its adapter's declared capabilities.
///
/// - Never branches on adapter ID strings where a capability governs behavior.
/// - Respects [`REFRESH_BACKOFF_MS`] (or [`MIN_FORCED_GAP_MS`] when `force == true`).
/// - Preserves existing unexpired DB snapshots whenever a probe returns empty or fails (t1548).
/// - Broadcasts `{ "type": "quota.changed", "workerId": worker_id, "quota": flat }` on new data.
pub fn probe_worker_live(
    state: &RpcState,
    poller: &QuotaPoller,
    worker_id: &str,
    force: bool,
    now: i64,
) -> Result<Value, String> {
    let min_gap_ms = if force {
        MIN_FORCED_GAP_MS
    } else {
        REFRESH_BACKOFF_MS
    };
    probe_worker_live_with_gap(state, poller, worker_id, min_gap_ms, force, now)
}

/// Probe one worker live with an explicit minimum gap between attempts and optional identity refresh.
pub fn probe_worker_live_with_gap(
    state: &RpcState,
    poller: &QuotaPoller,
    worker_id: &str,
    min_gap_ms: i64,
    refresh_identity: bool,
    now: i64,
) -> Result<Value, String> {
    let mut worker = state
        .db
        .get_worker(worker_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("worker '{worker_id}' not found"))?;
    if refresh_identity {
        let _ = crate::rpc::workers::refresh_worker_identity_opts(state, worker_id, true);
        if let Ok(Some(refreshed)) = state.db.get_worker(worker_id) {
            worker = refreshed;
        }
    }

    let adapter = state
        .adapters
        .get(&worker.adapter_id)
        .map_err(|e| e.to_string())?;
    let info = adapter.info();
    let quota_cap = info.capabilities.quota_probe.value;
    let spend_cap = info.capabilities.spend_probe.value;
    let screen_refresh = info
        .usage_refresh
        .as_ref()
        .filter(|r| r.answer == Some(UsageRefreshAnswer::Screen));

    if quota_cap == QuotaProbe::None {
        return format_existing_or_unknown(
            state,
            worker_id,
            now,
            "adapter declares no quota probe",
        );
    }

    if screen_refresh.is_some()
        && (worker.retired_at.is_some() || !worker.enabled || worker.human_occupied)
    {
        return format_existing_or_unknown(
            state,
            worker_id,
            now,
            "worker cannot host a usage probe session right now",
        );
    }

    let effective_gap = min_gap_ms.max(MIN_FORCED_GAP_MS);
    if !poller.try_claim(worker_id, effective_gap, now) {
        return format_existing_or_unknown(
            state,
            worker_id,
            now,
            "quota probe skipped due to backoff",
        );
    }
    let _guard = AttemptGuard {
        poller,
        worker_id: worker_id.to_string(),
        now,
    };

    let root = PathBuf::from(&worker.isolation_root);
    let probed: QuotaSnapshot = if let Some(refresh) = screen_refresh {
        let scratch_dir = state.data_dir.join("scratch");
        let plan_ctx = PlanContext::host_for(adapter);
        probe_screen_quota(
            adapter,
            refresh,
            &root,
            &scratch_dir,
            worker_id,
            &worker.label,
            &plan_ctx,
            true,
            now,
        )
    } else {
        match (quota_cap, spend_cap) {
            (QuotaProbe::Cli, SpendProbe::ConfigCache) => {
                let has_claude_file = find_claude_usage_file(&root).is_some();
                if has_claude_file
                    || info.isolation_env_var.as_deref() == Some("CLAUDE_CONFIG_DIR")
                {
                    read_claude_disk_quota(&root, worker_id, now)
                } else if let Some(bin) = which(&info.command) {
                    match probe_codex_cli_quota(
                        &bin,
                        &root,
                        worker_id,
                        CODEX_APP_SERVER_TIMEOUT,
                        now,
                    ) {
                        Ok(snap) => snap,
                        Err(err) => unknown_snapshot(worker_id, now, err),
                    }
                } else {
                    unknown_snapshot(
                        worker_id,
                        now,
                        format!("'{}' is not on PATH", info.command),
                    )
                }
            }
            (QuotaProbe::Cli, _) => unknown_snapshot(
                worker_id,
                now,
                format!(
                    "{} requires an interactive TUI /usage panel; headless probe unavailable",
                    info.label
                ),
            ),
            (QuotaProbe::Api, _) => unknown_snapshot(
                worker_id,
                now,
                format!("{} API quota probe is not implemented yet", info.label),
            ),
            (QuotaProbe::None, _) => unreachable!(),
        }
    };

    let existing = state
        .db
        .latest_quota_snapshot(worker_id)
        .map_err(|e| e.to_string())?;

    // Empty-probe non-wipe invariant (t1548): never overwrite an existing unexpired reading with empty windows.
    if probed.windows.is_empty() {
        if let Some(prev) = existing {
            if existing_has_unexpired_windows(&prev, now) {
                let dated = stamp_quota_freshness(prev, true, now);
                return Ok(dated_quota_to_flat_json(&dated));
            }
        }
        let dated = stamp_quota_freshness(probed, true, now);
        return Ok(dated_quota_to_flat_json(&dated));
    }

    state
        .db
        .put_quota_snapshot(&probed)
        .map_err(|e| e.to_string())?;
    if probed.error.is_none() && worker.health_json.is_some() {
        worker.health_json = None;
        let _ = state.db.update_worker(&worker);
    }

    let dated = stamp_quota_freshness(probed, false, now);
    let flat = dated_quota_to_flat_json(&dated);
    state.broadcast(&json!({
        "type": "quota.changed",
        "workerId": worker_id,
        "quota": flat,
    }));
    Ok(flat)
}

fn read_interval_minutes_ms(state: &RpcState, key: &str, default_minutes: f64) -> i64 {
    let mins = state
        .db
        .get_setting::<Value>(key)
        .ok()
        .flatten()
        .and_then(|(v, _)| v.as_f64())
        .filter(|m| m.is_finite() && *m > 0.0)
        .unwrap_or(default_minutes);
    (mins * 60_000.0).round() as i64
}

fn worker_has_open_work_run(state: &RpcState, worker_id: &str) -> bool {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select 1 from runs where worker_id = ? and ended_at is null and kind = 'work' limit 1",
            )?;
            let mut rows = stmt.query((worker_id,))?;
            Ok(rows.next()?.is_some())
        })
        .unwrap_or(false)
}

fn sweep_gap_ms_for_worker(
    state: &RpcState,
    worker_id: &str,
    active_interval_ms: i64,
    idle_interval_ms: i64,
    now: i64,
) -> i64 {
    let gap = if worker_has_open_work_run(state, worker_id) {
        active_interval_ms
    } else {
        let existing = state.db.latest_quota_snapshot(worker_id).ok().flatten();
        match existing {
            Some(snap) if !snap.windows.is_empty() && !snap.windows.iter().any(|w| window_expired(w, now)) => {
                idle_interval_ms.max(REFRESH_BACKOFF_MS)
            }
            _ => REFRESH_BACKOFF_MS,
        }
    };
    gap.max(MIN_FORCED_GAP_MS)
}

/// Sweep all enabled, non-retired workers whose adapter declares a quota probe and whose backoff
/// has elapsed. Returns the number of workers probed on this sweep.
pub fn sweep_once(state: &RpcState, poller: &QuotaPoller, now: i64) -> usize {
    let active_interval_ms = read_interval_minutes_ms(state, "probeIntervalMinutes", 5.0);
    let idle_interval_ms = read_interval_minutes_ms(state, "idleProbeIntervalMinutes", 20.0);

    let worker_ids: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from workers
                  where retired_at is null and enabled = 1
                  order by sort_order asc, created_at asc",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default();

    let mut probed_count = 0usize;
    for worker_id in worker_ids {
        let Ok(Some(worker)) = state.db.get_worker(&worker_id) else {
            continue;
        };
        if worker.human_occupied {
            continue;
        }
        if let Some(ref raw_ident) = worker.identity_json {
            if let Ok(v) = serde_json::from_str::<Value>(raw_ident) {
                if v.get("loggedIn").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
            }
        }
        if let Some(ref raw_health) = worker.health_json {
            if let Ok(v) = serde_json::from_str::<Value>(raw_health) {
                if v.get("subscriptionExpired").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
            }
        }
        let Ok(adapter) = state.adapters.get(&worker.adapter_id) else {
            continue;
        };
        if adapter.info().capabilities.quota_probe.value == QuotaProbe::None {
            continue;
        }
        let gap_ms = sweep_gap_ms_for_worker(
            state,
            &worker_id,
            active_interval_ms,
            idle_interval_ms,
            now,
        );
        if poller
            .last_attempt(&worker_id)
            .is_some_and(|last| now.saturating_sub(last) < gap_ms)
        {
            continue;
        }
        if probe_worker_live_with_gap(state, poller, &worker_id, gap_ms, false, now).is_ok() {
            probed_count += 1;
        }
    }
    probed_count
}
