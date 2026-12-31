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
pub mod keystore;
pub mod power;
pub mod quit;
pub mod remoteclient;
pub mod sleep;
pub mod uisettings;
pub mod updates;
pub mod webview_mem;
pub mod windowstate;

pub use daemon::{DaemonEndpointRecord, RemoteCredential, SecretToken};

use daemon::{
    ensure_daemon_running, read_endpoint_file, spawn_local_events_loop, DaemonStartConfig,
    EventsSink, EventsStreamConfig, EventsStreamHandle, RoutedEvent, StartupRetryController,
    WS_RECONNECT_BACKOFF_MS,
};
use keystore::{
    default_remote_label, read_remotes, write_remotes_atomic, CredentialSealer,
    OsCredentialSealer, RemotesFile, StoredRemote,
};
use power::{has_active_work, BoxFuture, OsPowerExecutor, PowerActionController, PowerExecutor};
use quit::QuitConfirmation;
use remoteclient::{
    pair_remote_exchange, parse_desktop_pairing, remote_rpc, spawn_remote_events_loop,
    RemoteClientState, RemoteEventsConfig, RemoteEventsSink, RemoteRpcError,
    REMOTE_RECONNECT_BACKOFF_MS,
};
use sleep::{OsSleepBlocker, SleepInhibitor};
use updates::{UpdateConfig, UpdateManager};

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
    app_version: String,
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
    stored_remotes: Vec<StoredRemote>,
    remote_states: HashMap<String, RemoteClientState>,
    next_rpc_id: u64,
    resource_dir: Option<PathBuf>,
    window_bounds: Option<windowstate::WindowBounds>,
    window_bounds_dirty: bool,
    window_bounds_gen: u64,
}

/// Wraps a [`PowerExecutor`] so Sleep/Hibernate pause OS sleep inhibition during the transition.
struct SleepAwarePowerExecutor {
    inner: Arc<dyn PowerExecutor>,
    sleep: Arc<SleepInhibitor>,
}

impl PowerExecutor for SleepAwarePowerExecutor {
    fn execute(&self, action: PowerAction) -> BoxFuture<'_, Result<(), String>> {
        let inner = Arc::clone(&self.inner);
        let sleep = Arc::clone(&self.sleep);
        Box::pin(async move {
            let pausing = matches!(action, PowerAction::Sleep | PowerAction::Hibernate);
            if pausing {
                sleep.set_power_transition(true);
            }
            let res = inner.execute(action).await;
            if pausing && res.is_err() {
                sleep.set_power_transition(false);
            }
            res
        })
    }
}

pub struct ShellState {
    inner: Mutex<InnerState>,
    http: reqwest::Client,
    data_dir: Option<PathBuf>,
    pub sealer: Arc<dyn CredentialSealer>,
    pub sleep: Arc<SleepInhibitor>,
    pub startup_retry: Arc<StartupRetryController>,
    pub updates: Option<Arc<UpdateManager>>,
    pub power: Arc<PowerActionController>,
    pub quit_confirmation: Arc<QuitConfirmation>,
    quitting: AtomicBool,
    quit_pending: AtomicBool,
    bounds_tracking_ready: AtomicBool,
    session_stream_interest: AtomicBool,
    events_stream: Mutex<Option<EventsStreamHandle>>,
    remote_stream: Mutex<Option<EventsStreamHandle>>,
}

impl fmt::Debug for ShellState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock();
        f.debug_struct("ShellState")
            .field("inner", &guard)
            .field("data_dir", &self.data_dir)
            .field("sealer", &self.sealer)
            .field("sleep", &self.sleep)
            .field("startup_retry", &self.startup_retry)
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
        let sealer: Arc<dyn CredentialSealer> = Arc::new(OsCredentialSealer::new());
        Self::new_with_deps(app_version, data_dir, power_executor, sealer)
    }

    pub fn new_with_deps(
        app_version: impl Into<String>,
        data_dir: Option<PathBuf>,
        power_executor: Arc<dyn PowerExecutor>,
        sealer: Arc<dyn CredentialSealer>,
    ) -> Self {
        let version_str = app_version.into();
        let initial_settings = data_dir
            .as_deref()
            .map(uisettings::read_ui_settings)
            .unwrap_or_default();
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let sleep = Arc::new(SleepInhibitor::new(Arc::new(OsSleepBlocker::new())));
        let wrapped_executor: Arc<dyn PowerExecutor> = Arc::new(SleepAwarePowerExecutor {
            inner: power_executor,
            sleep: Arc::clone(&sleep),
        });
        let power = Arc::new(PowerActionController::new(
            node_platform_name(),
            wrapped_executor,
            Arc::new(|_| {}),
        ));
        let updates = data_dir.clone().map(|dir| {
            Arc::new(UpdateManager::new(
                UpdateConfig::production(version_str.clone(), dir),
                client.clone(),
            ))
        });

        let mut stored_remotes = Vec::new();
        let mut remotes = HashMap::new();
        let mut remote_states = HashMap::new();
        let mut active_target = LOCAL_TARGET.to_string();

        if let Some(dir) = data_dir.as_deref() {
            let file = read_remotes(dir);
            for sr in file.remotes {
                match sealer.open(&sr.sealed_token) {
                    Ok(plain) => {
                        remotes.insert(
                            sr.id.clone(),
                            RemoteCredential {
                                origin: sr.origin.clone(),
                                label: sr.label.clone(),
                                device_id: sr.device_id.clone(),
                                token: SecretToken::new(plain),
                                paired_at: sr.paired_at,
                            },
                        );
                        remote_states.insert(sr.id.clone(), RemoteClientState::Disconnected);
                    }
                    Err(err) => {
                        remote_states.insert(
                            sr.id.clone(),
                            RemoteClientState::Refused {
                                message: format!(
                                    "The stored credential could not be unlocked ({err}). Forget this computer and pair again."
                                ),
                                app_version: None,
                            },
                        );
                    }
                }
                stored_remotes.push(sr);
            }
            if file.selected != LOCAL_TARGET
                && stored_remotes.iter().any(|r| r.id == file.selected)
            {
                active_target = file.selected;
            }
        }

        Self {
            inner: Mutex::new(InnerState {
                app_version: version_str.clone(),
                endpoint: None,
                connected_at: None,
                daemon_error: None,
                daemon_starting: false,
                ui_settings: initial_settings,
                zoom_factor: 1.0,
                update_state: AppUpdateState {
                    phase: UpdatePhase::Idle,
                    current_version: version_str,
                    version: None,
                    asset_name: None,
                    downloaded_bytes: 0,
                    total_bytes: None,
                    message: None,
                },
                downloaded_update_path: None,
                active_target,
                remotes,
                stored_remotes,
                remote_states,
                next_rpc_id: 1,
                resource_dir: None,
                window_bounds: None,
                window_bounds_dirty: false,
                window_bounds_gen: 0,
            }),
            http: client,
            data_dir,
            sealer,
            sleep,
            startup_retry: Arc::new(StartupRetryController::new()),
            updates,
            power,
            quit_confirmation: Arc::new(QuitConfirmation::new()),
            quitting: AtomicBool::new(false),
            quit_pending: AtomicBool::new(false),
            bounds_tracking_ready: AtomicBool::new(false),
            session_stream_interest: AtomicBool::new(false),
            events_stream: Mutex::new(None),
            remote_stream: Mutex::new(None),
        }
    }

    pub fn app_version(&self) -> String {
        self.inner
            .lock()
            .expect("shell state mutex poisoned")
            .app_version
            .clone()
    }

    pub fn app_info_snapshot(&self) -> AppInfo {
        AppInfo {
            name: APP_NAME.to_string(),
            version: self.app_version(),
            platform: node_platform_name().to_string(),
        }
    }

    pub fn seed_window_bounds(&self, bounds: Option<windowstate::WindowBounds>) {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        s.window_bounds = bounds;
        s.window_bounds_dirty = false;
    }

    pub fn set_bounds_tracking_ready(&self, ready: bool) {
        self.bounds_tracking_ready.store(ready, Ordering::SeqCst);
    }

    pub fn set_session_stream_interest(&self, enabled: bool) {
        self.session_stream_interest
            .store(enabled, Ordering::Release);
    }

    pub fn wants_session_streams(&self) -> bool {
        self.session_stream_interest.load(Ordering::Acquire)
    }

    pub fn record_window_geometry(
        &self,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        minimized: bool,
        maximized: bool,
    ) -> Option<u64> {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        let next = windowstate::merge_window_bounds(
            s.window_bounds,
            x,
            y,
            width,
            height,
            minimized,
            maximized,
        );
        if next != s.window_bounds {
            s.window_bounds = next;
            s.window_bounds_dirty = next.is_some();
            s.window_bounds_gen = s.window_bounds_gen.wrapping_add(1);
            return next.map(|_| s.window_bounds_gen);
        }
        None
    }

    pub fn persist_window_bounds_if_generation(&self, gen: Option<u64>) {
        let (bounds_opt, data_dir) = {
            let mut s = self.inner.lock().expect("shell state mutex poisoned");
            if let Some(expected) = gen {
                if s.window_bounds_gen != expected {
                    return;
                }
            }
            if !s.window_bounds_dirty {
                return;
            }
            let Some(bounds) = s.window_bounds else {
                return;
            };
            s.window_bounds_dirty = false;
            (Some(bounds), self.data_dir.clone())
        };
        if let (Some(bounds), Some(dir)) = (bounds_opt, data_dir) {
            if let Err(err) = windowstate::write_window_bounds_atomic(&dir, &bounds) {
                eprintln!("warning: {err}");
            }
        }
    }

    pub fn flush_window_bounds(&self) {
        self.persist_window_bounds_if_generation(None);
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
            let Some(remote) = s.stored_remotes.iter().find(|r| r.id == s.active_target) else {
                return DaemonUiStatus::Error {
                    message: "Selected remote computer is not paired.".to_string(),
                };
            };
            let st = s
                .remote_states
                .get(&remote.id)
                .cloned()
                .unwrap_or(RemoteClientState::Disconnected);
            return match st {
                RemoteClientState::Connected {
                    app_version,
                    connected_at,
                    ..
                } => {
                    let port = url::Url::parse(&remote.origin)
                        .ok()
                        .and_then(|u| u.port())
                        .unwrap_or(443);
                    DaemonUiStatus::Connected {
                        pid: 0,
                        port,
                        version: app_version,
                        connected_at,
                        remote: Some(RemoteUiEndpoint {
                            label: remote.label.clone(),
                            url: remote.origin.clone(),
                        }),
                    }
                }
                RemoteClientState::Refused { message, .. }
                | RemoteClientState::Error { message } => DaemonUiStatus::Error {
                    message: format!("{}: {message}", remote.label),
                },
                RemoteClientState::Connecting => DaemonUiStatus::Starting,
                RemoteClientState::Disconnected => DaemonUiStatus::Stopped,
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
        for remote in &s.stored_remotes {
            let rstate = if remote.id == s.active_target {
                s.remote_states
                    .get(&remote.id)
                    .cloned()
                    .unwrap_or(RemoteClientState::Disconnected)
            } else {
                RemoteClientState::Disconnected
            };
            let (state, message, remote_app_version, rpc_version, remote_needs_upgrade) =
                match rstate {
                    RemoteClientState::Connected {
                        app_version,
                        rpc_version,
                        remote_needs_upgrade,
                        ..
                    } => {
                        let msg = remote_needs_upgrade.then(|| {
                            format!(
                                "{} runs Warmstart {app_version}, which speaks an older protocol than this app. It works for now — upgrade Warmstart on that computer.",
                                remote.label
                            )
                        });
                        (
                            TargetState::Connected,
                            msg,
                            Some(app_version),
                            Some(rpc_version),
                            remote_needs_upgrade,
                        )
                    }
                    RemoteClientState::Connecting => (TargetState::Connecting, None, None, None, false),
                    RemoteClientState::Refused {
                        message,
                        app_version,
                    } => (TargetState::Refused, Some(message), app_version, None, false),
                    RemoteClientState::Error { message } => {
                        (TargetState::Error, Some(message), None, None, false)
                    }
                    RemoteClientState::Disconnected => {
                        (TargetState::Disconnected, None, None, None, false)
                    }
                };
            targets.push(TargetSummary {
                id: remote.id.clone(),
                label: remote.label.clone(),
                kind: TargetKind::Remote,
                url: Some(remote.origin.clone()),
                state,
                message,
                remote_app_version,
                rpc_version,
                remote_needs_upgrade,
                paired_at: Some(remote.paired_at),
            });
        }
        TargetsState {
            active: s.active_target.clone(),
            targets,
            can_store_credentials: self.sealer.available(),
        }
    }

    pub fn persist_remotes_file(&self) {
        let Some(ref dir) = self.data_dir else {
            return;
        };
        let file = {
            let s = self.inner.lock().expect("shell state mutex poisoned");
            RemotesFile {
                selected: s.active_target.clone(),
                remotes: s.stored_remotes.clone(),
            }
        };
        if let Err(err) = write_remotes_atomic(dir, &file) {
            eprintln!("warning: {err}");
        }
    }

    pub fn set_remote_state(&self, id: &str, state: RemoteClientState) {
        let mut s = self.inner.lock().expect("shell state mutex poisoned");
        s.remote_states.insert(id.to_string(), state);
    }

    pub fn remote_credential(&self, id: &str) -> Option<RemoteCredential> {
        self.inner
            .lock()
            .expect("shell state mutex poisoned")
            .remotes
            .get(id)
            .cloned()
    }

    pub fn insert_paired_remote(
        &self,
        origin: String,
        label: String,
        device_id: String,
        token: SecretToken,
        paired_at: u64,
    ) -> Result<TargetsState, String> {
        let sealed_token = self.sealer.seal(token.as_str())?;
        let id = uuid::Uuid::new_v4().to_string();
        let stored = StoredRemote {
            id: id.clone(),
            label: label.clone(),
            origin: origin.clone(),
            device_id: device_id.clone(),
            sealed_token,
            paired_at,
        };
        {
            let mut s = self.inner.lock().expect("shell state mutex poisoned");
            s.stored_remotes.push(stored);
            s.remotes.insert(
                id.clone(),
                RemoteCredential {
                    origin,
                    label,
                    device_id,
                    token,
                    paired_at,
                },
            );
            s.remote_states.insert(id, RemoteClientState::Disconnected);
        }
        self.persist_remotes_file();
        Ok(self.targets_snapshot())
    }

    pub fn select_target_by_id(&self, id: &str) -> Result<TargetsState, String> {
        {
            let mut s = self.inner.lock().expect("shell state mutex poisoned");
            if id != LOCAL_TARGET && !s.stored_remotes.iter().any(|r| r.id == id) {
                return Err("That computer is not paired with this one.".to_string());
            }
            s.active_target = id.to_string();
        }
        self.persist_remotes_file();
        Ok(self.targets_snapshot())
    }

    pub fn forget_remote_by_id(&self, id: &str) -> TargetsState {
        let removed = {
            let mut s = self.inner.lock().expect("shell state mutex poisoned");
            let before = s.stored_remotes.len();
            s.stored_remotes.retain(|r| r.id != id);
            s.remotes.remove(id);
            s.remote_states.remove(id);
            let changed = s.stored_remotes.len() != before;
            if changed && s.active_target == id {
                s.active_target = LOCAL_TARGET.to_string();
            }
            changed
        };
        if removed {
            self.persist_remotes_file();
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

    pub fn replace_remote_stream(&self, handle: EventsStreamHandle) {
        let mut slot = self
            .remote_stream
            .lock()
            .expect("remote stream mutex poisoned");
        if let Some(mut prev) = slot.take() {
            prev.cancel();
        }
        *slot = Some(handle);
    }

    pub fn cancel_remote_stream(&self) {
        let mut slot = self
            .remote_stream
            .lock()
            .expect("remote stream mutex poisoned");
        if let Some(mut prev) = slot.take() {
            prev.cancel();
        }
    }

    pub fn shutdown_background_tasks(&self) {
        self.startup_retry.dispose();
        self.cancel_events_stream();
        self.cancel_remote_stream();
        self.sleep.dispose();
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
    ) -> Result<RpcDispatchPlan, String> {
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
            let active_id = s.active_target.clone();
            let cred = s
                .remotes
                .get(&active_id)
                .cloned()
                .ok_or_else(|| "not connected to the selected computer".to_string())?;
            let rpc_version = match s.remote_states.get(&active_id) {
                Some(RemoteClientState::Connected { rpc_version, .. }) => *rpc_version,
                Some(RemoteClientState::Refused { message, .. })
                | Some(RemoteClientState::Error { message }) => return Err(message.clone()),
                _ => return Err(format!("not connected to {}", cred.origin)),
            };
            let req_id = s.next_rpc_id;
            s.next_rpc_id += 1;
            return Ok(RpcDispatchPlan::Remote {
                id: req_id,
                origin: cred.origin,
                token: cred.token,
                rpc_version,
            });
        }
        let ep = s
            .endpoint
            .as_ref()
            .ok_or_else(|| "orchestratord is not connected".to_string())?;
        let url = format!("http://127.0.0.1:{}/rpc", ep.port);
        let token = ep.token.as_str().to_string();
        let req_id = s.next_rpc_id;
        s.next_rpc_id += 1;
        Ok(RpcDispatchPlan::Local {
            id: req_id,
            url,
            token,
        })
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
        match self.resolve_rpc_target(target_id)? {
            RpcDispatchPlan::Local { id, url, token } => {
                self.send_rpc(id, &url, &token, method, params, None).await
            }
            RpcDispatchPlan::Remote {
                id,
                origin,
                token,
                rpc_version,
            } => remote_rpc(
                &self.http,
                &origin,
                &token,
                rpc_version,
                id,
                method,
                params,
                None,
            )
            .await
            .map_err(|e| match e {
                RemoteRpcError::Unauthorized(m)
                | RemoteRpcError::UpgradeRequired(m)
                | RemoteRpcError::Refused(m)
                | RemoteRpcError::Transport(m) => m,
            }),
        }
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
                .and_then(|v| daemon::extract_rpc_error_message(&v));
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

enum RpcDispatchPlan {
    Local {
        id: u64,
        url: String,
        token: String,
    },
    Remote {
        id: u64,
        origin: String,
        token: SecretToken,
        rpc_version: u32,
    },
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

struct AppRemoteEventsSink {
    app: AppHandle,
    target_id: String,
}

impl RemoteEventsSink for AppRemoteEventsSink {
    fn on_state(&self, next: RemoteClientState) {
        let state = self.app.state::<ShellState>();
        state.set_remote_state(&self.target_id, next);
        if state.active_target_id() == self.target_id {
            let _ = self.app.emit(events::DAEMON_STATUS_PUSH, &state.daemon_ui_status());
        }
        let _ = self.app.emit(events::TARGETS_PUSH, state.targets_snapshot());
    }

    fn on_event(&self, event: Value) {
        let state = self.app.state::<ShellState>();
        if state.active_target_id() != self.target_id {
            return;
        }
        if !state.wants_session_streams()
            && matches!(
                event.get("type").and_then(Value::as_str),
                Some("session.data" | "session.stream")
            )
        {
            return;
        }
        let _ = self.app.emit(events::DAEMON_EVENT_PUSH, event);
    }
}

fn open_remote_stream(app: &AppHandle, target_id: &str) {
    let state = app.state::<ShellState>();
    let Some(cred) = state.remote_credential(target_id) else {
        state.cancel_remote_stream();
        return;
    };
    let sink = Arc::new(AppRemoteEventsSink {
        app: app.clone(),
        target_id: target_id.to_string(),
    });
    let handle = spawn_remote_events_loop(RemoteEventsConfig {
        origin: cred.origin,
        token: cred.token,
        http: state.http.clone(),
        sink,
        backoff_ms: REMOTE_RECONNECT_BACKOFF_MS.to_vec(),
    });
    state.replace_remote_stream(handle);
}

fn local_hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Warmstart Desktop".to_string())
}

const TRAY_ICON_ID: &str = "warmstart-tray";
const TRAY_OPEN_ID: &str = "tray-open";
const TRAY_QUIT_ID: &str = "tray-quit";

fn sync_tray(app: &AppHandle, enabled: bool) {
    if !enabled {
        let _ = app.remove_tray_by_id(TRAY_ICON_ID);
        return;
    }
    if app.tray_by_id(TRAY_ICON_ID).is_some() {
        return;
    }
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let Ok(open_item) = MenuItem::with_id(app, TRAY_OPEN_ID, "Open Warmstart", true, None::<&str>)
    else {
        return;
    };
    let Ok(sep) = PredefinedMenuItem::separator(app) else {
        return;
    };
    let Ok(quit_item) =
        MenuItem::with_id(app, TRAY_QUIT_ID, "Quit and stop the daemon", true, None::<&str>)
    else {
        return;
    };
    let Ok(menu) = Menu::with_items(app, &[&open_item, &sep, &quit_item]) else {
        return;
    };

    let mut builder = TrayIconBuilder::with_id(TRAY_ICON_ID)
        .tooltip(APP_NAME)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            TRAY_OPEN_ID => focus_main_window(app),
            TRAY_QUIT_ID => {
                let handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    stop_daemon_and_quit(handle, "main".to_string()).await;
                });
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                focus_main_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    if let Err(err) = builder.build(app) {
        eprintln!("warning: failed to create system tray icon: {err}");
    }
}

async fn start_daemon_inner(app: &AppHandle) -> DaemonUiStatus {
    let status = start_daemon_attempt(app).await;
    if !matches!(status, DaemonUiStatus::Connected { .. }) {
        let state = app.state::<ShellState>();
        if state.active_target_id() == LOCAL_TARGET && state.data_dir.is_some() {
            let app_connected = app.clone();
            let app_retry = app.clone();
            state.startup_retry.schedule(
                move || app_connected.state::<ShellState>().has_local_endpoint(),
                move || {
                    let h = app_retry.clone();
                    async move {
                        let next = start_daemon_attempt(&h).await;
                        matches!(next, DaemonUiStatus::Connected { .. })
                    }
                },
            );
        }
    }
    status
}

async fn start_daemon_attempt(app: &AppHandle) -> DaemonUiStatus {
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
            state.startup_retry.note_connected();
            state.set_local_endpoint(endpoint.clone());
            let app_for_target = app.clone();
            let app_for_streams = app.clone();
            let sink = Arc::new(AppEventsSink { app: app.clone() });
            let handle = spawn_local_events_loop(EventsStreamConfig {
                initial_endpoint: endpoint,
                data_dir: Some(data_dir),
                http: state.http.clone(),
                active_target: Arc::new(move || {
                    app_for_target.state::<ShellState>().active_target_id()
                }),
                forward_session_streams: Arc::new(move || {
                    app_for_streams
                        .state::<ShellState>()
                        .wants_session_streams()
                }),
                sink,
                backoff_ms: WS_RECONNECT_BACKOFF_MS.to_vec(),
                health_timeout: Duration::from_secs(2),
            });
            state.replace_events_stream(handle);
        }
        Err(message) => {
            if is_headless() {
                eprintln!("Warmstart daemon startup failed: {message}");
            }
            state.clear_local_endpoint(Some(format!("{message} - retrying")));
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

pub fn is_headless_value(raw: Option<&str>) -> bool {
    raw.map(str::trim) == Some("1")
}

pub fn is_headless() -> bool {
    is_headless_value(std::env::var("WARMSTART_HEADLESS").ok().as_deref())
}

pub fn has_data_dir_override() -> bool {
    std::env::var("WARMSTART_DATA_DIR")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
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
        if !is_headless() {
            webview_mem::resume(&window);
            webview_mem::set_memory_target(&window, webview_mem::MemoryTarget::Normal);
        }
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
fn get_app_info(state: State<'_, ShellState>) -> AppInfo {
    state.app_info_snapshot()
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

fn tauri_window_theme(pref: ThemePreference) -> Option<tauri::Theme> {
    match pref {
        ThemePreference::System => None,
        ThemePreference::Light => Some(tauri::Theme::Light),
        ThemePreference::Dark => Some(tauri::Theme::Dark),
    }
}

fn sync_window_theme(app: &AppHandle, pref: ThemePreference) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_theme(tauri_window_theme(pref));
    }
}

#[tauri::command]
fn set_ui_settings(app: AppHandle, state: State<'_, ShellState>, patch: UiSettingsPatch) -> UiSettings {
    let updated = state.set_ui_settings_patch(patch);
    sync_tray(&app, updated.tray);
    sync_window_theme(&app, updated.theme);
    state.sleep.set_desired(updated.prevent_sleep);
    updated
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
    if id == LOCAL_TARGET {
        state.cancel_remote_stream();
    } else {
        open_remote_stream(&app, &id);
    }
    let _ = app.emit(events::TARGETS_PUSH, &next);
    let _ = app.emit(events::DAEMON_STATUS_PUSH, &state.daemon_ui_status());
    Ok(next)
}

#[tauri::command]
async fn pair_remote(
    app: AppHandle,
    state: State<'_, ShellState>,
    request: PairRemoteRequest,
) -> Result<TargetsState, String> {
    if !state.sealer.available() {
        return Err(
            "This computer cannot store the credential encrypted (no OS keychain is available), so pairing is refused rather than keeping it in plain text."
                .to_string(),
        );
    }
    let parsed = parse_desktop_pairing(&request.address, request.code.as_deref())?;
    {
        let s = state.inner.lock().expect("shell state mutex poisoned");
        if s.stored_remotes.iter().any(|r| r.origin == parsed.origin) {
            return Err(format!(
                "{} is already paired. Forget it first to pair it again.",
                parsed.origin
            ));
        }
    }
    let paired = pair_remote_exchange(&state.http, &parsed.origin, &parsed.code, &local_hostname())
        .await?;
    let label = request
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| default_remote_label(&parsed.origin));
    let next = state.insert_paired_remote(
        parsed.origin,
        label,
        paired.device_id,
        paired.token,
        unix_now_ms(),
    )?;
    let _ = app.emit(events::TARGETS_PUSH, &next);
    Ok(next)
}

#[tauri::command]
async fn forget_remote(
    app: AppHandle,
    state: State<'_, ShellState>,
    id: String,
) -> Result<TargetsState, String> {
    let was_active = state.active_target_id() == id;
    if was_active {
        if let Some(cred) = state.remote_credential(&id) {
            let rpc_ver = {
                let s = state.inner.lock().expect("shell state mutex poisoned");
                match s.remote_states.get(&id) {
                    Some(RemoteClientState::Connected { rpc_version, .. }) => Some(*rpc_version),
                    _ => None,
                }
            };
            if let Some(ver) = rpc_ver {
                let _ = remote_rpc(
                    &state.http,
                    &cred.origin,
                    &cred.token,
                    ver,
                    0,
                    "remote.revokeDevice",
                    Some(serde_json::json!({ "id": cred.device_id })),
                    Some(Duration::from_secs(5)),
                )
                .await;
            }
        }
        state.cancel_remote_stream();
    }
    let next = state.forget_remote_by_id(&id);
    let _ = app.emit(events::TARGETS_PUSH, &next);
    let _ = app.emit(events::DAEMON_STATUS_PUSH, &state.daemon_ui_status());
    Ok(next)
}

// ---------------------------------------------------------------------------- App Entrypoint

#[cfg_attr(mobile, tauri::mobile_entry_point)]
#[tauri::command]
fn window_minimize(window: tauri::WebviewWindow) -> Result<(), String> {
    window.minimize().map_err(|e| e.to_string())
}

#[tauri::command]
fn window_toggle_maximize(window: tauri::WebviewWindow) -> Result<bool, String> {
    let maximized = window.is_maximized().map_err(|e| e.to_string())?;
    if maximized {
        window.unmaximize().map_err(|e| e.to_string())?;
        Ok(false)
    } else {
        window.maximize().map_err(|e| e.to_string())?;
        Ok(true)
    }
}

#[tauri::command]
fn window_close(window: tauri::WebviewWindow) -> Result<(), String> {
    window.close().map_err(|e| e.to_string())
}

#[tauri::command]
fn window_is_maximized(window: tauri::WebviewWindow) -> Result<bool, String> {
    window.is_maximized().map_err(|e| e.to_string())
}

#[tauri::command]
fn set_session_stream_interest(state: State<'_, ShellState>, enabled: bool) {
    state.set_session_stream_interest(enabled);
}

pub fn isolated_webview_data_dir(
    data_dir: Option<&Path>,
    has_override: bool,
    existing_env: Option<&str>,
) -> Option<PathBuf> {
    if !has_override {
        return None;
    }
    if existing_env.is_some_and(|v| !v.trim().is_empty()) {
        return None;
    }
    data_dir.map(|dir| dir.join("ui").join("EBWebView"))
}

#[cfg(target_os = "windows")]
mod win_geometry {
    use std::ffi::c_void;

    use crate::windowstate::{
        OuterRect, WindowBounds, WindowFrameOffsets, WindowGeometryOps, WindowSnapshot,
    };

    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;

    #[repr(C)]
    #[derive(Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn GetWindowRect(hwnd: *mut c_void, lp_rect: *mut Rect) -> i32;
        fn GetClientRect(hwnd: *mut c_void, lp_rect: *mut Rect) -> i32;
        fn SetWindowPos(
            hwnd: *mut c_void,
            hwnd_insert_after: *mut c_void,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
    }

    struct Win32WindowOps<'a> {
        hwnd: *mut c_void,
        win: &'a tauri::WebviewWindow,
    }

    impl<'a> Win32WindowOps<'a> {
        fn new(win: &'a tauri::WebviewWindow) -> Result<Self, String> {
            let hwnd = win.hwnd().map_err(|e| format!("failed to read hwnd: {e}"))?;
            Ok(Self { hwnd: hwnd.0, win })
        }
    }

    impl WindowGeometryOps for Win32WindowOps<'_> {
        fn snapshot(&self) -> Option<WindowSnapshot> {
            let mut wr = Rect::default();
            let mut cr = Rect::default();
            // SAFETY: `self.hwnd` is a live top-level window handle for the duration of `setup`.
            let ok_wr = unsafe { GetWindowRect(self.hwnd, &mut wr) } != 0;
            let ok_cr = unsafe { GetClientRect(self.hwnd, &mut cr) } != 0;
            if !ok_wr || !ok_cr {
                return None;
            }
            let outer_w = wr.right - wr.left;
            let outer_h = wr.bottom - wr.top;
            let inner_w = cr.right - cr.left;
            let inner_h = cr.bottom - cr.top;
            if inner_w <= 0 || inner_h <= 0 {
                return None;
            }
            Some(WindowSnapshot {
                outer_x: wr.left,
                outer_y: wr.top,
                inner_width: inner_w as u32,
                inner_height: inner_h as u32,
                offsets: WindowFrameOffsets {
                    width: (outer_w - inner_w).max(0),
                    height: (outer_h - inner_h).max(0),
                },
            })
        }

        fn set_outer_rect(&mut self, rect: OuterRect) {
            // Synchronous SetWindowPos (no SWP_ASYNCWINDOWPOS) ensures WM_DPICHANGED
            // settles before the next pass measures frame offsets or maximize() captures
            // rcNormalPosition.
            // SAFETY: `self.hwnd` is a live top-level window handle owned by this thread.
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    std::ptr::null_mut(),
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }

        fn maximize(&mut self) {
            let _ = self.win.maximize();
        }
    }

    pub fn restore(win: &tauri::WebviewWindow, saved: WindowBounds) {
        match Win32WindowOps::new(win) {
            Ok(mut ops) => {
                crate::windowstate::restore_window_bounds(saved, &mut ops);
            }
            Err(_) => {
                let _ = win.set_position(tauri::Position::Physical(
                    tauri::PhysicalPosition::new(saved.x, saved.y),
                ));
                let _ = win.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(
                    saved.width,
                    saved.height,
                )));
                if saved.maximized {
                    let _ = win.maximize();
                }
            }
        }
    }
}

fn restore_main_window_bounds(win: &tauri::WebviewWindow, saved: windowstate::WindowBounds) {
    #[cfg(target_os = "windows")]
    {
        win_geometry::restore(win, saved);
    }
    #[cfg(not(target_os = "windows"))]
    {
        // Move to the target monitor first so any cross-DPI scale change settles before sizing.
        let _ = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
            saved.x, saved.y,
        )));
        let _ = win.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(
            saved.width,
            saved.height,
        )));
        if saved.maximized {
            let _ = win.maximize();
        }
    }
}

pub fn run() {
    let headless = is_headless();
    let isolated_profile = has_data_dir_override();
    let data_dir = resolve_data_dir();
    #[cfg(target_os = "windows")]
    if let Some(wv_dir) = isolated_webview_data_dir(
        data_dir.as_deref(),
        isolated_profile,
        std::env::var("WEBVIEW2_USER_DATA_FOLDER").ok().as_deref(),
    ) {
        // Must run before spawning the Tokio runtime so env mutation stays single-threaded.
        let _ = std::fs::create_dir_all(&wv_dir);
        std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", wv_dir);
    }

    // Keep the host shell's Tokio pool compact (2 worker threads vs CPU count).
    let _rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(16)
        .enable_all()
        .build()
        .expect("failed to build Warmstart Tauri Tokio runtime");
    tauri::async_runtime::set(_rt.handle().clone());

    let app_version = env!("WARMSTART_APP_VERSION").to_string();
    let shell_state = ShellState::new(app_version, data_dir.clone());
    if let Some(dir) = &data_dir {
        let _ = shell_state.load_local_endpoint_from_dir(dir);
    }

    let mut builder = tauri::Builder::default();
    if !headless && !isolated_profile {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            focus_main_window(app);
        }));
    }

    let app = builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .setup(move |app| {
            let handle = app.handle().clone();
            let state = app.state::<ShellState>();
            state.set_resource_dir(app.path().resource_dir().ok());

            let power_handle = handle.clone();
            state.power.set_on_change(Arc::new(move |next| {
                let _ = power_handle.emit(events::POWER_PUSH, &next);
            }));

            let initial_settings = state.get_ui_settings_copy();
            if !headless {
                if let Some(win) = app.get_webview_window("main") {
                    #[cfg(target_os = "linux")]
                    let _ = win.set_decorations(true);
                    if let Some(dir) = state.data_dir.as_deref() {
                        let monitors: Vec<windowstate::MonitorRect> = win
                            .available_monitors()
                            .unwrap_or_default()
                            .into_iter()
                            .map(|m| {
                                let pos = m.position();
                                let size = m.size();
                                windowstate::MonitorRect {
                                    x: pos.x,
                                    y: pos.y,
                                    width: size.width,
                                    height: size.height,
                                }
                            })
                            .collect();
                        if let Some(saved) = windowstate::read_window_bounds(dir, &monitors) {
                            restore_main_window_bounds(&win, saved);
                            state.seed_window_bounds(Some(saved));
                        } else if let (Ok(pos), Ok(size)) =
                            (win.outer_position(), win.inner_size())
                        {
                            let _ = state.record_window_geometry(
                                pos.x,
                                pos.y,
                                size.width,
                                size.height,
                                win.is_minimized().unwrap_or(false),
                                win.is_maximized().unwrap_or(false),
                            );
                        }
                    }
                    state.set_bounds_tracking_ready(true);
                    sync_window_theme(&handle, initial_settings.theme);
                    let _ = win.show();
                }
                sync_tray(&handle, initial_settings.tray);
            }
            state.sleep.set_desired(initial_settings.prevent_sleep);

            if let Some(ref updater) = state.updates {
                let upd_handle = handle.clone();
                updater.set_on_state(Arc::new(move |next_state, path| {
                    {
                        let st = upd_handle.state::<ShellState>();
                        let mut inner = st.inner.lock().expect("shell state mutex poisoned");
                        inner.update_state = next_state.clone();
                        inner.downloaded_update_path = path;
                    }
                    let _ = upd_handle.emit(events::UPDATE_PUSH, &next_state);
                }));
                if !headless && !isolated_profile && !cfg!(debug_assertions) {
                    let updater = Arc::clone(updater);
                    tauri::async_runtime::spawn(async move {
                        let _ = updater.check_and_download().await;
                    });
                }
            }

            let active = state.active_target_id();
            if active != LOCAL_TARGET {
                open_remote_stream(&handle, &active);
            }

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
                if headless {
                    eprintln!("Starting the Warmstart daemon from the headless desktop host");
                }
                let _ = start_daemon_inner(&startup_handle).await;
            });
            Ok(())
        })
        .on_window_event(move |window, event| match event {
            WindowEvent::Focused(focused) => {
                if window.label() != "main" || headless {
                    return;
                }
                if let Some(wv) = window.app_handle().get_webview_window(window.label()) {
                    if *focused {
                        webview_mem::resume(&wv);
                        webview_mem::set_memory_target(&wv, webview_mem::MemoryTarget::Normal);
                    } else {
                        webview_mem::set_memory_target(&wv, webview_mem::MemoryTarget::Low);
                    }
                }
            }
            WindowEvent::Resized(_) | WindowEvent::Moved(_) => {
                if window.label() != "main" {
                    return;
                }
                let app = window.app_handle().clone();
                let state = app.state::<ShellState>();
                if !state.bounds_tracking_ready.load(Ordering::SeqCst) || state.is_quitting() {
                    return;
                }
                let minimized = window.is_minimized().unwrap_or(false);
                if minimized && !headless && matches!(event, WindowEvent::Resized(_)) {
                    if let Some(wv) = app.get_webview_window(window.label()) {
                        webview_mem::set_memory_target(&wv, webview_mem::MemoryTarget::Low);
                    }
                }
                let (Ok(pos), Ok(size)) = (window.outer_position(), window.inner_size()) else {
                    return;
                };
                let maximized = window.is_maximized().unwrap_or(false);
                if let Some(gen) = state.record_window_geometry(
                    pos.x,
                    pos.y,
                    size.width,
                    size.height,
                    minimized,
                    maximized,
                ) {
                    let save_app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        save_app
                            .state::<ShellState>()
                            .persist_window_bounds_if_generation(Some(gen));
                    });
                }
            }
            WindowEvent::CloseRequested { api, .. } => {
                let app = window.app_handle().clone();
                let state = app.state::<ShellState>();
                state.flush_window_bounds();
                if state.is_quitting() {
                    return;
                }
                if state.get_ui_settings_copy().tray {
                    api.prevent_close();
                    let _ = window.hide();
                    if !headless {
                        if let Some(wv) = app.get_webview_window(window.label()) {
                            webview_mem::set_memory_target(&wv, webview_mem::MemoryTarget::Low);
                            webview_mem::try_suspend(&wv);
                        }
                    }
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
            window_minimize,
            window_toggle_maximize,
            window_close,
            window_is_maximized,
            set_session_stream_interest,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Warmstart Tauri shell");

    app.run(|app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            let state = app_handle.state::<ShellState>();
            state.flush_window_bounds();
            state.shutdown_background_tasks();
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
            device_id: "dev-1".to_string(),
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
    fn tauri_window_theme_maps_all_preferences() {
        assert_eq!(tauri_window_theme(ThemePreference::System), None);
        assert_eq!(tauri_window_theme(ThemePreference::Light), Some(tauri::Theme::Light));
        assert_eq!(tauri_window_theme(ThemePreference::Dark), Some(tauri::Theme::Dark));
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
        assert_eq!(local.can_store_credentials, state.sealer.available());

        // Fail-closed sealer must report canStoreCredentials = false and refuse sealing.
        let unavail = ShellState::new_with_deps(
            "0.3.18",
            None,
            Arc::new(OsPowerExecutor::new(node_platform_name())),
            Arc::new(keystore::UnavailableSealer::new("basic_text")),
        );
        assert!(!unavail.targets_snapshot().can_store_credentials);
        assert!(unavail
            .insert_paired_remote(
                "https://desk.tail.ts.net:8787".into(),
                "Desk".into(),
                "dev-1".into(),
                SecretToken::new("tok-secret"),
                1,
            )
            .is_err());

        let payload = NotificationActivatePayload {
            task_id: "t123".to_string(),
            target_id: LOCAL_TARGET.to_string(),
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["taskId"], "t123");
        assert_eq!(json["targetId"], LOCAL_TARGET);
    }

    #[test]
    fn is_headless_matches_exact_one_only() {
        assert!(is_headless_value(Some("1")));
        assert!(is_headless_value(Some(" 1 ")));
        assert!(!is_headless_value(Some("0")));
        assert!(!is_headless_value(Some("true")));
        assert!(!is_headless_value(Some("")));
        assert!(!is_headless_value(None));
    }

    #[test]
    fn isolated_webview_data_dir_applies_only_for_overridden_profile() {
        let dir = PathBuf::from("tmp-data");
        assert_eq!(
            isolated_webview_data_dir(Some(&dir), true, None),
            Some(dir.join("ui").join("EBWebView"))
        );
        assert_eq!(
            isolated_webview_data_dir(Some(&dir), true, Some("   ")),
            Some(dir.join("ui").join("EBWebView"))
        );
        assert_eq!(
            isolated_webview_data_dir(Some(&dir), true, Some("custom-wv")),
            None
        );
        assert_eq!(isolated_webview_data_dir(Some(&dir), false, None), None);
        assert_eq!(isolated_webview_data_dir(None, true, None), None);
    }

    #[test]
    fn app_info_uses_git_described_version_and_shell_state_flushes_window_bounds() {
        let embedded_ver = env!("WARMSTART_APP_VERSION");
        assert!(
            updates::parse_version(embedded_ver).is_some(),
            "WARMSTART_APP_VERSION '{embedded_ver}' must be valid semver"
        );
        let dev_ver = "0.3.18+84.gc61bbdcdd";
        let dir = std::env::temp_dir().join(format!(
            "warmstart-appinfo-winbounds-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let state = ShellState::new(dev_ver, Some(dir.clone()));
        let info = state.app_info_snapshot();
        assert_eq!(info.name, APP_NAME);
        assert_eq!(info.version, dev_ver);

        let monitor = windowstate::MonitorRect {
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
        };
        let gen = state
            .record_window_geometry(140, 90, 1600, 960, false, false)
            .expect("valid geometry should record a generation");
        state.persist_window_bounds_if_generation(Some(gen + 1));
        assert_eq!(windowstate::read_window_bounds(&dir, &[monitor]), None);

        state.flush_window_bounds();
        assert_eq!(
            windowstate::read_window_bounds(&dir, &[monitor]),
            Some(windowstate::WindowBounds {
                x: 140,
                y: 90,
                width: 1600,
                height: 960,
                maximized: false,
            })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
