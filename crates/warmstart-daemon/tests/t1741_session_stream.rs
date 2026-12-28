//! Integration test for t1741: structured `session.stream` WebSocket events and `session.streamlog`
//! backfill parity (including post-exit retention and unknown-session empty array).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use uuid::Uuid;
use warmstart_adapters::{StreamDecoder, StreamEvent};
use warmstart_daemon::{start_daemon, DaemonConfig};
use warmstart_runner::{OutputFraming, StreamSpawnSpec};

const TIMEOUT: Duration = Duration::from_secs(10);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-t1741-{tag}-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct T1741Decoder;

impl StreamDecoder for T1741Decoder {
    fn decode(&mut self, record: &Map<String, Value>) -> Vec<StreamEvent> {
        match record.get("type").and_then(Value::as_str) {
            Some("init") => vec![StreamEvent::Init {
                session_id: Some("vendor-1".to_string()),
                model: Some("test-model".to_string()),
                permission_mode: Some("auto".to_string()),
            }],
            Some("thinking") => vec![StreamEvent::Thinking {
                tokens: 512,
                start: true,
            }],
            Some("assistant") => vec![StreamEvent::text("hello session tui")],
            Some("tool") => vec![StreamEvent::ToolUse {
                name: "Bash".to_string(),
                summary: "[run: echo ok]".to_string(),
                detail: Some("echo ok".to_string()),
            }],
            Some("result") => vec![StreamEvent::Result {
                text: Some("done".to_string()),
                cost_usd: None,
                is_error: false,
                terminal_reason: None,
            }],
            other => vec![StreamEvent::other(other.unwrap_or("unknown"))],
        }
    }
}

async fn read_ws_json_frame(socket: &mut TcpStream) -> Value {
    loop {
        let first = socket.read_u8().await.expect("ws opcode");
        let len_byte = socket.read_u8().await.expect("ws len byte") & 0x7f;
        let len = match len_byte {
            0..=125 => usize::from(len_byte),
            126 => usize::from(socket.read_u16().await.expect("ws len16")),
            127 => usize::try_from(socket.read_u64().await.expect("ws len64")).expect("len fits"),
            _ => unreachable!(),
        };
        let mut body = vec![0u8; len];
        socket.read_exact(&mut body).await.expect("ws payload");
        // Text frame (0x81)
        if first & 0x0f == 0x01 {
            return serde_json::from_slice(&body).expect("ws json");
        }
    }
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
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let val = resp.json::<Value>().await.expect("rpc json");
    assert_eq!(val["ok"], true, "expected ok for {method}, got: {val}");
    val["result"].clone()
}

fn stream_script(tmp: &TempDir) -> (PathBuf, Vec<String>) {
    if cfg!(windows) {
        let script = tmp.0.join("emit_stream.cmd");
        let contents = [
            "@echo off",
            r#"echo {"type":"init"}"#,
            r#"echo {"type":"thinking"}"#,
            r#"echo {"type":"assistant"}"#,
            r#"echo {"type":"tool"}"#,
            r#"echo {"type":"result"}"#,
            "",
        ]
        .join("\r\n");
        fs::write(&script, contents).expect("write cmd script");
        (
            PathBuf::from("cmd.exe"),
            vec![
                "/d".to_string(),
                "/c".to_string(),
                script.to_string_lossy().into_owned(),
            ],
        )
    } else {
        (
            PathBuf::from("sh"),
            vec![
                "-c".to_string(),
                "printf '{\"type\":\"init\"}\\n{\"type\":\"thinking\"}\\n{\"type\":\"assistant\"}\\n{\"type\":\"tool\"}\\n{\"type\":\"result\"}\\n'"
                    .to_string(),
            ],
        )
    }
}

#[tokio::test]
async fn session_stream_ws_and_streamlog_emit_matching_structured_lines() {
    let tmp = TempDir::new("ws");
    let costmodels_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels");
    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        token: None,
        version: "0.3.18-t1741".to_string(),
        cost_models_dirs: vec![costmodels_dir],
        agent_auth: None,
    })
    .await
    .expect("start daemon");

    let client = reqwest::Client::new();

    // Unknown session returns empty lines cleanly rather than an error.
    let unknown = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "session.streamlog",
        Some(json!({ "id": "does-not-exist" })),
    )
    .await;
    assert_eq!(unknown["id"], "does-not-exist");
    assert_eq!(unknown["lines"], json!([]));

    // Connect authenticated WebSocket client before spawning the stream session.
    let mut socket = TcpStream::connect(("127.0.0.1", daemon.port))
        .await
        .expect("ws connect");
    let req = format!(
        "GET /events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        daemon.port, daemon.token
    );
    socket.write_all(req.as_bytes()).await.expect("ws handshake write");
    let mut handshake = Vec::new();
    while !handshake.ends_with(b"\r\n\r\n") {
        handshake.push(socket.read_u8().await.expect("ws handshake read"));
    }
    assert!(handshake.starts_with(b"HTTP/1.1 101"));

    let sid = "sess-t1741-ws".to_string();
    let (command, args) = stream_script(&tmp);
    daemon
        .rpc_state
        .sessions
        .spawn_stream(StreamSpawnSpec {
            session_id: Some(sid.clone()),
            worker_id: "worker-t1741".to_string(),
            adapter_id: "claude-code".to_string(),
            command,
            args,
            cwd: tmp.0.clone(),
            env_overrides: BTreeMap::new(),
            task_id: None,
            run_id: None,
            output_framing: OutputFraming::Message,
            decoder: Box::new(T1741Decoder),
            agent_url: None,
        })
        .expect("spawn stream");

    let mut ws_lines: Vec<Value> = Vec::new();
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let ev = read_ws_json_frame(&mut socket).await;
            let ty = ev.get("type").and_then(Value::as_str);
            assert_ne!(
                ty,
                Some("session.stream.raw"),
                "raw internal session stream event must never be broadcast: {ev}"
            );
            if ty == Some("session.stream") && ev.get("sessionId").and_then(Value::as_str) == Some(sid.as_str()) {
                assert!(ev.get("event").is_none(), "wire session.stream must not carry raw event: {ev}");
                let line = ev.get("line").expect("wire session.stream must carry line");
                assert!(line["seq"].is_u64(), "line.seq must be numeric: {ev}");
                assert!(line["ts"].is_i64(), "line.ts must be numeric: {ev}");
                assert!(line["kind"].is_string(), "line.kind must be string: {ev}");
                assert!(line["text"].is_string(), "line.text must be string: {ev}");
                ws_lines.push(line.clone());
            } else if ty == Some("session.exit")
                && ev.get("sessionId").and_then(Value::as_str) == Some(sid.as_str())
            {
                break;
            }
        }
    })
    .await
    .expect("receive stream lines and exit over /events");

    assert_eq!(ws_lines.len(), 5, "expected 5 structured lines, got: {ws_lines:?}");
    let kinds: Vec<&str> = ws_lines
        .iter()
        .map(|l| l["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["note", "thinking", "text", "tool", "result"]);
    assert_eq!(ws_lines[0]["text"], "test-model · auto");
    assert_eq!(ws_lines[1]["thinkingTokens"], 512);
    assert_eq!(ws_lines[2]["text"], "hello session tui");
    assert_eq!(ws_lines[3]["text"], "[run: echo ok]");
    assert_eq!(ws_lines[3]["detail"], "echo ok");
    assert_eq!(ws_lines[4]["text"], "Turn finished");

    let seqs: Vec<u64> = ws_lines.iter().map(|l| l["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "seq must be strictly increasing: {seqs:?}");

    // Post-exit streamlog backfill matches the exact wire lines and seq numbers.
    let streamlog = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "session.streamlog",
        Some(json!({ "id": sid })),
    )
    .await;
    assert_eq!(streamlog["id"], sid);
    assert_eq!(streamlog["lines"], Value::Array(ws_lines));

    daemon.shutdown().await;
}
