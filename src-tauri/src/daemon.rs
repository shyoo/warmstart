//! Daemon lifecycle, endpoint discovery, `/health` verification, startup log diagnosis,
//! and background WebSocket `/events` client.
//!
//! Mirrors `src/main/daemon.ts`, `src/main/daemonexit.ts`, and local event routing in
//! `src/main/targets.ts`.
//!
//! Security boundary: `SecretToken`, `DaemonEndpointRecord`, and `RemoteCredential`
//! intentionally omit `Serialize` and redact `fmt::Debug` so credentials can never leak
//! to the webview or into formatted error strings/logs.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{header::AUTHORIZATION, HeaderValue, Request};
use tokio_tungstenite::tungstenite::Message;

use crate::env::{configure_detached_command, daemon_spawn_env, resolve_daemon_binary};
use crate::{DaemonUiStatus, TargetEvent, LOCAL_TARGET};

/// Bounded WebSocket reconnect backoff steps (milliseconds).
pub const WS_RECONNECT_BACKOFF_MS: [u64; 4] = [500, 1_000, 2_000, 5_000];

/// Bounded `ensure` retry backoff steps matching `ENSURE_RETRY_BACKOFF_MS` in `src/main/daemon.ts`.
pub const ENSURE_RETRY_BACKOFF_MS: [u64; 4] = [2_000, 5_000, 15_000, 30_000];

pub fn ws_reconnect_delay(attempt: usize) -> Duration {
    let ms = WS_RECONNECT_BACKOFF_MS[attempt.min(WS_RECONNECT_BACKOFF_MS.len() - 1)];
    Duration::from_millis(ms)
}

pub fn ensure_retry_delay(attempt: usize) -> Duration {
    let ms = ENSURE_RETRY_BACKOFF_MS[attempt.min(ENSURE_RETRY_BACKOFF_MS.len() - 1)];
    Duration::from_millis(ms)
}

// ---------------------------------------------------------------------------- Token Boundary

/// Opaque bearer token kept strictly in Rust host memory.
///
/// Intentionally does NOT implement `Serialize` and redacts `Debug` output so no `#[tauri::command]`
/// return value, emitted event, or formatted log can expose daemon credentials to the webview.
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub struct SecretToken(String);

impl SecretToken {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretToken([REDACTED])")
    }
}

/// On-disk endpoint record read from `<dataDir>/orchestratord.json`.
///
/// Intentionally omits `Serialize`: only the sanitized `DaemonUiStatus` crosses into the webview.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonEndpointRecord {
    pub pid: u32,
    pub port: u16,
    pub token: SecretToken,
    pub version: String,
    pub started_at: u64,
}

#[derive(Clone, Deserialize)]
pub struct RemoteCredential {
    pub origin: String,
    pub label: String,
    #[serde(default)]
    pub device_id: String,
    pub token: SecretToken,
    pub paired_at: u64,
}

impl fmt::Debug for RemoteCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteCredential")
            .field("origin", &self.origin)
            .field("label", &self.label)
            .field("device_id", &self.device_id)
            .field("token", &"[REDACTED]")
            .field("paired_at", &self.paired_at)
            .finish()
    }
}

// ---------------------------------------------------------------------------- Discovery & Health

pub fn endpoint_path(data_dir: &Path) -> PathBuf {
    data_dir.join("orchestratord.json")
}

/// Read `<data_dir>/orchestratord.json`. Returns `Ok(None)` if the file does not exist.
pub fn read_endpoint_file(data_dir: &Path) -> Result<Option<DaemonEndpointRecord>, String> {
    let path = endpoint_path(data_dir);
    let raw = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("failed to read orchestratord.json: {err}")),
    };
    let record: DaemonEndpointRecord = serde_json::from_str(&raw)
        .map_err(|err| format!("failed to parse orchestratord.json: {err}"))?;
    Ok(Some(record))
}

/// Extract an error message from either `{ "error": { "message": "..." } }` (daemon envelope)
/// or `{ "error": "..." }` (plain string error body).
pub fn extract_rpc_error_message(body: &Value) -> Option<String> {
    body.get("error")
        .and_then(|err| err.get("message").and_then(Value::as_str).or_else(|| err.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Probe `GET http://127.0.0.1:<port>/health` with bearer authentication inside Rust.
pub async fn check_health(
    http: &reqwest::Client,
    endpoint: &DaemonEndpointRecord,
    timeout: Duration,
) -> bool {
    let url = format!("http://127.0.0.1:{}/health", endpoint.port);
    match http
        .get(&url)
        .bearer_auth(endpoint.token.as_str())
        .timeout(timeout)
        .send()
        .await
    {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------- Startup Log Diagnosis

const FAILED_TO_START_MARKER: &str = " ERROR orchestratord failed to start: ";

/// Parse an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SS(.sss)?Z`) into Unix epoch milliseconds.
pub fn parse_iso_utc_ms(ts: &str) -> Option<u64> {
    let ts = ts.strip_suffix('Z')?;
    let (date_part, time_part) = ts.split_once('T')?;
    let mut date_it = date_part.split('-');
    let year: i64 = date_it.next()?.parse().ok()?;
    let month: u32 = date_it.next()?.parse().ok()?;
    let day: u32 = date_it.next()?.parse().ok()?;
    if date_it.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (hms, frac) = match time_part.split_once('.') {
        Some((h, f)) => (h, f),
        None => (time_part, ""),
    };
    let mut time_it = hms.split(':');
    let hour: u64 = time_it.next()?.parse().ok()?;
    let min: u64 = time_it.next()?.parse().ok()?;
    let sec: u64 = time_it.next()?.parse().ok()?;
    if time_it.next().is_some() || hour > 23 || min > 59 || sec > 59 {
        return None;
    }

    let millis: u64 = if frac.is_empty() {
        0
    } else {
        let mut digits = [0u8; 3];
        for (i, b) in frac.bytes().take(3).enumerate() {
            if !b.is_ascii_digit() {
                return None;
            }
            digits[i] = b - b'0';
        }
        (digits[0] as u64) * 100 + (digits[1] as u64) * 10 + (digits[2] as u64)
    };

    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let total_secs = (days as u64) * 86_400 + hour * 3_600 + min * 60 + sec;
    Some(total_secs * 1_000 + millis)
}

/// Howard Hinnant's civil-from-days inverse: days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Return the latest `orchestratord failed to start:` reason logged at or after `since_ms`.
///
/// Mirrors `startupFailureIn` in `src/main/daemonexit.ts`: first line only, strips leading `Error: `.
pub fn startup_failure_in(log_text: &str, since_ms: u64) -> Option<String> {
    let mut found = None;
    for line in log_text.lines() {
        let Some((ts, rest)) = line.split_once(FAILED_TO_START_MARKER) else {
            continue;
        };
        let Some(logged_at) = parse_iso_utc_ms(ts) else {
            continue;
        };
        if logged_at < since_ms {
            continue;
        }
        let cleaned = rest
            .strip_prefix("Error:")
            .map(str::trim_start)
            .unwrap_or(rest)
            .trim();
        if !cleaned.is_empty() {
            found = Some(cleaned.to_string());
        }
    }
    found
}

/// Scan `<data_dir>/logs/orchestratord-*.log` (oldest to newest) for startup failures since `since_ms`.
pub fn read_startup_failure(data_dir: &Path, since_ms: u64) -> Option<String> {
    let logs_dir = data_dir.join("logs");
    let Ok(entries) = std::fs::read_dir(logs_dir) else {
        return None;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("orchestratord-") && n.ends_with(".log"))
        })
        .collect();
    files.sort();

    let mut found = None;
    for file in files {
        if let Ok(text) = std::fs::read_to_string(file) {
            if let Some(reason) = startup_failure_in(&text, since_ms) {
                found = Some(reason);
            }
        }
    }
    found
}

// ---------------------------------------------------------------------------- Lifecycle

#[derive(Clone, Debug)]
pub struct DaemonStartConfig {
    pub startup_timeout: Duration,
    pub poll_interval: Duration,
    pub health_timeout: Duration,
    pub daemon_bin_override: Option<PathBuf>,
    pub resource_dir: Option<PathBuf>,
}

impl Default for DaemonStartConfig {
    fn default() -> Self {
        Self {
            startup_timeout: Duration::from_secs(20),
            poll_interval: Duration::from_millis(250),
            health_timeout: Duration::from_secs(2),
            daemon_bin_override: None,
            resource_dir: None,
        }
    }
}

fn endpoint_signature(ep: &DaemonEndpointRecord) -> (u32, u16, u64) {
    (ep.pid, ep.port, ep.started_at)
}

/// Discover a healthy existing daemon from `<data_dir>/orchestratord.json`, or spawn
/// `warmstart-daemon` detached with scrubbed env and wait bounded for `/health`.
pub async fn ensure_daemon_running(
    http: &reqwest::Client,
    data_dir: &Path,
    config: &DaemonStartConfig,
) -> Result<DaemonEndpointRecord, String> {
    let existing = read_endpoint_file(data_dir).ok().flatten();
    if let Some(ref ep) = existing {
        if check_health(http, ep, config.health_timeout).await {
            return Ok(ep.clone());
        }
    }
    let stale_sig = existing.as_ref().map(endpoint_signature);

    let bin = if let Some(ref explicit) = config.daemon_bin_override {
        if explicit.is_file() {
            explicit.clone()
        } else {
            return Err(format!(
                "WARMSTART_DAEMON_BIN not found at {}",
                explicit.display()
            ));
        }
    } else {
        let env_override = std::env::var("WARMSTART_DAEMON_BIN").ok();
        let current_exe = std::env::current_exe().ok();
        resolve_daemon_binary(
            env_override.as_deref(),
            current_exe.as_deref(),
            config.resource_dir.as_deref(),
        )?
    };

    let spawned_at_ms = unix_now_ms();
    let mut cmd = Command::new(&bin);
    cmd.env_clear().envs(daemon_spawn_env(Some(data_dir)));
    configure_detached_command(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", bin.display()))?;

    let deadline = Instant::now() + config.startup_timeout;
    while Instant::now() < deadline {
        tokio::time::sleep(config.poll_interval).await;

        if let Ok(Some(published)) = read_endpoint_file(data_dir) {
            if stale_sig != Some(endpoint_signature(&published))
                && check_health(http, &published, config.health_timeout).await
            {
                return Ok(published);
            }
        }

        if let Ok(Some(status)) = child.try_wait() {
            // A concurrent daemon may have won the lock (exit code 3) and just finished publishing.
            if let Ok(Some(published)) = read_endpoint_file(data_dir) {
                if check_health(http, &published, config.health_timeout).await {
                    return Ok(published);
                }
            }
            let reason = read_startup_failure(data_dir, spawned_at_ms);
            let exit_desc = match status.code() {
                Some(code) => format!("orchestratord exited with code {code}"),
                None => "orchestratord exited".to_string(),
            };
            return Err(match reason {
                Some(r) => format!("{exit_desc}: {r}"),
                None => format!("{exit_desc} without saying why"),
            });
        }
    }

    let timeout_secs = config.startup_timeout.as_secs().max(1);
    let reason = read_startup_failure(data_dir, spawned_at_ms);
    Err(match reason {
        Some(r) => format!("orchestratord did not answer within {timeout_secs}s: {r}"),
        None => format!("orchestratord did not answer within {timeout_secs}s"),
    })
}

// ---------------------------------------------------------------------------- WebSocket /events

/// Outcome of routing one event from the local daemon given the currently selected target.
#[derive(Clone, Debug, PartialEq)]
pub enum RoutedEvent {
    ActiveDaemonEvent(Value),
    LocalBackgroundEvent(TargetEvent),
    Drop,
}

/// Return `true` when `raw` is a high-volume `session.data` or `session.stream` event payload.
///
/// Uses a borrowed struct peek so dropped chunks avoid allocating a full `serde_json::Value` tree.
pub fn is_high_volume_session_event_json(raw: &str) -> bool {
    #[derive(Deserialize)]
    struct EventTypePeek<'a> {
        #[serde(rename = "type")]
        kind: Option<std::borrow::Cow<'a, str>>,
    }
    serde_json::from_str::<EventTypePeek<'_>>(raw)
        .ok()
        .and_then(|p| p.kind)
        .is_some_and(|k| matches!(k.as_ref(), "session.data" | "session.stream"))
}

/// Mirror `TargetManager` local event routing in `src/main/targets.ts`:
/// - When viewing `local`, forward every local event to `daemon:event-push`.
/// - When viewing a remote target, forward only local `task.changed` events to
///   `target:background-event` so local notifications still arrive.
pub fn route_local_daemon_event(active_target: &str, event: Value) -> RoutedEvent {
    if active_target == LOCAL_TARGET {
        return RoutedEvent::ActiveDaemonEvent(event);
    }
    if event.get("type").and_then(Value::as_str) == Some("task.changed") {
        return RoutedEvent::LocalBackgroundEvent(TargetEvent {
            target_id: LOCAL_TARGET.to_string(),
            label: "This computer".to_string(),
            event,
        });
    }
    RoutedEvent::Drop
}

/// Construct an authenticated WebSocket upgrade request for `ws://127.0.0.1:<port>/events`.
///
/// Errors never interpolate the bearer token.
pub fn build_events_ws_request(port: u16, token: &SecretToken) -> Result<Request<()>, String> {
    let url = format!("ws://127.0.0.1:{port}/events");
    let mut req = url
        .into_client_request()
        .map_err(|_| "failed to construct /events WebSocket request".to_string())?;
    let header_val = HeaderValue::from_str(&format!("Bearer {}", token.as_str()))
        .map_err(|_| "invalid daemon authorization header value".to_string())?;
    req.headers_mut().insert(AUTHORIZATION, header_val);
    Ok(req)
}

pub trait EventsSink: Send + Sync {
    fn on_routed_event(&self, routed: RoutedEvent);
    fn on_status_change(&self, status: DaemonUiStatus);
    fn on_endpoint_revalidated(&self, endpoint: DaemonEndpointRecord);
    fn on_endpoint_lost(&self);
}

pub struct EventsStreamHandle {
    cancel_tx: watch::Sender<bool>,
    join: Option<JoinHandle<()>>,
}

impl fmt::Debug for EventsStreamHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventsStreamHandle")
            .field("active", &self.join.is_some())
            .finish()
    }
}

impl EventsStreamHandle {
    pub(crate) fn new(cancel_tx: watch::Sender<bool>, join: JoinHandle<()>) -> Self {
        Self {
            cancel_tx,
            join: Some(join),
        }
    }

    /// Signal the background `/events` loop to stop without blocking.
    pub fn cancel(&mut self) {
        let _ = self.cancel_tx.send(true);
    }

    /// Signal cancellation and wait for the background task to terminate cleanly.
    pub async fn shutdown(mut self) {
        let _ = self.cancel_tx.send(true);
        if let Some(handle) = self.join.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for EventsStreamHandle {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
    }
}

#[derive(Clone)]
pub struct EventsStreamConfig {
    pub initial_endpoint: DaemonEndpointRecord,
    pub data_dir: Option<PathBuf>,
    pub http: reqwest::Client,
    pub active_target: Arc<dyn Fn() -> String + Send + Sync>,
    pub forward_session_streams: Arc<dyn Fn() -> bool + Send + Sync>,
    pub sink: Arc<dyn EventsSink>,
    pub backoff_ms: Vec<u64>,
    pub health_timeout: Duration,
}

/// Spawn the background WebSocket `/events` consumer with bounded reconnect backoff.
pub fn spawn_local_events_loop(cfg: EventsStreamConfig) -> EventsStreamHandle {
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let backoff_schedule = if cfg.backoff_ms.is_empty() {
        WS_RECONNECT_BACKOFF_MS.to_vec()
    } else {
        cfg.backoff_ms
    };

    let join = tokio::spawn(async move {
        let mut current_endpoint = Some(cfg.initial_endpoint);
        let mut attempt: usize = 0;

        loop {
            if *cancel_rx.borrow() {
                break;
            }

            if let Some(ref ep) = current_endpoint {
                if let Ok(req) = build_events_ws_request(ep.port, &ep.token) {
                    let connect_res = tokio::select! {
                        biased;
                        _ = cancel_rx.changed() => break,
                        res = tokio_tungstenite::connect_async(req) => res,
                    };

                    if let Ok((mut ws_stream, _)) = connect_res {
                        attempt = 0;
                        let mut cancelled = false;
                        loop {
                            tokio::select! {
                                biased;
                                _ = cancel_rx.changed() => {
                                    cancelled = true;
                                    let _ = ws_stream.send(Message::Close(None)).await;
                                    break;
                                }
                                incoming = ws_stream.next() => {
                                    match incoming {
                                        Some(Ok(Message::Text(text))) => {
                                            if !(cfg.forward_session_streams)()
                                                && is_high_volume_session_event_json(&text)
                                            {
                                                continue;
                                            }
                                            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                                                let routed = route_local_daemon_event(&(cfg.active_target)(), val);
                                                if !matches!(routed, RoutedEvent::Drop) {
                                                    cfg.sink.on_routed_event(routed);
                                                }
                                            }
                                        }
                                        Some(Ok(Message::Binary(bin))) => {
                                            if let Ok(text) = std::str::from_utf8(&bin) {
                                                if !(cfg.forward_session_streams)()
                                                    && is_high_volume_session_event_json(text)
                                                {
                                                    continue;
                                                }
                                                if let Ok(val) = serde_json::from_str::<Value>(text) {
                                                    let routed = route_local_daemon_event(&(cfg.active_target)(), val);
                                                    if !matches!(routed, RoutedEvent::Drop) {
                                                        cfg.sink.on_routed_event(routed);
                                                    }
                                                }
                                            }
                                        }
                                        Some(Ok(Message::Ping(payload))) => {
                                            let _ = ws_stream.send(Message::Pong(payload)).await;
                                        }
                                        Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                                    }
                                }
                            }
                        }
                        if cancelled || *cancel_rx.borrow() {
                            break;
                        }
                    }
                }
            }

            let delay_ms = backoff_schedule[attempt.min(backoff_schedule.len() - 1)];
            attempt = attempt.saturating_add(1);
            tokio::select! {
                biased;
                _ = cancel_rx.changed() => break,
                _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
            }
            if *cancel_rx.borrow() {
                break;
            }

            // Revalidate endpoint (the daemon may have restarted on a new port).
            let candidate = if let Some(ref dir) = cfg.data_dir {
                read_endpoint_file(dir).ok().flatten()
            } else {
                current_endpoint.clone()
            };

            match candidate {
                Some(ep) if check_health(&cfg.http, &ep, cfg.health_timeout).await => {
                    let status = DaemonUiStatus::Connected {
                        pid: ep.pid,
                        port: ep.port,
                        version: ep.version.clone(),
                        connected_at: unix_now_ms(),
                        remote: None,
                    };
                    current_endpoint = Some(ep.clone());
                    cfg.sink.on_endpoint_revalidated(ep);
                    cfg.sink.on_status_change(status);
                }
                _ => {
                    current_endpoint = None;
                    cfg.sink.on_endpoint_lost();
                    cfg.sink.on_status_change(DaemonUiStatus::Stopped);
                }
            }
        }
    });

    EventsStreamHandle {
        cancel_tx,
        join: Some(join),
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------- Startup Retry Backoff

#[derive(Default)]
struct RetryInner {
    attempt: usize,
    disposed: bool,
    timer: Option<JoinHandle<()>>,
}

/// Bounded local startup retry controller matching `DaemonClient.scheduleEnsureRetry`
/// in `src/main/daemon.ts` (`[2s, 5s, 15s, 30s]`).
///
/// Never spawns two concurrent retry timers, resets backoff after a successful connection,
/// and cancels cleanly on dispose.
pub struct StartupRetryController {
    backoff_ms: Vec<u64>,
    inner: Arc<std::sync::Mutex<RetryInner>>,
}

impl fmt::Debug for StartupRetryController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock();
        match guard {
            Ok(inner) => f
                .debug_struct("StartupRetryController")
                .field("attempt", &inner.attempt)
                .field("disposed", &inner.disposed)
                .field("timer_active", &inner.timer.is_some())
                .field("backoff_ms", &self.backoff_ms)
                .finish(),
            Err(_) => f.write_str("StartupRetryController(<poisoned>)"),
        }
    }
}

impl Default for StartupRetryController {
    fn default() -> Self {
        Self::new()
    }
}

impl StartupRetryController {
    pub fn new() -> Self {
        Self::with_backoff(ENSURE_RETRY_BACKOFF_MS.to_vec())
    }

    pub fn with_backoff(backoff_ms: Vec<u64>) -> Self {
        let steps = if backoff_ms.is_empty() {
            ENSURE_RETRY_BACKOFF_MS.to_vec()
        } else {
            backoff_ms
        };
        Self {
            backoff_ms: steps,
            inner: Arc::new(std::sync::Mutex::new(RetryInner::default())),
        }
    }

    pub fn current_attempt(&self) -> usize {
        self.inner.lock().expect("retry mutex poisoned").attempt
    }

    pub fn is_scheduled(&self) -> bool {
        self.inner
            .lock()
            .expect("retry mutex poisoned")
            .timer
            .is_some()
    }

    pub fn next_delay_for(&self, attempt: usize) -> Duration {
        let ms = self.backoff_ms[attempt.min(self.backoff_ms.len() - 1)];
        Duration::from_millis(ms)
    }

    /// Clear any pending retry timer and reset backoff to the fast initial step.
    pub fn note_connected(&self) {
        let mut inner = self.inner.lock().expect("retry mutex poisoned");
        inner.attempt = 0;
        if let Some(handle) = inner.timer.take() {
            handle.abort();
        }
    }

    /// Cancel any pending retry timer without changing `disposed`.
    pub fn cancel(&self) {
        let mut inner = self.inner.lock().expect("retry mutex poisoned");
        if let Some(handle) = inner.timer.take() {
            handle.abort();
        }
    }

    /// Permanently stop scheduling retries and abort any active timer.
    pub fn dispose(&self) {
        let mut inner = self.inner.lock().expect("retry mutex poisoned");
        inner.disposed = true;
        if let Some(handle) = inner.timer.take() {
            handle.abort();
        }
    }

    /// Schedule one retry attempt after the bounded backoff delay if none is already pending.
    ///
    /// Returns `true` if a new timer was scheduled, `false` if disposed or already scheduled.
    pub fn schedule<C, R, Fut>(&self, is_connected: C, run_ensure: R) -> bool
    where
        C: Fn() -> bool + Send + Sync + 'static,
        R: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = bool> + Send + 'static,
    {
        let delay = {
            let mut inner = self.inner.lock().expect("retry mutex poisoned");
            if inner.disposed || inner.timer.is_some() {
                return false;
            }
            let d = self.next_delay_for(inner.attempt);
            inner.attempt += 1;
            d
        };

        let inner_arc = Arc::clone(&self.inner);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let should_run = {
                let mut inner = inner_arc.lock().expect("retry mutex poisoned");
                inner.timer = None;
                !inner.disposed
            };
            if !should_run || is_connected() {
                return;
            }
            let connected = run_ensure().await;
            if connected {
                let mut inner = inner_arc.lock().expect("retry mutex poisoned");
                inner.attempt = 0;
            }
        });

        let mut inner = self.inner.lock().expect("retry mutex poisoned");
        if inner.disposed {
            handle.abort();
            return false;
        }
        inner.timer = Some(handle);
        true
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn ensure_retry_backoff_is_bounded() {
        let ctrl = StartupRetryController::new();
        assert_eq!(ctrl.next_delay_for(0), Duration::from_secs(2));
        assert_eq!(ctrl.next_delay_for(1), Duration::from_secs(5));
        assert_eq!(ctrl.next_delay_for(2), Duration::from_secs(15));
        assert_eq!(ctrl.next_delay_for(3), Duration::from_secs(30));
        assert_eq!(ctrl.next_delay_for(99), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn startup_retry_deduplicates_resets_on_connect_and_stops_on_dispose() {
        let ctrl = StartupRetryController::with_backoff(vec![15, 25]);
        let calls = Arc::new(AtomicUsize::new(0));

        // Scheduling twice must only launch one timer.
        let c1 = Arc::clone(&calls);
        assert!(ctrl.schedule(|| false, move || {
            let c = Arc::clone(&c1);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                false
            }
        }));
        assert!(!ctrl.schedule(|| false, || async { false }));
        assert!(ctrl.is_scheduled());
        assert_eq!(ctrl.current_attempt(), 1);

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!ctrl.is_scheduled());

        // Second attempt advances backoff counter; succeeding resets to 0.
        let c2 = Arc::clone(&calls);
        assert!(ctrl.schedule(|| false, move || {
            let c = Arc::clone(&c2);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                true
            }
        }));
        tokio::time::sleep(Duration::from_millis(70)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(ctrl.current_attempt(), 0);

        // Dispose blocks further scheduling.
        ctrl.dispose();
        assert!(!ctrl.schedule(|| false, || async { false }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{
        ErrorResponse, Request as WsRequest, Response as WsResponse,
    };

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("warmstart-tauri-daemon-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    async fn spawn_mock_health_server(expected_token: &'static str) -> (u16, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected_hdr = format!("bearer {expected_token}");

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let expected_hdr = expected_hdr.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = match stream.read(&mut buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let authorized = req
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .any(|(k, v)| {
                            k.eq_ignore_ascii_case("authorization")
                                && v.trim().eq_ignore_ascii_case(&expected_hdr)
                        });
                    let (status, body) = if authorized {
                        ("200 OK", r#"{"ok":true}"#)
                    } else {
                        ("401 Unauthorized", r#"{"error":"unauthorized"}"#)
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        (port, task)
    }

    #[test]
    fn startup_failure_in_matches_electron_cases() {
        let log = [
            "2026-09-16T04:40:36.958Z INFO  shutting down: the app asked",
            "2026-09-16T04:40:49.915Z ERROR orchestratord failed to start: Error: database schema v73 is newer than this build understands (v71).",
            "    at migrate (orchestratord.js:2466:11)",
            "2026-09-16T04:41:12.006Z ERROR orchestratord failed to start: Error: second attempt, same answer",
            "    at migrate (...)",
            "",
        ]
        .join("\n");

        let t_before = parse_iso_utc_ms("2026-09-16T04:40:00Z").unwrap();
        let t_between = parse_iso_utc_ms("2026-09-16T04:41:00Z").unwrap();
        let t_after = parse_iso_utc_ms("2026-09-16T04:42:00Z").unwrap();

        assert_eq!(
            startup_failure_in(&log, t_before).as_deref(),
            Some("second attempt, same answer")
        );
        assert_eq!(
            startup_failure_in(&log, t_between).as_deref(),
            Some("second attempt, same answer")
        );
        assert_eq!(startup_failure_in(&log, t_after), None);

        let crlf = "2026-09-16T04:39:02.806Z INFO  listening\r\n";
        assert_eq!(startup_failure_in(crlf, 0), None);
        assert_eq!(startup_failure_in("", 0), None);

        let lock = "2026-12-17T16:33:28.131Z ERROR orchestratord failed to start: another orchestratord holds the lock (pid 4696)\n";
        assert_eq!(
            startup_failure_in(lock, parse_iso_utc_ms("2026-12-17T16:33:00Z").unwrap()).as_deref(),
            Some("another orchestratord holds the lock (pid 4696)")
        );
    }

    #[test]
    fn route_local_daemon_event_respects_active_target() {
        let task_ev = json!({ "type": "task.changed", "taskId": "t1" });
        let worker_ev = json!({ "type": "worker.updated", "workerId": "w1" });

        assert_eq!(
            route_local_daemon_event(LOCAL_TARGET, task_ev.clone()),
            RoutedEvent::ActiveDaemonEvent(task_ev.clone())
        );
        assert_eq!(
            route_local_daemon_event(LOCAL_TARGET, worker_ev.clone()),
            RoutedEvent::ActiveDaemonEvent(worker_ev.clone())
        );

        assert_eq!(
            route_local_daemon_event("remote-1", task_ev.clone()),
            RoutedEvent::LocalBackgroundEvent(TargetEvent {
                target_id: LOCAL_TARGET.to_string(),
                label: "This computer".to_string(),
                event: task_ev,
            })
        );
        assert_eq!(
            route_local_daemon_event("remote-1", worker_ev),
            RoutedEvent::Drop
        );
    }

    #[tokio::test]
    async fn endpoint_discovery_adopts_healthy_and_rejects_bad_token() {
        let dir = make_temp_dir("health");
        let (port, server) = spawn_mock_health_server("good-token-abc").await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        // Healthy existing endpoint is adopted immediately without spawning.
        std::fs::write(
            endpoint_path(&dir),
            format!(
                r#"{{"pid":4321,"port":{port},"token":"good-token-abc","version":"0.3.18","startedAt":1700000000000}}"#
            ),
        )
        .unwrap();
        let missing_bin = dir.join("never-should-be-spawned.exe");
        let cfg = DaemonStartConfig {
            startup_timeout: Duration::from_millis(200),
            poll_interval: Duration::from_millis(25),
            health_timeout: Duration::from_secs(2),
            daemon_bin_override: Some(missing_bin.clone()),
            resource_dir: None,
        };
        let adopted = ensure_daemon_running(&http, &dir, &cfg).await.unwrap();
        assert_eq!(adopted.pid, 4321);
        assert_eq!(adopted.port, port);

        // Wrong token fails /health and falls through to binary lookup (fast error, no token leak).
        std::fs::write(
            endpoint_path(&dir),
            format!(
                r#"{{"pid":4321,"port":{port},"token":"bad-token-xyz","version":"0.3.18","startedAt":1700000000000}}"#
            ),
        )
        .unwrap();
        let err = ensure_daemon_running(&http, &dir, &cfg)
            .await
            .expect_err("bad token must not be adopted");
        assert!(err.contains("WARMSTART_DAEMON_BIN"));
        assert!(!err.contains("bad-token-xyz"));

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct RecordingSink {
        events: Mutex<Vec<RoutedEvent>>,
        statuses: Mutex<Vec<DaemonUiStatus>>,
    }

    impl EventsSink for RecordingSink {
        fn on_routed_event(&self, routed: RoutedEvent) {
            self.events.lock().unwrap().push(routed);
        }

        fn on_status_change(&self, status: DaemonUiStatus) {
            self.statuses.lock().unwrap().push(status);
        }

        fn on_endpoint_revalidated(&self, _endpoint: DaemonEndpointRecord) {}

        fn on_endpoint_lost(&self) {}
    }

    #[tokio::test]
    async fn ws_events_client_authenticates_routes_reconnects_and_cancels() {
        const TOKEN: &str = "ws-secret-token-42";
        // Serve both HTTP /health and WS upgrade /events on the same loopback listener port.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ws_conns = Arc::new(AtomicUsize::new(0));
        let ws_conns_srv = Arc::clone(&ws_conns);
        let auth_failures = Arc::new(AtomicUsize::new(0));
        let auth_failures_srv = Arc::clone(&auth_failures);

        let dir = make_temp_dir("ws");
        std::fs::write(
            endpoint_path(&dir),
            format!(
                r#"{{"pid":99,"port":{port},"token":"{TOKEN}","version":"0.3.18","startedAt":1700000000000}}"#
            ),
        )
        .unwrap();

        let (phase2_tx, phase2_rx) = watch::channel(false);
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let ws_conns_c = Arc::clone(&ws_conns_srv);
                let auth_fail_c = Arc::clone(&auth_failures_srv);
                let mut phase2_rx = phase2_rx.clone();
                tokio::spawn(async move {
                    let mut peek = [0u8; 512];
                    let n = match stream.peek(&mut peek).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let head = String::from_utf8_lossy(&peek[..n]);
                    if head.starts_with("GET /health ") {
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf).await;
                        let body = r#"{"ok":true}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        return;
                    }

                    let auth_fail_cb = Arc::clone(&auth_fail_c);
                    let callback = |req: &WsRequest, resp: WsResponse| -> Result<WsResponse, ErrorResponse> {
                        let ok = req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .is_some_and(|v| v == format!("Bearer {TOKEN}"));
                        if !ok {
                            auth_fail_cb.fetch_add(1, Ordering::SeqCst);
                            let mut err = ErrorResponse::new(Some("unauthorized".to_string()));
                            *err.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED;
                            return Err(err);
                        }
                        Ok(resp)
                    };

                    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
                        return;
                    };
                    let conn_num = ws_conns_c.fetch_add(1, Ordering::SeqCst) + 1;
                    if conn_num == 1 {
                        // First connection: valid events + malformed frame, then close to force reconnect.
                        let _ = ws.send(Message::Text("{malformed-json".into())).await;
                        let _ = ws
                            .send(Message::Text(r#"{"type":"task.changed","id":"local-1"}"#.into()))
                            .await;
                        let _ = ws
                            .send(Message::Text(r#"{"type":"worker.updated","id":"w-1"}"#.into()))
                            .await;
                        let _ = ws.send(Message::Close(None)).await;
                    } else {
                        // Wait until test switches active_target to remote before sending.
                        while !*phase2_rx.borrow() {
                            if phase2_rx.changed().await.is_err() {
                                return;
                            }
                        }
                        let _ = ws
                            .send(Message::Text(r#"{"type":"worker.updated","id":"dropped"}"#.into()))
                            .await;
                        let _ = ws
                            .send(Message::Text(r#"{"type":"task.changed","id":"bg-1"}"#.into()))
                            .await;
                        // Keep socket open until client cancels cleanly.
                        while let Some(Ok(msg)) = ws.next().await {
                            if matches!(msg, Message::Close(_)) {
                                break;
                            }
                        }
                    }
                });
            }
        });

        let active_target = Arc::new(Mutex::new(LOCAL_TARGET.to_string()));
        let active_target_cb = Arc::clone(&active_target);
        let sink = Arc::new(RecordingSink {
            events: Mutex::new(Vec::new()),
            statuses: Mutex::new(Vec::new()),
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let ep = DaemonEndpointRecord {
            pid: 99,
            port,
            token: SecretToken::new(TOKEN),
            version: "0.3.18".to_string(),
            started_at: 1_700_000_000_000,
        };

        let handle = spawn_local_events_loop(EventsStreamConfig {
            initial_endpoint: ep,
            data_dir: Some(dir.clone()),
            http,
            active_target: Arc::new(move || active_target_cb.lock().unwrap().clone()),
            forward_session_streams: Arc::new(|| true),
            sink: Arc::clone(&sink) as Arc<dyn EventsSink>,
            backoff_ms: vec![20, 40],
            health_timeout: Duration::from_secs(2),
        });

        // Wait for reconnect (2 connections total).
        let start = Instant::now();
        while ws_conns.load(Ordering::SeqCst) < 2 && start.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(ws_conns.load(Ordering::SeqCst) >= 2, "expected WS reconnect");
        assert_eq!(auth_failures.load(Ordering::SeqCst), 0);

        // Switch active target to remote, then release phase 2 events.
        *active_target.lock().unwrap() = "remote-alpha".to_string();
        let _ = phase2_tx.send(true);

        let start2 = Instant::now();
        while sink.events.lock().unwrap().len() < 3 && start2.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // Clean cancellation must finish promptly.
        tokio::time::timeout(Duration::from_secs(2), handle.shutdown())
            .await
            .expect("WS events loop must stop promptly on cancel");

        let received = sink.events.lock().unwrap().clone();
        assert_eq!(received.len(), 3, "got events: {received:?}");
        assert_eq!(
            received[0],
            RoutedEvent::ActiveDaemonEvent(json!({"type": "task.changed", "id": "local-1"}))
        );
        assert_eq!(
            received[1],
            RoutedEvent::ActiveDaemonEvent(json!({"type": "worker.updated", "id": "w-1"}))
        );
        assert_eq!(
            received[2],
            RoutedEvent::LocalBackgroundEvent(TargetEvent {
                target_id: LOCAL_TARGET.to_string(),
                label: "This computer".to_string(),
                event: json!({"type": "task.changed", "id": "bg-1"}),
            })
        );

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn high_volume_session_event_peek_matches_only_data_and_stream() {
        assert!(is_high_volume_session_event_json(
            r#"{"type":"session.data","sessionId":"s1","data":"hello"}"#
        ));
        assert!(is_high_volume_session_event_json(
            r#" { "sessionId": "s1", "type" : "session.stream", "line": {} } "#
        ));
        assert!(!is_high_volume_session_event_json(
            r#"{"type":"task.changed","id":"t1"}"#
        ));
        assert!(!is_high_volume_session_event_json(
            r#"{"type":"task.activity","taskId":"t1"}"#
        ));
        assert!(!is_high_volume_session_event_json(
            r#"{"type":"session.changed","sessionId":"s1"}"#
        ));
        assert!(!is_high_volume_session_event_json(
            r#"{"type":"session.exit","sessionId":"s1"}"#
        ));
        assert!(!is_high_volume_session_event_json(
            r#"{"type":"quota.changed","quota":{}}"#
        ));
        assert!(!is_high_volume_session_event_json("{not valid json"));
    }

    #[tokio::test]
    async fn ws_events_loop_gates_high_volume_session_events() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (phase2_tx, phase2_rx) = watch::channel(false);

        let server_task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            let mut rx = phase2_rx;
            let _ = ws
                .send(Message::Text(
                    r#"{"type":"session.data","sessionId":"s1","data":"drop-1"}"#.into(),
                ))
                .await;
            let _ = ws
                .send(Message::Text(
                    r#"{"type":"session.stream","sessionId":"s1","line":{}}"#.into(),
                ))
                .await;
            let _ = ws
                .send(Message::Text(
                    r#"{"type":"task.changed","id":"keep-1"}"#.into(),
                ))
                .await;
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    return;
                }
            }
            let _ = ws
                .send(Message::Text(
                    r#"{"type":"session.data","sessionId":"s1","data":"keep-2"}"#.into(),
                ))
                .await;
            let _ = ws
                .send(Message::Text(
                    r#"{"type":"session.stream","sessionId":"s1","line":{"seq":1}}"#.into(),
                ))
                .await;
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
        });

        let forward = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let forward_cb = Arc::clone(&forward);
        let sink = Arc::new(RecordingSink {
            events: Mutex::new(Vec::new()),
            statuses: Mutex::new(Vec::new()),
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let ep = DaemonEndpointRecord {
            pid: 1,
            port,
            token: SecretToken::new("tok"),
            version: "0.3.18".to_string(),
            started_at: 1,
        };

        let handle = spawn_local_events_loop(EventsStreamConfig {
            initial_endpoint: ep,
            data_dir: None,
            http,
            active_target: Arc::new(|| LOCAL_TARGET.to_string()),
            forward_session_streams: Arc::new(move || forward_cb.load(Ordering::Acquire)),
            sink: Arc::clone(&sink) as Arc<dyn EventsSink>,
            backoff_ms: vec![20],
            health_timeout: Duration::from_secs(1),
        });

        let start = Instant::now();
        while sink.events.lock().unwrap().is_empty() && start.elapsed() < Duration::from_secs(3) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(sink.events.lock().unwrap().len(), 1);

        forward.store(true, Ordering::Release);
        let _ = phase2_tx.send(true);
        let start2 = Instant::now();
        while sink.events.lock().unwrap().len() < 3 && start2.elapsed() < Duration::from_secs(3) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        tokio::time::timeout(Duration::from_secs(2), handle.shutdown())
            .await
            .expect("WS events loop must stop promptly");

        let received = sink.events.lock().unwrap().clone();
        assert_eq!(
            received,
            vec![
                RoutedEvent::ActiveDaemonEvent(json!({"type": "task.changed", "id": "keep-1"})),
                RoutedEvent::ActiveDaemonEvent(
                    json!({"type": "session.data", "sessionId": "s1", "data": "keep-2"})
                ),
                RoutedEvent::ActiveDaemonEvent(
                    json!({"type": "session.stream", "sessionId": "s1", "line": {"seq": 1}})
                ),
            ]
        );
        server_task.abort();
    }

    #[test]
    fn extract_rpc_error_message_reads_object_and_string_shapes() {
        assert_eq!(
            extract_rpc_error_message(&serde_json::json!({
                "ok": false,
                "error": { "message": "unknown method: nope.method" }
            }))
            .as_deref(),
            Some("unknown method: nope.method")
        );
        assert_eq!(
            extract_rpc_error_message(&serde_json::json!({ "error": "  plain error  " }))
                .as_deref(),
            Some("plain error")
        );
        assert_eq!(
            extract_rpc_error_message(&serde_json::json!({ "error": { "message": "   " } })),
            None
        );
        assert_eq!(
            extract_rpc_error_message(&serde_json::json!({ "ok": true })),
            None
        );
    }
}
