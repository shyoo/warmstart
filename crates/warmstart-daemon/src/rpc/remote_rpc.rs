//! Daemon-owned lifecycle for the remote HTTP gateway and its local administration RPCs.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::{from_fn, Next};
use axum::response::IntoResponse;
use axum::Router;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use warmstart_db::Db;
use warmstart_protocol::{RpcId, RpcRequest, RpcResponse};
use warmstart_remote::config::{
    self, RemoteBind, RemoteConfig, RemoteListenerInfo, TailscaleStatus,
};
use warmstart_remote::devices::RemoteDeviceKind;
use warmstart_remote::server::{
    build_router, RemoteServerConfig, RemoteServerState, RpcDispatcher,
};
use warmstart_remote::state::RemoteStateManager;

use super::{dispatch_rpc_async, err_str, opt_bool, opt_str, req_str, rpc_handler, RpcState};
use crate::performance::now_ms;

pub struct RemoteRpcState {
    manager: Arc<RemoteStateManager>,
    router: OnceLock<Router>,
    listener: Mutex<Option<RemoteListener>>,
}

struct RemoteListener {
    requested: SocketAddr,
    bound: SocketAddr,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl RemoteRpcState {
    pub fn new(db: Arc<Db>) -> Self {
        Self {
            manager: Arc::new(RemoteStateManager::new(db)),
            router: OnceLock::new(),
            listener: Mutex::new(None),
        }
    }

    pub(crate) async fn start(&self, state: &Arc<RpcState>) -> Result<(), String> {
        // Keep the router (and its pairing rate limiter) across listener rebinds.
        self.router.get_or_init(|| {
            build_router(Arc::new(RemoteServerState::new(
                Arc::clone(&self.manager),
                Arc::new(DaemonDispatcher(Arc::downgrade(state))),
                RemoteServerConfig {
                    mobile_dir: mobile_dir(&state.data_dir),
                    app_version: state.version.clone(),
                    // This socket serves HTTP. Desktop admission requires actual TLS.
                    encrypted: false,
                },
            )))
        });
        let mut listener = self.listener.lock().await;
        self.refresh(state, &mut listener, false).await
    }

    pub(crate) async fn shutdown(&self) {
        let mut listener = self.listener.lock().await;
        self.stop_listener(&mut listener).await;
    }

    async fn stop_listener(&self, listener: &mut Option<RemoteListener>) {
        self.manager
            .set_listener_info(RemoteListenerInfo::default());
        if let Some(live) = listener.as_mut() {
            live.stop.send_replace(true);
            let _ = (&mut live.task).await;
            *listener = None;
        }
    }

    fn config(&self) -> Result<RemoteConfig, String> {
        let mut cfg = self.manager.config().map_err(err_str)?;
        // The shared config reserves zero for invalid user-facing ports. The daemon also
        // accepts it as an explicit request for an OS-assigned port and reports the live port.
        let (bind, port) = self
            .manager
            .db()
            .read(|conn| {
                let value = |key| {
                    let mut stmt = conn.prepare("select value from remote_config where key = ?")?;
                    let mut rows = stmt.query((key,))?;
                    rows.next()?.map(|row| row.get::<_, String>(0)).transpose()
                };
                Ok((value("bind")?, value("port")?))
            })
            .map_err(err_str)?;
        // Earlier Rust builds wrote bind modes as bare strings.
        if let Some(bind) = bind.and_then(|raw| RemoteBind::parse(&raw).ok()) {
            cfg.bind = bind;
        }
        if port
            .as_deref()
            .and_then(|raw| serde_json::from_str::<u16>(raw).ok())
            == Some(0)
        {
            cfg.port = 0;
        }
        Ok(cfg)
    }

    fn status(&self, listener: &Option<RemoteListener>) -> Result<Value, String> {
        let cfg = self.config()?;
        let mut status = self.manager.status().map_err(err_str)?;
        status.bind = cfg.bind;
        status.port = cfg.port;
        if let Some(live) = listener.as_ref().filter(|live| !live.task.is_finished()) {
            status.port = live.bound.port();
        } else {
            status.listening = false;
            status.secure = false;
            status.urls.clear();
        }
        let mut result = serde_json::to_value(&status).map_err(err_str)?;
        result["running"] = json!(status.listening);
        Ok(result)
    }

    async fn refresh(
        &self,
        state: &RpcState,
        listener: &mut Option<RemoteListener>,
        recheck: bool,
    ) -> Result<(), String> {
        let cfg = self.config()?;
        let enabled = config::remote_listening(&cfg) && !*state.shutdown_tx.borrow();
        let (tail_ip, tailscale) = if (enabled || recheck) && cfg.bind.allows_tls() {
            probe_tailscale().await
        } else {
            (None, None)
        };

        let ip = match cfg.bind {
            RemoteBind::Loopback => Some(Ipv4Addr::LOCALHOST),
            RemoteBind::Lan | RemoteBind::Both => Some(Ipv4Addr::UNSPECIFIED),
            RemoteBind::Tailscale => tail_ip,
        };
        let mut info = RemoteListenerInfo {
            tailscale,
            ..Default::default()
        };
        if !enabled || *state.shutdown_tx.borrow() || ip.is_none() {
            self.stop_listener(listener).await;
            self.manager.set_listener_info(info);
            return Ok(());
        }
        let requested = SocketAddr::from((ip.expect("bind address available"), cfg.port));
        if !listener
            .as_ref()
            .is_some_and(|live| live.requested == requested && !live.task.is_finished())
        {
            self.stop_listener(listener).await;
            self.manager.set_listener_info(info.clone());
            let router = self
                .router
                .get()
                .ok_or("remote server is not initialized")?;
            let mut daemon_shutdown = state.shutdown_tx.subscribe();
            if *daemon_shutdown.borrow() {
                return Ok(());
            }
            let socket = TcpListener::bind(requested)
                .await
                .map_err(|err| format!("could not bind remote listener: {}", err.kind()))?;
            let bound = socket.local_addr().map_err(err_str)?;
            let (stop, mut stopping) = watch::channel(false);
            let request_stop = stopping.clone();
            let router = router.clone().layer(from_fn(move |req: Request, next: Next| {
                let mut stopping = request_stop.clone();
                async move {
                    // A client can stall while streaming a body. End such requests when the
                    // listener drains so rebind and daemon shutdown cannot hang on a client.
                    tokio::select! {
                        biased;
                        _ = stopping.wait_for(|stop| *stop) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        response = next.run(req) => response,
                    }
                }
            }));
            let task = tokio::spawn(async move {
                let shutdown = async move {
                    tokio::select! {
                        _ = stopping.wait_for(|stop| *stop) => {}
                        _ = daemon_shutdown.wait_for(|stop| *stop) => {}
                    }
                };
                if axum::serve(
                    socket,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(shutdown)
                .await
                .is_err()
                {
                    tracing::warn!("remote HTTP listener exited with an error");
                }
            });
            *listener = Some(RemoteListener {
                requested,
                bound,
                stop,
                task,
            });
        }

        let port = listener.as_ref().expect("listener started").bound.port();
        info.listening = true;
        if let Some(ip) = tail_ip {
            info.urls.push(format!("http://{ip}:{port}"));
        }
        if cfg.bind != RemoteBind::Tailscale {
            let ip = if cfg.bind == RemoteBind::Loopback {
                Ipv4Addr::LOCALHOST
            } else {
                lan_address().unwrap_or(Ipv4Addr::LOCALHOST)
            };
            let url = format!("http://{ip}:{port}");
            if !info.urls.contains(&url) {
                info.urls.push(url);
            }
        }
        self.manager.set_listener_info(info);
        Ok(())
    }
}

fn mobile_dir(data_dir: &Path) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    let cwd = std::env::current_dir().ok();
    mobile_dir_from(data_dir, exe.as_deref(), cwd.as_deref())
}

fn mobile_dir_from(data_dir: &Path, exe: Option<&Path>, cwd: Option<&Path>) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(exe) = exe {
        if let Some(parent) = exe.parent() {
            // Windows Tauri installs bundled resources beside warmstart-daemon.exe.
            candidates.push(parent.join("mobile"));
            candidates.push(parent.join("resources").join("mobile"));
            if let Some(grandparent) = parent.parent() {
                // macOS Tauri bundle: Contents/MacOS/warmstart-daemon -> Contents/Resources/mobile.
                candidates.push(grandparent.join("Resources").join("mobile"));
                candidates.push(grandparent.join("resources").join("mobile"));
                candidates.push(grandparent.join("mobile"));
            }
        }
    }
    if let Some(cwd) = cwd {
        candidates.push(cwd.join("out/mobile"));
    }
    if let Some(exe) = exe {
        candidates.extend(exe.ancestors().skip(1).map(|dir| dir.join("out/mobile")));
    }
    let data_dir = data_dir.canonicalize().ok()?;
    candidates
        .into_iter()
        .filter_map(|path| path.canonicalize().ok())
        .find(|path| {
            !warmstart_os::fspath::within_path(&data_dir, path)
                && path.join("index.html").canonicalize().is_ok_and(|index| {
                    index.is_file() && warmstart_os::fspath::within_path(path, &index)
                })
        })
}

fn lan_address() -> Option<Ipv4Addr> {
    // UDP connect asks the OS which source address it would use, without sending a packet.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect(("192.0.2.1", 9)).ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(addr) => Some(*addr.ip()),
        SocketAddr::V6(_) => None,
    }
}

async fn probe_tailscale() -> (Option<Ipv4Addr>, Option<TailscaleStatus>) {
    let executable = warmstart_os::which::which("tailscale");
    let mut info = TailscaleStatus {
        installed: executable.is_some(),
        hostname: None,
        cert_available: false,
        error: None,
        cert_error: None,
        cert_timed_out: false,
    };
    let Some(executable) = executable else {
        info.error = Some("Tailscale is unavailable".into());
        return (None, Some(info));
    };

    let mut command = tokio::process::Command::new(executable);
    command
        .args(["ip", "-4"])
        .env_clear()
        .envs(warmstart_os::spawn_env::spawn_env())
        .kill_on_drop(true);
    #[cfg(windows)]
    warmstart_os::spawn_env::hide_window(command.as_std_mut());
    let output = tokio::time::timeout(Duration::from_secs(2), command.output()).await;
    let ip = match output {
        Ok(Ok(output)) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<Ipv4Addr>()
            .ok(),
        _ => None,
    }
    .filter(|ip| {
        let [first, second, ..] = ip.octets();
        first == 100 && (64..128).contains(&second)
    });
    if ip.is_none() {
        info.error = Some("Tailscale IPv4 address is unavailable".into());
    }
    (ip, Some(info))
}

struct DaemonDispatcher(Weak<RpcState>);

impl RpcDispatcher for DaemonDispatcher {
    fn has_method(&self, method: &str) -> bool {
        // The router applies phone policy or the desktop TLS and version gate first.
        !matches!(
            method,
            "project.poolStorage" | "daemon.shutdown" | "daemon.stop"
        ) && rpc_handler(method).is_some()
    }

    fn call(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + '_>> {
        let state = self.0.upgrade();
        let request = RpcRequest {
            id: RpcId::Number(0),
            method: method.to_owned(),
            params,
        };
        Box::pin(async move {
            let state = state.ok_or("daemon is unavailable")?;
            if !self.has_method(&request.method) || *state.shutdown_tx.borrow() {
                return Err("remote RPC unavailable".into());
            }
            let validate_db = Arc::clone(&state.db);
            let validate_req = request.clone();
            tokio::task::spawn_blocking(move || validate_remote_task_params(&validate_db, &validate_req))
                .await
                .map_err(|_| "remote RPC failed".to_owned())??;
            match dispatch_rpc_async(&state, &request).await.1 {
                RpcResponse::Ok(response) => Ok(response.result),
                RpcResponse::Err(_) => Err("remote RPC failed".into()),
            }
        })
    }
}

fn validate_remote_task_params(db: &Db, request: &RpcRequest) -> Result<(), String> {
    // The Rust handlers also accept internal controls for task creation and lifecycle.
    let denied = match request.method.as_str() {
        "task.create" => &[
            "id",
            "createdBy",
            "mandate",
            "budget",
            "requires",
            "status",
            "branch",
        ][..],
        "task.update" => &["status"][..],
        _ => return Ok(()),
    };
    let Some(params) = request.params.as_ref() else {
        return Ok(());
    };
    if denied.iter().any(|key| params.get(key).is_some()) {
        return Err("remote task parameters are not allowed".into());
    }

    // The router checks the primary task/project. References in the same request also
    // have to belong to exposed projects before the local handler can link them.
    let parent = params.get("parentTaskId").and_then(Value::as_str);
    let dependencies = params.get("dependsOn").and_then(Value::as_array);
    let referenced = parent
        .into_iter()
        .chain(dependencies.into_iter().flatten().filter_map(Value::as_str));
    for id in referenced {
        if !warmstart_remote::policy::project_enabled_for_task(db, id).unwrap_or(false) {
            return Err("referenced task is unavailable".into());
        }
    }
    Ok(())
}

pub(crate) async fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    let remote = &state.remote_state;
    let manager = &remote.manager;
    let mut listener = remote.listener.lock().await;
    let enabled =
        || opt_bool(params, "enabled").ok_or_else(|| "missing boolean 'enabled' param".to_owned());
    let now = now_ms();
    if method != "remote.status" && *state.shutdown_tx.borrow() {
        return Err("daemon is shutting down".into());
    }
    match method {
        "remote.status" => return remote.status(&listener),
        "remote.setEnabled" => {
            config::set_enabled(manager.db(), enabled()?, now).map_err(err_str)?;
        }
        "remote.setBind" => {
            let bind = match params.and_then(|p| p.get("bind")) {
                None => remote.config()?.bind,
                Some(value) => value
                    .as_str()
                    .and_then(|raw| RemoteBind::parse(raw).ok())
                    .ok_or("unsupported remote bind mode")?,
            };
            let port = params
                .and_then(|p| p.get("port"))
                .map(|value| {
                    value
                        .as_u64()
                        .and_then(|port| u16::try_from(port).ok())
                        .ok_or("invalid remote port")
                })
                .transpose()?;
            if port == Some(0) {
                set_ephemeral_bind(manager.db(), bind, now)?;
            } else {
                config::set_bind(manager.db(), bind, port, now).map_err(err_str)?;
            }
        }
        "remote.setDesktopsEnabled" => {
            config::set_desktops_enabled(manager.db(), enabled()?, now).map_err(err_str)?;
        }
        "remote.setProject" => {
            manager
                .set_project(req_str(params, "projectId")?, enabled()?, now)
                .map_err(err_str)?;
        }
        "remote.pairingCode" => {
            let kind = match opt_str(params, "kind").unwrap_or("phone") {
                "phone" => RemoteDeviceKind::Phone,
                "desktop" => RemoteDeviceKind::Desktop,
                _ => return Err("invalid pairing device kind".into()),
            };
            if kind == RemoteDeviceKind::Phone
                && (!manager.config().map_err(err_str)?.enabled
                    || !listener
                        .as_ref()
                        .is_some_and(|live| !live.task.is_finished()))
            {
                return Err("enable the remote phone listener before pairing".into());
            }
            let response = manager.pairing_code(kind, now).map_err(err_str)?;
            return serde_json::to_value(response).map_err(err_str);
        }
        "remote.revokeDevice" => {
            let id = req_str(params, "id")?;
            let revoked = manager.revoke_device(id).map_err(err_str)?;
            let status = remote.status(&listener)?;
            state.broadcast(&json!({ "type": "remote.changed", "status": status }));
            return Ok(json!({ "ok": true, "revoked": revoked, "id": id }));
        }
        "remote.recheck" => {}
        _ => return Err("unknown remote method".into()),
    }
    let result = remote
        .refresh(state, &mut listener, method == "remote.recheck")
        .await;
    let status = remote.status(&listener)?;
    state.broadcast(&json!({ "type": "remote.changed", "status": status }));
    result.map(|()| status)
}

fn set_ephemeral_bind(db: &Db, bind: RemoteBind, now: i64) -> Result<(), String> {
    let bind = serde_json::to_string(&bind).map_err(err_str)?;
    db.write(|tx| {
        tx.execute(
            "insert into remote_config (key, value, updated_at) values ('bind', ?, ?), ('port', '0', ?)
             on conflict(key) do update set value = excluded.value, updated_at = excluded.updated_at",
            (bind, now, now),
        )?;
        Ok(())
    }).map_err(err_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_dir_discovers_windows_and_macos_tauri_bundles_and_rejects_data_dir() {
        let root = std::env::temp_dir().join(format!(
            "warmstart-mobile-dir-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let data_dir = root.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        // Windows Tauri layout: <install>/warmstart-daemon.exe + <install>/mobile/index.html
        let win_app = root.join("win-app");
        let win_mobile = win_app.join("mobile");
        std::fs::create_dir_all(&win_mobile).unwrap();
        std::fs::write(win_mobile.join("index.html"), "<html>win</html>").unwrap();
        let win_exe = win_app.join("warmstart-daemon.exe");
        let found_win = mobile_dir_from(&data_dir, Some(&win_exe), None).unwrap();
        assert!(warmstart_os::fspath::same_path(
            &found_win,
            win_mobile.canonicalize().unwrap()
        ));

        // macOS Tauri layout: Contents/MacOS/warmstart-daemon + Contents/Resources/mobile/index.html
        let mac_contents = root.join("Warmstart.app").join("Contents");
        let mac_mobile = mac_contents.join("Resources").join("mobile");
        std::fs::create_dir_all(&mac_mobile).unwrap();
        std::fs::write(mac_mobile.join("index.html"), "<html>mac</html>").unwrap();
        let mac_exe = mac_contents.join("MacOS").join("warmstart-daemon");
        let found_mac = mobile_dir_from(&data_dir, Some(&mac_exe), None).unwrap();
        assert!(warmstart_os::fspath::same_path(
            &found_mac,
            mac_mobile.canonicalize().unwrap()
        ));

        // A mobile/ folder inside data_dir must be rejected.
        let unsafe_mobile = data_dir.join("mobile");
        std::fs::create_dir_all(&unsafe_mobile).unwrap();
        std::fs::write(unsafe_mobile.join("index.html"), "<html>bad</html>").unwrap();
        let unsafe_exe = data_dir.join("warmstart-daemon.exe");
        assert!(mobile_dir_from(&data_dir, Some(&unsafe_exe), None).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }
}
