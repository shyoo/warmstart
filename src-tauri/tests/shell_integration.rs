//! Tier 3b — Real Tauri host integration tests driving `warmstart_tauri_lib` against a live
//! `warmstart-daemon` binary (and a loopback HTTP/WS mock remote server).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use warmstart_tauri_lib::daemon::{
    extract_rpc_error_message, is_high_volume_session_event_json, read_endpoint_file,
    spawn_local_events_loop, DaemonEndpointRecord, EventsSink, EventsStreamConfig, RoutedEvent,
    SecretToken,
};
use warmstart_tauri_lib::remoteclient::{
    hello_remote, pair_remote_exchange, remote_rpc, RemoteRpcError,
};
use warmstart_tauri_lib::{DaemonUiStatus, LOCAL_TARGET};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "ws-tauri-integ-{tag}-{}",
            uuid::Uuid::new_v4().simple()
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

fn find_daemon_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("WARMSTART_TEST_DAEMON_BIN") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let name = format!("warmstart-daemon{ext}");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for profile in ["debug", "release"] {
        let p = root.join("target").join(profile).join(&name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn require_daemon_binary() -> Option<PathBuf> {
    if let Some(p) = find_daemon_binary() {
        return Some(p);
    }
    if std::env::var("WARMSTART_REQUIRE_DAEMON").as_deref() == Ok("1") {
        panic!("WARMSTART_REQUIRE_DAEMON=1 set, but warmstart-daemon binary was not found (run npm run build:rust)");
    }
    eprintln!("SKIP: warmstart-daemon binary not built yet (run npm run build:rust)");
    None
}

struct LiveDaemon {
    child: std::process::Child,
    endpoint: DaemonEndpointRecord,
    raw_token: String,
    data_dir: PathBuf,
}

impl LiveDaemon {
    async fn start(bin: &Path, data_dir: &Path) -> Self {
        let mut child = Command::new(bin)
            .env("WARMSTART_DATA_DIR", data_dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn warmstart-daemon");

        let deadline = Instant::now() + Duration::from_secs(15);
        let (endpoint, raw_token) = loop {
            if let Ok(Some(ep)) = read_endpoint_file(data_dir) {
                let raw_json: Value = serde_json::from_str(
                    &std::fs::read_to_string(data_dir.join("orchestratord.json")).unwrap(),
                )
                .unwrap();
                let tok = raw_json["token"].as_str().unwrap().to_string();
                break (ep, tok);
            }
            if let Ok(Some(status)) = child.try_wait() {
                panic!("warmstart-daemon exited early: {status}");
            }
            assert!(Instant::now() < deadline, "timed out waiting for orchestratord.json");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        Self {
            child,
            endpoint,
            raw_token,
            data_dir: data_dir.to_path_buf(),
        }
    }

    async fn rpc_raw(&self, method: &str, params: Value) -> (reqwest::StatusCode, Value) {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://127.0.0.1:{}/rpc", self.endpoint.port);
        let resp = http
            .post(url)
            .bearer_auth(&self.raw_token)
            .json(&json!({ "id": 1, "method": method, "params": params }))
            .send()
            .await
            .expect("send rpc");
        let status = resp.status();
        let body: Value = resp.json().await.expect("parse json");
        (status, body)
    }

    async fn shutdown(mut self) {
        let _ = self.rpc_raw("daemon.shutdown", json!({})).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = std::fs::remove_file(self.data_dir.join("orchestratord.json"));
    }
}

struct RecordingSink {
    events: Mutex<Vec<Value>>,
    statuses: Mutex<Vec<DaemonUiStatus>>,
    revalidated: Mutex<Vec<u16>>,
}

impl RecordingSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            statuses: Mutex::new(Vec::new()),
            revalidated: Mutex::new(Vec::new()),
        })
    }
}

impl EventsSink for RecordingSink {
    fn on_routed_event(&self, event: RoutedEvent) {
        if let RoutedEvent::ActiveDaemonEvent(ev) = event {
            self.events.lock().unwrap().push(ev);
        }
    }

    fn on_status_change(&self, status: DaemonUiStatus) {
        self.statuses.lock().unwrap().push(status);
    }

    fn on_endpoint_revalidated(&self, endpoint: DaemonEndpointRecord) {
        self.revalidated.lock().unwrap().push(endpoint.port);
    }

    fn on_endpoint_lost(&self) {}
}

#[tokio::test]
async fn shell_integration_events_error_extraction_and_restart_revalidation() {
    let Some(bin) = require_daemon_binary() else {
        return;
    };
    let tmp = TempDir::new("local");
    let d1 = LiveDaemon::start(&bin, &tmp.0).await;

    // 1. SecretToken redaction invariant.
    let debug_ep = format!("{:?}", d1.endpoint);
    assert!(
        !debug_ep.contains(&d1.raw_token),
        "DaemonEndpointRecord Debug leaked raw bearer token!"
    );

    // 2. HTTP 404 daemon error envelope preserves exact error message (not "HTTP 404").
    let (status_404, body_404) = d1.rpc_raw("nope.method", json!({})).await;
    assert_eq!(status_404, reqwest::StatusCode::NOT_FOUND);
    assert_eq!(
        extract_rpc_error_message(&body_404).as_deref(),
        body_404["error"]["message"].as_str(),
        "extract_rpc_error_message must unwrap object envelope from real daemon: {body_404}"
    );

    // 3. Connect Tauri local events loop and assert live task.changed delivery.
    let sink = RecordingSink::new();
    let interest = Arc::new(AtomicBool::new(false));
    let interest_cb = Arc::clone(&interest);
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let handle = spawn_local_events_loop(EventsStreamConfig {
        initial_endpoint: d1.endpoint.clone(),
        data_dir: Some(tmp.0.clone()),
        http,
        active_target: Arc::new(|| LOCAL_TARGET.to_string()),
        forward_session_streams: Arc::new(move || interest_cb.load(Ordering::Acquire)),
        sink: Arc::clone(&sink) as Arc<dyn EventsSink>,
        backoff_ms: vec![50, 100],
        health_timeout: Duration::from_secs(2),
    });

    // Wait for WS connected status.
    let conn_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < conn_deadline {
        if sink
            .statuses
            .lock()
            .unwrap()
            .iter()
            .any(|s| matches!(s, DaemonUiStatus::Connected { .. }))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let (st, created) = d1
        .rpc_raw("task.create", json!({ "title": "Tauri shell event check" }))
        .await;
    assert!(st.is_success() && created["ok"] == true, "task.create: {created}");

    let ev_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < ev_deadline {
        if sink
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|ev| ev["type"] == "task.changed" && ev["task"]["title"] == "Tauri shell event check")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        sink.events
            .lock()
            .unwrap()
            .iter()
            .any(|ev| ev["type"] == "task.changed" && ev["task"]["title"] == "Tauri shell event check"),
        "expected task.changed event via Tauri events loop"
    );

    // High-volume event gating predicate sanity.
    assert!(is_high_volume_session_event_json(r#"{"type":"session.data","data":"x"}"#));
    assert!(is_high_volume_session_event_json(r#"{"type":"session.stream","line":{}}"#));
    assert!(!is_high_volume_session_event_json(r#"{"type":"task.changed","task":{}}"#));

    // 4. Restart daemon on same data_dir (new ephemeral port & token) and confirm revalidation.
    let old_port = d1.endpoint.port;
    d1.shutdown().await;
    let d2 = LiveDaemon::start(&bin, &tmp.0).await;
    let reval_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < reval_deadline {
        if sink.revalidated.lock().unwrap().contains(&d2.endpoint.port) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        sink.revalidated.lock().unwrap().contains(&d2.endpoint.port)
            || d2.endpoint.port == old_port,
        "expected endpoint revalidation for restarted daemon port {}",
        d2.endpoint.port
    );

    handle.shutdown().await;
    d2.shutdown().await;
}

#[tokio::test]
async fn shell_integration_remote_pair_rpc_and_errors() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let origin = format!("http://127.0.0.1:{port}");
    const SECRET: &str = "remote-secret-value-xyz-999";

    let server = tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            let (status, body) = if first.starts_with("GET /remote/hello") {
                (
                    "200 OK",
                    json!({ "app": "warmstart", "appVersion": "0.3.18", "rpc": { "min": 1, "max": 1 } })
                        .to_string(),
                )
            } else if first.starts_with("POST /remote/pair") {
                (
                    "200 OK",
                    json!({ "kind": "desktop", "token": SECRET, "deviceId": "dev-1" }).to_string(),
                )
            } else if first.starts_with("POST /remote/rpc") {
                if req.contains("bogus.remote") {
                    (
                        "404 Not Found",
                        json!({ "ok": false, "error": { "message": "remote method not found" } })
                            .to_string(),
                    )
                } else {
                    ("200 OK", json!({ "ok": true, "result": { "pong": true } }).to_string())
                }
            } else {
                ("404 Not Found", json!({ "error": "not found" }).to_string())
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let (hello, _) = hello_remote(&http, &origin).await.expect("hello");
    assert_eq!(hello.app, "warmstart");

    let paired = pair_remote_exchange(&http, &origin, "ABCD-1234", "Test Desktop")
        .await
        .expect("pair");
    assert!(!format!("{paired:?}").contains(SECRET));

    let ok_res = remote_rpc(&http, &origin, &paired.token, 1, 1, "daemon.ping", None, None)
        .await
        .expect("remote ok");
    assert_eq!(ok_res["pong"], true);

    let err_res = remote_rpc(&http, &origin, &paired.token, 1, 2, "bogus.remote", None, None)
        .await
        .unwrap_err();
    match err_res {
        RemoteRpcError::Refused(msg) => {
            assert!(msg.contains("remote method not found"), "got: {msg}");
            assert!(!msg.contains(SECRET));
        }
        other => panic!("expected Refused, got {other:?}"),
    }

    let _ = SecretToken::new("unused");
    server.abort();
}
