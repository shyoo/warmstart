//! Automatic post-turn landing pipeline, check-stage runner, tree-SHA cache, and queued retries.
//!
//! Mirrors `src/daemon/landing.ts` and `src/daemon/finish.ts`.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_db::{Project, Task};
use warmstart_os::{canonical_path, hide_window, path_key, same_path, spawn_env};
use warmstart_protocol::TaskStatus;
use warmstart_vcs::{
    branch_commits_equivalent_to, commits_only_on, git, landed_ref, origin_refusal,
    push_to_target, GitBackend, JjBackend, RepoTrust, VcsBackend, WorktreePool,
};
use warmstart_workflow::landing::LandingStrategy;
use warmstart_workflow::lifecycle::{append_task_message, set_status, StatusExtra};

use crate::rpc::tasks::task_to_json;
use crate::rpc::RpcState;
use crate::runtime::{LandingProgress, RuntimeTracker, WorkspaceLeaseGuard};

/// Maximum number of clean-tree passing entries retained in [`CheckPassCache`].
pub const MAX_CHECK_CACHE_ENTRIES: usize = 64;

/// Time-to-live for [`CheckPassCache`] entries (30 minutes).
pub const CHECK_CACHE_TTL_MS: i64 = 1_800_000;

/// Threshold above which passing landing verification checks emit an actionable warning (1 minute).
pub const SLOW_LANDING_CHECKS_WARN_MS: i64 = 60_000;

/// Tail buffer retained per stdout/stderr pipe when executing check commands.
const MAX_OUTPUT_TAIL_BYTES: usize = 64 * 1024;

/// Poll interval while waiting for a check command child process to finish or time out.
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(15);

/// Maximum time to wait for stdout/stderr pipe reader threads to finish after child exit/kill.
const POST_KILL_PIPE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Machine-wide lock serializing landing check runs across projects within this daemon process.
/// Mirrors `checksInFlight` in `src/daemon/landing.ts` (`t697`).
static CHECK_EXECUTION_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CheckCacheKey {
    project_id: String,
    tree_sha: String,
    stages: Vec<Vec<String>>,
    sorted_env_pairs: Vec<(String, String)>,
}

struct CacheEntry {
    passed: usize,
    cached_at: i64,
}

#[derive(Default)]
struct CacheInner {
    entries: VecDeque<(CheckCacheKey, CacheEntry)>,
}

/// Bounded LRU+TTL cache of passing check-stage results keyed on clean git trees.
#[derive(Clone, Default)]
pub struct CheckPassCache {
    inner: Arc<Mutex<CacheInner>>,
}

impl CheckPassCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.entries.clear();
    }

    pub fn len(&self) -> usize {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, key: &CheckCacheKey, now: i64) -> Option<usize> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let pos = inner.entries.iter().position(|(k, _)| k == key)?;
        let (k, entry) = inner.entries.remove(pos)?;
        if now.saturating_sub(entry.cached_at) > CHECK_CACHE_TTL_MS {
            return None;
        }
        let passed = entry.passed;
        inner.entries.push_back((k, entry));
        Some(passed)
    }

    fn put(&self, key: CheckCacheKey, passed: usize, now: i64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(pos) = inner.entries.iter().position(|(k, _)| k == &key) {
            inner.entries.remove(pos);
        }
        while inner.entries.len() >= MAX_CHECK_CACHE_ENTRIES {
            inner.entries.pop_front();
        }
        inner
            .entries
            .push_back((key, CacheEntry { passed, cached_at: now }));
    }
}

/// Outcome of running a project's configured check stages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckStageResult {
    pub passed: usize,
    pub failed: Option<String>,
    pub cache_hit: bool,
    pub elapsed_ms: i64,
    pub slow_warning: Option<String>,
}

/// Format an actionable warning when landing verification checks exceed `warn_ms` (default 60s).
/// Returns `None` when checks finished under the threshold or warnings are disabled (`warn_ms <= 0`).
pub fn format_slow_check_warning(
    elapsed_ms: i64,
    command_timings: &[(String, i64)],
    warn_ms: i64,
) -> Option<String> {
    if warn_ms <= 0 || elapsed_ms < warn_ms {
        return None;
    }
    let elapsed_sec = elapsed_ms as f64 / 1000.0;
    let warn_sec = warn_ms / 1000;
    let slowest = command_timings
        .iter()
        .filter(|(_, ms)| *ms > 0)
        .max_by_key(|(_, ms)| *ms);
    let detail = match slowest {
        Some((cmd, ms)) => format!(" Slowest check: `{cmd}` ({:.1}s).", *ms as f64 / 1000.0),
        None => String::new(),
    };
    Some(format!(
        "WARNING: landing verification checks took {elapsed_sec:.1}s (target <{warn_sec}s, worst-case <120s).{detail} Action item: optimize the check commands to bring landing verification back under {warn_sec}s."
    ))
}

/// Outcome of attempting to automatically land a completed task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoLandResult {
    Landed {
        task_id: String,
        target: String,
        base_sha: String,
        head_sha: String,
        commits_recorded: usize,
        verified: bool,
        cache_hit: bool,
    },
    Queued {
        task_id: String,
        reason: String,
    },
    Held {
        task_id: String,
        reason: String,
    },
    AutoRetried {
        task_id: String,
        cause: String,
        reason: String,
    },
    LeftOnBranch {
        task_id: String,
        branch: String,
    },
}

/// RAII guard clearing the landing mark and releasing the per-project landing lock (and optional
/// trunk lease) on every exit path.
struct LandingGuard<'a> {
    tracker: &'a RuntimeTracker,
    project_id: &'a str,
    task_id: &'a str,
    holds_trunk: bool,
}

impl<'a> LandingGuard<'a> {
    fn enter(
        tracker: &'a RuntimeTracker,
        project_id: &'a str,
        task_id: &'a str,
        holds_trunk: bool,
    ) -> Self {
        tracker.mark_landing(task_id);
        Self {
            tracker,
            project_id,
            task_id,
            holds_trunk,
        }
    }
}

impl Drop for LandingGuard<'_> {
    fn drop(&mut self) {
        self.tracker
            .end_project_landing(self.project_id, self.task_id, self.holds_trunk);
    }
}

fn landing_temp_base() -> PathBuf {
    let base = std::env::temp_dir();
    std::fs::canonicalize(&base)
        .map(canonical_path)
        .unwrap_or(base)
}

/// Best-effort junction (Windows) or symlink (Unix) of `root/node_modules` into a temporary
/// landing worktree when `node_modules` is gitignored and dependency manifests match byte-for-byte.
/// Avoids triggering a full `npm install` on every temp-worktree landing verification (`t1715`).
fn maybe_link_temp_node_modules(root: &Path, worktree: &Path) -> Option<PathBuf> {
    let root_nm = root.join("node_modules");
    let wt_nm = worktree.join("node_modules");
    if !root_nm.is_dir() || wt_nm.exists() {
        return None;
    }
    if git(worktree, &["check-ignore", "-q", "node_modules/"]).is_err()
        && git(worktree, &["check-ignore", "-q", "node_modules"]).is_err()
    {
        return None;
    }
    let root_lock = root.join("package-lock.json");
    let wt_lock = worktree.join("package-lock.json");
    let manifests_match = if root_lock.is_file() || wt_lock.is_file() {
        match (std::fs::read(&root_lock), std::fs::read(&wt_lock)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    } else {
        match (
            std::fs::read(root.join("package.json")),
            std::fs::read(worktree.join("package.json")),
        ) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    };
    if !manifests_match {
        return None;
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let link = canonical_path(wt_nm.clone());
        let target = canonical_path(root_nm);
        let mut cmd = Command::new("cmd");
        cmd.arg("/d")
            .arg("/s")
            .arg("/c")
            .raw_arg(format!(
                "\"mklink /J \"{}\" \"{}\"\"",
                link.to_string_lossy(),
                target.to_string_lossy()
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        hide_window(&mut cmd);
        if cmd.status().ok().is_some_and(|s| s.success()) {
            return Some(wt_nm);
        }
        None
    }

    #[cfg(not(windows))]
    {
        if std::os::unix::fs::symlink(&root_nm, &wt_nm).is_ok() {
            // A directory-only ignore rule need not ignore the symlink itself.
            if git(worktree, &["check-ignore", "-q", "node_modules"]).is_ok() {
                return Some(wt_nm);
            }
            unlink_temp_node_modules(&wt_nm);
        }
        None
    }
}

/// Remove only the reparse point / symlink created by [`maybe_link_temp_node_modules`], never its target.
fn unlink_temp_node_modules(link_path: &Path) {
    #[cfg(windows)]
    {
        let _ = std::fs::remove_dir(link_path);
    }
    #[cfg(not(windows))]
    {
        let _ = std::fs::remove_file(link_path);
    }
}

/// RAII guard removing a temporary landing worktree created inside `landing_temp_base()`.
struct TempWorktreeGuard {
    root: PathBuf,
    path: PathBuf,
    linked_node_modules: Option<PathBuf>,
    active: bool,
}

impl TempWorktreeGuard {
    fn create(root: &Path, branch: &str) -> Result<Self, String> {
        let path = landing_temp_base().join(format!("warmstart-land-{}", Uuid::new_v4().simple()));
        let path_str = path.to_string_lossy().into_owned();
        git(root, &["worktree", "add", "--", &path_str, branch])
            .map_err(|e| format!("could not create landing worktree for '{branch}': {e}"))?;
        let linked_node_modules = maybe_link_temp_node_modules(root, &path);
        Ok(Self {
            root: root.to_path_buf(),
            path,
            linked_node_modules,
            active: true,
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn cleanup(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(nm) = self.linked_node_modules.take() {
            unlink_temp_node_modules(&nm);
        }
        let path_str = self.path.to_string_lossy().into_owned();
        let _ = git(&self.root, &["worktree", "remove", "--force", &path_str]);
        if self.path.exists() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
        let _ = git(&self.root, &["worktree", "prune"]);
    }
}

impl Drop for TempWorktreeGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn normalize_stages(stages: &[Vec<String>]) -> Vec<Vec<String>> {
    stages
        .iter()
        .map(|stage| {
            stage
                .iter()
                .map(|cmd| cmd.trim())
                .filter(|cmd| !cmd.is_empty())
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .filter(|stage| !stage.is_empty())
        .collect()
}

fn clean_tree_cache_key(
    project_id: &str,
    cwd: &Path,
    stages: &[Vec<String>],
    sorted_env_pairs: &[(String, String)],
) -> Option<CheckCacheKey> {
    // Do NOT trim stdout: leading whitespace in `git status --porcelain` is data.
    let status = git(cwd, &["status", "--porcelain"]).ok()?;
    if !status.is_empty() {
        return None;
    }
    let tree_bytes = git(cwd, &["rev-parse", "HEAD^{tree}"]).ok()?;
    let tree_sha = String::from_utf8(tree_bytes).ok()?.trim().to_string();
    if tree_sha.is_empty() {
        return None;
    }
    Some(CheckCacheKey {
        project_id: project_id.to_string(),
        tree_sha,
        stages: stages.to_vec(),
        sorted_env_pairs: sorted_env_pairs.to_vec(),
    })
}

fn build_check_env(sorted_env_pairs: &[(String, String)]) -> BTreeMap<String, String> {
    let mut env = spawn_env();
    env.insert("NO_COLOR".to_string(), "1".to_string());
    env.insert("FORCE_COLOR".to_string(), "0".to_string());
    for (k, v) in sorted_env_pairs {
        if cfg!(windows) && k.eq_ignore_ascii_case("PATH") {
            let key = path_key(&env);
            env.insert(key, v.clone());
        } else {
            env.insert(k.clone(), v.clone());
        }
    }
    env
}

fn drain_pipe_tail<R: Read>(mut reader: R) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > MAX_OUTPUT_TAIL_BYTES {
                    let drop_bytes = buf.len() - MAX_OUTPUT_TAIL_BYTES;
                    buf.drain(..drop_bytes);
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Kill only the spawned child process tree by PID (never by image name).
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

/// Kill only the spawned child process group by PID (never by image name).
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

fn build_shell_command(command: &str, cwd: &Path, env: &BTreeMap<String, String>) -> Command {
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        c.arg("/d")
            .arg("/s")
            .arg("/c")
            .raw_arg(format!("\"{command}\""));
        hide_window(&mut c);
        c
    };

    #[cfg(not(windows))]
    let mut cmd = {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new("sh");
        c.args(["-c", command]).process_group(0);
        c
    };

    cmd.current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn run_shell_command_with_timeout(
    command: &str,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout_ms: u64,
) -> Result<(), String> {
    let mut cmd = build_shell_command(command, cwd, env);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn check command '{command}': {e}"))?;
    let pid = child.id();

    let stdout_rx = child.stdout.take().map(|s| {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(drain_pipe_tail(s));
        });
        rx
    });
    let stderr_rx = child.stderr.take().map(|s| {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(drain_pipe_tail(s));
        });
        rx
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if timeout_ms > 0 && start.elapsed() >= Duration::from_millis(timeout_ms) {
                    kill_child_tree(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!("command timed out after {timeout_ms}ms: {command}"));
                }
                thread::sleep(CHILD_POLL_INTERVAL);
            }
            Err(e) => {
                break Err(format!("failed waiting on check command '{command}': {e}"));
            }
        }
    };

    let drain_deadline = Instant::now() + POST_KILL_PIPE_DRAIN_TIMEOUT;
    let drain = |rx: Option<mpsc::Receiver<String>>| -> String {
        let Some(rx) = rx else {
            return String::new();
        };
        let remaining = drain_deadline.saturating_duration_since(Instant::now());
        rx.recv_timeout(remaining).unwrap_or_default()
    };
    let stdout = drain(stdout_rx);
    let stderr = drain(stderr_rx);

    let combined = format!("{}{}", stdout, stderr);
    let tail = combined.trim();

    let exit = match status {
        Ok(st) => st,
        Err(msg) => {
            if tail.is_empty() {
                return Err(msg);
            }
            let truncated = truncate_tail(tail, 2000);
            return Err(format!("{msg}\n{truncated}"));
        }
    };
    if exit.success() {
        return Ok(());
    }

    let code_label = exit
        .code()
        .map(|c| format!("exit {c}"))
        .unwrap_or_else(|| "terminated by signal".to_string());
    if tail.is_empty() {
        Err(format!("check failed ({code_label}): {command}"))
    } else {
        let truncated = truncate_tail(tail, 2000);
        Err(format!(
            "check failed ({code_label}): {command}\n{truncated}"
        ))
    }
}

fn truncate_tail(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while !text.is_char_boundary(start) && start < text.len() {
        start += 1;
    }
    &text[start..]
}

/// Run check stages sequentially with concurrent commands inside each stage, backed by
/// [`CheckPassCache`] on clean git trees.
pub fn run_check_stages(
    project_id: &str,
    cwd: &Path,
    stages: &[Vec<String>],
    timeout_ms: u64,
    cache: &CheckPassCache,
    now: i64,
) -> CheckStageResult {
    run_check_stages_with_env(project_id, cwd, stages, &[], timeout_ms, cache, now)
}

struct CheckProgressCtx<'a> {
    state: &'a RpcState,
    tracker: &'a RuntimeTracker,
    task_id: &'a str,
    project_name: &'a str,
    task_seq: i64,
    base_now: i64,
    started: Instant,
}

impl CheckProgressCtx<'_> {
    fn elapsed_now(&self) -> i64 {
        self.base_now
            .saturating_add(self.started.elapsed().as_millis() as i64)
    }
}

fn update_landing_progress(
    state: &RpcState,
    tracker: &RuntimeTracker,
    task_id: &str,
    progress: LandingProgress,
) {
    tracker.set_landing_progress(task_id, progress);
    broadcast_task(state, task_id);
}

fn run_check_stages_with_env(
    project_id: &str,
    cwd: &Path,
    stages: &[Vec<String>],
    sorted_env_pairs: &[(String, String)],
    timeout_ms: u64,
    cache: &CheckPassCache,
    now: i64,
) -> CheckStageResult {
    run_check_stages_with_env_progress(
        project_id,
        cwd,
        stages,
        sorted_env_pairs,
        timeout_ms,
        cache,
        now,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_check_stages_with_env_progress(
    project_id: &str,
    cwd: &Path,
    stages: &[Vec<String>],
    sorted_env_pairs: &[(String, String)],
    timeout_ms: u64,
    cache: &CheckPassCache,
    now: i64,
    progress_ctx: Option<CheckProgressCtx<'_>>,
) -> CheckStageResult {
    let normalized = normalize_stages(stages);
    if normalized.is_empty() {
        return CheckStageResult {
            passed: 0,
            failed: None,
            cache_hit: false,
            elapsed_ms: 0,
            slow_warning: None,
        };
    }

    let initial_key = clean_tree_cache_key(project_id, cwd, &normalized, sorted_env_pairs);
    if let Some(ref key) = initial_key {
        if let Some(passed) = cache.get(key, now) {
            return CheckStageResult {
                passed,
                failed: None,
                cache_hit: true,
                elapsed_ms: 0,
                slow_warning: None,
            };
        }
    }

    // Serialize landing checks across projects so concurrent suites do not starve CPU/disk.
    let check_mutex = CHECK_EXECUTION_LOCK.get_or_init(|| Mutex::new(()));
    let _check_lock = match check_mutex.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::WouldBlock) => {
            if let Some(ref ctx) = progress_ctx {
                struct CheckQueueGuard<'b>(&'b RuntimeTracker);
                impl Drop for CheckQueueGuard<'_> {
                    fn drop(&mut self) {
                        self.0.leave_check_queue();
                    }
                }
                let (queued_behind, active) = ctx.tracker.enter_check_queue();
                let _queue_guard = CheckQueueGuard(ctx.tracker);
                let (active_project, active_task_seq, active_command) = match active {
                    Some((proj, seq, cmd)) => (Some(proj), Some(seq), Some(cmd)),
                    None => (None, None, None),
                };
                update_landing_progress(
                    ctx.state,
                    ctx.tracker,
                    ctx.task_id,
                    LandingProgress::queued_checks(
                        ctx.elapsed_now(),
                        queued_behind,
                        active_project,
                        active_task_seq,
                        active_command,
                    ),
                );
                check_mutex
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            } else {
                check_mutex
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            }
        }
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
    };

    // Re-check after acquiring the lock in case an earlier queued landing just warmed the cache.
    if let Some(ref key) = initial_key {
        if let Some(passed) = cache.get(key, now) {
            return CheckStageResult {
                passed,
                failed: None,
                cache_hit: true,
                elapsed_ms: 0,
                slow_warning: None,
            };
        }
    }

    struct ActiveCheckGuard<'b> {
        tracker: &'b RuntimeTracker,
        task_id: &'b str,
    }
    impl Drop for ActiveCheckGuard<'_> {
        fn drop(&mut self) {
            self.tracker.clear_active_check(self.task_id);
        }
    }
    let _active_check_guard = progress_ctx.as_ref().map(|ctx| ActiveCheckGuard {
        tracker: ctx.tracker,
        task_id: ctx.task_id,
    });

    let started = Instant::now();
    let env = build_check_env(sorted_env_pairs);
    let mut passed = 0usize;
    let mut command_timings: Vec<(String, i64)> = Vec::new();
    let total_steps = normalized.iter().map(Vec::len).sum::<usize>();
    let mut step = 1usize;

    for stage in &normalized {
        if let Some(ref ctx) = progress_ctx {
            let cmd_label = stage.join(" && ");
            ctx.tracker
                .set_active_check(ctx.task_id, ctx.project_name, ctx.task_seq, &cmd_label);
            update_landing_progress(
                ctx.state,
                ctx.tracker,
                ctx.task_id,
                LandingProgress::running_checks(ctx.elapsed_now(), cmd_label, step, total_steps),
            );
        }
        let outcomes: Vec<(String, i64, Result<(), String>)> = thread::scope(|scope| {
            let handles: Vec<_> = stage
                .iter()
                .map(|command| {
                    let env_ref = &env;
                    let cmd_ref = command.as_str();
                    scope.spawn(move || {
                        let cmd_started = Instant::now();
                        let res = run_shell_command_with_timeout(cmd_ref, cwd, env_ref, timeout_ms);
                        let cmd_ms = cmd_started.elapsed().as_millis() as i64;
                        if res.is_ok() {
                            tracing::info!("{project_id}: check \"{cmd_ref}\" passed in {cmd_ms}ms");
                        } else {
                            tracing::info!("{project_id}: check \"{cmd_ref}\" failed in {cmd_ms}ms");
                        }
                        (cmd_ref.to_string(), cmd_ms, res)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        (
                            String::new(),
                            0,
                            Err("check command thread panicked".to_string()),
                        )
                    })
                })
                .collect()
        });

        let mut first_failure: Option<String> = None;
        for (cmd_label, cmd_ms, outcome) in outcomes {
            command_timings.push((cmd_label, cmd_ms));
            match outcome {
                Ok(()) => passed += 1,
                Err(msg) => {
                    if first_failure.is_none() {
                        first_failure = Some(msg);
                    }
                }
            }
        }
        if let Some(reason) = first_failure {
            return CheckStageResult {
                passed,
                failed: Some(reason),
                cache_hit: false,
                elapsed_ms: started.elapsed().as_millis() as i64,
                slow_warning: None,
            };
        }
        step = step.saturating_add(stage.len());
    }

    // Re-verify the tree remained clean before caching so dirty side effects are never cached.
    if let Some(key) = initial_key {
        if clean_tree_cache_key(project_id, cwd, &normalized, sorted_env_pairs).as_ref()
            == Some(&key)
        {
            cache.put(key, passed, now);
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as i64;
    let slow_warning =
        format_slow_check_warning(elapsed_ms, &command_timings, SLOW_LANDING_CHECKS_WARN_MS);
    if let Some(ref w) = slow_warning {
        tracing::warn!("{project_id}: {w}");
    }

    CheckStageResult {
        passed,
        failed: None,
        cache_hit: false,
        elapsed_ms,
        slow_warning,
    }
}

fn read_project_check_stages(project_cfg: &Value) -> Vec<Vec<String>> {
    if let Some(groups) = project_cfg.get("checkGroups").and_then(Value::as_array) {
        let stages: Vec<Vec<String>> = groups
            .iter()
            .filter_map(Value::as_array)
            .map(|group| {
                group
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|stage| !stage.is_empty())
            .collect();
        if !stages.is_empty() {
            return stages;
        }
    }

    match project_cfg.get("check") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|cmd| vec![cmd.to_string()])
            .collect(),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![vec![trimmed.to_string()]]
            }
        }
        _ => Vec::new(),
    }
}

fn read_sorted_env_pairs(project_cfg: &Value) -> Vec<(String, String)> {
    let Some(obj) = project_cfg.get("env").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut pairs: Vec<(String, String)> = obj
        .iter()
        .filter_map(|(k, v)| match v {
            Value::String(s) => Some((k.clone(), s.clone())),
            Value::Number(n) => Some((k.clone(), n.to_string())),
            _ => None,
        })
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    pairs
}

fn configured_trust(project_cfg: &Value) -> RepoTrust {
    let perm = project_cfg
        .get("landing")
        .and_then(|l| l.get("upstreamPermission").or_else(|| l.get("originPermission")))
        .and_then(Value::as_str);
    if perm.is_some() {
        return RepoTrust::from_viewer_permission(perm);
    }
    match project_cfg
        .get("landing")
        .and_then(|l| l.get("repoTrust"))
        .and_then(Value::as_str)
    {
        Some("own") => RepoTrust::Own,
        Some("external") => RepoTrust::External,
        _ => RepoTrust::Unknown,
    }
}

fn resolve_finish_policy_raw(state: &RpcState, task_policy: &str, project_cfg: &Value) -> String {
    let fleet_policy = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select value from settings where key = 'finishPolicy'")?;
            let mut rows = stmt.query(())?;
            match rows.next()? {
                Some(row) => Ok(Some(row.get::<_, String>(0)?)),
                None => Ok(None),
            }
        })
        .ok()
        .flatten()
        .and_then(|raw| {
            serde_json::from_str::<String>(&raw)
                .ok()
                .or(Some(raw.trim().to_string()))
        });

    let project_policy = project_cfg
        .get("landing")
        .and_then(|l| l.get("finish").or_else(|| l.get("strategy")))
        .and_then(Value::as_str)
        .or_else(|| project_cfg.get("finish").and_then(Value::as_str));

    let chosen = Some(task_policy)
        .filter(|p| !p.trim().is_empty() && *p != "inherit")
        .or_else(|| project_policy.filter(|p| !p.trim().is_empty() && *p != "inherit"))
        .or_else(|| {
            fleet_policy
                .as_deref()
                .filter(|p| !p.trim().is_empty() && *p != "inherit")
        })
        .unwrap_or("commit-and-merge");

    match chosen {
        "leave-branch" => "await-human".to_string(),
        "auto-land" => "commit-and-push".to_string(),
        other => other.to_string(),
    }
}

/// Resolve the effective finish policy name for `task`.
///
/// Open conversations (`kind == "conversation"` and `finish_policy == "inherit"`) always answer
/// `"await-human"` from their kind, above project and fleet settings.
pub fn resolve_finish_policy_name(state: &RpcState, task: &Task) -> String {
    if task.kind == "conversation" && task.finish_policy == "inherit" {
        return "await-human".to_string();
    }
    let project_cfg: Value = load_project_for_task(state, task.project_id.as_deref())
        .ok()
        .and_then(|p| serde_json::from_str::<Value>(&p.config_json).ok())
        .unwrap_or_else(|| json!({}));
    resolve_finish_policy_raw(state, &task.finish_policy, &project_cfg)
}

/// Returns `true` when `task_complete` should rest `task` at `awaiting_human` instead of
/// marking it `completed` (so dependents remain `blocked` until a person finishes or lands it).
pub fn task_awaits_human_on_complete(state: &RpcState, task: &Task) -> bool {
    if resolve_finish_policy_name(state, task) != "await-human" {
        return false;
    }
    matches!(task.kind.as_str(), "work" | "conversation")
        || matches!(task.finish_policy.as_str(), "await-human" | "leave-branch")
}

/// Standard hold reason for a task whose `await-human` finish policy rested after completion.
pub fn await_human_hold_reason(task: &Task) -> String {
    match task.branch.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(branch) => format!("Finished on `{branch}` and waiting for your review"),
        None => "Finished and waiting for your review".to_string(),
    }
}

fn resolve_strategy(state: &RpcState, task_policy: &str, project_cfg: &Value) -> LandingStrategy {
    match resolve_finish_policy_raw(state, task_policy, project_cfg).as_str() {
        "leave-branch" | "await-human" | "commit-only" | "report-only" | "custom" => {
            LandingStrategy::LeaveBranch
        }
        "commit-and-verify" | "verify-only" => LandingStrategy::CommitAndVerify,
        "merge-branch" => LandingStrategy::MergeBranch,
        "commit-and-merge" | "merge-local" => LandingStrategy::MergeLocal,
        "commit-and-push" | "auto-land" => LandingStrategy::CommitAndPush,
        "pull-request" => LandingStrategy::PullRequest,
        _ => LandingStrategy::MergeLocal,
    }
}

pub(crate) fn resolve_project_target(project_cfg: &Value) -> String {
    project_cfg
        .get("landing")
        .and_then(|l| l.get("target"))
        .and_then(Value::as_str)
        .or_else(|| project_cfg.get("landingTarget").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("main")
        .to_string()
}

fn resolve_target(task_target: Option<&str>, project_cfg: &Value) -> String {
    task_target
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| resolve_project_target(project_cfg))
}

fn is_parent_aggregation_target(
    state: &RpcState,
    task: &Task,
    target: &str,
    project_target: &str,
) -> bool {
    let Some(parent_id) = task.parent_task_id.as_deref() else {
        return false;
    };
    if let Ok(Some(parent)) = state.db.get_task(parent_id) {
        if parent.branch.as_deref().map(str::trim) == Some(target) {
            return true;
        }
    }
    task.landing_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|t| t != project_target)
}

/// Resolve the effective landing strategy for `task`.
///
/// Tasks targeting a non-trunk branch (for example `task_create --aggregate` or Plan & Split
/// children targeting their parent's branch) merge locally via `MergeBranch` using a
/// compare-and-swap `git update-ref` rather than demanding the operator's trunk checkout sit on
/// that branch. For parent-aggregation children whose `finish_policy` is still `"inherit"`, a
/// project configured for `pull-request` also resolves to `MergeBranch` so subtasks merge into
/// the parent's local branch without opening pull requests or hitting `origin_refusal`.
pub(crate) fn resolve_strategy_for_task(
    state: &RpcState,
    task: &Task,
    project_cfg: &Value,
) -> LandingStrategy {
    let raw = resolve_strategy(state, &task.finish_policy, project_cfg);
    let project_target = resolve_project_target(project_cfg);
    let target = resolve_target(task.landing_target.as_deref(), project_cfg);
    let has_custom_target = task
        .landing_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|t| t != project_target);
    if !has_custom_target {
        return raw;
    }
    match raw {
        LandingStrategy::MergeLocal | LandingStrategy::CommitAndPush => LandingStrategy::MergeBranch,
        LandingStrategy::PullRequest
            if task.finish_policy == "inherit"
                && is_parent_aggregation_target(state, task, &target, &project_target) =>
        {
            LandingStrategy::MergeBranch
        }
        other => other,
    }
}

pub(crate) fn format_landing_queue_reason(state: &RpcState, holder_id: &str) -> String {
    let label = state
        .db
        .get_task(holder_id)
        .ok()
        .flatten()
        .map(|t| format!("t{}", t.seq))
        .unwrap_or_else(|| holder_id.to_string());
    format!("waiting for trunk held by {label}")
}

/// Returns `true` when `task` is a work task with a branch and project whose effective finish
/// policy performs automatic landing or verification (so completion must wait for landing).
pub fn task_needs_auto_land(state: &RpcState, task: &Task) -> bool {
    if task.kind != "work" {
        return false;
    }
    let has_branch = task
        .branch
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if !has_branch {
        return false;
    }
    let Ok(project) = load_project_for_task(state, task.project_id.as_deref()) else {
        return false;
    };
    let project_cfg: Value =
        serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}));
    resolve_strategy_for_task(state, task, &project_cfg) != LandingStrategy::LeaveBranch
}

fn blocked_dependent_ids(state: &RpcState, task_id: &str) -> Vec<String> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select t.id
                   from task_deps d
                   join tasks t on t.id = d.task_id
                  where d.depends_on = ? and t.deleted_at is null and t.status = 'blocked'",
            )?;
            let mut rows = stmt.query((task_id,))?;
            let mut ids = Vec::new();
            while let Some(row) = rows.next()? {
                ids.push(row.get::<_, String>(0)?);
            }
            Ok(ids)
        })
        .unwrap_or_default()
}

pub(crate) fn broadcast_unblocked_dependents(state: &RpcState, blocked_before: &[String]) {
    for dep_id in blocked_before {
        if let Ok(Some(dep)) = state.db.get_task(dep_id) {
            if dep.status != "blocked" {
                let out = task_to_json(state, &dep);
                state.broadcast(&json!({ "type": "task.changed", "task": out }));
            }
        }
    }
}

fn broadcast_task(state: &RpcState, task_id: &str) {
    if let Ok(Some(updated)) = state.db.get_task(task_id) {
        let out = task_to_json(state, &updated);
        state.broadcast(&json!({ "type": "task.changed", "task": out }));
    }
}

pub(crate) fn dependent_statuses_for(state: &RpcState, task_id: &str) -> Vec<(String, String)> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select distinct t.id, t.status
                   from task_deps d
                   join tasks t on t.id = d.task_id
                  where d.depends_on = ? and t.deleted_at is null",
            )?;
            let mut rows = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
            }
            Ok(out)
        })
        .unwrap_or_default()
}

pub(crate) fn broadcast_changed_dependents(state: &RpcState, before: &[(String, String)]) {
    for (dep_id, prev_status) in before {
        if let Ok(Some(dep)) = state.db.get_task(dep_id) {
            if dep.status != *prev_status {
                let out = task_to_json(state, &dep);
                state.broadcast(&json!({ "type": "task.changed", "task": out }));
            }
        }
    }
}

fn settle_leave_branch_queued_task(state: &RpcState, task: &Task, now: i64) {
    if task.status != "landing_queued" {
        return;
    }
    if task_awaits_human_on_complete(state, task) {
        let deps_before = dependent_statuses_for(state, &task.id);
        let _ = set_status(
            &state.db,
            &task.id,
            TaskStatus::AwaitingHuman,
            StatusExtra {
                assignee: Some(Some("human".to_string())),
                hold_reason: Some(Some(await_human_hold_reason(task))),
                hold_until: Some(None),
                ..Default::default()
            },
            now,
        );
        broadcast_task(state, &task.id);
        broadcast_changed_dependents(state, &deps_before);
        return;
    }
    let blocked_before = blocked_dependent_ids(state, &task.id);
    let _ = set_status(
        &state.db,
        &task.id,
        TaskStatus::Completed,
        StatusExtra {
            hold_reason: Some(None),
            hold_until: Some(None),
            ..Default::default()
        },
        now,
    );
    broadcast_task(state, &task.id);
    crate::runtime::delegation::on_task_settled(state, &task.id, now);
    broadcast_unblocked_dependents(state, &blocked_before);
    state.nudge_scheduler();
}

fn hold_task(
    state: &RpcState,
    task_id: &str,
    reason: &str,
    event: &str,
    now: i64,
    broadcast: bool,
) -> Result<AutoLandResult, String> {
    let deps_before = dependent_statuses_for(state, task_id);
    set_status(
        &state.db,
        task_id,
        TaskStatus::AwaitingHuman,
        StatusExtra {
            assignee: Some(Some("human".to_string())),
            hold_reason: Some(Some(reason.to_string())),
            ..Default::default()
        },
        now,
    )
    .map_err(|e| e.to_string())?;
    append_task_message(
        &state.db,
        task_id,
        "system",
        reason,
        None,
        Some(event),
        None,
        now,
    )
    .map_err(|e| e.to_string())?;
    if broadcast {
        broadcast_task(state, task_id);
        broadcast_changed_dependents(state, &deps_before);
    }
    Ok(AutoLandResult::Held {
        task_id: task_id.to_string(),
        reason: reason.to_string(),
    })
}

fn hold_if_still_queued_on_error(
    state: &RpcState,
    task_id: &str,
    err: &str,
    now: i64,
    broadcast: bool,
) {
    let still_queued = state
        .db
        .get_task(task_id)
        .ok()
        .flatten()
        .is_some_and(|t| t.status == "landing_queued");
    if still_queued {
        if let Err(hold_err) = hold_task(state, task_id, err, "landing.failed", now, broadcast) {
            tracing::warn!(
                "failed to hold queued task {task_id} after auto-land error ({err}): {hold_err}"
            );
        }
    }
}

fn queue_task_inner(
    state: &RpcState,
    task_id: &str,
    previous_status: &str,
    reason: &str,
    now: i64,
    broadcast: bool,
) -> Result<AutoLandResult, String> {
    if previous_status == "landing_queued"
        && state.db.get_task(task_id).ok().flatten().is_some_and(|t| {
            t.status == "landing_queued" && t.hold_reason.as_deref() == Some(reason)
        })
    {
        return Ok(AutoLandResult::Queued {
            task_id: task_id.to_string(),
            reason: reason.to_string(),
        });
    }
    set_status(
        &state.db,
        task_id,
        TaskStatus::LandingQueued,
        StatusExtra {
            assignee: Some(None),
            hold_reason: Some(Some(reason.to_string())),
            ..Default::default()
        },
        now,
    )
    .map_err(|e| e.to_string())?;
    if previous_status != "landing_queued" {
        append_task_message(
            &state.db,
            task_id,
            "system",
            reason,
            None,
            Some("landing_queued"),
            None,
            now,
        )
        .map_err(|e| e.to_string())?;
    }
    if broadcast {
        broadcast_task(state, task_id);
    }
    Ok(AutoLandResult::Queued {
        task_id: task_id.to_string(),
        reason: reason.to_string(),
    })
}

fn queue_task(
    state: &RpcState,
    task_id: &str,
    previous_status: &str,
    reason: &str,
    now: i64,
) -> Result<AutoLandResult, String> {
    queue_task_inner(state, task_id, previous_status, reason, now, true)
}

fn try_git_trimmed(cwd: &Path, args: &[&str]) -> Option<String> {
    git(cwd, args)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn is_sha40(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Collect conflicted file paths from an in-progress git rebase or merge (before aborting).
pub(crate) fn collect_conflicted_files(dir: &Path) -> Vec<String> {
    let Ok(raw) = git(dir, &["diff", "--name-only", "--diff-filter=U"]) else {
        return Vec::new();
    };
    let mut files: Vec<String> = String::from_utf8_lossy(&raw)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    files.sort();
    files.dedup();
    files
}

/// Format an actionable conflict refusal naming any conflicted files captured before abort.
pub(crate) fn format_conflict_reason(
    kind: &str,
    branch: &str,
    target: &str,
    files: &[String],
    err: &impl std::fmt::Display,
) -> String {
    if !files.is_empty() {
        format!(
            "{kind} conflict landing '{branch}' onto '{target}' (conflicted files: {}) — use Resolve & retry to rebase and resolve conflicts",
            files.join(", ")
        )
    } else {
        format!("{kind} conflict landing '{branch}' onto '{target}': {err}")
    }
}

/// Read project configuration from disk at landing time, falling back to the DB cache if absent.
fn load_fresh_project_config(project: &Project) -> Value {
    let (cfg, path) = crate::rpc::projects::load_project_config(Path::new(&project.root));
    if path.is_some() {
        cfg
    } else {
        serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}))
    }
}

/// Return true when `mandate_json` permits landing (or omits `allowed` for legacy rows).
fn mandate_allows_land(mandate_json: &str) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(mandate_json) else {
        return true;
    };
    let Some(allowed) = val.get("allowed").and_then(Value::as_array) else {
        return true;
    };
    allowed
        .iter()
        .filter_map(Value::as_str)
        .any(|s| s == "land" || s == "*")
}

/// Compute the next numbered branch name after a conversation landing retires `current_branch`.
pub(crate) fn next_branch_name(task: &Task, current_branch: &str, next_unit: i64) -> String {
    let prefix_plain = format!("warmstart/t{}-", task.seq);
    let prefix_unit = format!("warmstart/t{}.", task.seq);
    let slug = if let Some(rest) = current_branch.strip_prefix(&prefix_unit) {
        rest.split_once('-').map(|(_, s)| s).unwrap_or(rest)
    } else if let Some(rest) = current_branch.strip_prefix(&prefix_plain) {
        rest
    } else {
        current_branch
    };
    let clean_slug = if slug.trim().is_empty() {
        "task"
    } else {
        slug
    };
    format!("warmstart/t{}.{next_unit}-{clean_slug}", task.seq)
}

fn is_rescue_tip(root: &Path, branch: &str) -> bool {
    try_git_trimmed(root, &["log", "-1", "--format=%B", branch])
        .is_some_and(|msg| msg.contains("Multi-Agent-Controller-Rescue"))
}

enum PrepareWorktreeError {
    Contended(String),
    Failed(String),
}

enum WorktreeLocation {
    /// Non-root worktree (e.g. a pool slot) already has `branch` checked out and is leased.
    PoolWorktree(WorkspaceLeaseGuard),
    /// The project trunk root itself has `branch` checked out.
    Root,
    /// Temporary worktree created solely for rebase + checks.
    Temp(TempWorktreeGuard),
}

impl WorktreeLocation {
    fn path<'a>(&'a self, root: &'a Path) -> &'a Path {
        match self {
            Self::PoolWorktree(guard) => guard.path(),
            Self::Root => root,
            Self::Temp(g) => g.path(),
        }
    }

    fn release_for_trunk_merge(self, root: &Path, target: &str) -> Result<(), String> {
        match self {
            Self::PoolWorktree(mut guard) => {
                // Detach BEFORE releasing the workspace lease so no dispatch can claim the slot
                // mid-switch.
                let res = git(guard.path(), &["switch", "--detach", "HEAD"])
                    .map_err(|e| format!("could not detach pool worktree before merge: {e}"));
                guard.release();
                res.map(|_| ())
            }
            Self::Root => {
                git(root, &["switch", target])
                    .map_err(|e| format!("could not switch trunk checkout to '{target}': {e}"))?;
                Ok(())
            }
            Self::Temp(mut guard) => {
                guard.cleanup();
                Ok(())
            }
        }
    }

    fn release_without_trunk_merge(self) {
        match self {
            Self::PoolWorktree(mut guard) => {
                let _ = git(guard.path(), &["switch", "--detach", "HEAD"]);
                guard.release();
            }
            Self::Root => {}
            Self::Temp(mut guard) => {
                guard.cleanup();
            }
        }
    }

    fn advance_conversation_branch(self, next_branch: &str, target: &str) {
        match self {
            Self::PoolWorktree(mut guard) => {
                if git(guard.path(), &["switch", "-c", next_branch, target]).is_err() {
                    let _ = git(guard.path(), &["switch", "--detach", "HEAD"]);
                }
                guard.release();
            }
            Self::Root => {}
            Self::Temp(mut guard) => {
                guard.cleanup();
            }
        }
    }
}

fn list_all_workspaces(root: &Path, project: &Project) -> Vec<warmstart_vcs::WorkspaceEntry> {
    let mut entries = GitBackend.list_workspaces(root).unwrap_or_default();
    if project.vcs == "jj" && root.join(".jj").is_dir() {
        for jw in JjBackend.list_workspaces(root).unwrap_or_default() {
            if !entries.iter().any(|e| same_path(&e.path, &jw.path)) {
                entries.push(jw);
            } else if let Some(existing) = entries.iter_mut().find(|e| same_path(&e.path, &jw.path))
            {
                if existing.branch.is_none() {
                    existing.branch = jw.branch;
                }
            }
        }
    }
    entries
}

fn list_workspaces_for_strategy(
    root: &Path,
    project: &Project,
    strategy: LandingStrategy,
) -> Vec<warmstart_vcs::WorkspaceEntry> {
    if strategy == LandingStrategy::MergeBranch {
        list_all_workspaces(root, project)
    } else {
        GitBackend.list_workspaces(root).unwrap_or_default()
    }
}

/// Read-only check for `MergeBranch` landings: returns `Some(empty_guard_reason)` when
/// `branch` has zero commits ahead of `target` or every non-merge commit in `target..branch` is
/// already present on `target` by patch-id equivalence (`git cherry`).
///
/// Safe to run while `target` is held by a live session in a pooled slot so a branch whose work
/// already landed (e.g. cherry-picked or rebased onto the parent branch) never queues forever
/// waiting on a workspace it does not need.
fn merge_branch_empty_reason(root: &Path, branch: &str, target: &str) -> Option<String> {
    if branch == target {
        return None;
    }
    let target_ref = format!("refs/heads/{target}^{{commit}}");
    let branch_ref = format!("refs/heads/{branch}^{{commit}}");
    if try_git_trimmed(root, &["rev-parse", "--verify", "--quiet", &target_ref]).is_none()
        || try_git_trimmed(root, &["rev-parse", "--verify", "--quiet", &branch_ref]).is_none()
    {
        return None;
    }
    let range = format!("{target}..{branch}");
    let unique = try_git_trimmed(root, &["rev-list", "--count", &range])
        .and_then(|s| s.parse::<usize>().ok())?;
    if unique == 0 {
        return Some(format!(
            "empty_commit_guard: branch '{branch}' has no commits ahead of '{target}'"
        ));
    }
    if matches!(
        branch_commits_equivalent_to(root, branch, target),
        Ok(Some(true))
    ) {
        return Some(format!(
            "empty_commit_guard: all commits on '{branch}' are already present on '{target}' (matching patch)"
        ));
    }
    None
}

/// Read-only pre-flight check matching the contention conditions in
/// `park_pooled_holders_for_merge_branch` and `prepare_worktree_inner`.
///
/// Returns `Some(wait_reason)` when a live session or active workspace lease currently blocks
/// this task from landing, so callers can keep it queued without flipping `landing: true`,
/// running `jj git export`, rewriting `updated_at`, or starving sibling queued tasks.
#[allow(clippy::too_many_arguments)]
fn workspace_contention_reason(
    state: &RpcState,
    tracker: &RuntimeTracker,
    task_id: &str,
    project: &Project,
    root: &Path,
    branch: &str,
    target: &str,
    strategy: LandingStrategy,
    workspaces: &[warmstart_vcs::WorkspaceEntry],
) -> Option<String> {
    if strategy == LandingStrategy::LeaveBranch {
        return None;
    }
    let live_sessions = state.sessions.list_live();
    if strategy == LandingStrategy::MergeBranch {
        let pool_dir = crate::rpc::projects::project_pool_dir(project);
        let slot_subdir = crate::rpc::projects::project_loomfs_slot_subdir(project);
        for ws in workspaces {
            if ws.branch.as_deref() != Some(target) {
                continue;
            }
            if !is_pooled_slot_path_in(&ws.path, root, &pool_dir, slot_subdir) {
                continue;
            }
            let has_live_session = live_sessions.iter().any(|s| {
                same_path(&s.cwd, &ws.path) && s.state != warmstart_runner::SessionState::Closing
            });
            if has_live_session || tracker.is_workspace_leased(&ws.path) {
                return Some(format!(
                    "waiting for workspace '{}' holding '{target}' to become free",
                    ws.path.display()
                ));
            }
        }
    }
    let own_holder = format!("land:{task_id}");
    for ws in workspaces {
        if ws.branch.as_deref() != Some(branch) {
            continue;
        }
        if is_same_checkout(&ws.path, root) {
            continue;
        }
        let other_live = live_sessions
            .iter()
            .any(|s| same_path(&s.cwd, &ws.path) && s.task_id.as_deref() != Some(task_id));
        if other_live {
            return Some(format!(
                "waiting for workspace '{}' in use by another live session",
                ws.path.display()
            ));
        }
        if let Some(holder) = tracker.workspace_holder(&ws.path) {
            if holder != own_holder {
                return Some(format!(
                    "waiting for workspace '{}' held by {holder}",
                    ws.path.display()
                ));
            }
        }
    }
    None
}

fn is_pooled_slot_path_in(
    path: &Path,
    root: &Path,
    pool_dir: &Path,
    slot_subdir: Option<&str>,
) -> bool {
    let slot_dir = match slot_subdir {
        Some(_) => path.parent(),
        None => Some(path),
    };
    !same_path(path, root)
        && slot_dir
            .and_then(|p| p.parent())
            .is_some_and(|parent| same_path(parent, pool_dir))
}

fn park_pooled_holders_for_merge_branch(
    state: &RpcState,
    tracker: &RuntimeTracker,
    task_id: &str,
    project: &Project,
    root: &Path,
    target: &str,
    project_target: &str,
) -> Result<Option<String>, String> {
    let pool_dir = crate::rpc::projects::project_pool_dir(project);
    let slot_subdir = crate::rpc::projects::project_loomfs_slot_subdir(project);
    let workspaces = list_all_workspaces(root, project);
    let live_sessions = state.sessions.list_live();
    let jj = JjBackend;
    let git_backend = GitBackend;
    let backend: &dyn VcsBackend = if project.vcs == "jj" && root.join(".jj").is_dir() {
        &jj
    } else {
        &git_backend
    };

    for ws in workspaces {
        if ws.branch.as_deref() != Some(target) {
            continue;
        }
        if !is_pooled_slot_path_in(&ws.path, root, &pool_dir, slot_subdir) {
            continue;
        }
        if !backend.is_valid_workspace(&ws.path) {
            let _ = backend.prune_stale_workspace(root, &ws.path);
            continue;
        }
        let has_live_session = live_sessions
            .iter()
            .any(|s| same_path(&s.cwd, &ws.path) && s.state != warmstart_runner::SessionState::Closing);
        if has_live_session || tracker.is_workspace_leased(&ws.path) {
            return Ok(Some(format!(
                "waiting for workspace '{}' holding '{target}' to become free",
                ws.path.display()
            )));
        }
        let Some(slot_idx) = WorktreePool::slot_index_in(&ws.path, slot_subdir) else {
            continue;
        };
        let Ok(park_guard) =
            tracker.try_acquire_workspace_guard(ws.path.clone(), format!("park:{task_id}"))
        else {
            return Ok(Some(format!(
                "waiting for workspace '{}' holding '{target}' to become free",
                ws.path.display()
            )));
        };
        let mut pool = WorktreePool::new(backend, root, &pool_dir)
            .map_err(|e| format!("could not open workspace pool for '{}': {e}", project.name))?
            .with_slot_subdir(slot_subdir);
        let park_base = if backend.resolve_revision(root, project_target).is_ok() {
            project_target
        } else {
            "HEAD"
        };
        pool.park(slot_idx, park_base).map_err(|e| {
            format!(
                "could not park pooled workspace '{}' holding '{target}': {e}",
                ws.path.display()
            )
        })?;
        drop(park_guard);
    }
    Ok(None)
}

fn best_effort_sync_jj_bookmark(root: &Path, project: &Project) {
    if project.vcs != "jj" || !root.join(".jj").is_dir() {
        return;
    }
    let mut cmd = Command::new("jj");
    cmd.arg("-R")
        .arg(root)
        .args(["git", "import"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    hide_window(&mut cmd);
    match cmd.output() {
        Ok(out) if !out.status.success() => {
            tracing::warn!(
                root = %root.display(),
                stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                "jj git import after merge-branch update-ref returned non-zero"
            );
        }
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            tracing::warn!(root = %root.display(), error = %err, "failed to invoke jj git import");
        }
        _ => {}
    }
}

fn prepare_worktree(
    state: &RpcState,
    tracker: &RuntimeTracker,
    task_id: &str,
    root: &Path,
    branch: &str,
    target: &str,
    requires_trunk: bool,
) -> Result<WorktreeLocation, PrepareWorktreeError> {
    prepare_worktree_inner(
        state,
        tracker,
        task_id,
        root,
        branch,
        target,
        requires_trunk,
        false,
    )
}

fn is_same_checkout(a: &Path, b: &Path) -> bool {
    if same_path(a, b) {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => same_path(canonical_path(ca), canonical_path(cb)),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_worktree_inner(
    state: &RpcState,
    tracker: &RuntimeTracker,
    task_id: &str,
    root: &Path,
    branch: &str,
    target: &str,
    requires_trunk: bool,
    allow_untracked_in_worktree: bool,
) -> Result<WorktreeLocation, PrepareWorktreeError> {
    let backend = GitBackend;
    let workspaces = backend.list_workspaces(root).unwrap_or_default();
    let check_worktree_clean = |path: &Path| -> Result<(), PrepareWorktreeError> {
        let args: &[&str] = if allow_untracked_in_worktree {
            &["status", "--porcelain", "--untracked-files=no"]
        } else {
            &["status", "--porcelain"]
        };
        let status = git(path, args).map_err(|e| {
            PrepareWorktreeError::Failed(format!(
                "could not inspect workspace for '{branch}': {e}"
            ))
        })?;
        if !status.is_empty() {
            let msg = if allow_untracked_in_worktree {
                format!(
                    "the workspace holding '{branch}' has uncommitted tracked changes; commit or revert them before landing"
                )
            } else {
                format!("the workspace holding '{branch}' has uncommitted changes")
            };
            return Err(PrepareWorktreeError::Failed(msg));
        }
        Ok(())
    };

    for ws in &workspaces {
        if ws.branch.as_deref() == Some(branch) {
            let is_root = is_same_checkout(&ws.path, root);
            if is_root {
                check_worktree_clean(&ws.path)?;
                return Ok(WorktreeLocation::Root);
            }

            let other_live = state.sessions.list_live().into_iter().any(|s| {
                same_path(&s.cwd, &ws.path) && s.task_id.as_deref() != Some(task_id)
            });
            if other_live {
                return Err(PrepareWorktreeError::Contended(format!(
                    "waiting for workspace '{}' in use by another live session",
                    ws.path.display()
                )));
            }

            let ws_guard = tracker
                .try_acquire_workspace_guard(ws.path.clone(), format!("land:{task_id}"))
                .map_err(|holder| {
                    PrepareWorktreeError::Contended(format!(
                        "waiting for workspace '{}' held by {holder}",
                        ws.path.display()
                    ))
                })?;

            check_worktree_clean(ws_guard.path())?;
            if requires_trunk {
                let root_branch = backend.current_branch(root).ok().flatten();
                if root_branch.as_deref() != Some(target) {
                    return Err(PrepareWorktreeError::Failed(format!(
                        "trunk checkout is on '{}' instead of '{target}'",
                        root_branch.as_deref().unwrap_or("detached HEAD")
                    )));
                }
                let root_status = git(root, &["status", "--porcelain"]).map_err(|e| {
                    PrepareWorktreeError::Failed(format!("could not inspect trunk checkout: {e}"))
                })?;
                if !root_status.is_empty() {
                    return Err(PrepareWorktreeError::Failed(format!(
                        "trunk checkout has uncommitted changes; clean '{target}' before landing"
                    )));
                }
            }
            return Ok(WorktreeLocation::PoolWorktree(ws_guard));
        }
    }

    if requires_trunk {
        let root_branch = backend.current_branch(root).ok().flatten();
        if root_branch.as_deref() != Some(target) {
            return Err(PrepareWorktreeError::Failed(format!(
                "trunk checkout is on '{}' instead of '{target}'",
                root_branch.as_deref().unwrap_or("detached HEAD")
            )));
        }
        let root_status = git(root, &["status", "--porcelain"]).map_err(|e| {
            PrepareWorktreeError::Failed(format!("could not inspect trunk checkout: {e}"))
        })?;
        if !root_status.is_empty() {
            return Err(PrepareWorktreeError::Failed(format!(
                "trunk checkout has uncommitted changes; clean '{target}' before landing"
            )));
        }
    }

    Ok(WorktreeLocation::Temp(
        TempWorktreeGuard::create(root, branch).map_err(PrepareWorktreeError::Failed)?,
    ))
}

fn collect_branch_commits(
    root: &Path,
    base_sha: &str,
    branch: &str,
) -> Vec<(String, Option<String>, Option<i64>)> {
    let range = format!("{base_sha}..{branch}");
    let Some(list) = try_git_trimmed(root, &["rev-list", "--reverse", &range]) else {
        return Vec::new();
    };
    list.lines()
        .map(str::trim)
        .filter(|sha| is_sha40(sha))
        .map(|sha| {
            let subject = try_git_trimmed(root, &["log", "-1", "--format=%s", sha]);
            let authored_at = try_git_trimmed(root, &["log", "-1", "--format=%at", sha])
                .and_then(|s| s.parse::<i64>().ok())
                .map(|sec| sec * 1000);
            (sha.to_ascii_lowercase(), subject, authored_at)
        })
        .collect()
}

fn record_landed_commits_and_range(
    state: &RpcState,
    task_id: &str,
    target: &str,
    base_sha: &str,
    head_sha: &str,
    commits: &[(String, Option<String>, Option<i64>)],
    now: i64,
) -> Result<usize, String> {
    state
        .db
        .write(|tx| {
            let mut disowned = HashSet::new();
            {
                let mut stmt =
                    tx.prepare("select lower(sha) from disowned_commits where task_id = ?")?;
                let mut rows = stmt.query((task_id,))?;
                while let Some(row) = rows.next()? {
                    disowned.insert(row.get::<_, String>(0)?);
                }
            }

            let mut recorded = 0usize;
            for (idx, (sha, subject, authored_at)) in commits.iter().enumerate() {
                if disowned.contains(&sha.to_ascii_lowercase()) {
                    continue;
                }
                let inserted = tx.execute(
                    "insert or ignore into task_commits
                        (task_id, sha, subject, authored_at, target, recorded_at, source, position)
                     values (?, ?, ?, ?, ?, ?, 'landing', ?)",
                    (
                        task_id,
                        sha,
                        subject,
                        authored_at,
                        target,
                        now,
                        idx as i64,
                    ),
                )?;
                if inserted > 0 {
                    recorded += 1;
                }
            }

            tx.execute(
                "update tasks
                    set landed_base_sha = ?, landed_head_sha = ?, updated_at = ?
                  where id = ?",
                (base_sha, head_sha, now, task_id),
            )?;
            Ok(recorded)
        })
        .map_err(|e| e.to_string())
}

fn load_project_for_task(state: &RpcState, project_id: Option<&str>) -> Result<Project, String> {
    let pid = project_id.ok_or_else(|| "task belongs to no project".to_string())?;
    state
        .db
        .get_project(pid)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("project '{pid}' not found"))
}

/// Automatically land a completed task onto its configured target branch.
pub fn land_completed_task(
    state: &RpcState,
    tracker: &RuntimeTracker,
    cache: &CheckPassCache,
    task_id: &str,
    check_timeout_ms: u64,
    now: i64,
) -> Result<AutoLandResult, String> {
    land_completed_task_inner(
        state,
        tracker,
        cache,
        task_id,
        check_timeout_ms,
        now,
        None,
        true,
    )
}

/// Manual landing entry point (e.g. `task.land`, `task.setFinishPolicy`) using the same
/// rebase, check, merge, push, and progress pipeline as auto-land without triggering automatic
/// agent resolve-and-retry on failure.
pub fn land_completed_task_manual(
    state: &RpcState,
    tracker: &RuntimeTracker,
    cache: &CheckPassCache,
    task_id: &str,
    check_timeout_ms: u64,
    now: i64,
) -> Result<AutoLandResult, String> {
    land_completed_task_inner(
        state,
        tracker,
        cache,
        task_id,
        check_timeout_ms,
        now,
        None,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn land_completed_task_inner(
    state: &RpcState,
    tracker: &RuntimeTracker,
    cache: &CheckPassCache,
    task_id: &str,
    check_timeout_ms: u64,
    now: i64,
    slot_guard: Option<LandingSlotGuard>,
    allow_auto_retry: bool,
) -> Result<AutoLandResult, String> {
    let task = state
        .db
        .get_task(task_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("task '{task_id}' not found"))?;
    let project = match load_project_for_task(state, task.project_id.as_deref()) {
        Ok(project) => project,
        Err(err) => {
            hold_if_still_queued_on_error(state, task_id, &err, now, false);
            return Err(err);
        }
    };
    let project_cfg = load_fresh_project_config(&project);
    let target = resolve_target(task.landing_target.as_deref(), &project_cfg);
    let strategy = resolve_strategy_for_task(state, &task, &project_cfg);

    let Some(branch) = task
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
    else {
        if let Some(mut g) = slot_guard {
            g.release_without_broadcast();
        }
        return hold_task(
            state,
            task_id,
            "this task has no branch to land",
            "landing.failed",
            now,
            true,
        );
    };

    if strategy == LandingStrategy::LeaveBranch {
        drop(slot_guard);
        settle_leave_branch_queued_task(state, &task, now);
        return Ok(AutoLandResult::LeftOnBranch {
            task_id: task_id.to_string(),
            branch,
        });
    }

    if strategy == LandingStrategy::MergeBranch {
        let root = PathBuf::from(&project.root);
        if let Some(reason) = merge_branch_empty_reason(&root, &branch, &target) {
            if let Some(mut g) = slot_guard {
                g.release_without_broadcast();
            }
            return hold_task(state, task_id, &reason, "empty_commit_guard", now, true);
        }
    }

    if slot_guard.is_none() {
        let root = PathBuf::from(&project.root);
        let workspaces = list_workspaces_for_strategy(&root, &project, strategy);
        if let Some(reason) = workspace_contention_reason(
            state,
            tracker,
            task_id,
            &project,
            &root,
            &branch,
            &target,
            strategy,
            &workspaces,
        ) {
            return queue_task(state, task_id, &task.status, &reason, now);
        }
    }

    let requires_trunk = strategy.requires_trunk_lease();
    if let Err(holder) = tracker.try_begin_project_landing(&project.id, task_id, requires_trunk) {
        if let Some(mut g) = slot_guard {
            g.release_without_broadcast();
        }
        let reason = format_landing_queue_reason(state, &holder);
        return queue_task(state, task_id, &task.status, &reason, now);
    }

    let started = Instant::now();
    let guard = LandingGuard::enter(tracker, &project.id, task_id, requires_trunk);
    // Transfer sole ownership of clearing the landing mark from LandingSlotGuard to LandingGuard
    // so drop(guard) before the final broadcast cannot race with a second release.
    if let Some(mut g) = slot_guard {
        g.disarm();
    }
    // Broadcast immediately while the guard is held so live UIs observe `landing: true`.
    broadcast_task(state, task_id);

    let deps_before_land = dependent_statuses_for(state, task_id);
    let result = land_completed_task_guarded(
        state,
        tracker,
        &project,
        &project_cfg,
        task_id,
        task.seq,
        &task.status,
        &branch,
        &target,
        strategy,
        requires_trunk,
        check_timeout_ms,
        cache,
        now,
        started,
    );

    // Drop the guard BEFORE auto-retry or the final broadcast so listeners always see
    // `landing: false` and any freshly dispatched retry sees the trunk lease released.
    drop(guard);
    if let Err(ref err) = result {
        // Never leave a `landing_queued` task spinning on a persistent landing error.
        let hold_now = now.saturating_add(started.elapsed().as_millis() as i64);
        hold_if_still_queued_on_error(state, task_id, err, hold_now, false);
    }
    if allow_auto_retry {
        if let Ok(AutoLandResult::Held {
            ref task_id,
            ref reason,
        }) = result
        {
            let retry_now = now.saturating_add(started.elapsed().as_millis() as i64);
            match crate::rpc::tasks_ext::try_auto_resolve_retry(state, task_id, retry_now) {
                Ok(Some(cause)) => {
                    // `try_auto_resolve_retry` already broadcast `task.changed` with `status: "ready"`
                    // and `landing: false`.
                    broadcast_changed_dependents(state, &deps_before_land);
                    state.nudge_scheduler();
                    return Ok(AutoLandResult::AutoRetried {
                        task_id: task_id.clone(),
                        cause: cause.to_string(),
                        reason: reason.clone(),
                    });
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!("automatic resolve-and-retry failed for {task_id}: {err}");
                }
            }
        }
    }
    broadcast_task(state, task_id);
    broadcast_changed_dependents(state, &deps_before_land);
    // Do not nudge the scheduler immediately when landing returned `Queued` or `Err`; otherwise a
    // contended or failing `landing_queued` task spins through `landing: true` -> `queued` -> `landing: false`.
    if !matches!(result, Ok(AutoLandResult::Queued { .. }) | Err(_)) {
        state.nudge_scheduler();
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn land_completed_task_guarded(
    state: &RpcState,
    tracker: &RuntimeTracker,
    project: &Project,
    project_cfg: &Value,
    task_id: &str,
    task_seq: i64,
    previous_status: &str,
    branch: &str,
    target: &str,
    strategy: LandingStrategy,
    requires_trunk: bool,
    check_timeout_ms: u64,
    cache: &CheckPassCache,
    now: i64,
    started: Instant,
) -> Result<AutoLandResult, String> {
    let elapsed_now = || now.saturating_add(started.elapsed().as_millis() as i64);
    let root = PathBuf::from(&project.root);

    // Export jj bookmarks into git refs before inspecting git state without touching working copy
    // or HEAD.
    if project.vcs == "jj" && warmstart_os::which("jj").is_some() {
        let root_str = root.to_string_lossy().into_owned();
        let _ = crate::rpc::projects::run_jj(
            &root,
            &["--ignore-working-copy", "-R", &root_str, "git", "export"],
        );
    }

    if let Some(action) = strategy.origin_action() {
        let trust = configured_trust(project_cfg);
        if let Some(refusal) =
            origin_refusal(&root, action, |_| trust, None).map_err(|e| e.to_string())?
        {
            return hold_task(state, task_id, &refusal, "origin_refusal", elapsed_now(), false);
        }
    }

    let backend = GitBackend;
    if !backend
        .branch_exists(&root, branch)
        .map_err(|e| e.to_string())?
    {
        return hold_task(
            state,
            task_id,
            &format!("branch '{branch}' does not exist in '{}'", project.name),
            "landing.failed",
            elapsed_now(),
            false,
        );
    }

    if strategy == LandingStrategy::MergeBranch {
        if branch == target {
            return hold_task(
                state,
                task_id,
                &format!("cannot merge branch '{branch}' into itself"),
                "landing.failed",
                elapsed_now(),
                false,
            );
        }
        let project_target = resolve_project_target(project_cfg);
        match park_pooled_holders_for_merge_branch(
            state,
            tracker,
            task_id,
            project,
            &root,
            target,
            &project_target,
        ) {
            Ok(Some(wait_reason)) => {
                return queue_task_inner(
                    state,
                    task_id,
                    previous_status,
                    &wait_reason,
                    elapsed_now(),
                    false,
                );
            }
            Ok(None) => {}
            Err(err) => {
                return hold_task(state, task_id, &err, "landing.failed", elapsed_now(), false);
            }
        }
    }

    let target_ref = format!("refs/heads/{target}^{{commit}}");
    let baseline = if strategy == LandingStrategy::MergeBranch {
        if try_git_trimmed(&root, &["rev-parse", "--verify", "--quiet", &target_ref]).is_none() {
            return hold_task(
                state,
                task_id,
                &format!("target branch '{target}' does not exist in '{}'", project.name),
                "landing.failed",
                elapsed_now(),
                false,
            );
        }
        target.to_string()
    } else {
        match landed_ref(&backend, &root, target) {
            Ok(b) => b,
            Err(err) => {
                return hold_task(
                    state,
                    task_id,
                    &err.to_string(),
                    "landing.failed",
                    elapsed_now(),
                    false,
                );
            }
        }
    };
    let unique = if strategy == LandingStrategy::MergeBranch {
        let range = format!("{target}..{branch}");
        try_git_trimmed(&root, &["rev-list", "--count", &range])
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0)
    } else {
        match commits_only_on(&backend, &root, branch, target, &[]) {
            Ok(count) => count,
            Err(err) => {
                return hold_task(
                    state,
                    task_id,
                    &err.to_string(),
                    "landing.failed",
                    elapsed_now(),
                    false,
                );
            }
        }
    };
    if unique == 0 {
        let reason = format!(
            "empty_commit_guard: branch '{branch}' has no commits ahead of '{baseline}'"
        );
        return hold_task(state, task_id, &reason, "empty_commit_guard", elapsed_now(), false);
    }
    if strategy == LandingStrategy::MergeBranch
        && matches!(
            branch_commits_equivalent_to(&root, branch, target),
            Ok(Some(true))
        )
    {
        let reason = format!(
            "empty_commit_guard: all commits on '{branch}' are already present on '{target}' (matching patch)"
        );
        return hold_task(state, task_id, &reason, "empty_commit_guard", elapsed_now(), false);
    }

    let worktree = match prepare_worktree(
        state,
        tracker,
        task_id,
        &root,
        branch,
        target,
        requires_trunk,
    ) {
        Ok(wt) => wt,
        Err(PrepareWorktreeError::Contended(reason)) => {
            return queue_task_inner(state, task_id, previous_status, &reason, elapsed_now(), false)
        }
        Err(PrepareWorktreeError::Failed(reason)) => {
            return hold_task(state, task_id, &reason, "landing.failed", elapsed_now(), false)
        }
    };
    let work_dir = worktree.path(&root).to_path_buf();

    if matches!(
        strategy,
        LandingStrategy::MergeLocal
            | LandingStrategy::MergeBranch
            | LandingStrategy::CommitAndPush
            | LandingStrategy::PullRequest
    ) {
        let already_based = git(&work_dir, &["merge-base", "--is-ancestor", target, branch])
            .is_ok();
        if !already_based {
            update_landing_progress(
                state,
                tracker,
                task_id,
                LandingProgress::rebasing(elapsed_now()),
            );
            if let Err(err) = git(&work_dir, &["rebase", target]) {
                let conflicted = collect_conflicted_files(&work_dir);
                let _ = git(&work_dir, &["rebase", "--abort"]);
                let reason = format_conflict_reason("rebase", branch, target, &conflicted, &err);
                return hold_task(state, task_id, &reason, "landing.failed", elapsed_now(), false);
            }
        }
    }

    let stages = read_project_check_stages(project_cfg);
    let env_pairs = read_sorted_env_pairs(project_cfg);
    let verified = !normalize_stages(&stages).is_empty();
    let check_res = run_check_stages_with_env_progress(
        &project.id,
        &work_dir,
        &stages,
        &env_pairs,
        check_timeout_ms,
        cache,
        now,
        Some(CheckProgressCtx {
            state,
            tracker,
            task_id,
            project_name: &project.name,
            task_seq,
            base_now: now,
            started,
        }),
    );
    let finish_now = elapsed_now();
    if let Some(reason) = check_res.failed {
        return hold_task(state, task_id, &reason, "landing.failed", finish_now, false);
    }

    if strategy == LandingStrategy::CommitAndVerify {
        let blocked_before = blocked_dependent_ids(state, task_id);
        set_status(
            &state.db,
            task_id,
            TaskStatus::Completed,
            StatusExtra {
                hold_reason: Some(None),
                hold_until: Some(None),
                ..Default::default()
            },
            finish_now,
        )
        .map_err(|e| e.to_string())?;
        broadcast_unblocked_dependents(state, &blocked_before);
        let headline = if verified {
            format!("Verified on `{branch}`; nothing landed")
        } else {
            format!("Committed on `{branch}`; nothing verified and nothing landed")
        };
        let mut detail = if verified {
            format!(
                "{} project check(s) passed on `{branch}`.",
                check_res.passed
            )
        } else {
            "Nothing was verified — this project declares no check commands.".to_string()
        };
        if let Some(ref w) = check_res.slow_warning {
            detail.push_str(&format!(" ⚠️ {w}"));
        }
        append_task_message(
            &state.db,
            task_id,
            "system",
            &headline,
            None,
            Some("landing.kept"),
            Some(&detail),
            finish_now,
        )
        .map_err(|e| e.to_string())?;
        crate::runtime::delegation::on_task_settled(state, task_id, finish_now);
        return Ok(AutoLandResult::LeftOnBranch {
            task_id: task_id.to_string(),
            branch: branch.to_string(),
        });
    }

    if strategy == LandingStrategy::MergeBranch {
        // Step 4: Verify `target` is checked out in NO worktree before compare-and-swap update-ref.
        let pool_dir = crate::rpc::projects::project_pool_dir(project);
        let slot_subdir = crate::rpc::projects::project_loomfs_slot_subdir(project);
        for ws in list_all_workspaces(&root, project) {
            if ws.branch.as_deref() == Some(target) {
                if is_pooled_slot_path_in(&ws.path, &root, &pool_dir, slot_subdir) {
                    let wait_reason = format!(
                        "waiting for workspace '{}' holding '{target}' to become free",
                        ws.path.display()
                    );
                    return queue_task_inner(
                        state,
                        task_id,
                        previous_status,
                        &wait_reason,
                        finish_now,
                        false,
                    );
                }
                let reason = format!(
                    "target branch '{target}' is currently checked out in '{}'; switch it away or merge manually",
                    ws.path.display()
                );
                return hold_task(state, task_id, &reason, "landing.failed", finish_now, false);
            }
        }

        // Step 5: Fast-forward `refs/heads/<target>` via compare-and-swap without touching trunk.
        let target_full_ref = format!("refs/heads/{target}");
        let target_commit_ref = format!("{target_full_ref}^{{commit}}");
        let old_sha = try_git_trimmed(&root, &["rev-parse", "--verify", "--quiet", &target_commit_ref])
            .ok_or_else(|| format!("target branch '{target}' does not resolve"))?;
        let new_sha = try_git_trimmed(&work_dir, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
            .ok_or_else(|| format!("branch '{branch}' does not resolve"))?;
        if old_sha == new_sha {
            let reason = format!(
                "empty_commit_guard: branch '{branch}' has no commits ahead of '{target}'"
            );
            return hold_task(state, task_id, &reason, "empty_commit_guard", finish_now, false);
        }
        let branch_commits = collect_branch_commits(&work_dir, &old_sha, "HEAD");
        if branch_commits.is_empty() {
            let reason = format!(
                "empty_commit_guard: branch '{branch}' has no commits ahead of '{target}'"
            );
            return hold_task(state, task_id, &reason, "empty_commit_guard", finish_now, false);
        }
        if git(&root, &["merge-base", "--is-ancestor", &old_sha, &new_sha]).is_err() {
            let wait_reason = format!(
                "target branch '{target}' moved while landing '{branch}'; queued to retry rebase"
            );
            return queue_task_inner(
                state,
                task_id,
                previous_status,
                &wait_reason,
                finish_now,
                false,
            );
        }
        update_landing_progress(
            state,
            tracker,
            task_id,
            LandingProgress::merging(elapsed_now()),
        );
        if let Err(err) = git(&root, &["update-ref", &target_full_ref, &new_sha, &old_sha]) {
            let wait_reason = format!(
                "target branch '{target}' moved during update-ref ({err}); queued to retry"
            );
            return queue_task_inner(
                state,
                task_id,
                previous_status,
                &wait_reason,
                elapsed_now(),
                false,
            );
        }
        best_effort_sync_jj_bookmark(&root, project);

        // Step 6: Release the worktree off `branch`, delete `branch`, record commits, complete.
        worktree.release_without_trunk_merge();
        let branch_deleted = git(&root, &["branch", "-d", branch]).is_ok();
        let finish_now = elapsed_now();
        let commits_recorded = record_landed_commits_and_range(
            state,
            task_id,
            target,
            &old_sha,
            &new_sha,
            &branch_commits,
            finish_now,
        )?;
        let blocked_before = blocked_dependent_ids(state, task_id);
        set_status(
            &state.db,
            task_id,
            TaskStatus::Completed,
            StatusExtra {
                hold_reason: Some(None),
                hold_until: Some(None),
                ..Default::default()
            },
            finish_now,
        )
        .map_err(|e| e.to_string())?;
        broadcast_unblocked_dependents(state, &blocked_before);

        let short = &new_sha[..new_sha.len().min(8)];
        let headline = format!("Landed as `{short}` onto `{target}` — local only, not pushed");
        let mut parts = Vec::new();
        if verified {
            parts.push(format!(
                "Verified first: {} project check(s) passed{}.",
                check_res.passed,
                if check_res.cache_hit {
                    " (cache hit)"
                } else {
                    ""
                }
            ));
        } else {
            parts.push(
                "Nothing was verified — this project declares no check commands. Add them in Project settings."
                    .to_string(),
            );
        }
        if branch_deleted {
            parts.push(format!(
                "`{branch}` held nothing `{target}` does not now have, so it was deleted."
            ));
        } else {
            parts.push(format!("`{branch}` was kept."));
        }
        if let Some(ref w) = check_res.slow_warning {
            parts.push(format!("⚠️ {w}"));
        }
        let detail = parts.join(" ");
        append_task_message(
            &state.db,
            task_id,
            "system",
            &headline,
            None,
            Some("landing.landed"),
            Some(&detail),
            finish_now,
        )
        .map_err(|e| e.to_string())?;
        crate::runtime::delegation::on_task_settled(state, task_id, finish_now);

        return Ok(AutoLandResult::Landed {
            task_id: task_id.to_string(),
            target: target.to_string(),
            base_sha: old_sha,
            head_sha: new_sha,
            commits_recorded,
            verified,
            cache_hit: check_res.cache_hit,
        });
    }

    if strategy == LandingStrategy::PullRequest {
        return hold_task(
            state,
            task_id,
            &format!(
                "pull-request landing for '{branch}' onto '{target}' requires operator confirmation or gh CLI"
            ),
            "landing.failed",
            finish_now,
            false,
        );
    }

    let base_ref = format!("{target}^{{commit}}");
    let branch_ref = format!("refs/heads/{branch}^{{commit}}");
    let base_sha = try_git_trimmed(&root, &["rev-parse", "--verify", "--quiet", &base_ref])
        .ok_or_else(|| format!("target branch '{target}' does not resolve"))?;
    let branch_tip = try_git_trimmed(&root, &["rev-parse", "--verify", "--quiet", &branch_ref])
        .ok_or_else(|| format!("branch '{branch}' does not resolve"))?;
    let branch_commits = collect_branch_commits(&root, &base_sha, branch);

    if base_sha == branch_tip || branch_commits.is_empty() {
        let reason = format!(
            "empty_commit_guard: branch '{branch}' has no commits ahead of '{target}'"
        );
        return hold_task(state, task_id, &reason, "empty_commit_guard", finish_now, false);
    }

    worktree.release_for_trunk_merge(&root, target)?;

    update_landing_progress(
        state,
        tracker,
        task_id,
        LandingProgress::merging(elapsed_now()),
    );
    if git(&root, &["merge", "--ff-only", branch]).is_err() {
        if let Err(err) = git(&root, &["merge", "--no-edit", branch]) {
            let conflicted = collect_conflicted_files(&root);
            let _ = git(&root, &["merge", "--abort"]);
            let reason = format_conflict_reason("merge", branch, target, &conflicted, &err);
            return hold_task(state, task_id, &reason, "landing.failed", elapsed_now(), false);
        }
    }

    let head_sha = try_git_trimmed(&root, &["rev-parse", "--verify", "--quiet", &base_ref])
        .ok_or_else(|| format!("target branch '{target}' missing after merge"))?;

    let pushed = if strategy == LandingStrategy::CommitAndPush {
        update_landing_progress(
            state,
            tracker,
            task_id,
            LandingProgress::pushing(elapsed_now()),
        );
        let trust = configured_trust(project_cfg);
        if let Err(err) = push_to_target(&root, target, target, |_| trust, None) {
            let reason = format!(
                "merged locally onto '{target}' as {}, but push failed: {err}",
                &head_sha[..head_sha.len().min(8)]
            );
            return hold_task(state, task_id, &reason, "landing.failed", elapsed_now(), false);
        }
        true
    } else {
        false
    };

    let branch_deleted = git(&root, &["branch", "-d", branch]).is_ok();
    let finish_now = elapsed_now();
    let commits_recorded = record_landed_commits_and_range(
        state,
        task_id,
        target,
        &base_sha,
        &head_sha,
        &branch_commits,
        finish_now,
    )?;

    let blocked_before = blocked_dependent_ids(state, task_id);
    set_status(
        &state.db,
        task_id,
        TaskStatus::Completed,
        StatusExtra {
            hold_reason: Some(None),
            hold_until: Some(None),
            ..Default::default()
        },
        finish_now,
    )
    .map_err(|e| e.to_string())?;
    broadcast_unblocked_dependents(state, &blocked_before);

    let short = &head_sha[..head_sha.len().min(8)];
    let headline = if pushed {
        format!("Landed as `{short}` onto `{target}` and pushed to `origin/{target}`")
    } else {
        format!("Landed as `{short}` onto `{target}` — local only, not pushed")
    };
    let mut parts = Vec::new();
    if verified {
        parts.push(format!(
            "Verified first: {} project check(s) passed{}.",
            check_res.passed,
            if check_res.cache_hit {
                " (cache hit)"
            } else {
                ""
            }
        ));
    } else {
        parts.push(
            "Nothing was verified — this project declares no check commands. Add them in Project settings."
                .to_string(),
        );
    }
    if branch_deleted {
        parts.push(format!(
            "`{branch}` held nothing `{target}` does not now have, so it was deleted."
        ));
    } else {
        parts.push(format!("`{branch}` was kept."));
    }
    if let Some(ref w) = check_res.slow_warning {
        parts.push(format!("⚠️ {w}"));
    }
    let detail = parts.join(" ");

    append_task_message(
        &state.db,
        task_id,
        "system",
        &headline,
        None,
        Some("landing.landed"),
        Some(&detail),
        finish_now,
    )
    .map_err(|e| e.to_string())?;
    crate::runtime::delegation::on_task_settled(state, task_id, finish_now);

    Ok(AutoLandResult::Landed {
        task_id: task_id.to_string(),
        target: target.to_string(),
        base_sha,
        head_sha,
        commits_recorded,
        verified,
        cache_hit: check_res.cache_hit,
    })
}

fn eligible_queued_landing_ids(
    state: &RpcState,
    tracker: &RuntimeTracker,
    now: i64,
) -> Vec<String> {
    let queued: Vec<(String, Option<String>)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, project_id
                   from tasks
                  where deleted_at is null and status = 'landing_queued'
                  order by seq asc",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?));
            }
            Ok(out)
        })
        .unwrap_or_default();

    let mut seen_projects = HashSet::new();
    let mut workspace_cache: BTreeMap<String, (bool, Vec<warmstart_vcs::WorkspaceEntry>)> =
        BTreeMap::new();
    let mut eligible = Vec::new();
    for (task_id, project_id) in queued {
        if let Some(ref pid) = project_id {
            if tracker
                .project_landing_holder(pid)
                .is_some_and(|holder| holder != task_id)
            {
                continue;
            }
            if let Ok(Some(task)) = state.db.get_task(&task_id) {
                if let Ok(project) = load_project_for_task(state, task.project_id.as_deref()) {
                    let cfg: Value =
                        serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}));
                    let strategy = resolve_strategy_for_task(state, &task, &cfg);
                    if strategy.requires_trunk_lease()
                        && tracker
                            .trunk_holder(pid)
                            .is_some_and(|holder| holder != task_id)
                    {
                        continue;
                    }
                    if strategy != LandingStrategy::LeaveBranch {
                        if let Some(branch) = task
                            .branch
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let root = PathBuf::from(&project.root);
                            let need_all = strategy == LandingStrategy::MergeBranch;
                            let entry = workspace_cache
                                .entry(pid.clone())
                                .or_insert_with(|| {
                                    (need_all, list_workspaces_for_strategy(&root, &project, strategy))
                                });
                            if need_all && !entry.0 {
                                *entry = (true, list_all_workspaces(&root, &project));
                            }
                            let target = resolve_target(task.landing_target.as_deref(), &cfg);
                            let skip_contention = strategy == LandingStrategy::MergeBranch
                                && merge_branch_empty_reason(&root, branch, &target).is_some();
                            if !skip_contention {
                                if let Some(reason) = workspace_contention_reason(
                                    state,
                                    tracker,
                                    &task_id,
                                    &project,
                                    &root,
                                    branch,
                                    &target,
                                    strategy,
                                    &entry.1,
                                ) {
                                    let _ = queue_task(state, &task_id, &task.status, &reason, now);
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
            if !seen_projects.insert(pid.clone()) {
                continue;
            }
        }
        eligible.push(task_id);
    }
    eligible
}

/// Retry all `landing_queued` tasks whose project trunk lease is currently free.
///
/// Returns the number of tasks that transitioned to [`AutoLandResult::Landed`].
pub fn retry_queued_landings(
    state: &RpcState,
    tracker: &RuntimeTracker,
    cache: &CheckPassCache,
    check_timeout_ms: u64,
    now: i64,
) -> usize {
    let mut landed_count = 0usize;
    for task_id in eligible_queued_landing_ids(state, tracker, now) {
        if let Ok(AutoLandResult::Landed { .. }) =
            land_completed_task(state, tracker, cache, &task_id, check_timeout_ms, now)
        {
            landed_count += 1;
        }
    }
    landed_count
}

struct LandingSlotGuard {
    state: RpcState,
    tracker: RuntimeTracker,
    project_id: Option<String>,
    task_id: String,
    holds_trunk: bool,
    armed: bool,
}

impl LandingSlotGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }

    fn release_inner(&mut self) {
        if let Some(ref pid) = self.project_id {
            self.tracker
                .end_project_landing(pid, &self.task_id, self.holds_trunk);
        } else {
            self.tracker.clear_landing(&self.task_id);
        }
    }

    /// Clear the landing mark before a caller-owned `task.changed` broadcast so no duplicate
    /// event is emitted while guaranteeing observers see `landing: false`.
    fn release_without_broadcast(&mut self) {
        if self.armed {
            self.armed = false;
            self.release_inner();
        }
    }
}

impl Drop for LandingSlotGuard {
    fn drop(&mut self) {
        if self.armed {
            self.armed = false;
            self.release_inner();
            broadcast_task(&self.state, &self.task_id);
        }
    }
}

/// Atomically reserve the per-project landing slot for `task_id` and run `land_completed_task`
/// on a blocking worker thread so slow check commands never stall async workers or race another
/// landing in the same project.
pub fn spawn_land_completed_task(
    state: &RpcState,
    tracker: &RuntimeTracker,
    cache: &CheckPassCache,
    task_id: String,
    check_timeout_ms: u64,
    now: i64,
) -> bool {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let task_opt = state.db.get_task(&task_id).ok().flatten();
    let (project_id, holds_trunk) = if let Some(ref task) = task_opt {
        if let Ok(project) = load_project_for_task(state, task.project_id.as_deref()) {
            let cfg: Value =
                serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}));
            let strategy = resolve_strategy_for_task(state, task, &cfg);
            if strategy == LandingStrategy::LeaveBranch {
                settle_leave_branch_queued_task(state, task, now);
                return false;
            }
            if let Some(branch) = task
                .branch
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let root = PathBuf::from(&project.root);
                let target = resolve_target(task.landing_target.as_deref(), &cfg);
                let skip_contention = strategy == LandingStrategy::MergeBranch
                    && merge_branch_empty_reason(&root, branch, &target).is_some();
                if !skip_contention {
                    let workspaces = list_workspaces_for_strategy(&root, &project, strategy);
                    if let Some(reason) = workspace_contention_reason(
                        state,
                        tracker,
                        &task_id,
                        &project,
                        &root,
                        branch,
                        &target,
                        strategy,
                        &workspaces,
                    ) {
                        let _ = queue_task(state, &task_id, &task.status, &reason, now);
                        return false;
                    }
                }
            }
            (Some(project.id), strategy.requires_trunk_lease())
        } else {
            (task.project_id.clone(), false)
        }
    } else {
        (None, false)
    };

    if let Some(ref pid) = project_id {
        match tracker.try_begin_project_landing(pid, &task_id, holds_trunk) {
            Ok(true) => {}
            Ok(false) => return false,
            Err(holder) => {
                if let Some(ref task) = task_opt {
                    let reason = format_landing_queue_reason(state, &holder);
                    let _ = queue_task(state, &task_id, &task.status, &reason, now);
                }
                return false;
            }
        }
    } else if !tracker.try_mark_landing(&task_id) {
        return false;
    }

    let task_state = state.clone();
    let task_tracker = tracker.clone();
    let task_cache = cache.clone();
    let task_id_clone = task_id.clone();
    let guard_project_id = project_id;
    handle.spawn_blocking(move || {
        let slot_guard = LandingSlotGuard {
            state: task_state.clone(),
            tracker: task_tracker.clone(),
            project_id: guard_project_id,
            task_id: task_id_clone.clone(),
            holds_trunk,
            armed: true,
        };
        if let Err(err) = land_completed_task_inner(
            &task_state,
            &task_tracker,
            &task_cache,
            &task_id_clone,
            check_timeout_ms,
            now,
            Some(slot_guard),
            true,
        ) {
            tracing::warn!("auto-land failed for {task_id_clone}: {err}");
            hold_if_still_queued_on_error(&task_state, &task_id_clone, &err, now, true);
        }
    });
    true
}

/// Spawn detached blocking workers for eligible `landing_queued` tasks so slow check commands
/// never stall the scheduler loop or RPC handlers.
pub fn spawn_queued_landings(
    state: &RpcState,
    tracker: &RuntimeTracker,
    cache: &CheckPassCache,
    check_timeout_ms: u64,
    now: i64,
) -> usize {
    let mut spawned = 0usize;
    for task_id in eligible_queued_landing_ids(state, tracker, now) {
        if spawn_land_completed_task(state, tracker, cache, task_id, check_timeout_ms, now) {
            spawned += 1;
        }
    }
    spawned
}

/// Options controlling [`land_conversation_task`] for both `task.landConversation` and `agent.land`.
#[derive(Debug, Clone)]
pub struct ConversationLandOptions {
    pub finish_policy: Option<String>,
    pub target: Option<String>,
    pub summary: Option<String>,
    pub run_id: Option<String>,
    pub set_aside: Vec<String>,
    pub record_failure_on_task: bool,
    pub allow_non_landing_policies: bool,
    pub check_delegated_children: bool,
    pub check_timeout_ms: u64,
}

fn normalize_conversation_finish_policy(
    state: &RpcState,
    requested: Option<&str>,
    project_cfg: &Value,
) -> String {
    let raw = requested.map(str::trim).filter(|s| !s.is_empty());
    let chosen = match raw {
        None | Some("inherit") => resolve_finish_policy_raw(state, "inherit", project_cfg),
        Some(other) => other.to_string(),
    };
    match chosen.as_str() {
        "local-merge" | "merge-local" => "commit-and-merge".to_string(),
        "merge-and-push" | "auto-land" => "commit-and-push".to_string(),
        "verify-only" => "commit-and-verify".to_string(),
        "leave-branch" => "await-human".to_string(),
        _ => chosen,
    }
}

fn record_conversation_failure(
    state: &RpcState,
    task_id: &str,
    branch: &str,
    target: &str,
    reason: &str,
    event: &str,
    now: i64,
) {
    let _ = state.db.write(|tx| {
        tx.execute(
            "update tasks set hold_reason = ?, updated_at = ? where id = ?",
            (reason, now, task_id),
        )?;
        Ok(())
    });
    let _ = append_task_message(
        &state.db,
        task_id,
        "system",
        &format!("Could not land `{branch}` onto `{target}`: {reason}"),
        None,
        Some(event),
        Some(reason),
        now,
    );
}

#[allow(clippy::too_many_arguments)]
fn fail_conversation_land(
    state: &RpcState,
    task_id: &str,
    branch: Option<&str>,
    target: &str,
    reason: String,
    event: &str,
    record_on_task: bool,
    broadcast_now: bool,
    now: i64,
) -> Value {
    if record_on_task {
        record_conversation_failure(
            state,
            task_id,
            branch.unwrap_or("(no branch)"),
            target,
            &reason,
            event,
            now,
        );
        if broadcast_now {
            broadcast_task(state, task_id);
        }
    }
    let mut out = json!({
        "ok": false,
        "taskId": task_id,
        "target": target,
        "landed": false,
        "reason": reason,
    });
    if let Some(br) = branch {
        out["branch"] = Value::String(br.to_string());
    }
    out
}

/// Unified conversation landing pipeline shared by `task.landConversation` and `agent.land`.
///
/// Always returns structured `{ ok: false, landed: false, reason }` for git, rebase, check,
/// mandate, origin-trust, and policy refusals rather than JSON-RPC `Err`. Never runs `jj new`
/// or `jj git import` on `root` after `git merge` on colocated `jj` repositories, preserving an
/// attached Git `HEAD` and clean index.
pub fn land_conversation_task(
    state: &RpcState,
    tracker: &RuntimeTracker,
    cache: &CheckPassCache,
    task_id: &str,
    opts: ConversationLandOptions,
    now: i64,
) -> Result<Value, String> {
    let task = state
        .db
        .get_task(task_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("task '{task_id}' not found"))?;
    let Some(project_id) = task.project_id.as_deref() else {
        return Ok(json!({
            "ok": false,
            "taskId": task.id,
            "landed": false,
            "reason": "task has no project attached",
        }));
    };
    let Some(project) = state.db.get_project(project_id).map_err(|e| e.to_string())? else {
        return Ok(json!({
            "ok": false,
            "taskId": task.id,
            "landed": false,
            "reason": format!("project '{project_id}' not found"),
        }));
    };
    let project_cfg = load_fresh_project_config(&project);
    let project_target = resolve_project_target(&project_cfg);
    let target = opts
        .target
        .as_deref()
        .or(task.landing_target.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| project_target.clone());

    let Some(branch) = task
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
    else {
        return Ok(json!({
            "ok": false,
            "taskId": task.id,
            "target": target,
            "commitsOnlyOn": 0,
            "commitsAhead": 0,
            "landed": false,
            "reason": "task has no branch to land",
        }));
    };

    if project.vcs == "none" {
        return Ok(json!({
            "ok": false,
            "taskId": task.id,
            "branch": branch,
            "target": target,
            "landed": false,
            "reason": "project root is not a git repository",
        }));
    }
    let root = PathBuf::from(&project.root);
    if !root.join(".git").exists() {
        return Ok(json!({
            "ok": false,
            "taskId": task.id,
            "branch": branch,
            "target": target,
            "landed": false,
            "reason": "project root is not a git repository",
        }));
    }

    let effective_policy =
        normalize_conversation_finish_policy(state, opts.finish_policy.as_deref(), &project_cfg);
    let base_strategy = match effective_policy.as_str() {
        "commit-only" | "branch-only" | "report-only" | "await-human" => {
            LandingStrategy::LeaveBranch
        }
        "commit-and-verify" => LandingStrategy::CommitAndVerify,
        "commit-and-merge" => LandingStrategy::MergeLocal,
        "commit-and-push" => LandingStrategy::CommitAndPush,
        "pull-request" => LandingStrategy::PullRequest,
        other => {
            return Ok(json!({
                "ok": false,
                "taskId": task.id,
                "branch": branch,
                "target": target,
                "landed": false,
                "reason": format!("unsupported finishPolicy '{other}'"),
            }));
        }
    };
    let strategy = if target != project_target
        && matches!(
            base_strategy,
            LandingStrategy::MergeLocal | LandingStrategy::CommitAndPush
        ) {
        LandingStrategy::MergeBranch
    } else {
        base_strategy
    };

    if !opts.allow_non_landing_policies && strategy == LandingStrategy::LeaveBranch {
        return Ok(json!({
            "ok": false,
            "taskId": task.id,
            "branch": branch,
            "target": target,
            "landed": false,
            "reason": format!("finishPolicy '{effective_policy}' does not land commits"),
        }));
    }

    if !matches!(
        strategy,
        LandingStrategy::LeaveBranch | LandingStrategy::CommitAndVerify
    ) && !mandate_allows_land(&task.mandate_json)
    {
        return Ok(fail_conversation_land(
            state,
            &task.id,
            Some(&branch),
            &target,
            "this task's mandate does not allow landing".to_string(),
            "landing.failed",
            opts.record_failure_on_task,
            true,
            now,
        ));
    }

    // Export jj bookmarks into git refs before inspecting git state without touching working copy
    // or HEAD.
    if project.vcs == "jj" && warmstart_os::which("jj").is_some() {
        let root_str = root.to_string_lossy().into_owned();
        let _ = crate::rpc::projects::run_jj(
            &root,
            &["--ignore-working-copy", "-R", &root_str, "git", "export"],
        );
    }

    let backend = GitBackend;
    if !backend
        .branch_exists(&root, &branch)
        .map_err(|e| e.to_string())?
    {
        return Ok(fail_conversation_land(
            state,
            &task.id,
            Some(&branch),
            &target,
            format!("branch '{branch}' does not exist in '{}'", project.name),
            "landing.failed",
            opts.record_failure_on_task,
            true,
            now,
        ));
    }

    let target_commit_ref = format!("{target}^{{commit}}");
    if try_git_trimmed(&root, &["rev-parse", "--verify", "--quiet", &target_commit_ref]).is_none() {
        return Ok(fail_conversation_land(
            state,
            &task.id,
            Some(&branch),
            &target,
            format!(
                "landing target '{target}' does not exist in '{}'",
                project.name
            ),
            "landing.failed",
            opts.record_failure_on_task,
            true,
            now,
        ));
    }

    if opts.check_delegated_children {
        let set_aside: HashSet<String> = opts
            .set_aside
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let children: Vec<(i64, String)> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select seq, branch from tasks
                      where parent_task_id = ? and deleted_at is null and status = 'completed' and branch is not null",
                )?;
                let mut rows = stmt.query((&task.id,))?;
                let mut out = Vec::new();
                while let Some(r) = rows.next()? {
                    out.push((r.get::<_, i64>(0)?, r.get::<_, String>(1)?));
                }
                Ok(out)
            })
            .map_err(|e| e.to_string())?;
        for (child_seq, child_branch) in children {
            let key_t = format!("t{child_seq}");
            let key_num = child_seq.to_string();
            if set_aside.contains(&key_t) || set_aside.contains(&key_num) {
                continue;
            }
            if git(&root, &["merge-base", "--is-ancestor", &child_branch, &branch]).is_err() {
                return Ok(fail_conversation_land(
                    state,
                    &task.id,
                    Some(&branch),
                    &target,
                    format!(
                        "completed delegated piece t{child_seq} ({child_branch}) is not merged into {branch}; merge it or pass setAside"
                    ),
                    "landing.failed",
                    opts.record_failure_on_task,
                    true,
                    now,
                ));
            }
        }
    }

    if strategy != LandingStrategy::LeaveBranch && is_rescue_tip(&root, &branch) {
        return Ok(fail_conversation_land(
            state,
            &task.id,
            Some(&branch),
            &target,
            format!(
                "cannot land a rescue wip commit on '{branch}'; review and commit your changes first"
            ),
            "landing.failed",
            opts.record_failure_on_task,
            true,
            now,
        ));
    }

    let baseline = if matches!(
        strategy,
        LandingStrategy::MergeBranch | LandingStrategy::LeaveBranch
    ) {
        target.clone()
    } else {
        landed_ref(&backend, &root, &target).map_err(|e| e.to_string())?
    };
    let unique = if matches!(
        strategy,
        LandingStrategy::MergeBranch | LandingStrategy::LeaveBranch
    ) {
        let range = format!("{target}..{branch}");
        try_git_trimmed(&root, &["rev-list", "--count", &range])
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0)
    } else {
        commits_only_on(&backend, &root, &branch, &target, &[]).map_err(|e| e.to_string())?
    };
    if unique == 0 {
        return Ok(json!({
            "ok": false,
            "taskId": task.id,
            "branch": branch,
            "target": baseline,
            "commitsOnlyOn": 0,
            "commitsAhead": 0,
            "landed": false,
            "reason": format!("branch '{branch}' has no commits ahead of '{baseline}' to land"),
        }));
    }

    if opts.allow_non_landing_policies && strategy == LandingStrategy::LeaveBranch {
        let base_sha = try_git_trimmed(&root, &["merge-base", &target, &branch])
            .unwrap_or_default();
        let head_sha = try_git_trimmed(&root, &["rev-parse", &branch]).unwrap_or_default();
        let mut updated = task.clone();
        updated.landed_base_sha = Some(base_sha.clone());
        updated.landed_head_sha = Some(head_sha.clone());
        updated.updated_at = now;
        state.db.update_task(&updated).map_err(|e| e.to_string())?;
        if let Some(summary) = opts
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            append_task_message(
                &state.db,
                &task.id,
                "agent",
                summary,
                opts.run_id.as_deref(),
                Some("landed"),
                None,
                now,
            )
            .map_err(|e| e.to_string())?;
        }
        broadcast_task(state, &task.id);
        return Ok(json!({
            "ok": true,
            "taskId": task.id,
            "branch": branch,
            "target": target,
            "baseSha": base_sha,
            "headSha": head_sha,
            "commitsAhead": unique,
            "commitsOnlyOn": unique,
            "landed": false,
            "finishPolicy": effective_policy,
        }));
    }

    if let Some(action) = strategy.origin_action() {
        let trust = configured_trust(&project_cfg);
        if let Some(refusal) =
            origin_refusal(&root, action, |_| trust, None).map_err(|e| e.to_string())?
        {
            return Ok(fail_conversation_land(
                state,
                &task.id,
                Some(&branch),
                &target,
                refusal,
                "origin_refusal",
                opts.record_failure_on_task,
                true,
                now,
            ));
        }
    }

    let requires_trunk = strategy.requires_trunk_lease();
    if let Err(holder) = tracker.try_begin_project_landing(&project.id, &task.id, requires_trunk) {
        let reason = format_landing_queue_reason(state, &holder);
        return Ok(fail_conversation_land(
            state,
            &task.id,
            Some(&branch),
            &target,
            reason,
            "landing.failed",
            opts.record_failure_on_task,
            true,
            now,
        ));
    }

    let started = Instant::now();
    let guard = LandingGuard::enter(tracker, &project.id, &task.id, requires_trunk);
    broadcast_task(state, &task.id);

    let (result, should_broadcast) = land_conversation_task_guarded(
        state,
        tracker,
        cache,
        &task,
        &project,
        &project_cfg,
        &root,
        &branch,
        &target,
        &project_target,
        &baseline,
        &effective_policy,
        strategy,
        requires_trunk,
        unique,
        &opts,
        now,
        started,
    );

    // Drop the guard BEFORE broadcasting so listeners always observe `landing: false`.
    drop(guard);
    if should_broadcast {
        broadcast_task(state, &task.id);
    }
    state.nudge_scheduler();
    result
}

#[allow(clippy::too_many_arguments)]
fn land_conversation_task_guarded(
    state: &RpcState,
    tracker: &RuntimeTracker,
    cache: &CheckPassCache,
    task: &Task,
    project: &Project,
    project_cfg: &Value,
    root: &Path,
    branch: &str,
    target: &str,
    project_target: &str,
    baseline: &str,
    effective_policy: &str,
    strategy: LandingStrategy,
    requires_trunk: bool,
    unique: usize,
    opts: &ConversationLandOptions,
    now: i64,
    started: Instant,
) -> (Result<Value, String>, bool) {
    let elapsed_now = || now.saturating_add(started.elapsed().as_millis() as i64);
    let fail = |reason: String, event: &str| {
        let val = fail_conversation_land(
            state,
            &task.id,
            Some(branch),
            target,
            reason,
            event,
            opts.record_failure_on_task,
            false,
            elapsed_now(),
        );
        (Ok(val), true)
    };

    if strategy == LandingStrategy::MergeBranch {
        if branch == target {
            return fail(
                format!("cannot merge branch '{branch}' into itself"),
                "landing.failed",
            );
        }
        match park_pooled_holders_for_merge_branch(
            state,
            tracker,
            &task.id,
            project,
            root,
            target,
            project_target,
        ) {
            Ok(Some(wait_reason)) => return fail(wait_reason, "landing.failed"),
            Ok(None) => {}
            Err(err) => return fail(err, "landing.failed"),
        }
    }

    let worktree = match prepare_worktree_inner(
        state,
        tracker,
        &task.id,
        root,
        branch,
        target,
        requires_trunk,
        true,
    ) {
        Ok(wt) => wt,
        Err(PrepareWorktreeError::Contended(reason))
        | Err(PrepareWorktreeError::Failed(reason)) => {
            return fail(reason, "landing.failed");
        }
    };
    let work_dir = worktree.path(root).to_path_buf();

    if matches!(
        strategy,
        LandingStrategy::MergeLocal
            | LandingStrategy::MergeBranch
            | LandingStrategy::CommitAndPush
            | LandingStrategy::PullRequest
    ) {
        let already_based = git(&work_dir, &["merge-base", "--is-ancestor", target, branch]).is_ok();
        if !already_based {
            update_landing_progress(
                state,
                tracker,
                &task.id,
                LandingProgress::rebasing(elapsed_now()),
            );
            if let Err(err) = git(&work_dir, &["rebase", target]) {
                let conflicted = collect_conflicted_files(&work_dir);
                let _ = git(&work_dir, &["rebase", "--abort"]);
                let reason = format_conflict_reason("rebase", branch, target, &conflicted, &err);
                return fail(reason, "landing.failed");
            }
        }
    }

    let stages = read_project_check_stages(project_cfg);
    let env_pairs = read_sorted_env_pairs(project_cfg);
    let verified = !normalize_stages(&stages).is_empty();
    let check_res = run_check_stages_with_env_progress(
        &project.id,
        &work_dir,
        &stages,
        &env_pairs,
        opts.check_timeout_ms,
        cache,
        now,
        Some(CheckProgressCtx {
            state,
            tracker,
            task_id: &task.id,
            project_name: &project.name,
            task_seq: task.seq,
            base_now: now,
            started,
        }),
    );
    let finish_now = elapsed_now();
    if let Some(reason) = check_res.failed {
        return fail(reason, "landing.failed");
    }

    if strategy == LandingStrategy::CommitAndVerify {
        let _ = state.db.write(|tx| {
            tx.execute(
                "update tasks set hold_reason = null, updated_at = ? where id = ?",
                (finish_now, &task.id),
            )?;
            Ok(())
        });
        let headline = if verified {
            format!("Verified on `{branch}`; nothing landed")
        } else {
            format!("Committed on `{branch}`; nothing verified and nothing landed")
        };
        let mut detail = if verified {
            format!("{} project check(s) passed on `{branch}`.", check_res.passed)
        } else {
            "Nothing was verified — this project declares no check commands.".to_string()
        };
        if let Some(ref w) = check_res.slow_warning {
            detail.push_str(&format!(" ⚠️ {w}"));
        }
        if let Some(summary) = opts
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            detail = format!("{summary}\n\n{detail}");
        }
        if let Err(err) = append_task_message(
            &state.db,
            &task.id,
            "system",
            &headline,
            opts.run_id.as_deref(),
            Some("landing.kept"),
            Some(&detail),
            finish_now,
        ) {
            return (Err(err.to_string()), true);
        }
        return (
            Ok(json!({
                "ok": true,
                "taskId": task.id,
                "branch": branch,
                "target": target,
                "commitsOnlyOn": unique,
                "commitsAhead": unique,
                "landed": false,
                "verified": verified,
                "finishPolicy": effective_policy,
                "reason": headline,
            })),
            true,
        );
    }

    if strategy == LandingStrategy::PullRequest {
        return fail(
            format!(
                "pull-request landing for '{branch}' onto '{target}' requires operator confirmation or gh CLI"
            ),
            "landing.failed",
        );
    }

    let next_unit = task.branch_unit.unwrap_or(1) + 1;
    let next_branch = next_branch_name(task, branch, next_unit);
    let mut pushed = false;
    let (base_sha, head_sha, branch_commits, branch_deleted) =
        if strategy == LandingStrategy::MergeBranch {
            let pool_dir = crate::rpc::projects::project_pool_dir(project);
            let slot_subdir = crate::rpc::projects::project_loomfs_slot_subdir(project);
            for ws in list_all_workspaces(root, project) {
                if ws.branch.as_deref() == Some(target) {
                    let reason = if is_pooled_slot_path_in(&ws.path, root, &pool_dir, slot_subdir) {
                        format!(
                            "waiting for workspace '{}' holding '{target}' to become free",
                            ws.path.display()
                        )
                    } else {
                        format!(
                            "target branch '{target}' is currently checked out in '{}'; switch it away or merge manually",
                            ws.path.display()
                        )
                    };
                    return fail(reason, "landing.failed");
                }
            }

            let target_full_ref = format!("refs/heads/{target}");
            let target_commit_ref = format!("{target_full_ref}^{{commit}}");
            let Some(old_sha) =
                try_git_trimmed(root, &["rev-parse", "--verify", "--quiet", &target_commit_ref])
            else {
                return (
                    Err(format!("target branch '{target}' does not resolve")),
                    true,
                );
            };
            let Some(new_sha) =
                try_git_trimmed(&work_dir, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
            else {
                return (Err(format!("branch '{branch}' does not resolve")), true);
            };
            let commits = collect_branch_commits(&work_dir, &old_sha, "HEAD");
            if old_sha == new_sha || commits.is_empty() {
                return fail(
                    format!("branch '{branch}' has no commits ahead of '{target}' to land"),
                    "landing.failed",
                );
            }
            if git(root, &["merge-base", "--is-ancestor", &old_sha, &new_sha]).is_err() {
                return fail(
                    format!(
                        "target branch '{target}' moved while landing '{branch}'; retry landing to rebase"
                    ),
                    "landing.failed",
                );
            }
            update_landing_progress(
                state,
                tracker,
                &task.id,
                LandingProgress::merging(elapsed_now()),
            );
            if let Err(err) = git(root, &["update-ref", &target_full_ref, &new_sha, &old_sha]) {
                return fail(
                    format!("target branch '{target}' moved during update-ref ({err}); retry landing"),
                    "landing.failed",
                );
            }
            best_effort_sync_jj_bookmark(root, project);
            worktree.advance_conversation_branch(&next_branch, target);
            let deleted = git(root, &["branch", "-d", branch]).is_ok();
            (old_sha, new_sha, commits, deleted)
        } else {
            let base_ref = format!("{target}^{{commit}}");
            let branch_ref = format!("refs/heads/{branch}^{{commit}}");
            let Some(base_sha) =
                try_git_trimmed(root, &["rev-parse", "--verify", "--quiet", &base_ref])
            else {
                return (
                    Err(format!("target branch '{target}' does not resolve")),
                    true,
                );
            };
            let Some(branch_tip) =
                try_git_trimmed(root, &["rev-parse", "--verify", "--quiet", &branch_ref])
            else {
                return (Err(format!("branch '{branch}' does not resolve")), true);
            };
            let commits = collect_branch_commits(root, &base_sha, branch);
            if base_sha == branch_tip || commits.is_empty() {
                return fail(
                    format!("branch '{branch}' has no commits ahead of '{target}' to land"),
                    "landing.failed",
                );
            }

            if matches!(worktree, WorktreeLocation::Root) {
                if let Err(err) = git(root, &["switch", target]) {
                    return fail(
                        format!("could not switch trunk checkout to '{target}': {err}"),
                        "landing.failed",
                    );
                }
            }

            update_landing_progress(
                state,
                tracker,
                &task.id,
                LandingProgress::merging(elapsed_now()),
            );
            if git(root, &["merge", "--ff-only", branch]).is_err() {
                if let Err(err) = git(root, &["merge", "--no-edit", branch]) {
                    let conflicted = collect_conflicted_files(root);
                    let _ = git(root, &["merge", "--abort"]);
                    let reason = format_conflict_reason("merge", branch, target, &conflicted, &err);
                    return fail(reason, "landing.failed");
                }
            }

            let Some(head_sha) =
                try_git_trimmed(root, &["rev-parse", "--verify", "--quiet", &base_ref])
            else {
                return (
                    Err(format!("target branch '{target}' missing after merge")),
                    true,
                );
            };

            if strategy == LandingStrategy::CommitAndPush {
                update_landing_progress(
                    state,
                    tracker,
                    &task.id,
                    LandingProgress::pushing(elapsed_now()),
                );
                let trust = configured_trust(project_cfg);
                if let Err(err) = push_to_target(root, target, target, |_| trust, None) {
                    return fail(
                        format!(
                            "merged locally onto '{target}' as {}, but push failed: {err}",
                            &head_sha[..head_sha.len().min(8)]
                        ),
                        "landing.failed",
                    );
                }
                pushed = true;
            }

            // Do NOT run `jj new <target>` or `jj git import` on `root` after `git merge` in a
            // colocated jj repository: `jj new` detaches Git HEAD (breaking subsequent landings),
            // and `jj git import` resets Git's index.
            worktree.advance_conversation_branch(&next_branch, target);
            let deleted = git(root, &["branch", "-d", branch]).is_ok();
            (base_sha, head_sha, commits, deleted)
        };

    let finish_now = elapsed_now();
    if let Err(err) = record_landed_commits_and_range(
        state,
        &task.id,
        target,
        &base_sha,
        &head_sha,
        &branch_commits,
        finish_now,
    ) {
        return (Err(err), true);
    }
    if let Err(err) = state.db.write(|tx| {
        tx.execute(
            "update tasks
                set branch_unit = ?,
                    branch = ?,
                    hold_reason = null,
                    updated_at = ?
              where id = ?",
            (next_unit, &next_branch, finish_now, &task.id),
        )?;
        Ok(())
    }) {
        return (Err(err.to_string()), true);
    }

    let short = &head_sha[..head_sha.len().min(8)];
    let headline = if pushed {
        format!("Landed as `{short}` onto `{target}` and pushed to `origin/{target}`")
    } else {
        format!("Landed as `{short}` onto `{target}` — local only, not pushed")
    };
    let mut parts = Vec::new();
    if let Some(summary) = opts
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(summary.to_string());
    }
    if verified {
        parts.push(format!(
            "Verified first: {} project check(s) passed{}.",
            check_res.passed,
            if check_res.cache_hit {
                " (cache hit)"
            } else {
                ""
            }
        ));
    } else {
        parts.push(
            "Nothing was verified — this project declares no check commands. Add them in Project settings."
                .to_string(),
        );
    }
    if branch_deleted {
        parts.push(format!(
            "`{branch}` held nothing `{target}` does not now have, so it was deleted."
        ));
    } else {
        parts.push(format!("`{branch}` was kept."));
    }
    parts.push(format!("Next branch: `{next_branch}`."));
    if let Some(ref w) = check_res.slow_warning {
        parts.push(format!("⚠️ {w}"));
    }
    let detail = parts.join(" ");

    if let Err(err) = append_task_message(
        &state.db,
        &task.id,
        "system",
        &headline,
        opts.run_id.as_deref(),
        Some("landing.landed"),
        Some(&detail),
        finish_now,
    ) {
        return (Err(err.to_string()), true);
    }

    (
        Ok(json!({
            "ok": true,
            "taskId": task.id,
            "branch": next_branch,
            "previousBranch": branch,
            "branchUnit": next_unit,
            "target": baseline,
            "baseSha": base_sha,
            "headSha": head_sha,
            "commitsOnlyOn": unique,
            "commitsAhead": unique,
            "landed": true,
            "finishPolicy": effective_policy,
            "reason": format!("landed {unique} commit(s) onto '{baseline}'"),
        })),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::{broadcast, watch};
    use warmstart_adapters::AdapterRegistry;
    use warmstart_cost::CostModelCatalog;
    use warmstart_db::{Db, NewProject};
    use warmstart_runner::{AgentTokenStore, SessionRegistry};
    use warmstart_workflow::lifecycle::{create_task, TaskCreateInput};

    use crate::performance::TimingMetrics;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "warmstart-autoland-unit-{tag}-{}-{}",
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

    fn test_state(tmp: &TempDir) -> RpcState {
        let db = Arc::new(Db::open(tmp.0.join("warmstart.db")).expect("open db"));
        let cost_models = Arc::new(CostModelCatalog::default());
        let adapters = Arc::new(AdapterRegistry::builtin());
        let tokens = Arc::new(AgentTokenStore::new());
        let sessions = Arc::new(SessionRegistry::new(tokens, Some(Arc::clone(&db))));
        let timings = Arc::new(TimingMetrics::default());
        let (events_tx, _) = broadcast::channel(32);
        let (shutdown_tx, _) = watch::channel(false);
        RpcState::new(
            db,
            cost_models,
            adapters,
            sessions,
            timings,
            events_tx,
            "test".to_string(),
            1_000,
            shutdown_tx,
            tmp.0.clone(),
        )
    }

    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).expect("mkdir repo");
        git(dir, &["init", "-b", "main"]).expect("git init");
        git(dir, &["config", "user.name", "Test"]).expect("git user.name");
        git(dir, &["config", "user.email", "test@example.com"]).expect("git user.email");
        std::fs::write(dir.join("README.md"), "hello\n").expect("write readme");
        git(dir, &["add", "README.md"]).expect("git add");
        git(dir, &["commit", "-m", "init"]).expect("git commit");
    }

    #[test]
    fn check_pass_cache_enforces_lru_and_ttl() {
        let cache = CheckPassCache::new();
        let make_key = |n: usize| CheckCacheKey {
            project_id: "proj".to_string(),
            tree_sha: format!("tree-{n:03}"),
            stages: vec![vec!["echo ok".to_string()]],
            sorted_env_pairs: Vec::new(),
        };

        for i in 0..MAX_CHECK_CACHE_ENTRIES {
            cache.put(make_key(i), 1, 1_000);
        }
        assert_eq!(cache.len(), MAX_CHECK_CACHE_ENTRIES);

        // Touch entry 0 so entry 1 becomes the least recently used.
        assert_eq!(cache.get(&make_key(0), 2_000), Some(1));

        // Adding one more entry evicts entry 1 while keeping entry 0.
        cache.put(make_key(MAX_CHECK_CACHE_ENTRIES), 2, 3_000);
        assert_eq!(cache.len(), MAX_CHECK_CACHE_ENTRIES);
        assert_eq!(cache.get(&make_key(1), 3_000), None);
        assert_eq!(cache.get(&make_key(0), 3_000), Some(1));
        assert_eq!(cache.get(&make_key(MAX_CHECK_CACHE_ENTRIES), 3_000), Some(2));

        // TTL expires strictly after CHECK_CACHE_TTL_MS.
        assert_eq!(
            cache.get(&make_key(0), 1_000 + CHECK_CACHE_TTL_MS),
            Some(1)
        );
        assert_eq!(
            cache.get(&make_key(0), 1_000 + CHECK_CACHE_TTL_MS + 1),
            None
        );
    }

    #[test]
    fn run_check_stages_enforces_timeout_and_kills_child() {
        let tmp = TempDir::new("timeout");
        let repo = tmp.0.join("repo");
        init_repo(&repo);
        let cache = CheckPassCache::new();

        #[cfg(windows)]
        let slow_cmd = "ping -n 10 127.0.0.1 >nul".to_string();
        #[cfg(not(windows))]
        let slow_cmd = "sleep 10".to_string();

        let started = Instant::now();
        let res = run_check_stages("p1", &repo, &[vec![slow_cmd]], 250, &cache, 10_000);
        assert!(res.failed.is_some(), "expected timeout failure, got {res:?}");
        assert!(
            res.failed.as_deref().unwrap_or("").contains("timed out"),
            "unexpected failure message: {:?}",
            res.failed
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout took too long: {:?}",
            started.elapsed()
        );
        assert!(cache.is_empty(), "timed-out run must not populate cache");
    }

    #[test]
    fn leave_branch_strategy_keeps_branch_untouched() {
        let tmp = TempDir::new("leave");
        let state = test_state(&tmp);
        let repo = tmp.0.join("repo");
        init_repo(&repo);

        let mut project = state
            .db
            .insert_project(&NewProject {
                id: "p-leave".to_string(),
                name: "leave-proj".to_string(),
                root: repo.to_string_lossy().into_owned(),
                vcs: "git".to_string(),
                created_at: 1_000,
            })
            .expect("insert project");
        project.config_json = json!({
            "landing": { "strategy": "leave-branch", "target": "main" }
        })
        .to_string();
        state.db.update_project(&project).expect("update project");

        git(&repo, &["checkout", "-b", "warmstart/t1-leave"]).expect("checkout branch");
        std::fs::write(repo.join("note.txt"), "keep me\n").expect("write note");
        git(&repo, &["add", "note.txt"]).expect("add note");
        git(&repo, &["commit", "-m", "work on branch"]).expect("commit note");
        git(&repo, &["checkout", "main"]).expect("back to main");

        let main_before = try_git_trimmed(&repo, &["rev-parse", "main"]).expect("main sha");

        let task = create_task(
            &state.db,
            TaskCreateInput {
                title: "leave branch task".to_string(),
                project_id: Some(project.id.clone()),
                branch: Some("warmstart/t1-leave".to_string()),
                finish_policy: "inherit".to_string(),
                ..Default::default()
            },
            1_000,
        )
        .expect("create task");

        let tracker = RuntimeTracker::new();
        let cache = CheckPassCache::new();
        let res = land_completed_task(&state, &tracker, &cache, &task.id, 5_000, 2_000)
            .expect("land_completed_task");
        assert_eq!(
            res,
            AutoLandResult::LeftOnBranch {
                task_id: task.id.clone(),
                branch: "warmstart/t1-leave".to_string(),
            }
        );

        let main_after = try_git_trimmed(&repo, &["rev-parse", "main"]).expect("main sha after");
        assert_eq!(main_before, main_after);
        assert!(GitBackend
            .branch_exists(&repo, "warmstart/t1-leave")
            .expect("branch exists"));
        assert!(!tracker.is_task_landing(&task.id));
        assert_eq!(tracker.trunk_holder(&project.id), None);
    }

    #[test]
    fn disowned_commits_are_skipped_when_recording_task_commits() {
        let tmp = TempDir::new("disowned");
        let state = test_state(&tmp);
        let repo = tmp.0.join("repo");
        init_repo(&repo);

        let project = state
            .db
            .insert_project(&NewProject {
                id: "p-dis".to_string(),
                name: "dis-proj".to_string(),
                root: repo.to_string_lossy().into_owned(),
                vcs: "git".to_string(),
                created_at: 1_000,
            })
            .expect("insert project");

        git(&repo, &["checkout", "-b", "warmstart/t1-dis"]).expect("checkout branch");
        std::fs::write(repo.join("a.txt"), "a\n").expect("write a");
        git(&repo, &["add", "a.txt"]).expect("add a");
        git(&repo, &["commit", "-m", "commit a"]).expect("commit a");
        let sha_a = try_git_trimmed(&repo, &["rev-parse", "HEAD"])
            .expect("sha a")
            .to_ascii_lowercase();

        std::fs::write(repo.join("b.txt"), "b\n").expect("write b");
        git(&repo, &["add", "b.txt"]).expect("add b");
        git(&repo, &["commit", "-m", "commit b"]).expect("commit b");
        let sha_b = try_git_trimmed(&repo, &["rev-parse", "HEAD"])
            .expect("sha b")
            .to_ascii_lowercase();
        git(&repo, &["checkout", "main"]).expect("back to main");

        let task = create_task(
            &state.db,
            TaskCreateInput {
                title: "disowned task".to_string(),
                project_id: Some(project.id.clone()),
                branch: Some("warmstart/t1-dis".to_string()),
                finish_policy: "commit-and-merge".to_string(),
                ..Default::default()
            },
            1_000,
        )
        .expect("create task");

        state
            .db
            .write(|tx| {
                tx.execute(
                    "insert into disowned_commits (task_id, sha, reason, disowned_at)
                     values (?, ?, 'unrelated', ?)",
                    (&task.id, &sha_a, 1_500i64),
                )?;
                Ok(())
            })
            .expect("insert disowned commit");

        let tracker = RuntimeTracker::new();
        let cache = CheckPassCache::new();
        let res = land_completed_task(&state, &tracker, &cache, &task.id, 5_000, 2_000)
            .expect("land task");
        match res {
            AutoLandResult::Landed {
                commits_recorded, ..
            } => assert_eq!(commits_recorded, 1),
            other => panic!("expected Landed, got {other:?}"),
        }

        let recorded: Vec<String> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select lower(sha) from task_commits where task_id = ? order by position asc",
                )?;
                let mut rows = stmt.query((&task.id,))?;
                let mut out = Vec::new();
                while let Some(r) = rows.next()? {
                    out.push(r.get::<_, String>(0)?);
                }
                Ok(out)
            })
            .expect("read task_commits");
        assert_eq!(recorded, vec![sha_b]);
        assert!(!recorded.contains(&sha_a));
    }

    #[test]
    fn default_check_timeout_is_thirty_minutes() {
        assert_eq!(
            crate::scheduler_loop::DEFAULT_CHECK_TIMEOUT_MS,
            30 * 60 * 1_000
        );
    }

    #[test]
    fn read_project_check_stages_splits_flat_check_into_sequential_stages() {
        assert_eq!(
            read_project_check_stages(&json!({ "check": ["a", "b", "c"] })),
            vec![
                vec!["a".to_string()],
                vec!["b".to_string()],
                vec!["c".to_string()]
            ]
        );
        assert_eq!(
            read_project_check_stages(&json!({ "check": "only" })),
            vec![vec!["only".to_string()]]
        );
        assert_eq!(
            read_project_check_stages(&json!({
                "check": ["ignored"],
                "checkGroups": [["a", "b"], ["c"]]
            })),
            vec![
                vec!["a".to_string(), "b".to_string()],
                vec!["c".to_string()]
            ]
        );
    }

    #[test]
    fn run_check_stages_timeout_includes_output_tail() {
        let tmp = TempDir::new("timeout-tail");
        let repo = tmp.0.join("repo");
        init_repo(&repo);
        let cache = CheckPassCache::new();

        #[cfg(windows)]
        let slow_cmd = "echo diagnostic-before-timeout && ping -n 10 127.0.0.1 >nul".to_string();
        #[cfg(not(windows))]
        let slow_cmd = "echo diagnostic-before-timeout && sleep 10".to_string();

        let started = Instant::now();
        let res = run_check_stages("p-tail", &repo, &[vec![slow_cmd]], 250, &cache, 10_000);
        let msg = res.failed.expect("expected timeout failure");
        assert!(msg.contains("timed out"), "unexpected error: {msg}");
        assert!(
            msg.contains("diagnostic-before-timeout"),
            "expected echoed diagnostic line in timeout error: {msg}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn run_check_stages_serializes_concurrent_calls() {
        let tmp = TempDir::new("serialize");
        let repo_a = tmp.0.join("repo-a");
        let repo_b = tmp.0.join("repo-b");
        init_repo(&repo_a);
        init_repo(&repo_b);
        let log_path = tmp.0.join("order.log");
        let cache = CheckPassCache::new();

        #[cfg(windows)]
        let make_cmd = |label: &str| {
            let p = log_path.to_string_lossy();
            format!("echo enter-{label}>>\"{p}\" && ping -n 2 127.0.0.1 >nul && echo exit-{label}>>\"{p}\"")
        };
        #[cfg(not(windows))]
        let make_cmd = |label: &str| {
            let p = log_path.to_string_lossy();
            format!("echo enter-{label} >> '{p}' && sleep 0.25 && echo exit-{label} >> '{p}'")
        };

        let cmd_a = make_cmd("A");
        let cmd_b = make_cmd("B");
        let (res_a, res_b) = thread::scope(|scope| {
            let h_a = scope.spawn(|| {
                run_check_stages("p-ser-a", &repo_a, &[vec![cmd_a]], 10_000, &cache, 1_000)
            });
            let h_b = scope.spawn(|| {
                run_check_stages("p-ser-b", &repo_b, &[vec![cmd_b]], 10_000, &cache, 1_000)
            });
            (h_a.join().expect("thread A"), h_b.join().expect("thread B"))
        });

        assert_eq!(res_a.failed, None);
        assert_eq!(res_b.failed, None);

        let lines: Vec<String> = std::fs::read_to_string(&log_path)
            .expect("read order log")
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        assert!(
            lines == vec!["enter-A", "exit-A", "enter-B", "exit-B"]
                || lines == vec!["enter-B", "exit-B", "enter-A", "exit-A"],
            "expected serialized non-overlapping check execution, got {lines:?}"
        );
    }

    #[test]
    fn landing_temp_base_is_canonical_without_extended_prefix() {
        let base = landing_temp_base();
        assert!(base.exists(), "landing_temp_base must exist: {base:?}");
        assert!(
            !base.to_string_lossy().starts_with(r"\\?\"),
            "landing_temp_base must not carry extended-length prefix: {base:?}"
        );
        let expected = canonical_path(
            std::fs::canonicalize(std::env::temp_dir()).expect("canonicalize temp_dir"),
        );
        assert_eq!(base, expected);
    }

    #[test]
    fn format_slow_check_warning_flags_only_at_or_above_threshold() {
        assert_eq!(
            format_slow_check_warning(
                59_999,
                &[("npm test".to_string(), 59_999)],
                SLOW_LANDING_CHECKS_WARN_MS,
            ),
            None
        );
        assert_eq!(
            format_slow_check_warning(90_000, &[("npm test".to_string(), 90_000)], 0),
            None
        );
        let msg = format_slow_check_warning(
            72_500,
            &[
                ("npm run typecheck".to_string(), 2_500),
                ("npm test".to_string(), 51_000),
                ("npm run lint".to_string(), 19_000),
            ],
            SLOW_LANDING_CHECKS_WARN_MS,
        )
        .expect("expected warning");
        assert!(msg.contains("72.5s"), "got: {msg}");
        assert!(msg.contains("target <60s"), "got: {msg}");
        assert!(msg.contains("npm test"), "got: {msg}");
        assert!(msg.contains("51.0s"), "got: {msg}");
        assert!(msg.contains("Action item:"), "got: {msg}");
    }

    #[test]
    fn temp_worktree_links_node_modules_when_lockfile_matches_and_preserves_target_on_cleanup() {
        let tmp = TempDir::new("nm-link-ok");
        let repo = tmp.0.join("repo");
        init_repo(&repo);
        std::fs::write(repo.join(".gitignore"), "node_modules\n").expect("write gitignore");
        std::fs::write(repo.join("package.json"), r#"{"name":"demo"}"#).expect("write pkg");
        std::fs::write(repo.join("package-lock.json"), r#"{"lockfileVersion":3}"#)
            .expect("write lock");
        git(&repo, &["add", ".gitignore", "package.json", "package-lock.json"])
            .expect("git add");
        git(&repo, &["commit", "-m", "add manifests"]).expect("git commit");
        git(&repo, &["branch", "feature/nm"]).expect("create branch");

        let root_nm = repo.join("node_modules");
        std::fs::create_dir_all(&root_nm).expect("mkdir node_modules");
        let sentinel = root_nm.join("sentinel.txt");
        std::fs::write(&sentinel, "keep-me").expect("write sentinel");

        let mut guard = TempWorktreeGuard::create(&repo, "feature/nm").expect("create worktree");
        assert!(
            guard.linked_node_modules.is_some(),
            "expected node_modules link when gitignored and lockfile matches"
        );
        assert!(guard.path().join("node_modules").join("sentinel.txt").is_file());
        let status = git(guard.path(), &["status", "--porcelain"]).expect("git status");
        assert!(
            status.is_empty(),
            "linked node_modules must not dirty worktree: {:?}",
            String::from_utf8_lossy(&status)
        );
        guard.cleanup();
        assert_eq!(
            std::fs::read_to_string(&sentinel).expect("sentinel must survive cleanup"),
            "keep-me"
        );

        #[cfg(unix)]
        {
            let guard = TempWorktreeGuard::create(&repo, "feature/nm").expect("create worktree");
            unlink_temp_node_modules(&guard.path().join("node_modules"));
            std::fs::write(guard.path().join(".gitignore"), "node_modules/\n")
                .expect("write directory-only rule");
            assert!(maybe_link_temp_node_modules(&repo, guard.path()).is_none());
            assert!(!guard.path().join("node_modules").exists());
            assert!(sentinel.is_file());
        }
    }

    #[test]
    fn temp_worktree_skips_node_modules_link_when_lockfile_differs() {
        let tmp = TempDir::new("nm-link-diff");
        let repo = tmp.0.join("repo");
        init_repo(&repo);
        std::fs::write(repo.join(".gitignore"), "node_modules/\n").expect("write gitignore");
        std::fs::write(repo.join("package-lock.json"), r#"{"lockfileVersion":3,"v":1}"#)
            .expect("write lock v1");
        git(&repo, &["add", ".gitignore", "package-lock.json"]).expect("git add");
        git(&repo, &["commit", "-m", "v1"]).expect("git commit");
        git(&repo, &["branch", "feature/diff"]).expect("create branch");
        std::fs::write(repo.join("package-lock.json"), r#"{"lockfileVersion":3,"v":2}"#)
            .expect("write lock v2");
        git(&repo, &["add", "package-lock.json"]).expect("git add v2");
        git(&repo, &["commit", "-m", "v2"]).expect("git commit v2");

        let root_nm = repo.join("node_modules");
        std::fs::create_dir_all(&root_nm).expect("mkdir node_modules");

        let guard = TempWorktreeGuard::create(&repo, "feature/diff").expect("create worktree");
        assert!(
            guard.linked_node_modules.is_none(),
            "must not link node_modules when package-lock.json differs"
        );
        assert!(!guard.path().join("node_modules").exists());
    }
}
