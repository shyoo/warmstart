//! Startup and graceful shutdown lifecycle for Rust `orchestratord`.
//!
//! Sequence mirrors `src/daemon/index.ts`:
//! 1. Resolve data directory (and adopt legacy directory when not overridden).
//! 2. Acquire single-instance lockfile via `warmstart_os::lock` (never kill any process).
//! 3. Open SQLite WAL store (`warmstart-db`) and repoint legacy worker isolation roots.
//! 4. Load versioned cost models, built-in adapters, and `warmstart-runner` session registry.
//! 5. Bind loopback HTTP/WS server on `127.0.0.1:<port>` with `/agent` auth separated,
//!    then restore the configured remote HTTP listener.
//! 6. Start runner event bridge + zero-token scheduler loop (`Notify` + interval).
//! 7. Atomically publish `<dataDir>/orchestratord.json` (mode `0600` on Unix).
//! 8. On shutdown, drain both listeners, stop scheduler and event bridge, close sessions, remove
//!    `orchestratord.json` only if owned, and drop the lockfile.

use std::fs::OpenOptions;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;
use warmstart_adapters::AdapterRegistry;
use warmstart_cost::{CostModelCatalog, CostModelSource};
use warmstart_db::Db;
use warmstart_os::lock::{acquire_lock, LockAttempt, LockGuard};
use warmstart_protocol::{DaemonEndpoint, TaskStatus};
use warmstart_runner::{AgentTokenStore, SessionRegistry};
use warmstart_workflow::lifecycle::{
    admit, append_task_message, resume_task, set_status, StatusExtra,
};

use crate::agent_bridge::RunnerAgentAuth;
use crate::paths::{
    adopt_legacy_data_dir, clear_endpoint_if_owned, legacy_data_dirs, publish_endpoint,
    resolve_data_dir, DaemonPaths,
};
use crate::performance::{now_ms, TimingMetrics};
use crate::rpc::active_time::RESTART_REAP_NOTE;
use crate::rpc::{AgentAuthHandler, RpcState};
use crate::scheduler_loop::{SchedulerLoop, DEFAULT_SCHEDULER_INTERVAL_MS};
use crate::server::DaemonServer;
use crate::DaemonError;

const EVENTS_CHANNEL_CAPACITY: usize = 2048;

/// Howard Hinnant's civil-from-days algorithm: convert days since 1970-01-01 to `(year, month, day)`.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// Format a `SystemTime` as `(YYYY-MM-DD, YYYY-MM-DDTHH:MM:SS.mmmZ)` in UTC using pure `std`.
fn utc_date_and_iso(now: SystemTime) -> (String, String) {
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    let date = format!("{year:04}-{month:02}-{day:02}");
    let iso = format!("{date}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z");
    (date, iso)
}

/// Append one line matching `src/daemon/log.ts` (`<ISO-8601> <LEVEL-5> <message>\n`) to the
/// daily log file `<logs_dir>/orchestratord-YYYY-MM-DD.log`.
///
/// The exact `<ISO> ERROR orchestratord failed to start: <reason>` format is required by both
/// `readStartupFailure` (`src/main/daemonexit.ts`) and `read_startup_failure` (`src-tauri/src/daemon.rs`).
pub fn append_daemon_log(
    logs_dir: &Path,
    level: &str,
    message: &str,
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(logs_dir)?;
    let (date, iso) = utc_date_and_iso(SystemTime::now());
    let log_path = logs_dir.join(format!("orchestratord-{date}.log"));
    let level_padded = format!("{:<5}", level.trim().to_ascii_uppercase());
    let line = format!("{iso} {level_padded} {message}\n");
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    file.write_all(line.as_bytes())?;
    Ok(log_path)
}

pub const KEEP_DAILY_BACKUPS: usize = 7;
pub const KEEP_DAILY_LOGS: usize = 14;
pub const KEEP_UPDATE_INSTALLERS: usize = 2;

/// Summary of files pruned from `<dataDir>` on daemon startup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub backups_removed: usize,
    pub backup_sidecars_removed: usize,
    pub logs_removed: usize,
    pub updates_removed: usize,
}

impl PruneReport {
    pub fn total_removed(&self) -> usize {
        self.backups_removed
            + self.backup_sidecars_removed
            + self.logs_removed
            + self.updates_removed
    }
}

fn is_dated_name(name: &str, prefix: &str, suffix: &str) -> bool {
    let Some(rest) = name.strip_prefix(prefix).and_then(|s| s.strip_suffix(suffix)) else {
        return false;
    };
    let bytes = rest.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
}

fn is_finalized_installer(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".part") || !lower.starts_with("warmstart-") {
        return false;
    }
    [".exe", ".msi", ".dmg", ".appimage", ".deb", ".zip", ".tar.gz"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// Prune old daily backups (and orphaned `-wal`/`-shm` sidecars), daily logs past the fortnight
/// window, and stale downloaded installer binaries. Never touches `.part` files or `warmstart.db`.
pub fn prune_data_dir_artifacts(paths: &DaemonPaths) -> PruneReport {
    let mut report = PruneReport::default();

    // 1. Backups: keep newest `KEEP_DAILY_BACKUPS` dated `.db` files + remove orphaned sidecars.
    let backups_dir = paths.backups();
    if let Ok(entries) = std::fs::read_dir(&backups_dir) {
        let mut dbs: Vec<(String, PathBuf)> = Vec::new();
        let mut sidecars: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_dated_name(&name, "warmstart-", ".db") {
                dbs.push((name, path));
            } else if is_dated_name(&name, "warmstart-", ".db-wal")
                || is_dated_name(&name, "warmstart-", ".db-shm")
            {
                sidecars.push((name, path));
            }
        }
        dbs.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, path) in dbs.into_iter().skip(KEEP_DAILY_BACKUPS) {
            if std::fs::remove_file(path).is_ok() {
                report.backups_removed += 1;
            }
        }
        for (name, path) in sidecars {
            let base = name
                .strip_suffix("-wal")
                .or_else(|| name.strip_suffix("-shm"))
                .unwrap_or(&name);
            if !backups_dir.join(base).exists() && std::fs::remove_file(path).is_ok() {
                report.backup_sidecars_removed += 1;
            }
        }
    }

    // 2. Logs: keep newest `KEEP_DAILY_LOGS` dated `orchestratord-YYYY-MM-DD.log` files.
    let logs_dir = paths.logs();
    if let Ok(entries) = std::fs::read_dir(&logs_dir) {
        let mut logs: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_dated_name(&name, "orchestratord-", ".log") {
                logs.push((name, path));
            }
        }
        logs.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, path) in logs.into_iter().skip(KEEP_DAILY_LOGS) {
            if std::fs::remove_file(path).is_ok() {
                report.logs_removed += 1;
            }
        }
    }

    // 3. Updates: keep newest `KEEP_UPDATE_INSTALLERS` finalized installers; skip `.part`.
    let updates_dir = paths.root.join("updates");
    if let Ok(entries) = std::fs::read_dir(&updates_dir) {
        let mut installers: Vec<(SystemTime, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_finalized_installer(&name) {
                let modified = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH);
                installers.push((modified, path));
            }
        }
        installers.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for (_, path) in installers.into_iter().skip(KEEP_UPDATE_INSTALLERS) {
            if std::fs::remove_file(path).is_ok() {
                report.updates_removed += 1;
            }
        }
    }

    report
}

#[derive(Default)]
struct LogMessageVisitor {
    message: String,
    extras: Vec<String>,
}

impl tracing::field::Visit for LogMessageVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.extras.push(format!("{}={value}", field.name()));
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.extras.push(format!("{}={value:?}", field.name()));
        }
    }
}

/// Minimal `tracing_subscriber::Layer` that mirrors emitted events into the daily
/// `<logs_dir>/orchestratord-YYYY-MM-DD.log` file using the standard format.
pub struct DailyFileLogLayer {
    logs_dir: PathBuf,
    write_lock: std::sync::Mutex<()>,
}

impl DailyFileLogLayer {
    pub fn new(logs_dir: impl Into<PathBuf>) -> Self {
        Self {
            logs_dir: logs_dir.into(),
            write_lock: std::sync::Mutex::new(()),
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for DailyFileLogLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = LogMessageVisitor::default();
        event.record(&mut visitor);
        let msg = if visitor.extras.is_empty() {
            visitor.message
        } else if visitor.message.is_empty() {
            visitor.extras.join(" ")
        } else {
            format!("{} {}", visitor.message, visitor.extras.join(" "))
        };
        if msg.is_empty() {
            return;
        }
        let level = event.metadata().level().as_str();
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = append_daemon_log(&self.logs_dir, level, &msg);
    }
}

/// Configuration for launching a Rust `orchestratord` instance.
#[derive(Clone)]
pub struct DaemonConfig {
    pub data_dir: Option<PathBuf>,
    pub port: u16,
    pub token: Option<String>,
    pub version: String,
    pub cost_models_dirs: Vec<PathBuf>,
    pub agent_auth: Option<Arc<dyn AgentAuthHandler>>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            data_dir: None,
            port: 0,
            token: None,
            version: env!("WARMSTART_APP_VERSION").to_string(),
            cost_models_dirs: Vec::new(),
            agent_auth: None,
        }
    }
}

/// Live handle owning a running `orchestratord` instance, its lockfile, and its endpoint file.
pub struct RunningDaemon {
    pub paths: DaemonPaths,
    pub addr: SocketAddr,
    pub port: u16,
    pub token: String,
    pub version: String,
    pub started_at: i64,
    pub db: Arc<Db>,
    pub rpc_state: Arc<RpcState>,
    server: DaemonServer,
    scheduler: Option<SchedulerLoop>,
    controller: Option<crate::runtime::controller::ControllerLoop>,
    event_bridge: Option<JoinHandle<()>>,
    lock: Option<LockGuard>,
}

/// Discover bundled `costmodels/` directories when callers do not pass explicit paths.
///
/// Checks `WARMSTART_COSTMODELS_DIR`, walks up to 4 parent levels from `current_exe()`
/// (covering `target/debug/warmstart-daemon` -> repo root and packaged `resources/costmodels`),
/// and checks `<cwd>/costmodels`. Deduplicates via `warmstart_os::fspath::same_path`.
fn discover_bundled_cost_models_dirs() -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut push_unique = |candidate: PathBuf| {
        if candidate.is_dir()
            && !found
                .iter()
                .any(|existing| warmstart_os::fspath::same_path(existing, &candidate))
        {
            found.push(candidate);
        }
    };

    if let Some(env_dir) = std::env::var_os("WARMSTART_COSTMODELS_DIR") {
        let s = env_dir.to_string_lossy();
        if !s.trim().is_empty() {
            push_unique(PathBuf::from(env_dir));
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        let mut cursor = exe.parent();
        for _ in 0..4 {
            let Some(dir) = cursor else { break };
            push_unique(dir.join("costmodels"));
            push_unique(dir.join("resources").join("costmodels"));
            push_unique(dir.join("Resources").join("costmodels"));
            cursor = dir.parent();
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        push_unique(cwd.join("costmodels"));
    }

    found
}

/// Summary of orphaned sessions reconciled during daemon startup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OrphanSessionReport {
    pub abandoned: usize,
    pub killed: usize,
    pub unidentifiable: usize,
}

/// Mark sessions left open by a previous daemon run as `abandoned`.
///
/// Only terminates a live process when its adapter mints session IDs and the exact session ID is
/// verified in that process's command line (fails closed if unreadable).
pub fn reconcile_orphaned_sessions_on_startup(
    db: &Db,
    adapters: &AdapterRegistry,
    data_dir: &Path,
    now: i64,
) -> OrphanSessionReport {
    let mut report = OrphanSessionReport::default();
    let stale: Vec<(String, String, Option<i64>)> = db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, adapter_id, pid from sessions
                  where state not in ('closed', 'abandoned', 'failed')",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ));
            }
            Ok(out)
        })
        .unwrap_or_default();

    for (id, adapter_id, pid_opt) in stale {
        let mints_id = adapters
            .get(&adapter_id)
            .ok()
            .is_some_and(|a| a.info().capabilities.mints_session_id.value);
        if let Some(pid) = pid_opt
            .and_then(|p| u32::try_from(p).ok())
            .filter(|&p| p > 0)
        {
            if warmstart_os::is_pid_alive(pid) {
                if !mints_id {
                    report.unidentifiable += 1;
                } else if warmstart_os::process_owns_session(pid, &id) {
                    warmstart_os::kill_process_tree(pid);
                    report.killed += 1;
                }
            }
        }
        let _ = db.write(|tx| {
            tx.execute(
                "update sessions set state = 'abandoned', closed_at = coalesce(closed_at, ?) where id = ?",
                (now, &id),
            )?;
            Ok(())
        });
        crate::runtime::helpers::remove_mcp_config(data_dir, &id);
        report.abandoned += 1;
    }

    report
}

/// Release any open `resource_claims` left behind by a previous daemon run.
pub fn reconcile_claims_on_startup(db: &Db, now: i64) -> usize {
    db.write(|tx| {
        let count = tx.execute(
            "update resource_claims set released_at = ? where released_at is null",
            (now,),
        )?;
        Ok(count)
    })
    .unwrap_or(0)
}

/// Summary of tasks, runs, and queued follow-ups reconciled during daemon startup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReconcileTasksReport {
    pub recovered_tasks: usize,
    pub closed_runs: usize,
    pub woke_followups: usize,
}

/// Recover tasks and close open runs left behind by a previous daemon run.
pub fn reconcile_tasks_on_startup(db: &Db, now: i64) -> ReconcileTasksReport {
    let mut report = ReconcileTasksReport::default();

    let stuck: Vec<(String, String)> = db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, status from tasks
                  where deleted_at is null
                    and status in ('running', 'assigned', 'cancelling')",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get::<_, String>(0)?, r.get::<_, String>(1)?));
            }
            Ok(out)
        })
        .unwrap_or_default();

    for (task_id, status) in stuck {
        let closed = db
            .write(|tx| {
                let n = tx.execute(
                    "update runs
                        set ended_at = ?, outcome = coalesce(outcome, 'terminated'),
                            note = coalesce(note, ?)
                      where task_id = ? and ended_at is null",
                    (now, RESTART_REAP_NOTE, &task_id),
                )?;
                Ok(n)
            })
            .unwrap_or(0);
        report.closed_runs += closed;

        if status == "cancelling" {
            let why = "orchestratord restarted while this was cancelling; paused.";
            let _ = append_task_message(
                db,
                &task_id,
                "system",
                "Restarted while cancelling — paused",
                None,
                None,
                Some(why),
                now,
            );
            let _ = set_status(
                db,
                &task_id,
                TaskStatus::PausedUser,
                StatusExtra {
                    assignee: Some(None),
                    hold_reason: Some(Some(why.to_string())),
                    hold_until: Some(None),
                    ..Default::default()
                },
                now,
            );
        } else {
            let why =
                "orchestratord restarted while this was running; awaiting human input before resuming.";
            let _ = append_task_message(
                db,
                &task_id,
                "system",
                "Restarted while running — over to you",
                None,
                None,
                Some(why),
                now,
            );
            let _ = set_status(
                db,
                &task_id,
                TaskStatus::AwaitingHuman,
                StatusExtra {
                    assignee: Some(Some("human".to_string())),
                    hold_reason: Some(Some(why.to_string())),
                    hold_until: Some(None),
                    ..Default::default()
                },
                now,
            );
        }
        report.recovered_tasks += 1;
    }

    // Reap all remaining open runs across other tasks (including taskless runs).
    // Pending quality-review runs are left to `reconcile_reviews_on_startup` so they are
    // recorded as `terminated` with the grading note rather than inheriting the task's
    // `completed` status.
    let open_runs: Vec<(String, Option<String>)> = db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select r.id, t.status
                   from runs r
                   left join tasks t on t.id = r.task_id
                  where r.ended_at is null
                    and not exists (
                        select 1 from quality_reviews q
                         where q.run_id = r.id and q.status = 'pending'
                    )",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?));
            }
            Ok(out)
        })
        .unwrap_or_default();

    for (run_id, task_status) in open_runs {
        let outcome = match task_status.as_deref() {
            Some("completed") => "completed",
            Some("cancelled") => "cancelled",
            _ => "terminated",
        };
        let closed = db
            .write(|tx| {
                let n = tx.execute(
                    "update runs
                        set ended_at = ?, outcome = coalesce(outcome, ?),
                            note = coalesce(note, ?)
                      where id = ? and ended_at is null",
                    (now, outcome, RESTART_REAP_NOTE, &run_id),
                )?;
                Ok(n)
            })
            .unwrap_or(0);
        report.closed_runs += closed;
    }

    // Wake queued-landing or trunk-blocked awaiting-human tasks with undelivered human follow-ups.
    let followups: Vec<(String, String, Option<String>)> = db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, status, hold_reason from tasks
                  where deleted_at is null
                    and status in ('landing_queued', 'awaiting_human', 'waiting_workers', 'idle')
                    and exists (
                        select 1 from task_messages m
                         where m.task_id = tasks.id and m.delivered_at is null
                           and ((m.role = 'human' and (m.queued = 1
                                 or tasks.status in ('landing_queued', 'awaiting_human')))
                                or (m.role = 'system' and m.event in ('delegation.brief', 'delegation.settled')
                                    and tasks.status in ('waiting_workers', 'idle')))
                    )",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ));
            }
            Ok(out)
        })
        .unwrap_or_default();

    for (task_id, status, hold_reason) in followups {
        if status == "landing_queued" {
            let transitioned = set_status(
                db,
                &task_id,
                TaskStatus::Ready,
                StatusExtra {
                    hold_reason: Some(None),
                    hold_until: Some(None),
                    ..Default::default()
                },
                now,
            )
            .is_ok();
            if transitioned && admit(db, &task_id, now).is_ok() {
                report.woke_followups += 1;
            }
        } else if (matches!(status.as_str(), "waiting_workers" | "idle")
            || hold_reason
                .as_deref()
                .is_some_and(crate::rpc::tasks_ext::is_trunk_blocked_reason))
            && resume_task(db, &task_id, now).is_ok()
        {
            report.woke_followups += 1;
        }
    }

    // Reset any task epochs left in 'rolling_out' by a crashed/restarted daemon so pre-dispatch
    // can cleanly complete or re-evaluate rollover on the next turn.
    let _ = db.write(|tx| {
        tx.execute(
            "update task_epochs set status = 'active', rollout_requested_at = null where status = 'rolling_out'",
            (),
        )?;
        Ok(())
    });

    report
}

/// Requeue pending consults whose session vanished with the previous daemon run.
pub fn reconcile_consults_on_startup(db: &Db) -> usize {
    db.write(|tx| {
        let count = tx.execute(
            "update consults
                set session_id = null, worker_id = null, started_at = null
              where status = 'pending' and session_id is not null",
            (),
        )?;
        Ok(count)
    })
    .unwrap_or(0)
}

/// Settle pending quality reviews left behind by a previous daemon run.
pub fn reconcile_reviews_on_startup(db: &Db, now: i64) -> usize {
    let pending: Vec<(String, String, String)> = db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, task_id, run_id from quality_reviews where status = 'pending'",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ));
            }
            Ok(out)
        })
        .unwrap_or_default();

    let why = "orchestratord restarted while this was grading";
    let mut settled = 0usize;
    for (review_id, task_id, run_id) in pending {
        let changed = db
            .write(|tx| {
                let n = tx.execute(
                    "update quality_reviews
                        set status = 'failed', failure_reason = ?, composite = null,
                            completed_at = ?
                      where id = ? and status = 'pending'",
                    (why, now, &review_id),
                )?;
                if n > 0 {
                    tx.execute(
                        "update runs
                            set ended_at = coalesce(ended_at, ?),
                                outcome = coalesce(outcome, 'terminated'),
                                note = coalesce(note, ?)
                          where id = ? and ended_at is null",
                        (now, why, &run_id),
                    )?;
                }
                Ok(n > 0)
            })
            .unwrap_or(false);
        if changed {
            let _ = warmstart_workflow::review::recompute_task_quality(db, &task_id);
            settled += 1;
        }
    }
    settled
}

/// Start a daemon instance on `127.0.0.1:<config.port>`.
///
/// Creates `<dataDir>/logs/` without emitting a file log entry so embedded library callers
/// (and tests expecting an empty logs directory until explicit writes) stay quiet. The binary
/// entry point calls [`start_daemon_with_file_logging`].
pub async fn start_daemon(config: DaemonConfig) -> Result<RunningDaemon, DaemonError> {
    start_daemon_inner(config, false).await
}

/// Start a daemon instance and append startup diagnostics (`ready` and `scheduler started`)
/// to `<dataDir>/logs/orchestratord-YYYY-MM-DD.log` before publishing `orchestratord.json`.
pub async fn start_daemon_with_file_logging(
    config: DaemonConfig,
) -> Result<RunningDaemon, DaemonError> {
    start_daemon_inner(config, true).await
}

async fn start_daemon_inner(
    config: DaemonConfig,
    write_file_log: bool,
) -> Result<RunningDaemon, DaemonError> {
    let (root, is_override) = resolve_data_dir(config.data_dir.as_deref());
    let paths = DaemonPaths::new(root);
    let legacy_dirs = if is_override {
        Vec::new()
    } else {
        legacy_data_dirs()
    };

    if !is_override {
        let report = adopt_legacy_data_dir(&paths.root, &legacy_dirs);
        if let Some(from) = report.adopted_from {
            tracing::info!(
                "adopted legacy data dir {} -> {} ({} moved)",
                from.display(),
                paths.root.display(),
                report.moved_entries.len()
            );
        }
    }

    std::fs::create_dir_all(&paths.root)?;
    std::fs::create_dir_all(paths.logs())?;

    let lock = match acquire_lock(paths.lock()) {
        LockAttempt::Acquired(guard) => guard,
        LockAttempt::Contended { reason, .. } => {
            return Err(DaemonError::AlreadyRunning(reason));
        }
    };

    let pruned = prune_data_dir_artifacts(&paths);
    if pruned.total_removed() > 0 {
        let msg = format!(
            "pruned old data artifacts: {} backup(s), {} orphaned sidecar(s), {} log(s), {} installer(s)",
            pruned.backups_removed,
            pruned.backup_sidecars_removed,
            pruned.logs_removed,
            pruned.updates_removed
        );
        tracing::info!("{msg}");
        if write_file_log {
            let _ = append_daemon_log(&paths.logs(), "INFO", &msg);
        }
    }

    let started_at = now_ms();
    let db = Arc::new(Db::open(paths.db())?);
    if !legacy_dirs.is_empty() {
        let repointed = db.repoint_isolation_roots(&paths.root, &legacy_dirs)?;
        if repointed > 0 {
            tracing::info!("repointed {repointed} worker isolation root(s) after migration");
        }
    }
    let mut cost_dirs = vec![(paths.cost_models(), CostModelSource::User)];
    let bundled_dirs = if config.cost_models_dirs.is_empty() {
        discover_bundled_cost_models_dirs()
    } else {
        config.cost_models_dirs.clone()
    };
    for dir in bundled_dirs {
        cost_dirs.push((dir, CostModelSource::Bundled));
    }
    let cost_models = Arc::new(
        CostModelCatalog::load_from_dirs(cost_dirs)
            .map_err(|e| DaemonError::Message(e.to_string()))?,
    );
    let mut registry = AdapterRegistry::builtin();
    for problem in registry.load_external_dir(&paths.adapters()) {
        tracing::warn!("external adapter skipped: {problem}");
    }
    let adapters = Arc::new(registry);

    let orphans = reconcile_orphaned_sessions_on_startup(&db, &adapters, &paths.root, started_at);
    if orphans.abandoned > 0 {
        let msg = format!(
            "marked {} orphaned session(s) abandoned at startup{}{}",
            orphans.abandoned,
            if orphans.killed > 0 {
                format!(", stopped {} still-running agent process(es)", orphans.killed)
            } else {
                String::new()
            },
            if orphans.unidentifiable > 0 {
                format!(
                    ", left {} unidentifiable process(es) running",
                    orphans.unidentifiable
                )
            } else {
                String::new()
            }
        );
        tracing::warn!("{msg}");
        if write_file_log {
            let _ = append_daemon_log(&paths.logs(), "WARN", &msg);
        }
    }
    let released_claims = reconcile_claims_on_startup(&db, started_at);
    if released_claims > 0 {
        let msg = format!(
            "released {released_claims} resource claim(s) left behind by a previous run"
        );
        tracing::warn!("{msg}");
        if write_file_log {
            let _ = append_daemon_log(&paths.logs(), "WARN", &msg);
        }
    }
    let task_report = reconcile_tasks_on_startup(&db, started_at);
    if task_report.recovered_tasks > 0
        || task_report.closed_runs > 0
        || task_report.woke_followups > 0
    {
        let msg = format!(
            "reconciled startup task state: {} recovered task(s), {} closed run(s), {} woken follow-up(s)",
            task_report.recovered_tasks, task_report.closed_runs, task_report.woke_followups
        );
        tracing::warn!("{msg}");
        if write_file_log {
            let _ = append_daemon_log(&paths.logs(), "WARN", &msg);
        }
    }
    let requeued_consults = reconcile_consults_on_startup(&db);
    if requeued_consults > 0 {
        let msg = format!("requeued {requeued_consults} consult(s) interrupted by a restart");
        tracing::warn!("{msg}");
        if write_file_log {
            let _ = append_daemon_log(&paths.logs(), "WARN", &msg);
        }
    }
    let settled_reviews = reconcile_reviews_on_startup(&db, started_at);
    if settled_reviews > 0 {
        let msg = format!("settled {settled_reviews} quality review(s) interrupted by a restart");
        tracing::warn!("{msg}");
        if write_file_log {
            let _ = append_daemon_log(&paths.logs(), "WARN", &msg);
        }
    }
    if let Ok((relinked, voided)) =
        warmstart_workflow::questions::sweep_settled_task_questions(&db, started_at)
    {
        if relinked > 0 || voided > 0 {
            let msg = format!(
                "swept questions on startup: {relinked} relinked to run/task, {voided} voided"
            );
            tracing::info!("{msg}");
            if write_file_log {
                let _ = append_daemon_log(&paths.logs(), "INFO", &msg);
            }
        }
    }

    let timings = Arc::new(TimingMetrics::default());
    let (events_tx, _) = broadcast::channel(EVENTS_CHANNEL_CAPACITY);
    let (shutdown_tx, _) = watch::channel(false);

    let token = config
        .token
        .unwrap_or_else(|| format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()));

    let agent_tokens = Arc::new(AgentTokenStore::with_daemon_token(token.clone()));
    let sessions = Arc::new(SessionRegistry::new(agent_tokens, Some(Arc::clone(&db))));

    let rpc_state = Arc::new(RpcState::new(
        Arc::clone(&db),
        cost_models,
        adapters,
        Arc::clone(&sessions),
        timings,
        events_tx,
        config.version.clone(),
        started_at,
        shutdown_tx.clone(),
        paths.root.clone(),
    ));

    let agent_auth: Arc<dyn AgentAuthHandler> = config
        .agent_auth
        .unwrap_or_else(|| Arc::new(RunnerAgentAuth::new(Arc::clone(&sessions), Arc::clone(&db))));

    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), config.port);
    let server = DaemonServer::bind(
        bind_addr,
        Arc::<str>::from(token.as_str()),
        rpc_state.as_ref().clone(),
        Some(agent_auth),
        shutdown_tx.clone(),
    )
    .await?;

    rpc_state.set_agent_url(format!("http://127.0.0.1:{}/agent", server.port));

    let endpoint = DaemonEndpoint {
        pid: std::process::id(),
        port: server.port,
        token: token.clone(),
        version: config.version.clone(),
        started_at,
    };
    if rpc_state.remote_state.start(&rpc_state).await.is_err() {
        tracing::warn!("could not start the configured remote HTTP listener");
    }

    // Bridge RunnerEvent broadcasts onto the daemon WebSocket `/events` hub.
    let mut runner_rx = sessions.subscribe();
    let mut bridge_shutdown = shutdown_tx.subscribe();
    let bridge_state = rpc_state.clone();
    let bridge_logs_dir = paths.logs();
    let event_bridge = tokio::spawn(async move {
        let turns = Arc::new(std::sync::Mutex::new(
            crate::runtime::turn_handler::TurnTracker::default(),
        ));
        loop {
            tokio::select! {
                ev = runner_rx.recv() => {
                    match ev {
                        Ok(event) => {
                            let is_heavy = match &event {
                                warmstart_runner::RunnerEvent::SessionChanged { .. }
                                | warmstart_runner::RunnerEvent::SessionExit { .. } => true,
                                warmstart_runner::RunnerEvent::SessionStream { event: payload, .. } => {
                                    matches!(
                                        payload
                                            .get("kind")
                                            .or_else(|| payload.get("type"))
                                            .and_then(serde_json::Value::as_str),
                                        Some("result" | "compact")
                                    )
                                }
                                _ => false,
                            };

                            let outcome = if is_heavy {
                                let state = bridge_state.clone();
                                let ev_owned = event;
                                let turns_ref = Arc::clone(&turns);
                                match tokio::task::spawn_blocking(move || {
                                    let mut guard = turns_ref
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    process_runner_event(&state, &mut guard, &ev_owned)
                                })
                                .await
                                {
                                    Ok(outcome) => outcome,
                                    Err(err) => {
                                        let detail = if err.is_panic() {
                                            let payload = err.into_panic();
                                            if let Some(s) = payload.downcast_ref::<&str>() {
                                                format!("panic: {s}")
                                            } else if let Some(s) = payload.downcast_ref::<String>() {
                                                format!("panic: {s}")
                                            } else {
                                                "panic: <non-string payload>".to_string()
                                            }
                                        } else {
                                            err.to_string()
                                        };
                                        let msg = format!("event bridge worker panicked ({detail})");
                                        tracing::error!("{msg}");
                                        let _ = append_daemon_log(&bridge_logs_dir, "ERROR", &msg);
                                        crate::runtime::turn_handler::TurnOutcome::Ignored
                                    }
                                }
                            } else {
                                let mut guard = turns.lock().unwrap_or_else(|e| e.into_inner());
                                process_runner_event(&bridge_state, &mut guard, &event)
                            };

                            if let crate::runtime::turn_handler::TurnOutcome::NeedsAutoLand { task_id } = outcome {
                                crate::runtime::auto_land::spawn_land_completed_task(
                                    &bridge_state,
                                    &bridge_state.runtime_tracker,
                                    &bridge_state.check_cache,
                                    task_id,
                                    crate::scheduler_loop::DEFAULT_CHECK_TIMEOUT_MS,
                                    crate::performance::now_ms(),
                                );
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            let msg = format!(
                                "runner event bridge lagged by {skipped} event(s); runtime watchdog will reconcile any missed exit"
                            );
                            tracing::warn!("{msg}");
                            let _ = append_daemon_log(&bridge_logs_dir, "WARN", &msg);
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                changed = bridge_shutdown.changed() => {
                    if changed.is_err() || *bridge_shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });

    // Zero-token background scheduler loop.
    let scheduler = SchedulerLoop::spawn(
        rpc_state.as_ref().clone(),
        Duration::from_millis(DEFAULT_SCHEDULER_INTERVAL_MS),
        shutdown_tx.subscribe(),
    );

    // Controller judgment loop (30s cadence, 1 in flight, 20/hr cap, zero tools).
    let controller = crate::runtime::controller::ControllerLoop::spawn(
        rpc_state.as_ref().clone(),
        Duration::from_millis(crate::runtime::controller::CONTROLLER_LOOP_MS),
        shutdown_tx.subscribe(),
    );

    // Non-blocking startup identity/model-discovery refresh for live `agy` workers so the
    // picker reflects `agy models` immediately on boot without delaying daemon readiness.
    {
        let boot_state = rpc_state.as_ref().clone();
        std::thread::spawn(move || {
            let worker_ids: Vec<String> = boot_state
                .db
                .read(|conn| {
                    let mut stmt = conn.prepare(
                        "select id from workers where retired_at is null and adapter_id = 'antigravity-cli'",
                    )?;
                    let mut rows = stmt.query([])?;
                    let mut out = Vec::new();
                    while let Some(r) = rows.next()? {
                        out.push(r.get::<_, String>(0)?);
                    }
                    Ok(out)
                })
                .unwrap_or_default();
            for wid in worker_ids {
                let _ = crate::rpc::workers::refresh_worker_identity(&boot_state, &wid);
            }
        });
    }

    let logs_dir = paths.logs();
    let ready_msg = format!(
        "orchestratord {} ready on 127.0.0.1:{} (pid {}, data {})",
        config.version,
        endpoint.port,
        std::process::id(),
        paths.root.display()
    );
    tracing::info!("{ready_msg}");
    let scheduler_msg = format!(
        "scheduler started (tick {}s, zero tokens)",
        DEFAULT_SCHEDULER_INTERVAL_MS / 1_000
    );
    tracing::info!("{scheduler_msg}");
    if write_file_log {
        // Written before publishing `orchestratord.json` so any caller observing the endpoint
        // immediately sees both startup lines on disk with zero race.
        let _ = append_daemon_log(&logs_dir, "INFO", &ready_msg);
        let _ = append_daemon_log(&logs_dir, "INFO", &scheduler_msg);
    }

    if let Err(err) = publish_endpoint(&paths.endpoint(), &endpoint) {
        let _ = shutdown_tx.send(true);
        scheduler.stop().await;
        controller.stop().await;
        let _ = event_bridge.await;
        server.shutdown().await;
        rpc_state.remote_state.shutdown().await;
        drop(lock);
        return Err(err);
    }

    Ok(RunningDaemon {
        paths,
        addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), endpoint.port),
        port: endpoint.port,
        token,
        version: config.version,
        started_at,
        db,
        rpc_state,
        server,
        scheduler: Some(scheduler),
        controller: Some(controller),
        event_bridge: Some(event_bridge),
        lock: Some(lock),
    })
}

impl RunningDaemon {
    /// Request graceful shutdown and clean up background loops, live sessions, endpoint, and lockfile.
    pub async fn shutdown(self) {
        let Self {
            paths,
            token,
            rpc_state,
            server,
            scheduler,
            controller,
            event_bridge,
            lock,
            ..
        } = self;
        server.shutdown().await;
        finish_teardown(
            paths,
            token,
            &rpc_state,
            scheduler,
            controller,
            event_bridge,
            lock,
        )
        .await;
    }

    /// Wait until shutdown is triggered (e.g. via `daemon.stop`), then clean up.
    pub async fn wait_for_shutdown(self) {
        let Self {
            paths,
            token,
            rpc_state,
            server,
            scheduler,
            controller,
            event_bridge,
            lock,
            ..
        } = self;
        server.wait_for_shutdown().await;
        finish_teardown(
            paths,
            token,
            &rpc_state,
            scheduler,
            controller,
            event_bridge,
            lock,
        )
        .await;
    }
}

async fn finish_teardown(
    paths: DaemonPaths,
    token: String,
    rpc_state: &RpcState,
    scheduler: Option<SchedulerLoop>,
    controller: Option<crate::runtime::controller::ControllerLoop>,
    event_bridge: Option<JoinHandle<()>>,
    lock: Option<LockGuard>,
) {
    if let Some(sched) = scheduler {
        sched.stop().await;
    }
    if let Some(ctrl) = controller {
        ctrl.stop().await;
    }
    rpc_state.remote_state.shutdown().await;
    let live_ids: Vec<String> = rpc_state
        .sessions
        .list_live()
        .into_iter()
        .map(|s| s.session_id)
        .collect();
    if !live_ids.is_empty() {
        let mut join_set = tokio::task::JoinSet::new();
        for sid in &live_ids {
            let sessions = Arc::clone(&rpc_state.sessions);
            let sid_owned = sid.clone();
            join_set.spawn(async move {
                let _ = sessions.close_and_wait(&sid_owned, Duration::from_secs(3)).await;
            });
        }
        while join_set.join_next().await.is_some() {}
        let closed_at = now_ms();
        let _ = rpc_state.db.write(|tx| {
            let mut stmt = tx.prepare(
                "update sessions set state = 'closed', closed_at = coalesce(closed_at, ?)
                  where id = ? and state not in ('closed', 'abandoned', 'failed')",
            )?;
            for sid in &live_ids {
                let _ = stmt.execute((closed_at, sid));
            }
            Ok(())
        });
    }
    if let Some(bridge) = event_bridge {
        let _ = bridge.await;
    }
    let endpoint_path = paths.endpoint();
    let pid = std::process::id();
    let _ = clear_endpoint_if_owned(&endpoint_path, pid, &token);
    drop(lock);
}

fn capture_quota_after_exit(state: &RpcState, session_id: &str) {
    struct ExitRunRow {
        id: String,
        task_id: Option<String>,
        worker_id: String,
        started_at: i64,
        quota_after_json: Option<String>,
        metered_tokens: i64,
    }
    let row: Option<ExitRunRow> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, task_id, worker_id, started_at, quota_after_json,
                        coalesce(input_tokens, 0) + coalesce(output_tokens, 0)
                        + coalesce(cache_read_tokens, 0) + coalesce(cache_write_tokens, 0)
                   from runs
                  where session_id = ? and kind = 'work'
                  order by started_at desc
                  limit 1",
            )?;
            let mut rows = stmt.query((session_id,))?;
            match rows.next()? {
                Some(r) => Ok(Some(ExitRunRow {
                    id: r.get(0)?,
                    task_id: r.get(1)?,
                    worker_id: r.get(2)?,
                    started_at: r.get(3)?,
                    quota_after_json: r.get(4)?,
                    metered_tokens: r.get(5)?,
                })),
                None => Ok(None),
            }
        })
        .ok()
        .flatten();
    let Some(ExitRunRow {
        id: run_id,
        task_id,
        worker_id,
        started_at,
        quota_after_json: None,
        metered_tokens,
    }) = row
    else {
        return;
    };
    if metered_tokens <= 0 {
        return;
    }
    let Ok(Some(worker)) = state.db.get_worker(&worker_id) else {
        return;
    };
    let Ok(adapter) = state.adapters.get(&worker.adapter_id) else {
        return;
    };
    let caps = &adapter.info().capabilities;
    if caps.quota_probe.value == warmstart_adapters::capabilities::QuotaProbe::None {
        return;
    }

    let now = now_ms();
    let _ = crate::runtime::quota_poller::probe_worker_live_with_gap(
        state,
        &state.quota_poller,
        &worker_id,
        crate::runtime::quota_poller::MIN_FORCED_GAP_MS,
        false,
        now,
    );
    if let Some(q) = crate::pricing::snapshot_to_run_quota_json(state, &worker_id, now) {
        let sampled_at = q
            .get("sampledAt")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        if sampled_at >= started_at {
            crate::pricing::set_run_quota(state, &run_id, "after", Some(&q));
            if let Some(tid) = task_id {
                if let Ok(Some(task)) = state.db.get_task(&tid) {
                    let payload = crate::rpc::tasks::task_to_json(state, &task);
                    state.broadcast(&serde_json::json!({
                        "type": "task.changed",
                        "task": payload,
                    }));
                }
            }
        }
    }
}

fn process_runner_event(
    state: &RpcState,
    turns: &mut crate::runtime::turn_handler::TurnTracker,
    event: &warmstart_runner::RunnerEvent,
) -> crate::runtime::turn_handler::TurnOutcome {
    match event {
        warmstart_runner::RunnerEvent::SessionChanged {
            session_id,
            worker_id,
            state: session_state,
            pid,
        } => {
            let session = crate::rpc::sessions::session_json_by_id(state, session_id);
            let mut payload = serde_json::json!({
                "type": "session.changed",
                "sessionId": session_id,
                "workerId": worker_id,
                "state": session_state,
                "pid": pid,
            });
            if let Some(sess) = session {
                payload["session"] = sess;
            }
            state.broadcast(&payload);
        }
        // Internal raw adapter stream event; never broadcast on the wire `session.stream` channel.
        warmstart_runner::RunnerEvent::SessionStream { .. } => {}
        warmstart_runner::RunnerEvent::SessionStreamLine { session_id, line } => {
            state.broadcast(&serde_json::json!({
                "type": "session.stream",
                "sessionId": session_id,
                "line": line,
            }));
        }
        other => {
            if let Ok(value) = serde_json::to_value(other) {
                state.broadcast(&value);
            }
        }
    }

    // Ensure transcript-metered and adapter-log context_tokens & compactions are up to date
    // before turn-end epoch threshold evaluation runs on StreamEvent::Result or SessionExit.
    if let warmstart_runner::RunnerEvent::SessionStream {
        session_id,
        event: payload,
    } = event
    {
        if payload
            .get("kind")
            .or_else(|| payload.get("type"))
            .and_then(serde_json::Value::as_str)
            == Some("result")
        {
            let _ = crate::runtime::transcript_tailer::poll_session(
                state,
                &state.transcript_tailer,
                session_id,
                crate::performance::now_ms(),
            );
            let _ = crate::runtime::transcript_tailer::refresh_session_context_from_adapter(
                state, session_id,
            );
        }
    }

    let exit_session_id = match event {
        warmstart_runner::RunnerEvent::SessionExit { session_id, .. } => {
            let _ = crate::runtime::transcript_tailer::poll_session(
                state,
                &state.transcript_tailer,
                session_id,
                crate::performance::now_ms(),
            );
            let _ = crate::runtime::transcript_tailer::refresh_session_context_from_adapter(
                state, session_id,
            );
            Some(session_id.clone())
        }
        _ => None,
    };

    let outcome = crate::runtime::turn_handler::handle_runner_event(
        state,
        &state.runtime_tracker,
        turns,
        event,
        crate::performance::now_ms(),
    );

    if let Some(sid) = exit_session_id {
        state.transcript_tailer.forget_session(&sid);
        crate::runtime::helpers::remove_mcp_config(&state.data_dir, &sid);
        // Non-blocking closing quota capture for the finished work run.
        let q_state = state.clone();
        tokio::task::spawn_blocking(move || {
            capture_quota_after_exit(&q_state, &sid);
        });
    }

    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_from_days_matches_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(20_813), (2026, 12, 26));
    }

    #[test]
    fn utc_date_and_iso_formats_epoch_and_millis() {
        let t = UNIX_EPOCH + Duration::from_millis(123);
        assert_eq!(
            utc_date_and_iso(t),
            (
                "1970-01-01".to_string(),
                "1970-01-01T00:00:00.123Z".to_string()
            )
        );

        let t2 = UNIX_EPOCH + Duration::from_secs(20_813 * 86_400 + 3_723) + Duration::from_millis(45);
        assert_eq!(
            utc_date_and_iso(t2),
            (
                "2026-12-26".to_string(),
                "2026-12-26T01:02:03.045Z".to_string()
            )
        );
    }

    #[test]
    fn prune_data_dir_artifacts_enforces_retention_and_preserves_parts() {
        let dir = std::env::temp_dir().join(format!(
            "warmstart_prune_test_{}",
            Uuid::new_v4().simple()
        ));
        let paths = DaemonPaths::new(&dir);
        std::fs::create_dir_all(paths.backups()).unwrap();
        std::fs::create_dir_all(paths.logs()).unwrap();
        let updates = dir.join("updates");
        std::fs::create_dir_all(&updates).unwrap();

        // 10 daily backups + 1 orphaned sidecar pair + 1 matching sidecar.
        for day in 1..=10 {
            std::fs::write(paths.backups().join(format!("warmstart-2026-12-{day:02}.db")), b"b").unwrap();
        }
        std::fs::write(paths.backups().join("warmstart-2026-09-18.db-wal"), b"w").unwrap();
        std::fs::write(paths.backups().join("warmstart-2026-09-18.db-shm"), b"s").unwrap();
        std::fs::write(paths.backups().join("warmstart-2026-12-10.db-wal"), b"w").unwrap();
        std::fs::write(paths.backups().join("custom-keep.db"), b"k").unwrap();

        // 17 daily logs.
        for day in 1..=17 {
            std::fs::write(paths.logs().join(format!("orchestratord-2026-12-{day:02}.log")), b"l").unwrap();
        }

        // 4 finalized installers + 1 in-progress .part file.
        for (i, ver) in ["0.1.0", "0.3.6", "0.3.13", "0.3.15"].iter().enumerate() {
            std::fs::write(updates.join(format!("warmstart-{ver}-win-x64.exe")), b"x").unwrap();
            // Sleep slightly or rely on deterministic tie-breaker by name descending.
            let _ = i;
        }
        std::fs::write(updates.join("warmstart-0.3.19-win-x64.exe.part"), b"p").unwrap();

        let report = prune_data_dir_artifacts(&paths);
        assert_eq!(report.backups_removed, 3);
        assert_eq!(report.backup_sidecars_removed, 2);
        assert_eq!(report.logs_removed, 3);
        assert_eq!(report.updates_removed, 2);

        assert!(paths.backups().join("custom-keep.db").exists());
        assert!(paths.backups().join("warmstart-2026-12-10.db").exists());
        assert!(paths.backups().join("warmstart-2026-12-10.db-wal").exists());
        assert!(!paths.backups().join("warmstart-2026-12-01.db").exists());
        assert!(!paths.backups().join("warmstart-2026-09-18.db-wal").exists());
        assert!(!paths.backups().join("warmstart-2026-09-18.db-shm").exists());
        assert!(paths.logs().join("orchestratord-2026-12-17.log").exists());
        assert!(!paths.logs().join("orchestratord-2026-12-01.log").exists());
        assert!(updates.join("warmstart-0.3.19-win-x64.exe.part").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
