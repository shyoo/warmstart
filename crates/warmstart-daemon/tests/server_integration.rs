use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use uuid::Uuid;
use warmstart_daemon::{
    read_endpoint, start_daemon, AgentAuthHandler, DaemonConfig, DaemonError, DaemonServer,
    RpcState, MAX_BODY_BYTES,
};
use warmstart_protocol::RpcRequest;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-daemon-test-{tag}-{}-{}",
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

struct TestAgentAuth {
    valid_token: String,
    session_id: String,
}

impl AgentAuthHandler for TestAgentAuth {
    fn authorize_token(&self, bearer_token: &str) -> Option<String> {
        (bearer_token == self.valid_token).then(|| self.session_id.clone())
    }

    fn handle_agent_rpc(
        &self,
        session_id: &str,
        request: &RpcRequest,
        _rpc_state: &RpcState,
    ) -> Result<Value, (u16, String)> {
        if request.method == "agent.echo" {
            Ok(json!({
                "sessionId": session_id,
                "params": request.params,
            }))
        } else {
            Err((403, format!("method '{}' not allowed for agent", request.method)))
        }
    }
}

fn repo_costmodels_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels")
}

async fn rpc_call(
    client: &reqwest::Client,
    port: u16,
    token: &str,
    id: i64,
    method: &str,
    params: Option<Value>,
) -> (reqwest::StatusCode, Value, String) {
    let mut body = json!({ "id": id, "method": method });
    if let Some(p) = params {
        body["params"] = p;
    }
    let resp = client
        .post(format!("http://127.0.0.1:{port}/rpc"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("rpc request");
    let status = resp.status();
    let acao = resp
        .headers()
        .get("access-control-allow-origin")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let json = resp.json::<Value>().await.expect("json response");
    (status, json, acao)
}

async fn read_ws_text_frame(stream: &mut TcpStream) -> String {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).await.expect("read ws header");
    let opcode = hdr[0] & 0x0f;
    assert_eq!(opcode, 0x1, "expected text frame, got opcode {opcode}");
    let masked = (hdr[1] & 0x80) != 0;
    assert!(!masked, "server frames must not be masked");
    let mut len = (hdr[1] & 0x7f) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext).await.expect("read len16");
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext).await.expect("read len64");
        len = u64::from_be_bytes(ext) as usize;
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await.expect("read payload");
    String::from_utf8(payload).expect("utf8 ws frame")
}

#[tokio::test]
async fn refuses_non_loopback_bind() {
    let tmp = TempDir::new("nonloopback");
    let db = Arc::new(warmstart_db::Db::open(tmp.0.join("warmstart.db")).unwrap());
    let (events_tx, _) = tokio::sync::broadcast::channel(8);
    let (shutdown_tx, _) = tokio::sync::watch::channel(false);
    let sessions = Arc::new(warmstart_runner::SessionRegistry::new(
        Arc::new(warmstart_runner::AgentTokenStore::with_daemon_token("tok")),
        Some(Arc::clone(&db)),
    ));
    let rpc = RpcState::new(
        db,
        Arc::new(warmstart_cost::CostModelCatalog::new()),
        Arc::new(warmstart_adapters::AdapterRegistry::builtin()),
        sessions,
        Arc::new(warmstart_daemon::TimingMetrics::default()),
        events_tx,
        "0.3.18".to_string(),
        0,
        shutdown_tx.clone(),
        tmp.0.clone(),
    );
    let non_loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
    let err = DaemonServer::bind(non_loopback, "tok", rpc, None, shutdown_tx).await;
    assert!(matches!(err, Err(DaemonError::NonLoopbackBind(_))));
}

#[tokio::test]
async fn auth_separation_status_codes_and_body_limit() {
    let tmp = TempDir::new("auth");
    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        token: Some("daemon-secret-token".to_string()),
        version: "0.3.18-test".to_string(),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: Some(Arc::new(TestAgentAuth {
            valid_token: "session-agent-token".to_string(),
            session_id: "sess-42".to_string(),
        })),
    })
    .await
    .expect("start daemon");

    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{}", daemon.port);

    // `/health` requires daemon token and rejects missing/wrong/agent tokens.
    assert_eq!(
        client.get(format!("{base}/health")).send().await.unwrap().status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .get(format!("{base}/health"))
            .bearer_auth("session-agent-token")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    let ok_health = client
        .get(format!("{base}/health"))
        .bearer_auth("daemon-secret-token")
        .send()
        .await
        .unwrap();
    assert_eq!(ok_health.status(), reqwest::StatusCode::OK);
    assert_eq!(
        ok_health
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "null"
    );
    let health_body: Value = ok_health.json().await.unwrap();
    assert_eq!(health_body["ok"], true);
    assert_eq!(health_body["version"], "0.3.18-test");

    // `/agent` rejects daemon token and accepts only scoped agent token.
    let agent_with_daemon_tok = client
        .post(format!("{base}/agent"))
        .bearer_auth("daemon-secret-token")
        .json(&json!({ "id": 1, "method": "agent.echo" }))
        .send()
        .await
        .unwrap();
    assert_eq!(agent_with_daemon_tok.status(), reqwest::StatusCode::UNAUTHORIZED);

    let agent_get = client
        .get(format!("{base}/agent"))
        .bearer_auth("session-agent-token")
        .send()
        .await
        .unwrap();
    assert_eq!(agent_get.status(), reqwest::StatusCode::NOT_FOUND);

    let agent_ok = client
        .post(format!("{base}/agent"))
        .bearer_auth("session-agent-token")
        .json(&json!({ "id": 7, "method": "agent.echo", "params": { "ping": true } }))
        .send()
        .await
        .unwrap();
    assert_eq!(agent_ok.status(), reqwest::StatusCode::OK);
    let agent_json: Value = agent_ok.json().await.unwrap();
    assert_eq!(agent_json["ok"], true);
    assert_eq!(agent_json["result"]["sessionId"], "sess-42");

    // `/rpc` rejects agent token (401), returns 404 on unknown method, 400 on malformed JSON.
    let rpc_with_agent_tok = client
        .post(format!("{base}/rpc"))
        .bearer_auth("session-agent-token")
        .json(&json!({ "id": 1, "method": "health" }))
        .send()
        .await
        .unwrap();
    assert_eq!(rpc_with_agent_tok.status(), reqwest::StatusCode::UNAUTHORIZED);

    let (status_404, body_404, acao_404) =
        rpc_call(&client, daemon.port, "daemon-secret-token", 2, "nope.missing", None).await;
    assert_eq!(status_404, reqwest::StatusCode::NOT_FOUND);
    assert_eq!(body_404["ok"], false);
    assert_eq!(acao_404, "null");

    let unknown_route = client
        .get(format!("{base}/does-not-exist"))
        .bearer_auth("daemon-secret-token")
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_route.status(), reqwest::StatusCode::NOT_FOUND);

    let bad_json = client
        .post(format!("{base}/rpc"))
        .bearer_auth("daemon-secret-token")
        .header("content-type", "application/json")
        .body("{not valid json")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_json.status(), reqwest::StatusCode::BAD_REQUEST);

    // Body exceeding MAX_BODY_BYTES (16 MB) returns HTTP 413 JSON.
    let oversized = vec![b'a'; MAX_BODY_BYTES + 128];
    let resp_413 = client
        .post(format!("{base}/rpc"))
        .bearer_auth("daemon-secret-token")
        .header("content-type", "application/json")
        .body(oversized)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_413.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        resp_413
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "null"
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn rpc_db_roundtrips_websocket_events_and_lifecycle_cleanup() {
    let tmp = TempDir::new("lifecycle");
    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        token: None,
        version: "0.3.18".to_string(),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
    })
    .await
    .expect("start daemon");

    // Endpoint file is published atomically.
    let ep = read_endpoint(&daemon.paths.endpoint()).expect("endpoint published");
    assert_eq!(ep.port, daemon.port);
    assert_eq!(ep.token, daemon.token);
    assert_eq!(ep.pid, std::process::id());

    // Second daemon on same data dir is blocked by single-instance lockfile.
    let second = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        token: None,
        version: "0.3.18".to_string(),
        cost_models_dirs: Vec::new(),
        agent_auth: None,
    })
    .await;
    assert!(matches!(second, Err(DaemonError::AlreadyRunning(_))));

    // `/events` rejects unauthenticated upgrade with 401.
    let mut unauth_ws = TcpStream::connect(daemon.addr).await.unwrap();
    unauth_ws
        .write_all(
            b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        )
        .await
        .unwrap();
    let mut resp_buf = [0u8; 256];
    let n = unauth_ws.read(&mut resp_buf).await.unwrap();
    assert!(String::from_utf8_lossy(&resp_buf[..n]).starts_with("HTTP/1.1 401"));
    drop(unauth_ws);

    // Authorized `/events` WebSocket upgrade receives broadcasts.
    let mut ws = TcpStream::connect(daemon.addr).await.unwrap();
    let req = format!(
        "GET /events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        daemon.port, daemon.token
    );
    ws.write_all(req.as_bytes()).await.unwrap();
    let mut handshake = Vec::new();
    let mut byte = [0u8; 1];
    while !handshake.ends_with(b"\r\n\r\n") {
        ws.read_exact(&mut byte).await.unwrap();
        handshake.push(byte[0]);
    }
    let hs_str = String::from_utf8_lossy(&handshake);
    assert!(hs_str.starts_with("HTTP/1.1 101"), "unexpected handshake: {hs_str}");

    let client = reqwest::Client::new();
    let tok = daemon.token.clone();
    let port = daemon.port;

    // project.add broadcasts project.changed over WS.
    let proj_dir = tmp.0.join("sample-proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let (st, proj_resp, _) = rpc_call(
        &client,
        port,
        &tok,
        1,
        "project.add",
        Some(json!({ "root": proj_dir.to_string_lossy(), "name": "Sample" })),
    )
    .await;
    assert_eq!(st, reqwest::StatusCode::OK);
    assert_eq!(proj_resp["ok"], true);
    let project_id = proj_resp["result"]["id"].as_str().unwrap().to_string();

    let ws_frame = tokio::time::timeout(Duration::from_secs(3), read_ws_text_frame(&mut ws))
        .await
        .expect("ws frame timely");
    let ws_json: Value = serde_json::from_str(&ws_frame).unwrap();
    assert_eq!(ws_json["type"], "project.changed");
    assert_eq!(ws_json["project"]["id"], project_id);

    // task.create -> task.cancel -> task.delete (soft delete).
    let (_, task_resp, _) = rpc_call(
        &client,
        port,
        &tok,
        2,
        "task.create",
        Some(json!({ "title": "First task", "projectId": project_id })),
    )
    .await;
    assert_eq!(task_resp["ok"], true);
    let task_id = task_resp["result"]["id"].as_str().unwrap().to_string();
    assert_eq!(task_resp["result"]["seq"], 1);

    let (_, cancel_resp, _) = rpc_call(
        &client,
        port,
        &tok,
        3,
        "task.cancel",
        Some(json!({ "id": task_id, "restingState": "cancelled" })),
    )
    .await;
    assert_eq!(cancel_resp["result"]["status"], "cancelled");

    let (_, del_resp, _) =
        rpc_call(&client, port, &tok, 4, "task.delete", Some(json!({ "id": task_id }))).await;
    assert!(del_resp["result"]["deletedAt"].is_number());

    // worker.create + quota.record + quota.latest.
    let (_, worker_resp, _) = rpc_call(
        &client,
        port,
        &tok,
        5,
        "worker.create",
        Some(json!({ "adapterId": "claude-code", "label": "Claude Test" })),
    )
    .await;
    let worker_id = worker_resp["result"]["id"].as_str().unwrap().to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let (_, q_rec, _) = rpc_call(
        &client,
        port,
        &tok,
        6,
        "quota.record",
        Some(json!({
            "workerId": worker_id,
            "sampledAt": now,
            "source": "cli",
            "windows": [{ "id": "5h", "label": "5h", "percent": 25.0, "resetsAt": now + 3_600_000 }]
        })),
    )
    .await;
    assert_eq!(q_rec["ok"], true);
    assert_eq!(q_rec["result"]["stale"], false);

    let (_, q_lat, _) = rpc_call(
        &client,
        port,
        &tok,
        7,
        "quota.latest",
        Some(json!({ "workerId": worker_id })),
    )
    .await;
    assert_eq!(q_lat["result"]["quota"]["snapshot"]["windows"][0]["percent"], 25.0);

    // settings.set + settings.get.
    let (_, s_set, _) = rpc_call(
        &client,
        port,
        &tok,
        8,
        "settings.set",
        Some(json!({ "key": "probeIntervalMinutes", "value": 7 })),
    )
    .await;
    assert_eq!(s_set["ok"], true);
    let (_, s_get, _) = rpc_call(
        &client,
        port,
        &tok,
        9,
        "settings.get",
        Some(json!({ "key": "probeIntervalMinutes" })),
    )
    .await;
    assert_eq!(s_get["result"]["value"], 7);

    // cost.* + vcs.* + daemon.timings.
    let (_, cost_models, _) = rpc_call(&client, port, &tok, 10, "cost.models", None).await;
    assert_eq!(cost_models["result"].as_array().unwrap().len(), 5);

    let (_, cow, _) = rpc_call(
        &client,
        port,
        &tok,
        11,
        "vcs.cowProbe",
        Some(json!({ "targetDir": tmp.0.to_string_lossy() })),
    )
    .await;
    assert!(cow["result"]["filesystem"].as_str().is_some());

    let (_, adapters, _) = rpc_call(&client, port, &tok, 12, "vcs.adapters", None).await;
    assert!(adapters["result"].as_array().unwrap().len() >= 4);

    let (_, timings, _) = rpc_call(&client, port, &tok, 13, "daemon.timings", None).await;
    let rows = timings["result"]["rows"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["label"] == "RPC total project.add"));

    // Graceful shutdown via `daemon.stop` removes endpoint file and releases lockfile.
    let endpoint_path = daemon.paths.endpoint();
    let lock_path = daemon.paths.lock();
    let (_, stop_resp, _) = rpc_call(&client, port, &tok, 14, "daemon.stop", None).await;
    assert_eq!(stop_resp["result"]["stopping"], true);

    tokio::time::timeout(Duration::from_secs(5), daemon.wait_for_shutdown())
        .await
        .expect("daemon stopped cleanly");

    assert!(!endpoint_path.exists(), "orchestratord.json should be removed on shutdown");
    assert!(!lock_path.exists(), "orchestratord.lock should be removed on shutdown");
}

async fn local_remote_admin(
    client: &reqwest::Client,
    daemon: &warmstart_daemon::RunningDaemon,
    method: &str,
    params: Option<Value>,
) -> Value {
    let (status, response, _) =
        rpc_call(client, daemon.port, &daemon.token, 1, method, params).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{method}");
    assert_eq!(response["ok"], true, "{method} failed");
    response["result"].clone()
}

async fn phone_rpc(
    client: &reqwest::Client,
    origin: &str,
    token: &str,
    method: &str,
) -> reqwest::Response {
    client
        .post(format!("{origin}/remote/rpc"))
        .bearer_auth(token)
        .json(&json!({ "id": 42, "method": method }))
        .send()
        .await
        .expect("phone RPC request")
}

#[tokio::test]
async fn remote_http_pairs_once_enforces_policy_revokes_and_shuts_down() {
    let tmp = TempDir::new("remote-http");
    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        ..DaemonConfig::default()
    })
    .await
    .unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    let mut project_ids = Vec::new();
    let mut task_ids = Vec::new();
    for name in ["shared", "private"] {
        let root = tmp.0.join(name);
        std::fs::create_dir(&root).unwrap();
        let project = local_remote_admin(
            &client,
            &daemon,
            "project.add",
            Some(json!({ "root": root, "name": name, "vcs": "git" })),
        )
        .await;
        let task = local_remote_admin(
            &client,
            &daemon,
            "task.create",
            Some(json!({ "title": name, "projectId": project["id"], "status": "paused_user" })),
        )
        .await;
        project_ids.push(project["id"].as_str().unwrap().to_owned());
        task_ids.push(task["id"].as_str().unwrap().to_owned());
    }

    let disabled = local_remote_admin(
        &client,
        &daemon,
        "remote.setBind",
        Some(json!({ "bind": "loopback", "port": 0 })),
    )
    .await;
    assert_eq!(disabled["listening"], false);
    assert_eq!(disabled["port"], 0);
    let enabled = local_remote_admin(
        &client,
        &daemon,
        "remote.setEnabled",
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(enabled["listening"], true);
    assert!(enabled["port"].as_u64().is_some_and(|port| port > 0));
    let origin = enabled["urls"][0].as_str().unwrap();
    let exposed = local_remote_admin(
        &client,
        &daemon,
        "remote.setProject",
        Some(json!({ "projectId": project_ids[0], "enabled": true })),
    )
    .await;
    assert_eq!(exposed["urls"][0], origin);

    let issued = local_remote_admin(&client, &daemon, "remote.pairingCode", None).await;
    let code = issued["code"].as_str().expect("issued code");
    assert!(issued["url"].as_str().unwrap().starts_with(origin));
    assert!(issued["expiresAt"].is_i64());
    let pair = || {
        client
            .post(format!("{origin}/remote/pair"))
            .json(&json!({ "code": code, "label": "Integration phone" }))
            .send()
    };
    let pair_response = pair().await.unwrap();
    assert_eq!(pair_response.status(), reqwest::StatusCode::OK);
    let paired: Value = pair_response.json().await.unwrap();
    let token = paired["token"].as_str().expect("minted device token");
    let device_id = paired["deviceId"].as_str().expect("registered device ID");
    assert_eq!(
        pair().await.unwrap().status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    for (method, id) in [
        ("project.list", &project_ids[0]),
        ("task.list", &task_ids[0]),
    ] {
        let response = phone_rpc(&client, origin, token, method).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK, "{method}");
        let response: Value = response.json().await.unwrap();
        assert_eq!(response["id"], 42);
        assert_eq!(response["ok"], true, "{method}");
        let rows = response["result"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{method} returned the exposed row only");
        assert_eq!(rows[0]["id"], id.as_str());
    }
    for method in ["daemon.shutdown", "daemon.stop", "project.poolStorage"] {
        let denied = phone_rpc(&client, origin, token, method).await;
        assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN, "{method}");
    }
    assert_eq!(
        phone_rpc(&client, origin, token, "unknown.remote.rpc")
            .await
            .status(),
        reqwest::StatusCode::NOT_FOUND
    );
    assert_eq!(
        phone_rpc(&client, origin, &daemon.token, "project.list")
            .await
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    let max = 4 * 1024 * 1024;
    let mut body = br#"{"id":42,"method":"project.list"}"#.to_vec();
    body.resize(max, b' ');
    let response = client
        .post(format!("{origin}/remote/rpc"))
        .bearer_auth(token)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    // Advertise an oversized request without uploading it. Verify the server responds
    // before reading the body, even if the client waits for permission to send it.
    let addr = (
        Ipv4Addr::LOCALHOST,
        enabled["port"].as_u64().unwrap() as u16,
    );
    let mut oversized = TcpStream::connect(addr).await.unwrap();
    oversized
        .write_all(
            format!(
                "POST /remote/rpc HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
                max + 1,
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut status_line = [0; 12];
    tokio::time::timeout(
        Duration::from_secs(5),
        oversized.read_exact(&mut status_line),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(&status_line, b"HTTP/1.1 413");
    drop(oversized);

    let revoked = local_remote_admin(
        &client,
        &daemon,
        "remote.revokeDevice",
        Some(json!({ "id": device_id })),
    )
    .await;
    assert_eq!(revoked["revoked"], true);
    assert_eq!(
        phone_rpc(&client, origin, token, "project.list")
            .await
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    let mut stalled = TcpStream::connect(addr).await.unwrap();
    stalled
        .write_all(b"POST /remote/rpc HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1000\r\n\r\n{")
        .await
        .unwrap();

    let stopped = local_remote_admin(&client, &daemon, "daemon.shutdown", None).await;
    assert_eq!(stopped["stopping"], true);
    tokio::time::timeout(Duration::from_secs(5), daemon.wait_for_shutdown())
        .await
        .unwrap();
    assert!(TcpStream::connect(addr).await.is_err());
}

#[tokio::test]
async fn remote_listener_restores_rebinds_and_stops_with_either_switch() {
    let tmp = TempDir::new("remote-rebind");
    {
        let db = warmstart_db::Db::open(tmp.0.join("warmstart.db")).unwrap();
        // Also cover the bare bind strings written by the previous Rust implementation.
        db.write(|tx| {
            tx.execute(
                "insert into remote_config (key, value, updated_at) values
                 ('bind', 'loopback', 0), ('port', '0', 0), ('enabled', 'true', 0)",
                (),
            )?;
            Ok(())
        })
        .unwrap();
    }
    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        ..DaemonConfig::default()
    })
    .await
    .unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let first = local_remote_admin(&client, &daemon, "remote.status", None).await;
    let first_port = first["port"].as_u64().unwrap() as u16;
    assert_eq!(first["listening"], true);
    assert_eq!(first["bind"], "loopback");
    let addr = (Ipv4Addr::LOCALHOST, first_port);
    assert!(TcpStream::connect(addr).await.is_ok());

    // Force a collision with a socket we own, then recheck after it becomes available.
    let occupied = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let next_addr = occupied.local_addr().unwrap();
    let (_, response, _) = rpc_call(
        &client,
        daemon.port,
        &daemon.token,
        1,
        "remote.setBind",
        Some(json!({ "port": next_addr.port() })),
    )
    .await;
    assert_eq!(response["ok"], false);
    assert!(TcpStream::connect(addr).await.is_err());
    drop(occupied);
    let rechecked = local_remote_admin(&client, &daemon, "remote.recheck", None).await;
    assert_eq!(rechecked["port"], next_addr.port());
    assert_eq!(rechecked["listening"], true);
    let desktops = local_remote_admin(
        &client,
        &daemon,
        "remote.setDesktopsEnabled",
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(desktops["listening"], true);
    let phones_off = local_remote_admin(
        &client,
        &daemon,
        "remote.setEnabled",
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(phones_off["listening"], true);
    assert_eq!(phones_off["secure"], false);
    let desktop = warmstart_remote::devices::mint_device(
        &daemon.db,
        "Integration desktop",
        warmstart_remote::devices::RemoteDeviceKind::Desktop,
        warmstart_remote::now_ms(),
    )
    .unwrap();
    let denied = client
        .post(format!("http://{next_addr}/remote/rpc"))
        .bearer_auth(&desktop.token)
        .header(warmstart_remote::desktoppolicy::RPC_VERSION_HEADER, "1")
        .json(&json!({ "id": 1, "method": "project.list" }))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);
    let both_off = local_remote_admin(
        &client,
        &daemon,
        "remote.setDesktopsEnabled",
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(both_off["listening"], false);
    assert!(TcpStream::connect(next_addr).await.is_err());

    let restarted = local_remote_admin(
        &client,
        &daemon,
        "remote.setEnabled",
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(restarted["listening"], true);
    tokio::time::timeout(Duration::from_secs(5), daemon.shutdown())
        .await
        .unwrap();
    assert!(TcpStream::connect(next_addr).await.is_err());
}
