use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager, State, Webview};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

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
    pub token: SecretToken,
    pub paired_at: u64,
}

impl fmt::Debug for RemoteCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteCredential")
            .field("origin", &self.origin)
            .field("label", &self.label)
            .field("token", &"[REDACTED]")
            .field("paired_at", &self.paired_at)
            .finish()
    }
}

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
struct QuitPromptPending {
    id: u64,
    choice: Option<u8>,
}

#[derive(Debug)]
struct InnerState {
    endpoint: Option<DaemonEndpointRecord>,
    connected_at: Option<u64>,
    daemon_error: Option<String>,
    ui_settings: UiSettings,
    zoom_factor: f64,
    power_action: PowerActionState,
    update_state: AppUpdateState,
    downloaded_update_path: Option<PathBuf>,
    quit_ready: bool,
    pending_quit: Option<QuitPromptPending>,
    active_target: String,
    remotes: HashMap<String, RemoteCredential>,
    next_rpc_id: u64,
}

pub struct ShellState {
    inner: Mutex<InnerState>,
    http: reqwest::Client,
    data_dir: Option<PathBuf>,
}

impl fmt::Debug for ShellState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock();
        f.debug_struct("ShellState")
            .field("inner", &guard)
            .field("data_dir", &self.data_dir)
            .finish()
    }
}

impl ShellState {
    pub fn new(app_version: impl Into<String>, data_dir: Option<PathBuf>) -> Self {
        let available = default_available_power_actions();
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            inner: Mutex::new(InnerState {
                endpoint: None,
                connected_at: None,
                daemon_error: None,
                ui_settings: UiSettings::default(),
                zoom_factor: 1.0,
                power_action: PowerActionState {
                    available,
                    action: None,
                    due_at: None,
                    error: None,
                },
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
                quit_ready: false,
                pending_quit: None,
                active_target: LOCAL_TARGET.to_string(),
                remotes: HashMap::new(),
                next_rpc_id: 1,
            }),
            http: client,
            data_dir,
        }
    }

    pub fn load_local_endpoint_from_dir(&self, dir: &Path) -> Result<bool, String> {
        let endpoint_path = dir.join("orchestratord.json");
        if !endpoint_path.exists() {
            return Ok(false);
        }
        let raw = std::fs::read_to_string(&endpoint_path)
            .map_err(|e| format!("failed to read orchestratord.json: {e}"))?;
        let record: DaemonEndpointRecord = serde_json::from_str(&raw)
            .map_err(|e| format!("failed to parse orchestratord.json: {e}"))?;
        self.set_local_endpoint(record);
        Ok(true)
    }

    pub fn set_local_endpoint(&self, endpoint: DaemonEndpointRecord) {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        let now_ms = unix_now_ms();
        s.endpoint = Some(endpoint);
        s.connected_at = Some(now_ms);
        s.daemon_error = None;
    }

    pub fn clear_local_endpoint(&self, error_message: Option<String>) {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        s.endpoint = None;
        s.connected_at = None;
        s.daemon_error = error_message;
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
        let (local_state, local_msg) = match (&s.endpoint, &s.daemon_error) {
            (Some(_), _) => (TargetState::Connected, None),
            (None, Some(msg)) => (TargetState::Error, Some(msg.clone())),
            (None, None) => (TargetState::Disconnected, None),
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
            // OS keychain sealing is not yet wired in the Gate 0 spike.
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
        self.inner
            .lock()
            .expect("shell state mutex poisoned")
            .power_action
            .clone()
    }

    pub fn arm_power(&self, action: PowerAction) -> Result<PowerActionState, String> {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        if !s.power_action.available.contains(&action) {
            return Err("That power action is unavailable on this computer.".to_string());
        }
        s.power_action.action = Some(action);
        s.power_action.due_at = Some(unix_now_ms() + 60_000);
        s.power_action.error = None;
        Ok(s.power_action.clone())
    }

    pub fn cancel_power(&self) -> PowerActionState {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        s.power_action.action = None;
        s.power_action.due_at = None;
        s.power_action.error = None;
        s.power_action.clone()
    }

    pub fn get_update_state(&self) -> AppUpdateState {
        self.inner
            .lock()
            .expect("shell state mutex poisoned")
            .update_state
            .clone()
    }

    pub fn mark_quit_ready(&self) {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        s.quit_ready = true;
    }

    pub fn register_pending_quit(&self, id: u64) {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        s.pending_quit = Some(QuitPromptPending { id, choice: None });
    }

    pub fn record_quit_answer(&self, id: u64, choice: u8) -> bool {
        if choice > 2 {
            return false;
        }
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        if let Some(pending) = &mut s.pending_quit {
            if pending.id == id {
                pending.choice = Some(choice);
                return true;
            }
        }
        false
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
            return Err("Remote RPC transport is not wired in the Gate 0 spike.".to_string());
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

    pub async fn dispatch_rpc(
        &self,
        method: &str,
        params: Option<Value>,
        target_id: Option<&str>,
    ) -> Result<Value, String> {
        let (id, url, bearer) = self.resolve_rpc_target(target_id)?;
        let body = serde_json::json!({
            "id": id,
            "method": method,
            "params": params.unwrap_or(Value::Null),
        });
        let res = self
            .http
            .post(&url)
            .bearer_auth(&bearer)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("could not reach orchestratord for '{method}' ({e})"))?;

        let status = res.status();
        if !status.is_success() {
            return Err(format!("orchestratord returned HTTP {status}"));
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

pub fn node_platform_name() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

fn default_available_power_actions() -> Vec<PowerAction> {
    match std::env::consts::OS {
        "windows" | "linux" => vec![PowerAction::Shutdown, PowerAction::Sleep, PowerAction::Hibernate],
        "macos" => vec![PowerAction::Shutdown, PowerAction::Sleep],
        _ => Vec::new(),
    }
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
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
fn signal_quit_ready(state: State<'_, ShellState>) {
    state.mark_quit_ready();
}

#[tauri::command]
fn answer_quit_confirmation(state: State<'_, ShellState>, id: u64, choice: u8) -> bool {
    state.record_quit_answer(id, choice)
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
fn arm_power_action(
    app: AppHandle,
    state: State<'_, ShellState>,
    action: PowerAction,
) -> Result<PowerActionState, String> {
    let next = state.arm_power(action)?;
    let _ = app.emit(events::POWER_PUSH, &next);
    Ok(next)
}

#[tauri::command]
fn cancel_power_action(app: AppHandle, state: State<'_, ShellState>) -> PowerActionState {
    let next = state.cancel_power();
    let _ = app.emit(events::POWER_PUSH, &next);
    next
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
async fn start_daemon(
    app: AppHandle,
    state: State<'_, ShellState>,
) -> Result<DaemonUiStatus, String> {
    if let Some(dir) = &state.data_dir {
        let _ = state.load_local_endpoint_from_dir(dir);
    }
    let ep_probe = {
        let s = state.inner.lock().expect("shell state mutex poisoned");
        s.endpoint
            .as_ref()
            .map(|ep| (ep.port, ep.token.as_str().to_string()))
    };
    if let Some((port, bearer)) = ep_probe {
        let health_url = format!("http://127.0.0.1:{port}/health");
        match state.http.get(&health_url).bearer_auth(&bearer).send().await {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => {
                state.clear_local_endpoint(Some(format!(
                    "orchestratord /health returned HTTP {}",
                    resp.status()
                )));
            }
            Err(err) => {
                state.clear_local_endpoint(Some(format!(
                    "orchestratord is not reachable: {err}"
                )));
            }
        }
    }
    let status = state.daemon_ui_status();
    let _ = app.emit(events::DAEMON_STATUS_PUSH, &status);
    Ok(status)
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
        "This computer cannot store the credential encrypted (OS keychain sealing is deferred past Gate 0 Spike B), so pairing is refused rather than keeping the token in plain text."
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

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            focus_main_window(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            let handle = app.handle().clone();
            if let Err(err) = app.notification().on_action(move |performed| {
                if performed.action_id() != "tap" {
                    return;
                }
                focus_main_window(&handle);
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
                        let _ = handle.emit(events::NOTIFICATION_ACTIVATE, payload);
                    }
                }
            }) {
                eprintln!("warning: failed to register notification action handler: {err}");
            }
            Ok(())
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
        .run(tauri::generate_context!())
        .expect("error while running Warmstart Tauri shell");
}

// ---------------------------------------------------------------------------- Unit Tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("warmstart-tauri-test-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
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
        let state = ShellState::new("0.3.18", None);
        state.set_local_endpoint(DaemonEndpointRecord {
            pid: 4242,
            port: 39123,
            token: SecretToken::new(SENTINEL_TOKEN),
            version: "0.3.18".to_string(),
            started_at: 1_700_000_000_000,
        });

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

    #[test]
    fn ui_settings_partial_patch_preserves_other_fields() {
        let state = ShellState::new("0.3.18", None);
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

    #[test]
    fn power_action_arm_and_cancel_transitions() {
        let state = ShellState::new("0.3.18", None);
        let armed = state.arm_power(PowerAction::Shutdown).unwrap();
        assert_eq!(armed.action, Some(PowerAction::Shutdown));
        assert!(armed.due_at.is_some());

        let canceled = state.cancel_power();
        assert_eq!(canceled.action, None);
        assert_eq!(canceled.due_at, None);
    }

    #[test]
    fn quit_confirmation_accepts_only_matching_id_and_valid_choice() {
        let state = ShellState::new("0.3.18", None);
        state.register_pending_quit(7);
        assert!(!state.record_quit_answer(6, 1));
        assert!(!state.record_quit_answer(7, 3));
        assert!(state.record_quit_answer(7, 2));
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
