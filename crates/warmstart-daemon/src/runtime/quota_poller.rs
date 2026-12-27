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

use chrono::{DateTime, Datelike, Local, NaiveTime, TimeZone};
use serde_json::{json, Value};
use warmstart_adapters::capabilities::{QuotaProbe, SpendProbe};
use warmstart_cost::{stamp_quota_freshness, window_expired};
use warmstart_os::{hide_window, launchable, spawn_env, which};
use warmstart_protocol::{QuotaSnapshot, QuotaSource, QuotaWindow};

use crate::rpc::workers::dated_quota_to_flat_json;
use crate::rpc::RpcState;

/// Shortest gap between automatic refresh attempts for one worker (10 minutes).
pub const REFRESH_BACKOFF_MS: i64 = 10 * 60 * 1000;

/// Floor between forced manual probe attempts for one worker (60 seconds).
pub const MIN_FORCED_GAP_MS: i64 = 60_000;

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

// --------------------------------------------------------------------------- Antigravity /usage parser

fn split_agy_panel_rows(screen: &str) -> String {
    let mut s = screen.to_string();
    for marker in [
        "Weekly Limit Remaining",
        "Five Hour Limit Remaining",
        "Models within this group",
        "Refreshes in ",
        "Disabled:",
        "│",
    ] {
        let mut next = String::with_capacity(s.len() + 32);
        let mut rest = s.as_str();
        while let Some(pos) = rest.find(marker) {
            let before = &rest[..pos];
            next.push_str(before);
            let line_before = before.rsplit('\n').next().unwrap_or(before);
            if line_before.chars().any(|c| !c.is_whitespace()) {
                next.push('\n');
            }
            next.push_str(marker);
            rest = &rest[pos + marker.len()..];
        }
        next.push_str(rest);
        s = next;
    }

    // Break right after `] <pct>%` or `] Quota available` when followed by non-whitespace.
    let mut out = String::with_capacity(s.len() + 64);
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        out.push(chars[i]);
        if chars[i] == ']' {
            let mut j = i + 1;
            while j < chars.len() && (chars[j] == ' ' || chars[j] == '\t') {
                out.push(chars[j]);
                j += 1;
            }
            let tail: String = chars[j..].iter().collect();
            if let Some(consumed) = match_bar_value_prefix(&tail) {
                let end = j + consumed;
                for &c in &chars[j..end] {
                    out.push(c);
                }
                i = end;
                if i < chars.len() && chars[i] != '\n' && chars[i] != '\r' {
                    out.push('\n');
                }
                continue;
            }
            i = j;
            continue;
        }
        i += 1;
    }

    // Split `<UPPERCASE> MODELS` / `GEMINI 4 ARGON` headings glued to preceding non-uppercase text.
    let mut final_lines = Vec::new();
    for line in out.split('\n') {
        let cleaned = line.trim_end_matches('\r');
        final_lines.push(split_glued_headings(cleaned));
    }
    final_lines.join("\n")
}

fn match_bar_value_prefix(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    // Numeric percent: `<digits/dots>[ \t]*%`
    let mut k = 0usize;
    while k < bytes.len() && (bytes[k].is_ascii_digit() || bytes[k] == b'.') {
        k += 1;
    }
    if k > 0 && bytes[..k].iter().any(|b| b.is_ascii_digit()) {
        let mut p = k;
        while p < bytes.len() && (bytes[p] == b' ' || bytes[p] == b'\t') {
            p += 1;
        }
        if p < bytes.len() && bytes[p] == b'%' {
            return Some(p + 1);
        }
    }
    // Complete `Quota available` (case-insensitive)
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("quota") {
        let ws = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        if ws > 0 && rest[ws..].starts_with("available") {
            return Some(5 + ws + "available".len());
        }
    }
    None
}

fn split_glued_headings(line: &str) -> String {
    let mut result = String::with_capacity(line.len() + 8);
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut idx = 0usize;
    while idx < chars.len() {
        let (byte_pos, ch) = chars[idx];
        let rest = &line[byte_pos..];
        let prev_allows_split = if idx == 0 {
            false
        } else {
            let p = chars[idx - 1].1;
            !p.is_whitespace() && !p.is_ascii_uppercase()
        };
        if prev_allows_split && (starts_with_models_heading(rest) || rest.starts_with("GEMINI 4 ARGON")) {
            result.push('\n');
        }
        result.push(ch);
        idx += 1;
    }
    result
}

fn parse_models_heading(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let name = trimmed.strip_suffix("MODELS")?.trim();
    if name.is_empty() {
        return None;
    }
    let first = name.chars().next()?;
    if !first.is_ascii_uppercase() {
        return None;
    }
    if name
        .chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, ' ' | '&' | '/'))
    {
        Some(name.to_string())
    } else {
        None
    }
}

fn starts_with_models_heading(s: &str) -> bool {
    let Some(pos) = s.find("MODELS") else {
        return false;
    };
    let prefix = &s[..pos];
    if !prefix.ends_with(' ') && !prefix.ends_with('\t') {
        return false;
    }
    let name = prefix.trim();
    !name.is_empty()
        && name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, ' ' | '&' | '/'))
}

fn slugify_group(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    slug.trim_end_matches('-').to_string()
}

fn format_agy_group_label(heading: &str) -> String {
    let norm = heading.trim().to_ascii_uppercase();
    if matches!(norm.as_str(), "CLAUDE AND GPT" | "CLAUDE & GPT" | "CLAUDE/GPT") {
        return "Claude/GPT".to_string();
    }
    heading
        .to_ascii_lowercase()
        .split(' ')
        .map(|w| {
            if w == "and" {
                w.to_string()
            } else if w == "gpt" {
                "GPT".to_string()
            } else {
                let mut chars = w.chars();
                match chars.next() {
                    Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
                    None => String::new(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse `Refreshes in 167h 17m` or `Refreshes in 6d 9h 0m` (t1454) into Unix ms.
fn parse_agy_reset(line: &str, now: i64) -> Option<i64> {
    let pos = line.find("Refreshes in")?;
    let rest = line[pos + "Refreshes in".len()..].trim_start();
    let mut cursor = rest;
    let mut days = 0i64;
    let mut hours = 0i64;
    let mut minutes = 0i64;
    let mut saw_any = false;

    for unit in ['d', 'h', 'm'] {
        let trimmed = cursor.trim_start();
        let digit_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digit_len > 0 && trimmed.as_bytes().get(digit_len) == Some(&(unit as u8)) {
            let val = trimmed[..digit_len].parse::<i64>().ok()?;
            match unit {
                'd' => days = val,
                'h' => hours = val,
                'm' => minutes = val,
                _ => {}
            }
            saw_any = true;
            cursor = &trimmed[digit_len + 1..];
        }
    }

    if !saw_any {
        return None;
    }
    let total_minutes = days
        .saturating_mul(24)
        .saturating_add(hours)
        .saturating_mul(60)
        .saturating_add(minutes);
    Some(now.saturating_add(total_minutes.saturating_mul(60_000)))
}

fn parse_agy_bar_remaining(line: &str) -> Option<f64> {
    let bracket = line.rfind(']')?;
    let after = line[bracket + 1..].trim();
    if after.eq_ignore_ascii_case("quota available") {
        return Some(100.0);
    }
    let pct_str = after.strip_suffix('%')?.trim();
    let val = pct_str.parse::<f64>().ok()?;
    if val.is_finite() && (0.0..=100.0).contains(&val) {
        Some(val)
    } else {
        None
    }
}

fn has_models_and_quota(screen: &str) -> bool {
    let Some(pos) = screen.find("Models") else {
        return false;
    };
    let rest = screen[pos + "Models".len()..].trim_start();
    let Some(after_amp) = rest.strip_prefix('&') else {
        return false;
    };
    after_amp.trim_start().starts_with("Quota")
}

/// Parse Antigravity CLI's `/usage` panel into quota windows.
///
/// Supports both legacy `167h 17m` and compound `6d 9h 0m` resets (t1454), strips ANSI escapes,
/// rejects truncated/partial panels, and aliases the busiest `5h:*` window to `"5h"`.
pub fn parse_agy_usage_screen(screen: &str, now: i64) -> Option<Vec<QuotaWindow>> {
    let clean = strip_ansi(screen);
    if !has_models_and_quota(&clean) {
        return None;
    }

    let split = split_agy_panel_rows(&clean);
    let lines: Vec<&str> = split.split('\n').map(|l| l.trim_end_matches('\r')).collect();

    let mut windows_by_id: HashMap<String, QuotaWindow> = HashMap::new();
    let mut group_order: HashMap<String, usize> = HashMap::new();
    let mut current_group: Option<(String, String)> = None;
    let mut current_kind: Option<&'static str> = None;

    for (i, line) in lines.iter().enumerate() {
        if line.trim() == "GEMINI 4 ARGON" {
            current_group = None;
            current_kind = None;
            continue;
        }
        if let Some(name) = parse_models_heading(line) {
            let group_id = slugify_group(&name);
            let label = format_agy_group_label(&name);
            let next_order = group_order.len();
            group_order.entry(group_id.clone()).or_insert(next_order);
            current_group = Some((group_id, label));
            current_kind = None;
            continue;
        }

        if line.contains("Weekly Limit Remaining") {
            current_kind = Some("weekly");
        } else if line.contains("Five Hour Limit Remaining") {
            current_kind = Some("5h");
        }

        let (Some((ref group_id, ref group_label)), Some(kind)) = (&current_group, current_kind)
        else {
            continue;
        };

        if kind == "5h"
            && line
                .to_ascii_lowercase()
                .contains("you have hit your weekly limit")
            && line.to_ascii_lowercase().contains("disabled:")
        {
            let weekly_reset = windows_by_id
                .get(&format!("weekly:{group_id}"))
                .and_then(|w| w.resets_at);
            let id = format!("5h:{group_id}");
            windows_by_id.insert(
                id.clone(),
                QuotaWindow {
                    id,
                    label: format!("{group_label} 5h"),
                    percent: 100.0,
                    resets_at: weekly_reset,
                    group: Some(group_id.clone()),
                    duration_ms: None,
                },
            );
            current_kind = None;
            continue;
        }

        let Some(remaining) = parse_agy_bar_remaining(line) else {
            continue;
        };
        let next_line = lines.get(i + 1).copied().unwrap_or("");
        let resets_at = parse_agy_reset(next_line, now);
        let id = format!("{kind}:{group_id}");
        let suffix = if kind == "weekly" { "7d" } else { "5h" };
        let used = ((100.0 - remaining) * 100.0).round() / 100.0;
        windows_by_id.insert(
            id.clone(),
            QuotaWindow {
                id,
                label: format!("{group_label} {suffix}"),
                percent: used,
                resets_at,
                group: Some(group_id.clone()),
                duration_ms: None,
            },
        );
        current_kind = None;
    }

    if windows_by_id.is_empty() {
        return None;
    }

    // Require >= 2 windows per seen group and both Gemini + Claude/GPT pools present.
    let mut per_group: HashMap<String, usize> = HashMap::new();
    for w in windows_by_id.values() {
        let g = w.group.clone().unwrap_or_else(|| {
            w.id.split_once(':')
                .map(|(_, rest)| rest.to_string())
                .unwrap_or_default()
        });
        *per_group.entry(g).or_insert(0) += 1;
    }
    for group_id in group_order.keys() {
        if per_group.get(group_id).copied().unwrap_or(0) < 2 {
            return None;
        }
    }
    let has_gemini = per_group.keys().any(|g| g.contains("gemini"));
    let has_claude_or_gpt = per_group
        .keys()
        .any(|g| g.contains("claude") || g.contains("gpt"));
    if !has_gemini || !has_claude_or_gpt {
        return None;
    }

    let mut windows: Vec<QuotaWindow> = windows_by_id.into_values().collect();
    windows.sort_by(|a, b| {
        let ga = a.group.as_deref().unwrap_or("");
        let gb = b.group.as_deref().unwrap_or("");
        let oa = group_order.get(ga).copied().unwrap_or(0);
        let ob = group_order.get(gb).copied().unwrap_or(0);
        oa.cmp(&ob).then_with(|| {
            let ra = if a.id.starts_with("5h") { 0 } else { 1 };
            let rb = if b.id.starts_with("5h") { 0 } else { 1 };
            ra.cmp(&rb)
        })
    });

    // Alias the busiest five-hour window to bare `5h` while preserving its `group`.
    if let Some((busiest_idx, _)) = windows
        .iter()
        .enumerate()
        .filter(|(_, w)| w.id.starts_with("5h:"))
        .max_by(|(_, a), (_, b)| {
            a.percent
                .partial_cmp(&b.percent)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    {
        windows[busiest_idx].id = "5h".to_string();
    }

    Some(windows)
}

/// Detect explicit unavailable / not-signed-in / 503 answers on Antigravity's `/usage` screen.
pub fn detect_agy_usage_unavailable(screen: &str) -> Option<String> {
    let clean = strip_ansi(screen);
    let lower = clean.to_ascii_lowercase();
    if lower.contains("currently unavailable")
        || lower.contains("quota not available")
        || lower.contains("usage unavailable")
        || lower.contains("service is currently unavailable")
        || lower.contains("unavailable (code 503)")
    {
        return Some(
            "Antigravity CLI reported quota usage as currently unavailable.".to_string(),
        );
    }
    if lower.contains("not signed in")
        || lower.contains("sign in required")
        || lower.contains("please sign in")
    {
        return Some("Antigravity CLI reported that no account is signed in.".to_string());
    }
    None
}

// --------------------------------------------------------------------------- Muse /usage parser

fn has_word_ci(haystack: &str, word: &str) -> bool {
    let h_bytes = haystack.as_bytes();
    let w_bytes = word.as_bytes();
    let w_len = w_bytes.len();
    if w_len == 0 || w_len > h_bytes.len() {
        return false;
    }
    for start in 0..=(h_bytes.len() - w_len) {
        if h_bytes[start..start + w_len].eq_ignore_ascii_case(w_bytes) {
            let before_ok = start == 0
                || (!h_bytes[start - 1].is_ascii_alphanumeric() && h_bytes[start - 1] != b'_');
            let after_idx = start + w_len;
            let after_ok = after_idx == h_bytes.len()
                || (!h_bytes[after_idx].is_ascii_alphanumeric() && h_bytes[after_idx] != b'_');
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

fn find_last_muse_row(screen: &str, heading: &str) -> Option<(f64, Option<String>)> {
    let h_lower = heading.to_ascii_lowercase();
    let h_len = h_lower.len();
    let bytes = screen.as_bytes();
    let mut last: Option<(f64, Option<String>)> = None;
    let mut i = 0usize;

    while i + h_len <= bytes.len() {
        if !screen[i..].is_char_boundary(h_len) {
            i += 1;
            continue;
        }
        if screen[i..i + h_len].eq_ignore_ascii_case(&h_lower) {
            let before_ok =
                i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_';
            let after_h = i + h_len;
            if before_ok && after_h < bytes.len() && bytes[after_h].is_ascii_whitespace() {
                let after_ws = screen[after_h..].trim_start();
                let num_len = after_ws
                    .bytes()
                    .take_while(|b| b.is_ascii_digit() || *b == b'.')
                    .count();
                if num_len > 0 {
                    let num_str = &after_ws[..num_len];
                    if let Ok(percent) = num_str.parse::<f64>() {
                        let tail = after_ws[num_len..].trim_start();
                        if let Some(after_pct) = tail.strip_prefix('%') {
                            let tail2 = after_pct.trim_start();
                            if tail2.len() >= 4 && tail2[..4].eq_ignore_ascii_case("used") {
                                let after_used = &tail2[4..];
                                let reset_text = parse_muse_reset_clause(after_used);
                                last = Some((percent, reset_text));
                            }
                        }
                    }
                }
            }
        }
        i += 1;
        while i < bytes.len() && !screen.is_char_boundary(i) {
            i += 1;
        }
    }
    last
}

fn parse_muse_reset_clause(after_used: &str) -> Option<String> {
    let trimmed = after_used.trim_start();
    let after_dot = trimmed.strip_prefix('·')?.trim_start();
    if after_dot.len() < 6 || !after_dot[..6].eq_ignore_ascii_case("resets") {
        return None;
    }
    let rest = after_dot[6..].trim_start();
    // Accept either `at H:MM [AP]M` or `Mon DD at H:MM [AP]M`.
    let lower = rest.to_ascii_lowercase();
    if lower.starts_with("at ") {
        let time_len = extract_clock_prefix(&rest[3..])?;
        return Some(rest[..3 + time_len].trim().to_string());
    }
    if let Some(at_pos) = lower.find(" at ") {
        if at_pos <= 16 {
            let after_at = &rest[at_pos + 4..];
            let time_len = extract_clock_prefix(after_at)?;
            return Some(rest[..at_pos + 4 + time_len].trim().to_string());
        }
    }
    None
}

fn extract_clock_prefix(s: &str) -> Option<usize> {
    let trimmed_offset = s.len() - s.trim_start().len();
    let work = &s[trimmed_offset..];
    let h_len = work.bytes().take_while(|b| b.is_ascii_digit()).count();
    if h_len == 0 || h_len > 2 {
        return None;
    }
    if work.as_bytes().get(h_len) != Some(&b':') {
        return None;
    }
    let rest = &work[h_len + 1..];
    let m_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if m_len != 2 {
        return None;
    }
    let mut end = h_len + 1 + m_len;
    let after_time = &work[end..];
    let ws = after_time.len() - after_time.trim_start().len();
    let mer = &after_time[ws..];
    if mer.len() >= 2
        && (mer[..2].eq_ignore_ascii_case("AM") || mer[..2].eq_ignore_ascii_case("PM"))
    {
        end += ws + 2;
    }
    Some(trimmed_offset + end)
}

fn parse_muse_reset_time(text: &str, now: i64) -> Option<i64> {
    let lower = text.to_ascii_lowercase();
    let at_pos = lower.find("at ").map(|p| p + 3).unwrap_or(0);
    let clock_part = text[at_pos..].trim();
    let (h_str, rest) = clock_part.split_once(':')?;
    let mut hour = h_str.trim().parse::<u32>().ok()?;
    let m_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if m_len != 2 {
        return None;
    }
    let minute = rest[..2].parse::<u32>().ok()?;
    let meridiem = rest[2..].trim().to_ascii_uppercase();
    if meridiem == "PM" && hour != 12 {
        hour += 12;
    } else if meridiem == "AM" && hour == 12 {
        hour = 0;
    }
    if hour > 23 || minute > 59 {
        return None;
    }
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let base = Local
        .timestamp_millis_opt(now)
        .single()
        .unwrap_or_else(Local::now);

    let date_prefix = if at_pos >= 3 {
        text[..at_pos - 3].trim()
    } else {
        ""
    };
    if !date_prefix.is_empty() {
        let mut parts = date_prefix.split_whitespace();
        let mon_str = parts.next()?.to_ascii_lowercase();
        let day_str = parts.next()?;
        let month = match mon_str.get(..3)? {
            "jan" => 1,
            "feb" => 2,
            "mar" => 3,
            "apr" => 4,
            "may" => 5,
            "jun" => 6,
            "jul" => 7,
            "aug" => 8,
            "sep" => 9,
            "oct" => 10,
            "nov" => 11,
            "dec" => 12,
            _ => return None,
        };
        let day = day_str.parse::<u32>().ok()?;
        let year = base.year();
        let candidate = chrono::NaiveDate::from_ymd_opt(year, month, day)?
            .and_time(time);
        let mut at = Local
            .from_local_datetime(&candidate)
            .earliest()
            .map(|dt| dt.timestamp_millis())?;
        if at < now - 180 * 86_400_000 {
            let next_year = chrono::NaiveDate::from_ymd_opt(year + 1, month, day)?
                .and_time(time);
            at = Local
                .from_local_datetime(&next_year)
                .earliest()
                .map(|dt| dt.timestamp_millis())?;
        }
        return Some(at);
    }

    let today_dt = base.date_naive().and_time(time);
    let today_ms = Local
        .from_local_datetime(&today_dt)
        .earliest()
        .map(|dt| dt.timestamp_millis())?;
    Some(if today_ms > now {
        today_ms
    } else {
        today_ms + 86_400_000
    })
}

/// Parse Muse Code's `/usage` panel (ANSI-stripped, single-line safe, last paint wins).
///
/// Returns quota windows and nothing else.
pub fn parse_muse_usage_screen(screen: &str, now: i64) -> Option<Vec<QuotaWindow>> {
    let clean = strip_ansi(screen);
    if !has_word_ci(&clean, "Subscription") {
        return None;
    }

    let specs = [("5h", "Muse 5h", "Current"), ("7d", "Muse 7d", "Weekly")];
    let mut windows = Vec::new();
    for (id, label, heading) in specs {
        if let Some((percent, reset_clause)) = find_last_muse_row(&clean, heading) {
            if !percent.is_finite() {
                continue;
            }
            let resets_at = reset_clause
                .as_deref()
                .and_then(|clause| parse_muse_reset_time(clause, now));
            windows.push(QuotaWindow {
                id: id.to_string(),
                label: label.to_string(),
                percent,
                resets_at,
                group: None,
                duration_ms: None,
            });
        }
    }

    if windows.is_empty() {
        None
    } else {
        Some(windows)
    }
}

// --------------------------------------------------------------------------- Screen probe driver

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
    let mut worker = state
        .db
        .get_worker(worker_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("worker '{worker_id}' not found"))?;
    if force {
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

    if quota_cap == QuotaProbe::None {
        return format_existing_or_unknown(
            state,
            worker_id,
            now,
            "adapter declares no quota probe",
        );
    }

    let min_gap = if force {
        MIN_FORCED_GAP_MS
    } else {
        REFRESH_BACKOFF_MS
    };
    if !poller.try_claim(worker_id, min_gap, now) {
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
    let probed: QuotaSnapshot = match (quota_cap, spend_cap) {
        (QuotaProbe::Cli, SpendProbe::ConfigCache) => {
            let has_claude_file = find_claude_usage_file(&root).is_some();
            if has_claude_file || info.isolation_env_var.as_deref() == Some("CLAUDE_CONFIG_DIR") {
                read_claude_disk_quota(&root, worker_id, now)
            } else if let Some(bin) = which(&info.command) {
                match probe_codex_cli_quota(&bin, &root, worker_id, CODEX_APP_SERVER_TIMEOUT, now) {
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

/// Sweep all enabled, non-retired workers whose adapter declares a quota probe and whose backoff
/// has elapsed. Returns the number of workers probed on this sweep.
pub fn sweep_once(state: &RpcState, poller: &QuotaPoller, now: i64) -> usize {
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
        if poller
            .last_attempt(&worker_id)
            .is_some_and(|last| now.saturating_sub(last) < REFRESH_BACKOFF_MS)
        {
            continue;
        }
        if probe_worker_live(state, poller, &worker_id, false, now).is_ok() {
            probed_count += 1;
        }
    }
    probed_count
}
