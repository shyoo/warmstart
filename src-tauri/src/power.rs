//! One-shot OS power action controller, countdown timer, and command spec builder.
//!
//! Mirrors `src/main/poweraction.ts`:
//! - Never invokes a shell; builds explicit executable + argv specs.
//! - Uses `powrprof.dll` `SetSuspendState` on Windows sleep/hibernate because `shutdown /h`
//!   exits 0 with `"(126)"` when hibernation is disabled (t1186).
//! - Treats trailing `(<digits>)` output as a failure even when exit code is 0.
//! - Dispatches through `PowerExecutor` so tests never trigger real OS shutdown/sleep/hibernate.

use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::sync::watch;

use crate::{PowerAction, PowerActionState};

/// Default cancel grace window before executing an armed power action.
pub const POWER_GRACE_MS: u64 = 60_000;

/// Default poll interval while waiting for active work to drain.
pub const POWER_POLL_INTERVAL_MS: u64 = 5_000;

const MAX_CAPTURE_BYTES: usize = 4_000;

const POWRPROF: &str = "Add-Type -TypeDefinition 'using System.Runtime.InteropServices; public class Power { [DllImport(\"powrprof.dll\", SetLastError=true)] public static extern bool SetSuspendState(bool hibernate, bool forceCritical, bool disableWakeEvent); [DllImport(\"powrprof.dll\")] public static extern bool IsPwrHibernateAllowed(); [DllImport(\"powrprof.dll\")] public static extern bool IsPwrSuspendAllowed(); }'";

const ACTIVE_TASK_STATUSES: [&str; 7] = [
    "ready",
    "blocked",
    "scheduled",
    "assigned",
    "running",
    "landing_queued",
    "cancelling",
];

const ACTIVE_SESSION_PURPOSES: [&str; 3] = ["work", "consult", "review"];
const ENDED_SESSION_STATES: [&str; 3] = ["closed", "abandoned", "failed"];

pub fn available_power_actions(platform: &str) -> Vec<PowerAction> {
    match platform {
        "win32" | "linux" => vec![
            PowerAction::Shutdown,
            PowerAction::Sleep,
            PowerAction::Hibernate,
        ],
        "darwin" => vec![PowerAction::Shutdown, PowerAction::Sleep],
        _ => Vec::new(),
    }
}

pub fn power_label(action: PowerAction) -> &'static str {
    match action {
        PowerAction::Shutdown => "Shut down",
        PowerAction::Sleep => "Sleep",
        PowerAction::Hibernate => "Hibernate",
    }
}

/// Match `hasActiveWork` in `src/main/poweraction.ts`.
pub fn has_active_work(tasks: &[Value], sessions: &[Value]) -> bool {
    let active_task = tasks.iter().any(|task| {
        let deleted = task.get("deletedAt").is_some_and(|v| !v.is_null());
        if deleted {
            return false;
        }
        let landing = task.get("landing").and_then(Value::as_bool).unwrap_or(false);
        if landing {
            return true;
        }
        task.get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| ACTIVE_TASK_STATUSES.contains(&s))
    });
    if active_task {
        return true;
    }
    sessions.iter().any(|session| {
        let purpose = session.get("purpose").and_then(Value::as_str).unwrap_or("");
        if !ACTIVE_SESSION_PURPOSES.contains(&purpose) {
            return false;
        }
        let state = session.get("state").and_then(Value::as_str).unwrap_or("");
        if ENDED_SESSION_STATES.contains(&state) {
            return false;
        }
        let idle = session.get("idle").and_then(Value::as_bool).unwrap_or(false);
        !(purpose == "work" && (state == "idle" || idle))
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PowerCommandSpec {
    pub file: String,
    pub args: Vec<String>,
}

/// Build explicit platform executable + args without invoking a shell.
pub fn power_command(platform: &str, action: PowerAction) -> Option<PowerCommandSpec> {
    if !available_power_actions(platform).contains(&action) {
        return None;
    }
    match platform {
        "win32" => {
            if action == PowerAction::Shutdown {
                // /t 0 does not imply /f: without it Windows refuses a locked machine (1271).
                return Some(PowerCommandSpec {
                    file: "shutdown.exe".to_string(),
                    args: vec!["/s", "/f", "/t", "0"]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                });
            }
            let hibernate = action == PowerAction::Hibernate;
            let allowed = if hibernate {
                "IsPwrHibernateAllowed"
            } else {
                "IsPwrSuspendAllowed"
            };
            let refused = if hibernate {
                "Hibernation is not enabled on this computer"
            } else {
                "Sleep is not available on this computer"
            };
            let script = format!(
                "{POWRPROF}; if (-not [Power]::{}()) {{ [Console]::Error.WriteLine('{}'); exit 1 }}; if (-not [Power]::SetSuspendState(${},$false,$false)) {{ [Console]::Error.WriteLine(\"SetSuspendState failed with Windows error $([Runtime.InteropServices.Marshal]::GetLastWin32Error())\"); exit 1 }}",
                allowed, refused, hibernate
            );
            Some(PowerCommandSpec {
                file: "powershell.exe".to_string(),
                args: vec![
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-Command".to_string(),
                    script,
                ],
            })
        }
        "darwin" => match action {
            PowerAction::Sleep => Some(PowerCommandSpec {
                file: "pmset".to_string(),
                args: vec!["sleepnow".to_string()],
            }),
            PowerAction::Shutdown => Some(PowerCommandSpec {
                file: "osascript".to_string(),
                args: vec![
                    "-e".to_string(),
                    "tell application \"System Events\" to shut down".to_string(),
                ],
            }),
            PowerAction::Hibernate => None,
        },
        _ => {
            let verb = match action {
                PowerAction::Shutdown => "poweroff",
                PowerAction::Sleep => "suspend",
                PowerAction::Hibernate => "hibernate",
            };
            Some(PowerCommandSpec {
                file: "systemctl".to_string(),
                args: vec![verb.to_string()],
            })
        }
    }
}

/// Parse Windows powrprof capability output: `"sleep=True hibernate=False"`.
pub fn parse_power_probe(text: &str) -> Option<Vec<PowerAction>> {
    let sleep = parse_probe_bool(text, "sleep=")?;
    let hibernate = parse_probe_bool(text, "hibernate=")?;
    let mut actions = vec![PowerAction::Shutdown];
    if sleep {
        actions.push(PowerAction::Sleep);
    }
    if hibernate {
        actions.push(PowerAction::Hibernate);
    }
    Some(actions)
}

fn parse_probe_bool(text: &str, prefix: &str) -> Option<bool> {
    let idx = text.find(prefix)?;
    let rest = &text[idx + prefix.len()..];
    if rest.starts_with("True") {
        Some(true)
    } else if rest.starts_with("False") {
        Some(false)
    } else {
        None
    }
}

fn ends_with_windows_error_code(text: &str) -> bool {
    let trimmed = text.trim_end();
    let Some(without_paren) = trimmed.strip_suffix(')') else {
        return false;
    };
    let Some(open) = without_paren.rfind('(') else {
        return false;
    };
    let digits = &without_paren[open + 1..];
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Format an OS power command failure, treating trailing `(<digits>)` as failure even on exit 0.
pub fn power_failure(
    action: PowerAction,
    file: &str,
    code: Option<i32>,
    text: &str,
) -> Option<String> {
    if code == Some(0) && !ends_with_windows_error_code(text) {
        return None;
    }
    let said = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let detail = if !said.is_empty() {
        said
    } else {
        match code {
            Some(c) => format!("{file} exited with code {c}"),
            None => format!("{file} exited with code null"),
        }
    };
    Some(format!("{} failed: {detail}", power_label(action)))
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait PowerExecutor: Send + Sync {
    fn execute(&self, action: PowerAction) -> BoxFuture<'_, Result<(), String>>;
}

/// Production OS power command executor (never invoked in unit tests).
pub struct OsPowerExecutor {
    platform: String,
}

impl OsPowerExecutor {
    pub fn new(platform: impl Into<String>) -> Self {
        Self {
            platform: platform.into(),
        }
    }
}

impl PowerExecutor for OsPowerExecutor {
    fn execute(&self, action: PowerAction) -> BoxFuture<'_, Result<(), String>> {
        let platform = self.platform.clone();
        Box::pin(async move {
            let spec = power_command(&platform, action)
                .ok_or_else(|| format!("{action:?} is unavailable on this computer"))?;
            let mut cmd = tokio::process::Command::new(&spec.file);
            cmd.args(&spec.args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(windows)]
            {
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }

            let mut child = cmd
                .spawn()
                .map_err(|e| format!("failed to run {}: {e}", spec.file))?;

            let mut out_buf = Vec::new();
            let mut err_buf = Vec::new();
            if let Some(stdout) = child.stdout.take() {
                let mut take = stdout.take(MAX_CAPTURE_BYTES as u64);
                let _ = take.read_to_end(&mut out_buf).await;
            }
            if let Some(stderr) = child.stderr.take() {
                let mut take = stderr.take(MAX_CAPTURE_BYTES as u64);
                let _ = take.read_to_end(&mut err_buf).await;
            }
            let status = child
                .wait()
                .await
                .map_err(|e| format!("failed waiting for {}: {e}", spec.file))?;

            let mut combined = String::from_utf8_lossy(&out_buf).into_owned();
            combined.push_str(&String::from_utf8_lossy(&err_buf));
            let trimmed = combined.trim();
            if let Some(msg) = power_failure(action, &spec.file, status.code(), trimmed) {
                return Err(msg);
            }
            Ok(())
        })
    }
}

struct PowerInner {
    platform: String,
    probed: Option<Vec<PowerAction>>,
    action: Option<PowerAction>,
    due_at: Option<u64>,
    error: Option<String>,
    generation: u64,
    checking: bool,
    cancel_tx: Option<watch::Sender<bool>>,
    grace_ms: u64,
    poll_interval_ms: u64,
}

impl PowerInner {
    fn available(&self) -> Vec<PowerAction> {
        self.probed
            .clone()
            .unwrap_or_else(|| available_power_actions(&self.platform))
    }

    fn snapshot(&self) -> PowerActionState {
        PowerActionState {
            available: self.available(),
            action: self.action,
            due_at: self.due_at,
            error: self.error.clone(),
        }
    }
}

type ChangeCallback = Arc<dyn Fn(PowerActionState) + Send + Sync>;

pub struct PowerActionController {
    inner: Arc<Mutex<PowerInner>>,
    executor: Arc<dyn PowerExecutor>,
    on_change: Mutex<ChangeCallback>,
}

impl std::fmt::Debug for PowerActionController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let snapshot = self.state();
        f.debug_struct("PowerActionController")
            .field("state", &snapshot)
            .finish()
    }
}

impl PowerActionController {
    pub fn new(
        platform: impl Into<String>,
        executor: Arc<dyn PowerExecutor>,
        on_change: ChangeCallback,
    ) -> Self {
        Self::with_timings(
            platform,
            executor,
            on_change,
            POWER_GRACE_MS,
            POWER_POLL_INTERVAL_MS,
        )
    }

    pub fn with_timings(
        platform: impl Into<String>,
        executor: Arc<dyn PowerExecutor>,
        on_change: ChangeCallback,
        grace_ms: u64,
        poll_interval_ms: u64,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(PowerInner {
                platform: platform.into(),
                probed: None,
                action: None,
                due_at: None,
                error: None,
                generation: 0,
                checking: false,
                cancel_tx: None,
                grace_ms,
                poll_interval_ms,
            })),
            executor,
            on_change: Mutex::new(on_change),
        }
    }

    /// Replace the state-change emitter callback (e.g. once Tauri `AppHandle` is ready in `.setup`).
    pub fn set_on_change(&self, callback: ChangeCallback) {
        let mut cb = self.on_change.lock().expect("power on_change mutex poisoned");
        *cb = callback;
    }

    fn emit(&self, state: PowerActionState) {
        let cb = self
            .on_change
            .lock()
            .expect("power on_change mutex poisoned")
            .clone();
        cb(state);
    }

    pub fn state(&self) -> PowerActionState {
        self.inner
            .lock()
            .expect("power state mutex poisoned")
            .snapshot()
    }

    /// Intersect available actions with what the host probe reported; never widens.
    pub fn restrict(&self, actions: &[PowerAction]) {
        let snapshot = {
            let mut s = self.inner.lock().expect("power state mutex poisoned");
            let base = available_power_actions(&s.platform);
            s.probed = Some(base.into_iter().filter(|a| actions.contains(a)).collect());
            s.snapshot()
        };
        self.emit(snapshot);
    }

    /// Arm an immediate countdown timer (no work-polling required).
    /// When running inside a Tokio runtime, spawns a cancellable sleep that invokes `executor`.
    pub fn arm_countdown(self: &Arc<Self>, action: PowerAction) -> Result<PowerActionState, String> {
        let (generation, grace_ms, mut cancel_rx, snapshot) = {
            let mut s = self.inner.lock().expect("power state mutex poisoned");
            if !s.available().contains(&action) {
                return Err("That power action is unavailable on this computer.".to_string());
            }
            if let Some(prev) = s.cancel_tx.take() {
                let _ = prev.send(true);
            }
            s.generation += 1;
            let gen = s.generation;
            let (tx, rx) = watch::channel(false);
            s.cancel_tx = Some(tx);
            s.action = Some(action);
            s.due_at = Some(unix_now_ms() + s.grace_ms);
            s.error = None;
            (gen, s.grace_ms, rx, s.snapshot())
        };
        self.emit(snapshot.clone());

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let controller = Arc::clone(self);
            handle.spawn(async move {
                tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => return,
                    _ = tokio::time::sleep(Duration::from_millis(grace_ms)) => {}
                }
                let should_run = {
                    let mut s = controller.inner.lock().expect("power state mutex poisoned");
                    if s.generation != generation || s.action != Some(action) {
                        None
                    } else {
                        s.generation += 1;
                        s.cancel_tx = None;
                        s.action = None;
                        s.due_at = None;
                        s.error = None;
                        Some(s.snapshot())
                    }
                };
                let Some(cleared) = should_run else {
                    return;
                };
                controller.emit(cleared);
                if let Err(err) = controller.executor.execute(action).await {
                    let err_snap = {
                        let mut s = controller.inner.lock().expect("power state mutex poisoned");
                        s.error = Some(err);
                        s.snapshot()
                    };
                    controller.emit(err_snap);
                }
            });
        }

        Ok(snapshot)
    }

    /// Arm a work-aware power action matching `PowerActionController.arm` in `src/main/poweraction.ts`.
    pub async fn arm_when_idle<F, Fut>(
        self: &Arc<Self>,
        action: PowerAction,
        active_work: F,
    ) -> Result<PowerActionState, String>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<bool, String>> + Send + 'static,
    {
        let generation = {
            let mut s = self.inner.lock().expect("power state mutex poisoned");
            if !s.available().contains(&action) {
                return Err("That power action is unavailable on this computer.".to_string());
            }
            if let Some(prev) = s.cancel_tx.take() {
                let _ = prev.send(true);
            }
            s.generation += 1;
            s.generation
        };

        // A failed read must never be interpreted as an empty queue.
        let has_work = active_work().await?;
        if !has_work {
            return Err("No running or queued work to wait for".to_string());
        }

        let (mut cancel_rx, poll_ms, snapshot) = {
            let mut s = self.inner.lock().expect("power state mutex poisoned");
            if s.generation != generation {
                return Ok(s.snapshot());
            }
            let (tx, rx) = watch::channel(false);
            s.cancel_tx = Some(tx);
            s.action = Some(action);
            s.due_at = None;
            s.error = None;
            (rx, s.poll_interval_ms, s.snapshot())
        };
        self.emit(snapshot.clone());

        let controller = Arc::clone(self);
        let active_work = Arc::new(active_work);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(poll_ms)) => {}
                }
                let still_armed = {
                    let s = controller.inner.lock().expect("power state mutex poisoned");
                    s.generation == generation && s.action.is_some()
                };
                if !still_armed {
                    break;
                }
                let aw = Arc::clone(&active_work);
                controller
                    .check_once(move || aw(), unix_now_ms)
                    .await;
            }
        });

        Ok(snapshot)
    }

    /// Perform one poll step matching `PowerActionController.check` in `src/main/poweraction.ts`.
    pub async fn check_once<F, Fut, C>(&self, active_work: F, clock: C)
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<bool, String>>,
        C: Fn() -> u64,
    {
        let (generation, grace_ms) = {
            let mut s = self.inner.lock().expect("power state mutex poisoned");
            if s.action.is_none() || s.checking {
                return;
            }
            s.checking = true;
            (s.generation, s.grace_ms)
        };

        let result = self.check_inner(generation, grace_ms, active_work, clock).await;

        {
            let mut s = self.inner.lock().expect("power state mutex poisoned");
            s.checking = false;
        }

        if let Some(snapshot) = result {
            self.emit(snapshot);
        }
    }

    async fn check_inner<F, Fut, C>(
        &self,
        generation: u64,
        grace_ms: u64,
        active_work: F,
        clock: C,
    ) -> Option<PowerActionState>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<bool, String>>,
        C: Fn() -> u64,
    {
        let active = match active_work().await {
            Ok(v) => v,
            Err(err) => {
                let mut s = self.inner.lock().expect("power state mutex poisoned");
                if s.generation != generation {
                    return None;
                }
                if let Some(prev) = s.cancel_tx.take() {
                    let _ = prev.send(true);
                }
                s.generation += 1;
                s.action = None;
                s.due_at = None;
                s.error = Some(err);
                return Some(s.snapshot());
            }
        };

        let should_final_check = {
            let mut s = self.inner.lock().expect("power state mutex poisoned");
            if s.generation != generation {
                return None;
            }
            if active {
                if s.due_at.is_some() {
                    s.due_at = None;
                    return Some(s.snapshot());
                }
                return None;
            }
            match s.due_at {
                None => {
                    s.due_at = Some(clock() + grace_ms);
                    return Some(s.snapshot());
                }
                Some(due) if clock() < due => return None,
                Some(_) => true,
            }
        };

        if !should_final_check {
            return None;
        }

        // Read once more at the action boundary, after the countdown and any queued event.
        let final_active = match active_work().await {
            Ok(v) => v,
            Err(err) => {
                let mut s = self.inner.lock().expect("power state mutex poisoned");
                if s.generation != generation {
                    return None;
                }
                if let Some(prev) = s.cancel_tx.take() {
                    let _ = prev.send(true);
                }
                s.generation += 1;
                s.action = None;
                s.due_at = None;
                s.error = Some(err);
                return Some(s.snapshot());
            }
        };

        let (action_to_run, cleared_snapshot) = {
            let mut s = self.inner.lock().expect("power state mutex poisoned");
            if s.generation != generation {
                return None;
            }
            if final_active {
                s.due_at = None;
                return Some(s.snapshot());
            }
            let action = s.action?;
            if let Some(prev) = s.cancel_tx.take() {
                let _ = prev.send(true);
            }
            s.generation += 1;
            s.action = None;
            s.due_at = None;
            s.error = None;
            (action, s.snapshot())
        };

        self.emit(cleared_snapshot);

        if let Err(err) = self.executor.execute(action_to_run).await {
            let mut s = self.inner.lock().expect("power state mutex poisoned");
            s.error = Some(err);
            return Some(s.snapshot());
        }
        None
    }

    pub fn cancel(&self) -> PowerActionState {
        let snapshot = {
            let mut s = self.inner.lock().expect("power state mutex poisoned");
            if let Some(prev) = s.cancel_tx.take() {
                let _ = prev.send(true);
            }
            s.generation += 1;
            s.action = None;
            s.due_at = None;
            s.error = None;
            s.snapshot()
        };
        self.emit(snapshot.clone());
        snapshot
    }

    pub fn dispose(&self) {
        let _ = self.cancel();
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct MockExecutor {
        calls: Arc<Mutex<Vec<PowerAction>>>,
        fail_with: Option<String>,
    }

    impl PowerExecutor for MockExecutor {
        fn execute(&self, action: PowerAction) -> BoxFuture<'_, Result<(), String>> {
            let calls = Arc::clone(&self.calls);
            let fail = self.fail_with.clone();
            Box::pin(async move {
                calls.lock().unwrap().push(action);
                match fail {
                    Some(msg) => Err(msg),
                    None => Ok(()),
                }
            })
        }
    }

    #[test]
    fn has_active_work_matches_electron_rules() {
        for status in ACTIVE_TASK_STATUSES {
            let task = json!({ "status": status, "deletedAt": null });
            assert!(has_active_work(&[task], &[]), "expected active for {status}");
        }
        for status in [
            "awaiting_human",
            "paused_quota",
            "paused_user",
            "completed",
            "failed",
            "cancelled",
        ] {
            let task = json!({ "status": status, "deletedAt": null });
            assert!(
                !has_active_work(&[task], &[]),
                "expected inactive for {status}"
            );
        }
        assert!(has_active_work(
            &[json!({ "status": "awaiting_human", "deletedAt": null, "landing": true })],
            &[]
        ));
        assert!(!has_active_work(
            &[json!({ "status": "running", "deletedAt": 1234 })],
            &[]
        ));
        assert!(has_active_work(
            &[],
            &[json!({ "purpose": "work", "state": "live", "idle": false })]
        ));
        assert!(!has_active_work(
            &[json!({ "status": "awaiting_human", "deletedAt": null })],
            &[json!({ "purpose": "work", "state": "live", "idle": true })]
        ));
        assert!(!has_active_work(
            &[],
            &[json!({ "purpose": "work", "state": "idle", "idle": false })]
        ));
        assert!(has_active_work(
            &[],
            &[json!({ "purpose": "consult", "state": "live", "idle": true })]
        ));
        assert!(has_active_work(
            &[],
            &[json!({ "purpose": "review", "state": "live", "idle": true })]
        ));
    }

    #[test]
    fn platform_commands_probe_parsing_and_failures() {
        let win_shut = power_command("win32", PowerAction::Shutdown).unwrap();
        assert_eq!(win_shut.file, "shutdown.exe");
        assert_eq!(win_shut.args, vec!["/s", "/f", "/t", "0"]);

        let win_hib = power_command("win32", PowerAction::Hibernate).unwrap();
        assert_eq!(win_hib.file, "powershell.exe");
        let hib_cmd = win_hib.args.join(" ");
        assert!(hib_cmd.contains("IsPwrHibernateAllowed()"));
        assert!(hib_cmd.contains("SetSuspendState($true"));

        let win_sleep = power_command("win32", PowerAction::Sleep).unwrap();
        let sleep_cmd = win_sleep.args.join(" ");
        assert!(sleep_cmd.contains("IsPwrSuspendAllowed()"));
        assert!(sleep_cmd.contains("SetSuspendState($false"));

        assert!(power_command("darwin", PowerAction::Hibernate).is_none());
        let lin_sleep = power_command("linux", PowerAction::Sleep).unwrap();
        assert_eq!(lin_sleep.file, "systemctl");
        assert_eq!(lin_sleep.args, vec!["suspend"]);

        assert_eq!(
            parse_power_probe("sleep=True hibernate=False"),
            Some(vec![PowerAction::Shutdown, PowerAction::Sleep])
        );
        assert_eq!(
            parse_power_probe("sleep=False hibernate=True"),
            Some(vec![PowerAction::Shutdown, PowerAction::Hibernate])
        );
        assert_eq!(parse_power_probe("Add-Type : error"), None);

        assert_eq!(
            power_failure(PowerAction::Shutdown, "shutdown.exe", Some(0), ""),
            None
        );
        assert_eq!(
            power_failure(
                PowerAction::Hibernate,
                "shutdown.exe",
                Some(0),
                "Hibernation is not enabled.(126)"
            ),
            Some("Hibernate failed: Hibernation is not enabled.(126)".to_string())
        );
        assert_eq!(
            power_failure(
                PowerAction::Shutdown,
                "shutdown.exe",
                Some(1190),
                "Already scheduled.(1190)\r\n"
            ),
            Some("Shut down failed: Already scheduled.(1190)".to_string())
        );
        assert_eq!(
            power_failure(PowerAction::Sleep, "systemctl", Some(1), ""),
            Some("Sleep failed: systemctl exited with code 1".to_string())
        );
    }

    #[tokio::test]
    async fn countdown_timer_executes_once_and_cancel_aborts() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let exec = Arc::new(MockExecutor {
            calls: Arc::clone(&calls),
            fail_with: None,
        });
        let controller = Arc::new(PowerActionController::with_timings(
            "win32",
            exec,
            Arc::new(|_| {}),
            50,
            20,
        ));

        let armed = controller.arm_countdown(PowerAction::Sleep).unwrap();
        assert_eq!(armed.action, Some(PowerAction::Sleep));
        assert!(armed.due_at.is_some());

        // Cancel mid-countdown: mock executor must never fire.
        tokio::time::sleep(Duration::from_millis(15)).await;
        let cancelled = controller.cancel();
        assert_eq!(cancelled.action, None);
        assert_eq!(cancelled.due_at, None);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(calls.lock().unwrap().is_empty());

        // Arm again and let countdown complete.
        controller.arm_countdown(PowerAction::Hibernate).unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(*calls.lock().unwrap(), vec![PowerAction::Hibernate]);
        assert_eq!(controller.state().action, None);
        controller.dispose();
    }

    #[tokio::test]
    async fn countdown_surfaces_executor_failure_in_state() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let exec = Arc::new(MockExecutor {
            calls: Arc::clone(&calls),
            fail_with: Some("Hibernate failed: disabled".to_string()),
        });
        let controller = Arc::new(PowerActionController::with_timings(
            "win32",
            exec,
            Arc::new(|_| {}),
            30,
            20,
        ));
        controller.arm_countdown(PowerAction::Hibernate).unwrap();
        tokio::time::sleep(Duration::from_millis(90)).await;
        let st = controller.state();
        assert_eq!(st.action, None);
        assert_eq!(st.error.as_deref(), Some("Hibernate failed: disabled"));
    }

    #[tokio::test]
    async fn work_aware_arm_checks_queue_resets_due_at_and_guards_final_read() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let exec = Arc::new(MockExecutor {
            calls: Arc::clone(&calls),
            fail_with: None,
        });
        let controller = Arc::new(PowerActionController::with_timings(
            "win32",
            exec,
            Arc::new(|_| {}),
            POWER_GRACE_MS,
            60_000,
        ));

        // Refuses empty queue.
        let err = controller
            .arm_when_idle(PowerAction::Shutdown, || async { Ok(false) })
            .await
            .expect_err("empty queue must fail");
        assert!(err.contains("No running or queued work"));

        // Never widens platform list.
        let mac = PowerActionController::new(
            "darwin",
            Arc::new(MockExecutor {
                calls: Arc::new(Mutex::new(Vec::new())),
                fail_with: None,
            }),
            Arc::new(|_| {}),
        );
        mac.restrict(&[
            PowerAction::Shutdown,
            PowerAction::Sleep,
            PowerAction::Hibernate,
        ]);
        assert_eq!(
            mac.state().available,
            vec![PowerAction::Shutdown, PowerAction::Sleep]
        );

        let active = Arc::new(AtomicBool::new(true));
        let aw = Arc::clone(&active);
        controller
            .arm_when_idle(PowerAction::Sleep, move || {
                let v = aw.load(Ordering::SeqCst);
                async move { Ok(v) }
            })
            .await
            .unwrap();
        assert_eq!(controller.state().due_at, None);

        // Work drains -> countdown starts.
        let now = Arc::new(AtomicUsize::new(1_000));
        active.store(false, Ordering::SeqCst);
        controller
            .check_once(|| async { Ok(false) }, || now.load(Ordering::SeqCst) as u64)
            .await;
        assert_eq!(controller.state().due_at, Some(1_000 + POWER_GRACE_MS));

        // Work returns -> countdown clears.
        now.store(1_000 + POWER_GRACE_MS as usize, Ordering::SeqCst);
        controller
            .check_once(|| async { Ok(true) }, || now.load(Ordering::SeqCst) as u64)
            .await;
        assert_eq!(controller.state().due_at, None);
        assert!(calls.lock().unwrap().is_empty());

        // Work drains again; final boundary read sees work return -> does NOT fire.
        controller
            .check_once(|| async { Ok(false) }, || now.load(Ordering::SeqCst) as u64)
            .await;
        now.store(1_000 + 2 * POWER_GRACE_MS as usize, Ordering::SeqCst);
        let reads = Arc::new(AtomicUsize::new(0));
        let reads_c = Arc::clone(&reads);
        controller
            .check_once(
                move || {
                    let n = reads_c.fetch_add(1, Ordering::SeqCst);
                    async move { Ok(n == 1) }
                },
                || now.load(Ordering::SeqCst) as u64,
            )
            .await;
        assert!(calls.lock().unwrap().is_empty());
        assert_eq!(controller.state().due_at, None);

        // Read failure disarms with error instead of executing.
        controller
            .check_once(
                || async { Err("offline".to_string()) },
                || now.load(Ordering::SeqCst) as u64,
            )
            .await;
        assert_eq!(controller.state().action, None);
        assert_eq!(controller.state().error.as_deref(), Some("offline"));
        assert!(calls.lock().unwrap().is_empty());

        // Re-arm and complete cleanly.
        controller
            .arm_when_idle(PowerAction::Hibernate, || async { Ok(true) })
            .await
            .unwrap();
        controller
            .check_once(|| async { Ok(false) }, || 100)
            .await;
        controller
            .check_once(|| async { Ok(false) }, || 100 + POWER_GRACE_MS)
            .await;
        assert_eq!(*calls.lock().unwrap(), vec![PowerAction::Hibernate]);
        assert_eq!(controller.state().action, None);
        controller.dispose();
    }
}
