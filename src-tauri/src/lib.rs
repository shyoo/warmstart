use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager, State, Webview, WebviewWindow, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

pub mod daemon;
pub mod env;
pub mod power;
pub mod quit;
pub mod uisettings;

pub use daemon::{DaemonEndpointRecord, RemoteCredential, SecretToken};

use daemon::{
    ensure_daemon_running, read_endpoint_file, spawn_local_events_loop, DaemonStartConfig,
    EventsSink, EventsStreamConfig, EventsStreamHandle, RoutedEvent, WS_RECONNECT_BACKOFF_MS,
};
use power::{has_active_work, OsPowerExecutor, PowerActionController, PowerExecutor};
use quit::QuitConfirmation;

pub const APP_NAME: &str = "Warmstart";
pub const LOCAL_TARGET: &str = "local";

/// Event names matching `src/shared/ipc.ts` `IPC` channels.
pub mod events {
    pub const QUIT_CONFIRMATION: &str = "app:quit-confirmation";
    pub const POWER_PUSH: &str = "power:push";
    pub const UPDATE_PUSH: &str = "app:update-push";
    pub const DAEMON_STATUS_PUSH: &str = "daemon:status-push";
    pub const DAEMON_EVENT_PUSH: &str = "daemon:event-push";
    pub const NOTIFICATION_ACTIVATE: &str = "ui:notification-activate";
    pub const TARGETS_PUSH: &str = "target:push";
    pub const BACKGROUND_EVENT_PUSH: &str = "target:background-event";
}

/// Complete registry of all 28 `window.agentyard` (`AgentyardApi`) methods mapped to this Tauri shell.
pub const AGENTYARD_API_METHODS: [&str; 28] = [
    "onQuitConfirmation",
    "answerQuitConfirmation",
    "getAppInfo",
    "getPowerAction",
    "armPowerAction",
    "cancelPowerAction",
    "onPowerAction",
    "getUpdateStatus",
    "showDownloadedUpdate",
    "onUpdateStatus",
    "daemonStatus",
    "startDaemon",
    "rpc",
    "onDaemonStatus",
    "onDaemonEvent",
    "getUiSettings",
    "setUiSettings",
    "setZoomFactor",
    "getZoomFactor",
    "pickFolders",
    "notify",
    "onNotificationActivate",
    "getTargets",
    "onTargets",
    "selectTarget",
    "pairRemote",
    "forgetRemote",
    "onBackgroundEvent",
];

// ---------------------------------------------------------------------------- Public IPC Types

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub name: String,
    pub version: String,
    pub platform: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmationAction {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub danger: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmationOptions {
    pub title: String,
    pub message: String,
    pub actions: Vec<ConfirmationAction>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QuitConfirmationRequest {
    pub id: u64,
    pub options: ConfirmationOptions,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PowerAction {
    Shutdown,
    Sleep,
    Hibernate,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PowerActionState {
    pub available: Vec<PowerAction>,
    pub action: Option<PowerAction>,
    pub due_at: Option<u64>,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum UpdatePhase {
    Idle,
    Checking,
    Current,
    Downloading,
    Downloaded,
    Unavailable,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppUpdateState {
    pub phase: UpdatePhase,
    pub current_version: String,
    pub version: Option<String>,
    pub asset_name: Option<String>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub message: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum EnterBehavior {
    Send,
    Newline,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ThemePreference {
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UiSettings {
    pub tray: bool,
    pub enter_behavior: EnterBehavior,
    pub theme: ThemePreference,
    pub notifications: bool,
    pub prevent_sleep: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            tray: false,
            enter_behavior: EnterBehavior::Send,
            theme: ThemePreference::System,
            notifications: true,
            prevent_sleep: true,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiSettingsPatch {
    pub tray: Option<bool>,
    pub enter_behavior: Option<EnterBehavior>,
    pub theme: Option<ThemePreference>,
    pub notifications: Option<bool>,
    pub prevent_sleep: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NotifyRequest {
    pub title: String,
    pub body: String,
    pub task_id: String,
    pub target_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteUiEndpoint {
    pub label: String,
    pub url: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum DaemonUiStatus {
    Stopped,
    Starting,
    #[serde(rename_all = "camelCase")]
    Connected {
        pid: u32,
        port: u16,
        version: String,
        connected_at: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        remote: Option<RemoteUiEndpoint>,
    },
    Error {
        message: String,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TargetKind {
    Local,
    Remote,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TargetState {
    Connected,
    Connecting,
    Disconnected,
    Error,
    Refused,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TargetSummary {
    pub id: String,
    pub label: String,
    pub kind: TargetKind,
    pub url: Option<String>,
    pub state: TargetState,
    pub message: Option<String>,
    pub remote_app_version: Option<String>,
    pub rpc_version: Option<u32>,
    pub remote_needs_upgrade: bool,
    pub paired_at: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TargetsState {
    pub active: String,
    pub targets: Vec<TargetSummary>,
    pub can_store_credentials: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairRemoteRequest {
    pub address: String,
    pub code: Option<String>,
    pub label: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NotificationActivatePayload {
    pub task_id: String,
    pub target_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TargetEvent {
    pub target_id: String,
    pub label: String,
    pub event: Value,
}

#[derive(Clone, Debug, Deserialize)]
struct RpcEnvelope {
    ok: bool,
    result: Option<Value>,
    error: Option<RpcErrorPayload>,
}

#[derive(Clone, Debug, Deserialize)]
struct RpcErrorPayload {
    message: String,
}

#[derive(thiserror::Error, Debug)]
pub enum ShellError {
    #[error("{0}")]
    Message(String),
}

// ---------------------------------------------------------------------------- Core Shell State

#[derive(Debug)]
struct InnerState {
    endpoint: Option<DaemonEndpointRecord>,
    connected_at: Option<u64>,
    daemon_error: Option<String>,
    daemon_starting: bool,
    ui_settings: UiSettings,
    zoom_factor: f64,
    update_state: AppUpdateState,
    downloaded_update_path: Option<PathBuf>,
    active_target: String,
    remotes: HashMap<String, RemoteCredential>,
    next_rpc_id: u64,
    resource_dir: Option<PathBuf>,
}

pub struct ShellState {
    inner: Mutex<InnerState>,
    http: reqwest::Client,
    data_dir: Option<PathBuf>,
    pub power: Arc<PowerActionController>,
    pub quit_confirmation: Arc<QuitConfirmation>,
    quitting: AtomicBool,
    quit_pending: AtomicBool,
    events_stream: Mutex<Option<EventsStreamHandle>>,
}

impl fmt::Debug for ShellState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock();
        f.debug_struct("ShellState")
            .field("inner", &guard)
            .field("data_dir", &self.data_dir)
            .field("power", &self.power)
            .field("quit_confirmation", &self.quit_confirmation)
            .field("quitting", &self.quitting.load(Ordering::Relaxed))
            .finish()
    }
}

impl ShellState {
    pub fn new(app_version: impl Into<String>, data_dir: Option<PathBuf>) -> Self {
        let executor = Arc::new(OsPowerExecutor::new(node_platform_name()));
        Self::new_with_power_executor(app_version, data_dir, executor)
    }

    pub fn new_with_power_executor(
        app_version: impl Into<String>,
        data_dir: Option<PathBuf>,
        power_executor: Arc<dyn PowerExecutor>,
    ) -> Self {
        let initial_settings = data_dir
            .as_deref()
            .map(uisettings::read_ui_settings)
            .unwrap_or_default();
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let power = Arc::new(PowerActionController::new(
            node_platform_name(),
            power_executor,
            Arc::new(|_| {}),
        ));

        Self {
            inner: Mutex::new(InnerState {
                endpoint: None,
                connected_at: None,
                daemon_error: None,
                daemon_starting: false,
                ui_settings: initial_settings,
                zoom_factor: 1.0,
                update_state: AppUpdateState {
                    phase: UpdatePhase::Idle,
                    current_version: app_version.into(),
                    version: None,
                    asset_name: None,
                    downloaded_bytes: 0,
                    total_bytes: None,
                    message: None,
                },
                downloaded_update_path: None,
                active_target: LOCAL_TARGET.to_string(),
                remotes: HashMap::new(),
                next_rpc_id: 1,
                resource_dir: None,
            }),
            http: client,
            data_dir,
            power,
            quit_confirmation: Arc::new(QuitConfirmation::new()),
            quitting: AtomicBool::new(false),
            quit_pending: AtomicBool::new(false),
            events_stream: Mutex::new(None),
        }
    }

    pub fn set_resource_dir(&self, dir: Option<PathBuf>) {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        s.resource_dir = dir;
    }

    pub fn resource_dir(&self) -> Option<PathBuf> {
        self.inner
            .lock()
            .expect("shell state mutex poisoned")
            .resource_dir
            .clone()
    }

    pub fn load_local_endpoint_from_dir(&self, dir: &Path) -> Result<bool, String> {
        match read_endpoint_file(dir)? {
            Some(record) => {
                self.set_local_endpoint(record);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    pub fn set_local_endpoint(&self, endpoint: DaemonEndpointRecord) {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        s.endpoint = Some(endpoint);
        s.connected_at = Some(unix_now_ms());
        s.daemon_error = None;
        s.daemon_starting = false;
    }

    pub fn clear_local_endpoint(&self, error_message: Option<String>) {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        s.endpoint = None;
        s.connected_at = None;
        s.daemon_error = error_message;
        s.daemon_starting = false;
    }

    pub fn set_daemon_starting(&self, starting: bool) {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        s.daemon_starting = starting;
        if starting {
            s.daemon_error = None;
        }
    }

    pub fn active_target_id(&self) -> String {
        self.inner
            .lock()
            .expect("shell state mutex poisoned")
            .active_target
            .clone()
    }

    pub fn daemon_ui_status(&self) -> DaemonUiStatus {
        let s = self.inner.lock().expect("shell state mutex poisoned");
        if s.active_target != LOCAL_TARGET {
            return match s.remotes.get(&s.active_target) {
                Some(_) => DaemonUiStatus::Stopped,
                None => DaemonUiStatus::Error {
                    message: "Selected remote computer is not paired.".to_string(),
                },
            };
        }
        if s.daemon_starting {
            return DaemonUiStatus::Starting;
        }
        if let Some(ep) = &s.endpoint {
            return DaemonUiStatus::Connected {
                pid: ep.pid,
                port: ep.port,
                version: ep.version.clone(),
                connected_at: s.connected_at.unwrap_or(ep.started_at),
                remote: None,
            };
        }
        if let Some(err) = &s.daemon_error {
            return DaemonUiStatus::Error {
                message: err.clone(),
            };
        }
        DaemonUiStatus::Stopped
    }

    pub fn targets_snapshot(&self) -> TargetsState {
        let s = self.inner.lock().expect("shell state mutex poisoned");
        let (local_state, local_msg) = if s.daemon_starting {
            (TargetState::Connecting, None)
        } else {
            match (&s.endpoint, &s.daemon_error) {
                (Some(_), _) => (TargetState::Connected, None),
                (None, Some(msg)) => (TargetState::Error, Some(msg.clone())),
                (None, None) => (TargetState::Disconnected, None),
            }
        };
        let mut targets = vec![TargetSummary {
            id: LOCAL_TARGET.to_string(),
            label: "This computer".to_string(),
            kind: TargetKind::Local,
            url: None,
            state: local_state,
            message: local_msg,
            remote_app_version: None,
            rpc_version: None,
            remote_needs_upgrade: false,
            paired_at: None,
        }];
        for (id, remote) in &s.remotes {
            targets.push(TargetSummary {
                id: id.clone(),
                label: remote.label.clone(),
                kind: TargetKind::Remote,
                url: Some(remote.origin.clone()),
                state: TargetState::Disconnected,
                message: None,
                remote_app_version: None,
                rpc_version: None,
                remote_needs_upgrade: false,
                paired_at: Some(remote.paired_at),
            });
        }
        TargetsState {
            active: s.active_target.clone(),
            targets,
            // OS keychain sealing is deferred past Phase 5 (see PHASE5_NOTES.md).
            can_store_credentials: false,
        }
    }

    pub fn select_target_by_id(&self, id: &str) -> Result<TargetsState, String> {
        {
            let mut s = self.inner.lock().expect("shell state mutex poisoned");
            if id != LOCAL_TARGET && !s.remotes.contains_key(id) {
                return Err("That computer is not paired with this one.".to_string());
            }
            s.active_target = id.to_string();
        }
        Ok(self.targets_snapshot())
    }

    pub fn forget_remote_by_id(&self, id: &str) -> TargetsState {
        {
            let mut s = self.inner.lock().expect("shell state mutex poisoned");
            if s.remotes.remove(id).is_some() && s.active_target == id {
                s.active_target = LOCAL_TARGET.to_string();
            }
        }
        self.targets_snapshot()
    }

    pub fn set_ui_settings_patch(&self, patch: UiSettingsPatch) -> UiSettings {
        let updated = {
            let mut s = self.inner.lock().expect("shell state mutex poisoned");
            if let Some(tray) = patch.tray {
                s.ui_settings.tray = tray;
            }
            if let Some(enter_behavior) = patch.enter_behavior {
                s.ui_settings.enter_behavior = enter_behavior;
            }
            if let Some(theme) = patch.theme {
                s.ui_settings.theme = theme;
            }
            if let Some(notifications) = patch.notifications {
                s.ui_settings.notifications = notifications;
            }
            if let Some(prevent_sleep) = patch.prevent_sleep {
                s.ui_settings.prevent_sleep = prevent_sleep;
            }
            s.ui_settings.clone()
        };

        if let Some(ref dir) = self.data_dir {
            if let Err(err) = uisettings::write_ui_settings_atomic(dir, &updated) {
                eprintln!("warning: {err}");
            }
        }
        updated
    }

    pub fn get_ui_settings_copy(&self) -> UiSettings {
        self.inner
            .lock()
            .expect("shell state mutex poisoned")
            .ui_settings
            .clone()
    }

    pub fn clamp_and_store_zoom(&self, factor: f64) -> Result<f64, String> {
        if !factor.is_finite() || factor <= 0.0 {
            return Err("Zoom factor must be a positive finite number.".to_string());
        }
        let clamped = factor.clamp(0.25, 5.0);
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        s.zoom_factor = clamped;
        Ok(clamped)
    }

    pub fn current_zoom(&self) -> f64 {
        self.inner
            .lock()
            .expect("shell state mutex poisoned")
            .zoom_factor
    }

    pub fn get_power_state(&self) -> PowerActionState {
        self.power.state()
    }

    pub fn arm_power(&self, action: PowerAction) -> Result<PowerActionState, String> {
        self.power.arm_countdown(action)
    }

    pub fn cancel_power(&self) -> PowerActionState {
        self.power.cancel()
    }

    pub fn get_update_state(&self) -> AppUpdateState {
        self.inner
            .lock()
            .expect("shell state mutex poisoned")
            .update_state
            .clone()
    }

    pub fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }

    pub fn mark_quitting(&self) {
        self.quitting.store(true, Ordering::SeqCst);
    }

    pub fn replace_events_stream(&self, handle: EventsStreamHandle) {
        let mut slot = self
            .events_stream
            .lock()
            .expect("events stream mutex poisoned");
        if let Some(mut prev) = slot.take() {
            prev.cancel();
        }
        *slot = Some(handle);
    }

    pub fn cancel_events_stream(&self) {
        let mut slot = self
            .events_stream
            .lock()
            .expect("events stream mutex poisoned");
        if let Some(mut prev) = slot.take() {
            prev.cancel();
        }
    }

    pub fn shutdown_background_tasks(&self) {
        self.cancel_events_stream();
        self.power.dispose();
    }

    pub fn has_local_endpoint(&self) -> bool {
        self.inner
            .lock()
            .expect("shell state mutex poisoned")
            .endpoint
            .is_some()
    }

    /// Resolve RPC authorization details without ever returning credentials outside Rust.
    fn resolve_rpc_target(
        &self,
        expected_target_id: Option<&str>,
    ) -> Result<(u64, String, String), String> {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        if let Some(tid) = expected_target_id {
            if tid != s.active_target {
                return Err(
                    "Warmstart switched to another computer before this request was sent, so it was not sent."
                        .to_string(),
                );
            }
        }
        if s.active_target != LOCAL_TARGET {
            return Err("Remote RPC transport is not wired yet (see PHASE5_NOTES.md).".to_string());
        }
        let ep = s
            .endpoint
            .as_ref()
            .ok_or_else(|| "orchestratord is not connected".to_string())?;
        let url = format!("http://127.0.0.1:{}/rpc", ep.port);
        let token = ep.token.as_str().to_string();
        let req_id = s.next_rpc_id;
        s.next_rpc_id += 1;
        Ok((req_id, url, token))
    }

    fn resolve_local_rpc(&self) -> Result<(u64, String, String), String> {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        let ep = s
            .endpoint
            .as_ref()
            .ok_or_else(|| "orchestratord is not connected".to_string())?;
        let url = format!("http://127.0.0.1:{}/rpc", ep.port);
        let token = ep.token.as_str().to_string();
        let req_id = s.next_rpc_id;
        s.next_rpc_id += 1;
        Ok((req_id, url, token))
    }

    pub async fn dispatch_rpc(
        &self,
        method: &str,
        params: Option<Value>,
        target_id: Option<&str>,
    ) -> Result<Value, String> {
        let (id, url, bearer) = self.resolve_rpc_target(target_id)?;
        self.send_rpc(id, &url, &bearer, method, params, None).await
    }

    pub async fn dispatch_local_rpc_timeout(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let (id, url, bearer) = self.resolve_local_rpc()?;
        self.send_rpc(id, &url, &bearer, method, params, Some(timeout))
            .await
    }

    async fn send_rpc(
        &self,
        id: u64,
        url: &str,
        bearer: &str,
        method: &str,
        params: Option<Value>,
        timeout: Option<Duration>,
    ) -> Result<Value, String> {
        let body = serde_json::json!({
            "id": id,
            "method": method,
            "params": params.unwrap_or(Value::Null),
        });
        let mut req = self.http.post(url).bearer_auth(bearer).json(&body);
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        let res = req
            .send()
            .await
            .map_err(|e| format!("could not reach orchestratord for '{method}' ({e})"))?;

        let status = res.status();
        if !status.is_success() {
            let parsed_err = res
                .json::<Value>()
                .await
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(String::from))
                .filter(|s| !s.is_empty());
            return Err(parsed_err.unwrap_or_else(|| format!("orchestratord returned HTTP {status}")));
        }
        let env: RpcEnvelope = res
            .json()
            .await
            .map_err(|e| format!("invalid RPC response for '{method}': {e}"))?;
        if !env.ok {
            let msg = env
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "RPC call failed".to_string());
            return Err(msg);
        }
        Ok(env.result.unwrap_or(Value::Null))
    }
}

struct AppEventsSink {
    app: AppHandle,
}

impl EventsSink for AppEventsSink {
    fn on_routed_event(&self, routed: RoutedEvent) {
        match routed {
            RoutedEvent::ActiveDaemonEvent(ev) => {
                let _ = self.app.emit(events::DAEMON_EVENT_PUSH, ev);
            }
            RoutedEvent::LocalBackgroundEvent(bg) => {
                let _ = self.app.emit(events::BACKGROUND_EVENT_PUSH, bg);
            }
            RoutedEvent::Drop => {}
        }
    }

    fn on_status_change(&self, status: DaemonUiStatus) {
        let state = self.app.state::<ShellState>();
        if state.active_target_id() == LOCAL_TARGET {
            let _ = self.app.emit(events::DAEMON_STATUS_PUSH, &status);
        }
        let _ = self.app.emit(events::TARGETS_PUSH, state.targets_snapshot());
    }

    fn on_endpoint_revalidated(&self, endpoint: DaemonEndpointRecord) {
        let state = self.app.state::<ShellState>();
        state.set_local_endpoint(endpoint);
    }

    fn on_endpoint_lost(&self) {
        let state = self.app.state::<ShellState>();
        state.clear_local_endpoint(None);
    }
}

async fn start_daemon_inner(app: &AppHandle) -> DaemonUiStatus {
    let state = app.state::<ShellState>();
    if state.active_target_id() != LOCAL_TARGET {
        return state.daemon_ui_status();
    }

    let Some(data_dir) = state.data_dir.clone() else {
        state.clear_local_endpoint(Some("Could not resolve Warmstart data directory.".to_string()));
        let status = state.daemon_ui_status();
        let _ = app.emit(events::DAEMON_STATUS_PUSH, &status);
        let _ = app.emit(events::TARGETS_PUSH, state.targets_snapshot());
        return status;
    };

    state.set_daemon_starting(true);
    let starting = state.daemon_ui_status();
    let _ = app.emit(events::DAEMON_STATUS_PUSH, &starting);
    let _ = app.emit(events::TARGETS_PUSH, state.targets_snapshot());

    let cfg = DaemonStartConfig {
        resource_dir: state.resource_dir(),
        ..DaemonStartConfig::default()
    };
    match ensure_daemon_running(&state.http, &data_dir, &cfg).await {
        Ok(endpoint) => {
            state.set_local_endpoint(endpoint.clone());
            let app_for_target = app.clone();
            let sink = Arc::new(AppEventsSink { app: app.clone() });
            let handle = spawn_local_events_loop(EventsStreamConfig {
                initial_endpoint: endpoint,
                data_dir: Some(data_dir),
                http: state.http.clone(),
                active_target: Arc::new(move || {
                    app_for_target.state::<ShellState>().active_target_id()
                }),
                sink,
                backoff_ms: WS_RECONNECT_BACKOFF_MS.to_vec(),
                health_timeout: Duration::from_secs(2),
            });
            state.replace_events_stream(handle);
        }
        Err(message) => {
            state.clear_local_endpoint(Some(message));
        }
    }

    let status = state.daemon_ui_status();
    let _ = app.emit(events::DAEMON_STATUS_PUSH, &status);
    let _ = app.emit(events::TARGETS_PUSH, state.targets_snapshot());
    status
}

async fn check_local_active_work(app: &AppHandle) -> Result<bool, String> {
    let state = app.state::<ShellState>();
    let tasks_val = state
        .dispatch_local_rpc_timeout(
            "task.list",
            Some(serde_json::json!({})),
            Duration::from_secs(5),
        )
        .await?;
    let tasks = tasks_val.as_array().cloned().unwrap_or_default();

    let sessions = match state
        .dispatch_local_rpc_timeout("session.list", None, Duration::from_secs(5))
        .await
    {
        Ok(val) => val.as_array().cloned().unwrap_or_default(),
        Err(msg) if msg.contains("unknown method") || msg.contains("HTTP 404") => Vec::new(),
        Err(msg) => return Err(msg),
    };
    Ok(has_active_work(&tasks, &sessions))
}

async fn stop_daemon_and_quit(app: AppHandle, window_label: String) {
    let state = app.state::<ShellState>();
    if state.is_quitting() {
        return;
    }
    if state
        .quit_pending
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    let result = async {
        let sessions_val = state
            .dispatch_local_rpc_timeout("session.list", None, Duration::from_secs(3))
            .await
            .ok();
        let working = sessions_val
            .as_ref()
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter(|s| {
                        s.get("purpose").and_then(Value::as_str) == Some("work")
                            && !matches!(
                                s.get("state").and_then(Value::as_str),
                                Some("closed" | "abandoned" | "failed")
                            )
                    })
                    .count()
            })
            .unwrap_or(0);

        if working > 0 {
            focus_main_window(&app);
            let app_emit = app.clone();
            let label_emit = window_label.clone();
            let rx = state
                .quit_confirmation
                .ask(&window_label, working, move |request| {
                    let _ = app_emit.emit_to(
                        tauri::EventTarget::webview_window(label_emit),
                        events::QUIT_CONFIRMATION,
                        request,
                    );
                });
            let choice = rx.await.unwrap_or(0);
            if choice == 0 {
                return false;
            }
            if choice == 1 {
                return true;
            }
        }

        // Ask the daemon to stop gracefully over RPC — never kill by PID.
        let _ = state
            .dispatch_local_rpc_timeout("daemon.shutdown", None, Duration::from_secs(3))
            .await;
        true
    }
    .await;

    state.quit_pending.store(false, Ordering::SeqCst);
    if result {
        state.mark_quitting();
        state.shutdown_background_tasks();
        app.exit(0);
    }
}

pub fn node_platform_name() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn resolve_data_dir() -> Option<PathBuf> {
    if let Ok(override_dir) = std::env::var("WARMSTART_DATA_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("warmstart"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(|p| PathBuf::from(p).join("Library/Application Support/warmstart"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .map(|p| p.join("warmstart"))
    }
}

fn focus_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

// ---------------------------------------------------------------------------- Tauri Commands

#[tauri::command]
fn signal_quit_ready(window: WebviewWindow, state: State<'_, ShellState>) {
    state.quit_confirmation.ready(window.label());
}

#[tauri::command]
fn answer_quit_confirmation(
    window: WebviewWindow,
    state: State<'_, ShellState>,
    id: u64,
    choice: u8,
) -> bool {
    state.quit_confirmation.answer(window.label(), id, choice)
}

#[tauri::command]
fn get_app_info(app: AppHandle) -> AppInfo {
    AppInfo {
        name: APP_NAME.to_string(),
        version: app.package_info().version.to_string(),
        platform: node_platform_name().to_string(),
    }
}

#[tauri::command]
fn get_power_action(state: State<'_, ShellState>) -> PowerActionState {
    state.get_power_state()
}

#[tauri::command]
async fn arm_power_action(
    app: AppHandle,
    state: State<'_, ShellState>,
    action: PowerAction,
) -> Result<PowerActionState, String> {
    if state.has_local_endpoint() {
        let app_check = app.clone();
        state
            .power
            .arm_when_idle(action, move || {
                let app_c = app_check.clone();
                async move { check_local_active_work(&app_c).await }
            })
            .await
    } else {
        state.arm_power(action)
    }
}

#[tauri::command]
fn cancel_power_action(state: State<'_, ShellState>) -> PowerActionState {
    state.cancel_power()
}

#[tauri::command]
fn get_update_status(state: State<'_, ShellState>) -> AppUpdateState {
    state.get_update_state()
}

#[tauri::command]
fn show_downloaded_update(app: AppHandle, state: State<'_, ShellState>) -> Result<bool, String> {
    let path = {
        let s = state.inner.lock().expect("shell state mutex poisoned");
        s.downloaded_update_path.clone()
    };
    let Some(path) = path else {
        return Ok(false);
    };
    app.opener()
        .reveal_item_in_dir(path)
        .map_err(|e| format!("failed to reveal downloaded update: {e}"))?;
    Ok(true)
}

#[tauri::command]
fn daemon_status(state: State<'_, ShellState>) -> DaemonUiStatus {
    state.daemon_ui_status()
}

#[tauri::command]
async fn start_daemon(app: AppHandle) -> Result<DaemonUiStatus, String> {
    Ok(start_daemon_inner(&app).await)
}

#[tauri::command]
async fn rpc(
    state: State<'_, ShellState>,
    method: String,
    params: Option<Value>,
    target_id: Option<String>,
) -> Result<Value, String> {
    state
        .dispatch_rpc(&method, params, target_id.as_deref())
        .await
}

#[tauri::command]
fn get_ui_settings(state: State<'_, ShellState>) -> UiSettings {
    state.get_ui_settings_copy()
}

#[tauri::command]
fn set_ui_settings(state: State<'_, ShellState>, patch: UiSettingsPatch) -> UiSettings {
    state.set_ui_settings_patch(patch)
}

#[tauri::command]
fn set_zoom_factor(
    webview: Webview,
    state: State<'_, ShellState>,
    factor: f64,
) -> Result<f64, String> {
    let clamped = state.clamp_and_store_zoom(factor)?;
    webview
        .set_zoom(clamped)
        .map_err(|e| format!("failed to set webview zoom: {e}"))?;
    Ok(clamped)
}

#[tauri::command]
fn get_zoom_factor(state: State<'_, ShellState>) -> f64 {
    state.current_zoom()
}

#[tauri::command]
async fn pick_folders(app: AppHandle) -> Result<Vec<String>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_folders(move |selection| {
        let paths = selection
            .unwrap_or_default()
            .into_iter()
            .filter_map(|fp| fp.into_path().ok())
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let _ = tx.send(paths);
    });
    rx.await
        .map_err(|_| "folder picker dialog closed unexpectedly".to_string())
}

#[tauri::command]
fn notify(
    app: AppHandle,
    state: State<'_, ShellState>,
    request: NotifyRequest,
) -> Result<bool, String> {
    if !state.get_ui_settings_copy().notifications {
        return Ok(false);
    }
    let target_id = request.target_id.as_deref().unwrap_or(LOCAL_TARGET);
    // Text-only payload matching Electron's plain-string Notification boundary.
    app.notification()
        .builder()
        .title(&request.title)
        .body(&request.body)
        .extra("taskId", &request.task_id)
        .extra("targetId", target_id)
        .show()
        .map_err(|e| format!("failed to show OS notification: {e}"))?;
    Ok(true)
}

#[tauri::command]
fn get_targets(state: State<'_, ShellState>) -> TargetsState {
    state.targets_snapshot()
}

#[tauri::command]
fn select_target(
    app: AppHandle,
    state: State<'_, ShellState>,
    id: String,
) -> Result<TargetsState, String> {
    let next = state.select_target_by_id(&id)?;
    let _ = app.emit(events::TARGETS_PUSH, &next);
    let _ = app.emit(events::DAEMON_STATUS_PUSH, &state.daemon_ui_status());
    Ok(next)
}

#[tauri::command]
fn pair_remote(_request: PairRemoteRequest) -> Result<TargetsState, String> {
    Err(
        "This computer cannot store the credential encrypted (OS keychain sealing is not yet implemented — see PHASE5_NOTES.md), so pairing is refused rather than keeping the token in plain text."
            .to_string(),
    )
}

#[tauri::command]
fn forget_remote(app: AppHandle, state: State<'_, ShellState>, id: String) -> TargetsState {
    let next = state.forget_remote_by_id(&id);
    let _ = app.emit(events::TARGETS_PUSH, &next);
    let _ = app.emit(events::DAEMON_STATUS_PUSH, &state.daemon_ui_status());
    next
}

// ---------------------------------------------------------------------------- App Entrypoint

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let data_dir = resolve_data_dir();
    let app_version = env!("CARGO_PKG_VERSION").to_string();
    let shell_state = ShellState::new(app_version, data_dir.clone());
    if let Some(dir) = &data_dir {
        let _ = shell_state.load_local_endpoint_from_dir(dir);
    }

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            focus_main_window(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            let handle = app.handle().clone();
            let state = app.state::<ShellState>();
            state.set_resource_dir(app.path().resource_dir().ok());

            let power_handle = handle.clone();
            state.power.set_on_change(Arc::new(move |next| {
                let _ = power_handle.emit(events::POWER_PUSH, &next);
            }));

            let notif_handle = handle.clone();
            if let Err(err) = app.notification().on_action(move |performed| {
                if performed.action_id() != "tap" {
                    return;
                }
                focus_main_window(&notif_handle);
                if let Some(note) = performed.notification() {
                    let extra = note.extra();
                    if let Some(task_id) = extra.get("taskId").and_then(|v| v.as_str()) {
                        let target_id = extra
                            .get("targetId")
                            .and_then(|v| v.as_str())
                            .unwrap_or(LOCAL_TARGET);
                        let payload = NotificationActivatePayload {
                            task_id: task_id.to_string(),
                            target_id: target_id.to_string(),
                        };
                        let _ = notif_handle.emit(events::NOTIFICATION_ACTIVATE, payload);
                    }
                }
            }) {
                eprintln!("warning: failed to register notification action handler: {err}");
            }

            // Start/attach daemon in background so the window paints immediately.
            let startup_handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                let _ = start_daemon_inner(&startup_handle).await;
            });
            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                let app = window.app_handle().clone();
                let state = app.state::<ShellState>();
                if state.is_quitting() {
                    return;
                }
                if state.get_ui_settings_copy().tray {
                    api.prevent_close();
                    let _ = window.hide();
                    return;
                }
                if !cfg!(target_os = "macos") {
                    api.prevent_close();
                    let label = window.label().to_string();
                    tauri::async_runtime::spawn(async move {
                        stop_daemon_and_quit(app, label).await;
                    });
                }
            }
            WindowEvent::Destroyed => {
                window
                    .app_handle()
                    .state::<ShellState>()
                    .quit_confirmation
                    .forget(window.label());
            }
            _ => {}
        })
        .manage(shell_state)
        .invoke_handler(tauri::generate_handler![
            signal_quit_ready,
            answer_quit_confirmation,
            get_app_info,
            get_power_action,
            arm_power_action,
            cancel_power_action,
            get_update_status,
            show_downloaded_update,
            daemon_status,
            start_daemon,
            rpc,
            get_ui_settings,
            set_ui_settings,
            set_zoom_factor,
            get_zoom_factor,
            pick_folders,
            notify,
            get_targets,
            select_target,
            pair_remote,
            forget_remote,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Warmstart Tauri shell");

    app.run(|app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            app_handle.state::<ShellState>().shutdown_background_tasks();
        }
    });
}

// ---------------------------------------------------------------------------- Unit Tests

#[cfg(test)]
mod tests {
    use super::*;
    use power::BoxFuture;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("warmstart-tauri-test-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    struct NoopPowerExecutor {
        calls: Arc<Mutex<Vec<PowerAction>>>,
    }

    impl PowerExecutor for NoopPowerExecutor {
        fn execute(&self, action: PowerAction) -> BoxFuture<'_, Result<(), String>> {
            let calls = Arc::clone(&self.calls);
            Box::pin(async move {
                calls.lock().unwrap().push(action);
                Ok(())
            })
        }
    }

    #[test]
    fn maps_all_28_agentyard_api_methods() {
        assert_eq!(AGENTYARD_API_METHODS.len(), 28);
        let unique: std::collections::HashSet<&str> =
            AGENTYARD_API_METHODS.iter().copied().collect();
        assert_eq!(unique.len(), 28);
    }

    #[test]
    fn token_is_never_exposed_in_debug_or_serialized_state() {
        const SENTINEL_TOKEN: &str = "super-secret-daemon-token-999";
        let secret = SecretToken::new(SENTINEL_TOKEN);
        assert!(!format!("{secret:?}").contains(SENTINEL_TOKEN));
        assert_eq!(format!("{secret:?}"), "SecretToken([REDACTED])");

        let record = DaemonEndpointRecord {
            pid: 4242,
            port: 39123,
            token: secret.clone(),
            version: "0.3.18".to_string(),
            started_at: 1_700_000_000_000,
        };
        assert!(!format!("{record:?}").contains(SENTINEL_TOKEN));

        let remote = RemoteCredential {
            origin: "https://example.ts.net".to_string(),
            label: "Office".to_string(),
            token: secret.clone(),
            paired_at: 1_700_000_000_000,
        };
        assert!(!format!("{remote:?}").contains(SENTINEL_TOKEN));

        // Invalid header chars must never leak the token inside the error string.
        let bad_token = SecretToken::new("bad\ntoken-secret");
        let ws_err = daemon::build_events_ws_request(39123, &bad_token)
            .expect_err("newline in bearer token must fail");
        assert!(!ws_err.contains("bad\ntoken-secret"));
        assert!(!ws_err.contains("token-secret"));

        let state = ShellState::new("0.3.18", None);
        state.set_local_endpoint(record);

        let debug_dump = format!("{state:?}");
        assert!(
            !debug_dump.contains(SENTINEL_TOKEN),
            "Debug formatting leaked daemon token"
        );
        assert!(debug_dump.contains("[REDACTED]"));

        let status_json = serde_json::to_string(&state.daemon_ui_status()).unwrap();
        assert!(!status_json.contains(SENTINEL_TOKEN));
        assert!(status_json.contains("39123"));
        assert!(status_json.contains("4242"));

        let targets_json = serde_json::to_string(&state.targets_snapshot()).unwrap();
        assert!(!targets_json.contains(SENTINEL_TOKEN));
    }

    #[test]
    fn loads_orchestratord_endpoint_file_without_exposing_token() {
        let dir = make_temp_dir("endpoint");
        let file = dir.join("orchestratord.json");
        std::fs::write(
            &file,
            r#"{
              "pid": 1234,
              "port": 45678,
              "token": "top-secret-file-token",
              "version": "0.3.18",
              "startedAt": 1700000001234
            }"#,
        )
        .unwrap();

        let state = ShellState::new("0.3.18", Some(dir.clone()));
        let loaded = state.load_local_endpoint_from_dir(&dir).unwrap();
        assert!(loaded);

        let status = state.daemon_ui_status();
        let serialized = serde_json::to_string(&status).unwrap();
        assert!(!serialized.contains("top-secret-file-token"));
        match status {
            DaemonUiStatus::Connected { pid, port, .. } => {
                assert_eq!(pid, 1234);
                assert_eq!(port, 45678);
            }
            other => panic!("expected Connected, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_rejects_mismatched_target_id() {
        let state = ShellState::new("0.3.18", None);
        state.set_local_endpoint(DaemonEndpointRecord {
            pid: 1,
            port: 1234,
            token: SecretToken::new("tok"),
            version: "0.3.18".to_string(),
            started_at: 1,
        });

        let err = state
            .dispatch_rpc("task.list", None, Some("remote-999"))
            .await
            .expect_err("expected target mismatch error");
        assert!(err.contains("switched to another computer"));
        assert!(!err.contains("tok"));
    }

    #[tokio::test]
    async fn rpc_parses_http_error_body_without_leaking_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let body = r#"{"error":"body too large"}"#;
            let resp = format!(
                "HTTP/1.1 413 Payload Too Large\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let state = ShellState::new("0.3.18", None);
        state.set_local_endpoint(DaemonEndpointRecord {
            pid: 10,
            port,
            token: SecretToken::new("secret-rpc-tok"),
            version: "0.3.18".to_string(),
            started_at: 1,
        });
        let err = state
            .dispatch_rpc("attachment.create", None, Some(LOCAL_TARGET))
            .await
            .expect_err("413 must fail");
        assert_eq!(err, "body too large");
        assert!(!err.contains("secret-rpc-tok"));
        server.abort();
    }

    #[test]
    fn ui_settings_partial_patch_persists_atomically_and_reloads() {
        let dir = make_temp_dir("uisettings");
        let state = ShellState::new("0.3.18", Some(dir.clone()));
        let initial = state.get_ui_settings_copy();
        assert!(!initial.tray);
        assert!(initial.notifications);
        assert!(initial.prevent_sleep);

        let updated = state.set_ui_settings_patch(UiSettingsPatch {
            tray: Some(true),
            enter_behavior: Some(EnterBehavior::Newline),
            ..Default::default()
        });
        assert!(updated.tray);
        assert_eq!(updated.enter_behavior, EnterBehavior::Newline);
        assert_eq!(updated.theme, ThemePreference::System);
        assert!(updated.notifications);
        assert!(updated.prevent_sleep);

        // Fresh ShellState must reload persisted settings from ui-settings.json.
        let reloaded = ShellState::new("0.3.18", Some(dir.clone()));
        assert_eq!(reloaded.get_ui_settings_copy(), updated);

        // Verify zero stale temp files remain.
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["ui-settings.json".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zoom_factor_clamps_and_rejects_invalid_values() {
        let state = ShellState::new("0.3.18", None);
        assert_eq!(state.current_zoom(), 1.0);
        assert_eq!(state.clamp_and_store_zoom(10.0).unwrap(), 5.0);
        assert_eq!(state.clamp_and_store_zoom(0.05).unwrap(), 0.25);
        assert!(state.clamp_and_store_zoom(0.0).is_err());
        assert!(state.clamp_and_store_zoom(f64::NAN).is_err());
    }

    #[tokio::test]
    async fn power_action_arm_and_cancel_transitions_use_mock_executor() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let state = ShellState::new_with_power_executor(
            "0.3.18",
            None,
            Arc::new(NoopPowerExecutor {
                calls: Arc::clone(&calls),
            }),
        );
        let armed = state.arm_power(PowerAction::Shutdown).unwrap();
        assert_eq!(armed.action, Some(PowerAction::Shutdown));
        assert!(armed.due_at.is_some());

        let canceled = state.cancel_power();
        assert_eq!(canceled.action, None);
        assert_eq!(canceled.due_at, None);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn quit_confirmation_handshake_via_shell_state() {
        let state = ShellState::new("0.3.18", None);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sent_c = Arc::clone(&sent);

        let rx = state.quit_confirmation.ask("main", 2, move |req| {
            sent_c.lock().unwrap().push(req);
        });
        assert!(sent.lock().unwrap().is_empty());

        state.quit_confirmation.ready("main");
        let id = sent.lock().unwrap()[0].id;
        assert!(!state.quit_confirmation.answer("other", id, 1));
        assert!(!state.quit_confirmation.answer("main", id, 3));
        assert!(state.quit_confirmation.answer("main", id, 2));
        assert_eq!(rx.await.unwrap(), 2);
    }

    #[test]
    fn target_selection_rejects_unknown_and_notification_payload_uses_camel_case() {
        let state = ShellState::new("0.3.18", None);
        assert!(state.select_target_by_id("remote-missing").is_err());
        let local = state.select_target_by_id(LOCAL_TARGET).unwrap();
        assert_eq!(local.active, LOCAL_TARGET);
        assert!(!local.can_store_credentials);

        let payload = NotificationActivatePayload {
            task_id: "t123".to_string(),
            target_id: LOCAL_TARGET.to_string(),
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["taskId"], "t123");
        assert_eq!(json["targetId"], LOCAL_TARGET);
    }
}
