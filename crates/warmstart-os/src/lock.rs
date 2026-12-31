//! Single-instance lockfile helper with native process-ownership verification.
//!
//! Mirrors `src/daemon/lock.ts`:
//! - Records line 1 as bare decimal PID and line 2 as JSON metadata (`startedAt`, `exec`, `script`).
//! - Verifies holder liveness and metadata (start time + image/command name) via native OS APIs
//!   (ZERO PowerShell / `ps` subprocesses).
//! - **Fails closed** when process metadata cannot be read (`ProcessProbeResult::Unknown`).
//! - **Never kills any process** by image name or bare PID.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Tolerance for clock/timestamp skew between process creation and lockfile write.
pub const CREATED_AFTER_LOCK_TOLERANCE_MS: i64 = 10_000;

/// Grace window before an empty lockfile is treated as stale (another daemon may be mid-write).
pub const EMPTY_LOCK_GRACE_MS: i64 = 2_000;

/// Parsed lockfile contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockRecord {
    pub pid: u32,
    pub started_at: Option<i64>,
    pub exec: Option<String>,
    pub script: Option<String>,
    pub mtime_ms: Option<i64>,
}

/// Result of reading a lockfile from disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockReadResult {
    Missing,
    Empty { mtime_ms: Option<i64> },
    Corrupt,
    Record(LockRecord),
}

/// Lightweight existence signal for a PID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AliveSignal {
    Yes,
    AccessDenied,
    No,
}

/// Native process inspection result used to detect stale PID reuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessProbeResult {
    Gone,
    Unknown,
    Alive {
        name: Option<String>,
        image_path: Option<String>,
        command_line: Option<String>,
        created_ms: Option<i64>,
    },
}

/// Verdict on whether an existing lockfile holder is stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockVerdict {
    pub stale: bool,
    pub reason: String,
}

/// Options for acquiring a lockfile (injectable for deterministic tests).
pub struct AcquireLockOptions<'a> {
    pub pid: u32,
    pub now_ms: i64,
    pub exec_path: String,
    pub script: Option<String>,
    pub signal_alive: Option<&'a dyn Fn(u32) -> AliveSignal>,
    pub probe_process: Option<&'a dyn Fn(u32, AliveSignal) -> ProcessProbeResult>,
}

impl Default for AcquireLockOptions<'_> {
    fn default() -> Self {
        let exec_path = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let script = std::env::args().nth(1);
        Self {
            pid: std::process::id(),
            now_ms: now_unix_ms(),
            exec_path,
            script,
            signal_alive: None,
            probe_process: None,
        }
    }
}

/// RAII lock guard that removes the lockfile on drop only if it still belongs to `self.pid`.
#[derive(Debug)]
pub struct LockGuard {
    path: PathBuf,
    pid: u32,
    released: bool,
}

impl LockGuard {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Explicitly release the lockfile now (safe to call once; `Drop` becomes a no-op).
    pub fn release(mut self) {
        release_lock(&self.path, self.pid);
        self.released = true;
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        if !self.released {
            release_lock(&self.path, self.pid);
            self.released = true;
        }
    }
}

/// Outcome of attempting to acquire a lockfile.
#[derive(Debug)]
pub enum LockAttempt {
    Acquired(LockGuard),
    Contended {
        holder_pid: Option<u32>,
        reason: String,
    },
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn path_basename(raw: &str) -> String {
    raw.rsplit(['\\', '/'])
        .next()
        .unwrap_or(raw)
        .to_string()
}

fn stem_without_exe(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

fn json_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str(r#"\""#),
            '\\' => out.push_str(r"\\"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!(r"\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn format_lock_payload(pid: u32, started_at: i64, exec_name: &str, script: Option<&str>) -> String {
    let script_json = match script {
        Some(s) => json_escape_str(s),
        None => "null".to_string(),
    };
    format!(
        "{pid}\n{{\"startedAt\":{started_at},\"exec\":{},\"script\":{script_json}}}\n",
        json_escape_str(exec_name)
    )
}

/// Minimal parser for the line-2 JSON object emitted by `lock.ts` / `lock.rs`.
fn parse_lock_meta_json(line: &str) -> (Option<i64>, Option<String>, Option<String>) {
    let mut started_at = None;
    let mut exec = None;
    let mut script = None;

    let trimmed = line.trim();
    let Some(inner) = trimmed
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
    else {
        return (None, None, None);
    };

    let mut chars = inner.chars().peekable();
    while chars.peek().is_some() {
        skip_ws(&mut chars);
        if chars.peek().is_none() {
            break;
        }
        let Some(key) = parse_json_string(&mut chars) else {
            break;
        };
        skip_ws(&mut chars);
        if chars.next() != Some(':') {
            break;
        }
        skip_ws(&mut chars);
        match key.as_str() {
            "startedAt" => {
                if let Some(num) = parse_json_i64(&mut chars) {
                    started_at = Some(num);
                } else {
                    skip_json_value(&mut chars);
                }
            }
            "exec" => {
                if let Some(s) = parse_json_string_or_null(&mut chars) {
                    let t = s.trim();
                    if !t.is_empty() {
                        exec = Some(t.to_string());
                    }
                } else {
                    skip_json_value(&mut chars);
                }
            }
            "script" => {
                if let Some(s) = parse_json_string_or_null(&mut chars) {
                    let t = s.trim();
                    if !t.is_empty() {
                        script = Some(t.to_string());
                    }
                } else {
                    skip_json_value(&mut chars);
                }
            }
            _ => skip_json_value(&mut chars),
        }
        skip_ws(&mut chars);
        if chars.peek() == Some(&',') {
            chars.next();
        }
    }

    (started_at, exec, script)
}

fn skip_ws(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
        chars.next();
    }
}

fn parse_json_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    if chars.peek() != Some(&'"') {
        return None;
    }
    chars.next();
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'b' => out.push('\x08'),
                'f' => out.push('\x0c'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => {
                    let mut hex = String::with_capacity(4);
                    for _ in 0..4 {
                        hex.push(chars.next()?);
                    }
                    if let Ok(code) = u32::from_str_radix(&hex, 16) {
                        if let Some(c) = char::from_u32(code) {
                            out.push(c);
                        }
                    }
                }
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

fn parse_json_string_or_null(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Option<String> {
    if chars.peek() == Some(&'"') {
        parse_json_string(chars)
    } else if chars.peek() == Some(&'n') {
        for expected in ['n', 'u', 'l', 'l'] {
            if chars.next() != Some(expected) {
                return None;
            }
        }
        None
    } else {
        None
    }
}

fn parse_json_i64(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<i64> {
    let mut buf = String::new();
    if chars.peek() == Some(&'-') {
        buf.push(chars.next()?);
    }
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() || c == '.' || c == 'e' || c == 'E' || c == '+' || c == '-' {
            buf.push(chars.next()?);
        } else {
            break;
        }
    }
    if buf.is_empty() {
        return None;
    }
    if let Ok(n) = buf.parse::<i64>() {
        Some(n)
    } else {
        buf.parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| f as i64)
    }
}

fn skip_json_value(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek() {
        Some('"') => {
            let _ = parse_json_string(chars);
        }
        Some('{') | Some('[') => {
            let mut depth = 0usize;
            while let Some(c) = chars.next() {
                match c {
                    '"' => {
                        let mut escaped = false;
                        for s in chars.by_ref() {
                            if escaped {
                                escaped = false;
                            } else if s == '\\' {
                                escaped = true;
                            } else if s == '"' {
                                break;
                            }
                        }
                    }
                    '{' | '[' => depth += 1,
                    '}' | ']' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {
            while let Some(&c) = chars.peek() {
                if c == ',' || c == '}' {
                    break;
                }
                chars.next();
            }
        }
    }
}

/// Read and parse a lockfile from `path`.
pub fn read_lock(path: impl AsRef<Path>) -> LockReadResult {
    let p = path.as_ref();
    let raw = match fs::read_to_string(p) {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return LockReadResult::Missing,
        Err(_) => return LockReadResult::Corrupt,
    };

    let mtime_ms = fs::metadata(p)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok());

    if raw.trim().is_empty() {
        return LockReadResult::Empty { mtime_ms };
    }

    let mut lines = raw.lines();
    let line0 = lines.next().unwrap_or("").trim();
    if line0.is_empty() || !line0.bytes().all(|b| b.is_ascii_digit()) {
        return LockReadResult::Corrupt;
    }
    let Ok(pid) = line0.parse::<u32>() else {
        return LockReadResult::Corrupt;
    };
    if pid == 0 {
        return LockReadResult::Corrupt;
    }

    let (started_at, exec, script) = lines
        .next()
        .map(parse_lock_meta_json)
        .unwrap_or((None, None, None));

    LockReadResult::Record(LockRecord {
        pid,
        started_at,
        exec,
        script,
        mtime_ms,
    })
}

/// Return `true` when `pid` appears to exist (including when access is denied).
pub fn is_pid_alive(pid: u32) -> bool {
    default_signal_alive(pid) != AliveSignal::No
}

/// Native PID existence check (does NOT kill or signal any real event).
pub fn default_signal_alive(pid: u32) -> AliveSignal {
    if pid == 0 {
        return AliveSignal::No;
    }

    #[cfg(windows)]
    {
        use crate::win32::{
            GetExitCodeProcess, GetLastError, HandleGuard, OpenProcess, ERROR_ACCESS_DENIED,
            ERROR_INVALID_PARAMETER, PROCESS_QUERY_LIMITED_INFORMATION, STILL_ACTIVE,
        };
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if let Some(handle) = HandleGuard::from_raw(raw) {
            let mut exit_code: u32 = 0;
            let ok = unsafe { GetExitCodeProcess(handle.as_raw(), &mut exit_code) };
            if ok != 0 && exit_code != STILL_ACTIVE {
                return AliveSignal::No;
            }
            return AliveSignal::Yes;
        }
        let err = unsafe { GetLastError() };
        match err {
            ERROR_INVALID_PARAMETER => AliveSignal::No,
            ERROR_ACCESS_DENIED => AliveSignal::AccessDenied,
            _ => AliveSignal::Yes,
        }
    }

    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let Ok(signed_pid) = i32::try_from(pid) else {
            return AliveSignal::No;
        };
        let rc = unsafe { kill(signed_pid, 0) };
        if rc == 0 {
            return AliveSignal::Yes;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(1) => AliveSignal::AccessDenied, // EPERM
            Some(3) => AliveSignal::No,           // ESRCH
            _ => AliveSignal::Yes,
        }
    }
}

/// Native process metadata probe matching `defaultProbeProcess` in `src/daemon/lock.ts`.
///
/// Fails closed (`ProcessProbeResult::Unknown`) whenever metadata cannot be reliably read.
pub fn default_probe_process(pid: u32, alive: AliveSignal) -> ProcessProbeResult {
    if pid == 0 {
        return ProcessProbeResult::Unknown;
    }
    if alive == AliveSignal::No {
        return ProcessProbeResult::Gone;
    }

    #[cfg(windows)]
    {
        use crate::win32::{
            filetime_to_unix_ms, query_process_image_name, query_process_times,
            snapshot_process_entries, GetExitCodeProcess, GetLastError, HandleGuard, OpenProcess,
            ERROR_INVALID_PARAMETER, PROCESS_QUERY_LIMITED_INFORMATION, STILL_ACTIVE,
        };

        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if let Some(handle) = HandleGuard::from_raw(raw) {
            let mut exit_code: u32 = 0;
            let got_exit = unsafe { GetExitCodeProcess(handle.as_raw(), &mut exit_code) };
            if got_exit != 0 && exit_code != STILL_ACTIVE {
                return ProcessProbeResult::Gone;
            }
            let image_path = query_process_image_name(handle.as_raw());
            let name = image_path.as_deref().map(path_basename);
            let created_ms =
                query_process_times(handle.as_raw()).and_then(|(ct, _, _)| filetime_to_unix_ms(ct));

            // Fail closed if we opened the handle yet could read neither creation time nor name.
            if created_ms.is_none() && name.is_none() {
                return ProcessProbeResult::Unknown;
            }
            return ProcessProbeResult::Alive {
                name,
                image_path,
                command_line: None,
                created_ms,
            };
        }

        let err = unsafe { GetLastError() };
        if err == ERROR_INVALID_PARAMETER {
            return ProcessProbeResult::Gone;
        }

        // If `OpenProcess` is denied (e.g. Windows reassigned stale PID to `svchost.exe`),
        // try Toolhelp32 for the image name so unrelated system services are recognized as stale.
        if let Ok(entries) = snapshot_process_entries() {
            if let Some((_, _, exe_name)) = entries.into_iter().find(|(p, _, _)| *p == pid) {
                if !exe_name.is_empty() {
                    return ProcessProbeResult::Alive {
                        name: Some(exe_name),
                        image_path: None,
                        command_line: None,
                        created_ms: None,
                    };
                }
            } else {
                return ProcessProbeResult::Gone;
            }
        }
        ProcessProbeResult::Unknown
    }

    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/{pid}/stat");
        let Ok(stat) = fs::read_to_string(&stat_path) else {
            return if default_signal_alive(pid) == AliveSignal::No {
                ProcessProbeResult::Gone
            } else {
                ProcessProbeResult::Unknown
            };
        };
        let Some(rparen) = stat.rfind(')') else {
            return ProcessProbeResult::Unknown;
        };
        let Some(lparen) = stat.find('(') else {
            return ProcessProbeResult::Unknown;
        };
        let comm = stat[lparen + 1..rparen].to_string();
        let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
        // Field 22 in /proc/<pid>/stat is index 19 after comm + ')'.
        let start_ticks = fields.get(19).and_then(|s| s.parse::<u64>().ok());
        let created_ms = start_ticks.and_then(linux_start_ticks_to_unix_ms);
        let image_path = fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        let name = image_path
            .as_deref()
            .map(|path| path_basename(path.strip_suffix(" (deleted)").unwrap_or(path)))
            .or((!comm.is_empty()).then_some(comm));
        let command_line = fs::read(format!("/proc/{pid}/cmdline"))
            .ok()
            .filter(|b| !b.is_empty())
            .map(|bytes| {
                bytes
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            });
        if created_ms.is_none() && name.is_none() {
            return ProcessProbeResult::Unknown;
        }
        ProcessProbeResult::Alive {
            name,
            image_path,
            command_line,
            created_ms,
        }
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // Fail closed when native metadata is unavailable without spawning `ps`.
        ProcessProbeResult::Unknown
    }
}

#[cfg(target_os = "linux")]
fn linux_start_ticks_to_unix_ms(start_ticks: u64) -> Option<i64> {
    extern "C" {
        fn sysconf(name: i32) -> i64;
    }
    const SC_CLK_TCK: i32 = 2;
    let clk_tck = unsafe { sysconf(SC_CLK_TCK) };
    if clk_tck <= 0 {
        return None;
    }
    let proc_stat = fs::read_to_string("/proc/stat").ok()?;
    let btime_sec = proc_stat
        .lines()
        .find_map(|line| line.strip_prefix("btime ")?.trim().parse::<i64>().ok())?;
    let start_ms = (start_ticks as u128 * 1000) / (clk_tck as u128);
    btime_sec
        .checked_mul(1000)
        .and_then(|b| b.checked_add(i64::try_from(start_ms).ok()?))
}

fn looks_like_orchestratord(command_line: &str, record: &LockRecord) -> bool {
    let norm_cmd = command_line.replace('\\', "/").to_ascii_lowercase();
    if norm_cmd.contains("orchestratord") {
        return true;
    }
    if let Some(script) = &record.script {
        let norm_script = script.replace('\\', "/").to_ascii_lowercase();
        if !norm_script.is_empty() && norm_cmd.contains(&norm_script) {
            return true;
        }
    }
    false
}

fn looks_like_daemon_executable(name: &str, record: &LockRecord) -> bool {
    let stem = stem_without_exe(name);
    if let Some(exec) = &record.exec {
        if stem == stem_without_exe(exec) {
            return true;
        }
    }
    matches!(
        stem.as_str(),
        "warmstart-daemon" | "warmstart" | "electron" | "node" | "orchestratord"
    )
}

/// Decide whether the lock holder described by `record` is demonstrably stale.
///
/// Always fails closed (`stale: false`) when process metadata is unreadable (`Unknown`).
pub fn lock_holder_verdict(
    record: &LockRecord,
    alive: AliveSignal,
    probe: &ProcessProbeResult,
) -> LockVerdict {
    if alive == AliveSignal::No {
        return LockVerdict {
            stale: true,
            reason: format!("pid {} is no longer running", record.pid),
        };
    }

    match probe {
        ProcessProbeResult::Gone => LockVerdict {
            stale: true,
            reason: format!("pid {} exited during lock check", record.pid),
        },
        ProcessProbeResult::Unknown => LockVerdict {
            stale: false,
            reason: format!(
                "another orchestratord holds the lock (pid {}, metadata unavailable)",
                record.pid
            ),
        },
        ProcessProbeResult::Alive {
            name,
            image_path: _,
            command_line,
            created_ms,
        } => {
            let who = match name {
                Some(n) => format!("pid {} ({n})", record.pid),
                None => format!("pid {}", record.pid),
            };
            let lock_time_ms = record.started_at.or(record.mtime_ms);
            if let (Some(created), Some(lock_time)) = (created_ms, lock_time_ms) {
                if *created > lock_time + CREATED_AFTER_LOCK_TOLERANCE_MS {
                    return LockVerdict {
                        stale: true,
                        reason: format!("{who} started after the lock was written"),
                    };
                }
            }
            if let Some(cmd) = command_line {
                // Native daemons do not carry the legacy script name on their command line.
                // A shared executable still needs command-line evidence to identify its script.
                let native_match = name.as_deref().zip(record.exec.as_deref()).is_some_and(
                    |(live, expected)| {
                        let stem = stem_without_exe(live);
                        !matches!(stem.as_str(), "warmstart" | "electron" | "node")
                            && stem == stem_without_exe(expected)
                    },
                );
                if !native_match && !looks_like_orchestratord(cmd, record) {
                    return LockVerdict {
                        stale: true,
                        reason: format!("{who} is not orchestratord"),
                    };
                }
                return LockVerdict {
                    stale: false,
                    reason: format!("another orchestratord holds the lock (pid {})", record.pid),
                };
            }
            if let Some(n) = name {
                if !looks_like_daemon_executable(n, record) {
                    return LockVerdict {
                        stale: true,
                        reason: format!("{who} is not orchestratord"),
                    };
                }
            }
            LockVerdict {
                stale: false,
                reason: format!("another orchestratord holds the lock (pid {})", record.pid),
            }
        }
    }
}

fn unlink_quietly(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Acquire a single-instance lockfile at `path` using default process metadata and native probes.
pub fn acquire_lock(path: impl AsRef<Path>) -> LockAttempt {
    acquire_lock_with(path, &AcquireLockOptions::default())
}

/// Acquire a single-instance lockfile at `path` with explicit options.
pub fn acquire_lock_with(path: impl AsRef<Path>, opts: &AcquireLockOptions<'_>) -> LockAttempt {
    let lock_path = path.as_ref();
    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }

    let exec_name = path_basename(&opts.exec_path);
    for _ in 0..2 {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(mut file) => {
                let payload =
                    format_lock_payload(opts.pid, opts.now_ms, &exec_name, opts.script.as_deref());
                if let Err(err) = file.write_all(payload.as_bytes()).and_then(|()| file.flush()) {
                    let _ = unlink_quietly(lock_path);
                    return LockAttempt::Contended {
                        holder_pid: None,
                        reason: format!("could not write lock file: {err}"),
                    };
                }
                return LockAttempt::Acquired(LockGuard {
                    path: lock_path.to_path_buf(),
                    pid: opts.pid,
                    released: false,
                });
            }
            Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => {
                return LockAttempt::Contended {
                    holder_pid: None,
                    reason: format!("could not open lock file: {err}"),
                };
            }
            Err(_) => {
                let entry = read_lock(lock_path);
                match entry {
                    LockReadResult::Missing => continue,
                    LockReadResult::Empty { mtime_ms } => {
                        if let Some(mtime) = mtime_ms {
                            if opts.now_ms - mtime < EMPTY_LOCK_GRACE_MS {
                                return LockAttempt::Contended {
                                    holder_pid: None,
                                    reason:
                                        "another orchestratord is starting and holds the lock"
                                            .to_string(),
                                };
                            }
                        }
                        if !unlink_quietly(lock_path) {
                            return LockAttempt::Contended {
                                holder_pid: None,
                                reason: "could not remove stale empty lockfile".to_string(),
                            };
                        }
                    }
                    LockReadResult::Corrupt => {
                        if !unlink_quietly(lock_path) {
                            return LockAttempt::Contended {
                                holder_pid: None,
                                reason: "could not remove corrupt lockfile".to_string(),
                            };
                        }
                    }
                    LockReadResult::Record(record) => {
                        let alive = match opts.signal_alive {
                            Some(f) => f(record.pid),
                            None => default_signal_alive(record.pid),
                        };
                        let probe = if alive == AliveSignal::No {
                            ProcessProbeResult::Gone
                        } else {
                            match opts.probe_process {
                                Some(f) => f(record.pid, alive),
                                None => default_probe_process(record.pid, alive),
                            }
                        };
                        let verdict = lock_holder_verdict(&record, alive, &probe);
                        if !verdict.stale {
                            return LockAttempt::Contended {
                                holder_pid: Some(record.pid),
                                reason: verdict.reason,
                            };
                        }
                        if !unlink_quietly(lock_path) {
                            return LockAttempt::Contended {
                                holder_pid: Some(record.pid),
                                reason: format!("could not remove stale lock from pid {}", record.pid),
                            };
                        }
                    }
                }
            }
        }
    }

    LockAttempt::Contended {
        holder_pid: None,
        reason: "could not acquire orchestratord lock".to_string(),
    }
}

/// Remove the lockfile only if it currently records `owner_pid`.
pub fn release_lock(path: impl AsRef<Path>, owner_pid: u32) {
    let lock_path = path.as_ref();
    if let LockReadResult::Record(record) = read_lock(lock_path) {
        if record.pid == owner_pid {
            let _ = fs::remove_file(lock_path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "warmstart-os-lock-{tag}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn acquire_verify_contend_and_release() {
        let tmp = TempDir::new("basic");
        let lock_path = tmp.0.join("orchestratord.lock");

        let guard = match acquire_lock(&lock_path) {
            LockAttempt::Acquired(g) => g,
            LockAttempt::Contended { reason, .. } => panic!("unexpected contention: {reason}"),
        };

        // Lockfile records self PID + metadata.
        match read_lock(&lock_path) {
            LockReadResult::Record(rec) => {
                assert_eq!(rec.pid, std::process::id());
                assert!(rec.started_at.is_some());
                assert!(rec.exec.is_some());
            }
            other => panic!("expected Record, got {other:?}"),
        }

        // Second acquire against live self PID must contend.
        match acquire_lock(&lock_path) {
            LockAttempt::Contended { holder_pid, .. } => {
                assert_eq!(holder_pid, Some(std::process::id()));
            }
            LockAttempt::Acquired(_) => panic!("expected contention against live self PID"),
        }

        // Release with wrong PID must NOT remove lockfile.
        release_lock(&lock_path, std::process::id().wrapping_add(999_999));
        assert!(lock_path.exists());

        // Dropping guard removes lockfile.
        drop(guard);
        assert!(!lock_path.exists());
    }

    #[test]
    fn verifies_native_image_but_requires_the_legacy_script_for_node() {
        let mut record = LockRecord {
            pid: 42,
            started_at: Some(10_000),
            exec: Some("warmstart-daemon".into()),
            script: None,
            mtime_ms: None,
        };
        let observed = |name: &str, cmd: &str| ProcessProbeResult::Alive {
            name: Some(name.into()),
            image_path: None,
            command_line: Some(cmd.into()),
            created_ms: Some(9_000),
        };
        let native = observed("warmstart-daemon", "/opt/warmstart/warmstart-daemon");
        assert!(!lock_holder_verdict(&record, AliveSignal::Yes, &native).stale);

        record.exec = Some("node".into());
        let unrelated = observed("node", "/usr/bin/node other-script.js");
        assert!(lock_holder_verdict(&record, AliveSignal::Yes, &unrelated).stale);
    }

    #[test]
    fn fails_closed_when_process_metadata_is_unknown() {
        let tmp = TempDir::new("unknown");
        let lock_path = tmp.0.join("orchestratord.lock");
        let payload = format_lock_payload(std::process::id(), now_unix_ms(), "warmstart.exe", None);
        fs::write(&lock_path, payload).expect("write lock");

        let unknown_probe = |_pid: u32, _alive: AliveSignal| ProcessProbeResult::Unknown;
        let opts = AcquireLockOptions {
            probe_process: Some(&unknown_probe),
            ..AcquireLockOptions::default()
        };
        match acquire_lock_with(&lock_path, &opts) {
            LockAttempt::Contended { holder_pid, reason } => {
                assert_eq!(holder_pid, Some(std::process::id()));
                assert!(reason.contains("metadata unavailable"));
            }
            LockAttempt::Acquired(_) => panic!("must fail closed when metadata is Unknown"),
        }
        assert!(lock_path.exists(), "lockfile must not be deleted on Unknown");
    }

    #[test]
    fn reclaims_stale_dead_pid_and_reused_pid() {
        let tmp = TempDir::new("stale");
        let lock_path = tmp.0.join("orchestratord.lock");

        // Case 1: demonstrably dead PID.
        let payload = format_lock_payload(999_999_991, now_unix_ms() - 60_000, "warmstart.exe", None);
        fs::write(&lock_path, payload).expect("write dead lock");
        let dead_signal = |_pid: u32| AliveSignal::No;
        let opts = AcquireLockOptions {
            signal_alive: Some(&dead_signal),
            ..AcquireLockOptions::default()
        };
        let guard = match acquire_lock_with(&lock_path, &opts) {
            LockAttempt::Acquired(g) => g,
            LockAttempt::Contended { reason, .. } => panic!("expected dead lock reclaim: {reason}"),
        };
        drop(guard);

        // A live probe can supply process identity independently of the host's metadata support.
        let process_started_at = now_unix_ms();
        let live_signal = |_pid: u32| AliveSignal::Yes;
        let live_probe = |_pid: u32, _alive: AliveSignal| ProcessProbeResult::Alive {
            name: Some("editor-helper".into()),
            image_path: None,
            command_line: None,
            created_ms: Some(process_started_at),
        };
        let live_opts = AcquireLockOptions {
            signal_alive: Some(&live_signal),
            probe_process: Some(&live_probe),
            ..AcquireLockOptions::default()
        };

        // Case 2: Same executable, but the process started after the lock was written.
        let old_payload = format_lock_payload(
            std::process::id(),
            process_started_at - 60_000,
            "editor-helper",
            None,
        );
        fs::write(&lock_path, old_payload).expect("write reused-pid lock");
        let guard = match acquire_lock_with(&lock_path, &live_opts) {
            LockAttempt::Acquired(g) => g,
            LockAttempt::Contended { reason, .. } => {
                panic!("expected stale PID-reuse reclaim via start time: {reason}")
            }
        };
        drop(guard);

        // Case 3: Matching start time, but a different executable name.
        let wrong_exec = format_lock_payload(
            std::process::id(),
            process_started_at,
            "warmstart-daemon",
            None,
        );
        fs::write(&lock_path, wrong_exec).expect("write mismatched-exec lock");
        let guard = match acquire_lock_with(&lock_path, &live_opts) {
            LockAttempt::Acquired(g) => g,
            LockAttempt::Contended { reason, .. } => {
                panic!("expected stale lock reclaim via exec mismatch: {reason}")
            }
        };
        drop(guard);

        // Case 4: corrupt lockfile is cleaned up.
        fs::write(&lock_path, "not-a-pid\n").expect("write corrupt lock");
        let guard = match acquire_lock(&lock_path) {
            LockAttempt::Acquired(g) => g,
            LockAttempt::Contended { reason, .. } => panic!("expected corrupt reclaim: {reason}"),
        };
        drop(guard);
    }

    #[test]
    fn empty_lockfile_respects_grace_window() {
        let tmp = TempDir::new("empty");
        let lock_path = tmp.0.join("orchestratord.lock");
        fs::write(&lock_path, "").expect("write empty lock");

        let now = now_unix_ms();
        let within_grace = AcquireLockOptions {
            now_ms: now + 500,
            ..AcquireLockOptions::default()
        };
        match acquire_lock_with(&lock_path, &within_grace) {
            LockAttempt::Contended { holder_pid: None, .. } => {}
            other => panic!("expected empty grace contention, got {other:?}"),
        }

        let past_grace = AcquireLockOptions {
            now_ms: now + EMPTY_LOCK_GRACE_MS + 5_000,
            ..AcquireLockOptions::default()
        };
        match acquire_lock_with(&lock_path, &past_grace) {
            LockAttempt::Acquired(g) => drop(g),
            LockAttempt::Contended { reason, .. } => {
                panic!("expected stale empty lock reclaim: {reason}")
            }
        }
    }
}
