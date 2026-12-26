//! Wave 7 integration tests covering daily file logging (`<dataDir>/logs/orchestratord-YYYY-MM-DD.log`),
//! startup diagnostics, fatal startup error logging, and `log.files` / `log.tail` RPC parity.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::lifecycle::start_daemon_with_file_logging;
use warmstart_daemon::{read_endpoint, DaemonConfig};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w7-{tag}-{}-{}",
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

fn repo_costmodels_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels")
}

async fn start_test_daemon(tmp: &TempDir) -> warmstart_daemon::RunningDaemon {
    start_daemon_with_file_logging(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        token: None,
        version: "0.3.18-w7".to_string(),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
    })
    .await
    .expect("start daemon")
}

async fn rpc_ok(
    client: &reqwest::Client,
    port: u16,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> Value {
    let mut body = json!({ "id": Uuid::new_v4().to_string(), "method": method });
    if let Some(p) = params {
        body["params"] = p;
    }
    let resp = client
        .post(format!("http://127.0.0.1:{port}/rpc"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("rpc send");
    assert_eq!(resp.status(), reqwest::StatusCode::OK, "rpc {method}");
    let val = resp.json::<Value>().await.expect("rpc json");
    assert_eq!(val["ok"], true, "expected ok for {method}, got: {val}");
    val["result"].clone()
}

fn is_daily_log_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("orchestratord-") else {
        return false;
    };
    let Some(date) = rest.strip_suffix(".log") else {
        return false;
    };
    let b = date.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn is_iso_utc_ms_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 24
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'.'
        && b[23] == b'Z'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[11..13].iter().all(u8::is_ascii_digit)
        && b[14..16].iter().all(u8::is_ascii_digit)
        && b[17..19].iter().all(u8::is_ascii_digit)
        && b[20..23].iter().all(u8::is_ascii_digit)
}

fn find_daily_log(logs_dir: &Path) -> (String, PathBuf) {
    let entries = std::fs::read_dir(logs_dir).expect("read logs dir");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_daily_log_name(&name) {
            return (name, entry.path());
        }
    }
    panic!("no orchestratord-YYYY-MM-DD.log found in {}", logs_dir.display());
}

#[tokio::test]
async fn daily_log_file_created_on_startup_and_served_by_log_rpcs() {
    let tmp = TempDir::new("startup");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let tok = daemon.token.clone();

    let logs_dir = tmp.0.join("logs");
    assert!(logs_dir.is_dir(), "expected logs dir to exist at {}", logs_dir.display());

    let (daily_name, daily_path) = find_daily_log(&logs_dir);
    let content = std::fs::read_to_string(&daily_path).expect("read daily log");
    let ready_needle = format!("orchestratord 0.3.18-w7 ready on 127.0.0.1:{port}");
    assert!(
        content.contains(&ready_needle),
        "expected ready line containing '{ready_needle}', got:\n{content}"
    );
    assert!(
        content.contains("scheduler started"),
        "expected 'scheduler started' line, got:\n{content}"
    );

    let files_res = rpc_ok(&client, port, &tok, "log.files", None).await;
    assert!(
        files_res["directory"]
            .as_str()
            .is_some_and(|d| d.ends_with("logs")),
        "unexpected log.files directory: {files_res}"
    );
    let files = files_res["files"].as_array().expect("log.files array");
    let entry = files
        .iter()
        .find(|f| f["name"].as_str() == Some(daily_name.as_str()))
        .expect("daily log present in log.files");
    assert!(entry["bytes"].as_u64().unwrap_or(0) > 0);
    assert!(entry["modifiedAt"].as_i64().unwrap_or(0) > 0);

    let tail_default = rpc_ok(&client, port, &tok, "log.tail", None).await;
    let tail_default_arr = tail_default.as_array().expect("log.tail array");
    assert!(
        tail_default_arr.iter().any(|e| {
            e["level"] == "info"
                && e["ts"].as_i64().unwrap_or(0) > 0
                && e["message"]
                    .as_str()
                    .is_some_and(|m| m.contains(&ready_needle))
        }),
        "expected ready entry in default log.tail: {tail_default}"
    );
    assert!(
        tail_default_arr.iter().any(|e| {
            e["level"] == "info"
                && e["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("scheduler started"))
        }),
        "expected scheduler started entry in default log.tail: {tail_default}"
    );

    let tail_named = rpc_ok(
        &client,
        port,
        &tok,
        "log.tail",
        Some(json!({ "file": daily_name, "level": "info" })),
    )
    .await;
    assert!(
        tail_named
            .as_array()
            .is_some_and(|arr| arr.len() >= 2),
        "expected at least 2 info entries in named log.tail: {tail_named}"
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn daemon_binary_writes_startup_logs_before_endpoint_publish() {
    let tmp = TempDir::new("binary");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_warmstart-daemon"));
    for (k, _) in std::env::vars_os() {
        let upper = k.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with("WARMSTART_")
            || upper.starts_with("AGENTYARD_")
            || upper.starts_with("MULTI_AGENT_CONTROLLER_")
        {
            cmd.env_remove(k);
        }
    }
    cmd.env("WARMSTART_DATA_DIR", &tmp.0);
    let mut child = cmd.spawn().expect("spawn warmstart-daemon binary");

    let endpoint_path = tmp.0.join("orchestratord.json");
    let deadline = Instant::now() + Duration::from_secs(10);
    let endpoint = loop {
        if let Some(ep) = read_endpoint(&endpoint_path) {
            break ep;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not publish orchestratord.json within 10s"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    let logs_dir = tmp.0.join("logs");
    let (daily_name, _) = find_daily_log(&logs_dir);

    let client = reqwest::Client::new();
    let files_res = rpc_ok(&client, endpoint.port, &endpoint.token, "log.files", None).await;
    assert!(
        files_res["files"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|f| f["name"].as_str() == Some(&daily_name))),
        "expected daily log '{daily_name}' in log.files: {files_res}"
    );

    let ready_needle = format!("ready on 127.0.0.1:{}", endpoint.port);
    let tail_res = rpc_ok(&client, endpoint.port, &endpoint.token, "log.tail", None).await;
    let tail_arr = tail_res.as_array().expect("log.tail array");
    assert!(
        tail_arr.iter().any(|e| {
            e["level"] == "info"
                && e["message"]
                    .as_str()
                    .is_some_and(|m| m.contains(&ready_needle))
        }),
        "expected ready line in binary log.tail: {tail_res}"
    );
    assert!(
        tail_arr.iter().any(|e| {
            e["level"] == "info"
                && e["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("scheduler started"))
        }),
        "expected scheduler started line in binary log.tail: {tail_res}"
    );

    let _ = rpc_ok(
        &client,
        endpoint.port,
        &endpoint.token,
        "daemon.shutdown",
        None,
    )
    .await;
    let status = child.wait().expect("wait for daemon exit");
    assert_eq!(status.code(), Some(0), "expected clean exit 0, got {status:?}");
}

#[tokio::test]
async fn fatal_startup_error_writes_parseable_error_line_to_daily_log() {
    let tmp = TempDir::new("fatal");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let tok = daemon.token.clone();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_warmstart-daemon"));
    for (k, _) in std::env::vars_os() {
        let upper = k.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with("WARMSTART_")
            || upper.starts_with("AGENTYARD_")
            || upper.starts_with("MULTI_AGENT_CONTROLLER_")
        {
            cmd.env_remove(k);
        }
    }
    cmd.env("WARMSTART_DATA_DIR", &tmp.0);
    let output = cmd.output().expect("spawn second daemon");
    assert_eq!(
        output.status.code(),
        Some(3),
        "expected exit code 3 for AlreadyRunning, got {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let logs_dir = tmp.0.join("logs");
    let (_, daily_path) = find_daily_log(&logs_dir);
    let content = std::fs::read_to_string(&daily_path).expect("read daily log");
    let error_line = content
        .lines()
        .find(|line| {
            let Some((ts, rest)) = line.split_once(" ERROR orchestratord failed to start: ") else {
                return false;
            };
            is_iso_utc_ms_prefix(ts) && !rest.trim().is_empty()
        });
    assert!(
        error_line.is_some(),
        "expected parseable '<ISO> ERROR orchestratord failed to start: <reason>' line, got:\n{content}"
    );

    let tail_err = rpc_ok(
        &client,
        port,
        &tok,
        "log.tail",
        Some(json!({ "level": "error" })),
    )
    .await;
    let arr = tail_err.as_array().expect("log.tail error array");
    assert!(
        arr.iter().any(|e| {
            e["level"] == "error"
                && e["message"]
                    .as_str()
                    .is_some_and(|m| m.starts_with("orchestratord failed to start:"))
        }),
        "expected fatal startup error entry in log.tail: {tail_err}"
    );

    daemon.shutdown().await;
}
