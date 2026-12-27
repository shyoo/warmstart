//! End-to-end integration tests driving `McpServer` and the `warmstart-mcp` binary against a
//! real local `TcpListener` mock `/rpc` server.

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};

use warmstart_mcp::config::Tier;
use warmstart_mcp::rpc::DaemonRpcClient;
use warmstart_mcp::schedule::now_epoch_ms;
use warmstart_mcp::server::{McpServer, ServerConfig};

#[derive(Debug, Clone)]
struct RecordedRequest {
    method_line: String,
    auth: Option<String>,
    rpc_method: String,
    params: Option<Value>,
}

struct MockRpcServer {
    endpoint_path: PathBuf,
    temp_dir: PathBuf,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockRpcServer {
    fn start<F>(token: &str, handler: F) -> Self
    where
        F: Fn(&str, Option<&Value>) -> (u16, String, bool) + Send + Sync + 'static,
    {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_dir = env::temp_dir().join(format!(
            "warmstart-mcp-e2e-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let endpoint_path = temp_dir.join("orchestratord.json");
        let ep_json = json!({
            "pid": std::process::id(),
            "port": port,
            "token": token,
            "version": "0.3.18",
            "startedAt": 1_766_700_000_000_i64
        });
        fs::write(&endpoint_path, serde_json::to_string(&ep_json).unwrap()).unwrap();

        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_bg = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let expected_auth = format!("Bearer {token}");
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let reqs_c = Arc::clone(&reqs_bg);
                        let handler_c = Arc::clone(&handler);
                        let expected_auth_c = expected_auth.clone();
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut writer = stream;

                            let mut method_line = String::new();
                            if reader.read_line(&mut method_line).unwrap_or(0) == 0 {
                                return;
                            }
                            let mut content_length = 0usize;
                            let mut auth = None;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                    return;
                                }
                                let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                                if trimmed.is_empty() {
                                    break;
                                }
                                if let Some((k, v)) = trimmed.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_length = v.trim().parse().unwrap_or(0);
                                    } else if k.eq_ignore_ascii_case("authorization") {
                                        auth = Some(v.trim().to_string());
                                    }
                                }
                            }
                            let mut body = vec![0u8; content_length];
                            let _ = reader.read_exact(&mut body);
                            let parsed: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
                            let rpc_method = parsed
                                .get("method")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let params = parsed.get("params").cloned();
                            let req_id = parsed.get("id").cloned().unwrap_or(json!(0));

                            reqs_c.lock().unwrap().push(RecordedRequest {
                                method_line: method_line.trim().to_string(),
                                auth: auth.clone(),
                                rpc_method: rpc_method.clone(),
                                params: params.clone(),
                            });

                            if auth.as_deref() != Some(expected_auth_c.as_str()) {
                                let err_body = r#"{"error":"unauthorized"}"#;
                                let resp = format!(
                                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    err_body.len(),
                                    err_body
                                );
                                let _ = writer.write_all(resp.as_bytes());
                                let _ = writer.flush();
                                return;
                            }

                            let (status, body_override, chunked) =
                                handler_c(&rpc_method, params.as_ref());
                            let resp_body = if body_override.starts_with('{')
                                && body_override.contains("\"ok\"")
                                && body_override.contains("\"id\"")
                            {
                                body_override
                            } else {
                                // Wrap result directly with echoed id.
                                serde_json::from_str::<Value>(&body_override)
                                    .map(|val| {
                                        if val.get("__raw").is_some() {
                                            val["__raw"].to_string()
                                        } else {
                                            json!({ "id": req_id, "ok": true, "result": val })
                                                .to_string()
                                        }
                                    })
                                    .unwrap_or(body_override)
                            };

                            if chunked {
                                let mid = resp_body.len() / 2;
                                let (a, b) = resp_body.split_at(mid);
                                let resp = format!(
                                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
                                    a.len(),
                                    b.len()
                                );
                                let _ = writer.write_all(resp.as_bytes());
                            } else {
                                let resp = format!(
                                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                                    resp_body.len()
                                );
                                let _ = writer.write_all(resp.as_bytes());
                            }
                            let _ = writer.flush();
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            endpoint_path,
            temp_dir,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn take_requests(&self) -> Vec<RecordedRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl Drop for MockRpcServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

#[derive(Clone)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn run_session(
    mock: &MockRpcServer,
    tier: Tier,
    session_id: &str,
    heartbeat_interval: Duration,
    requests: &[Value],
) -> Vec<Value> {
    let mut input = String::new();
    for req in requests {
        input.push_str(&req.to_string());
        input.push('\n');
    }
    let out = Arc::new(Mutex::new(Vec::new()));
    let rpc = Arc::new(DaemonRpcClient::with_endpoint_path(mock.endpoint_path.clone()));
    let server = McpServer::new(
        ServerConfig {
            tier,
            session_id: session_id.to_string(),
            heartbeat_interval,
            server_version: "0.3.18".to_string(),
        },
        rpc,
    );
    server
        .serve(Cursor::new(input.into_bytes()), SharedBuf(Arc::clone(&out)))
        .unwrap();
    let raw = String::from_utf8(out.lock().unwrap().clone()).unwrap();
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn find_by_id(frames: &[Value], id: i64) -> &Value {
    frames
        .iter()
        .find(|f| f.get("id").and_then(Value::as_i64) == Some(id))
        .unwrap_or_else(|| panic!("missing response frame for id={id}; got {frames:?}"))
}

#[test]
fn worker_tier_end_to_end_against_mock_rpc() {
    let mock = MockRpcServer::start("worker-secret", |method, params| match method {
        "approval.request" => {
            let tool = params
                .and_then(|p| p.get("tool"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if tool == "Dangerous" {
                (200, json!({"decision": "deny", "reason": "blocked by rule"}).to_string(), false)
            } else {
                (200, json!({"decision": "allow"}).to_string(), false)
            }
        }
        "question.ask" => (200, json!({"reply": "Postgres"}).to_string(), true),
        // Void RPC omitting "result" completely!
        "agent.complete" | "agent.handoff" => {
            (200, r#"{"id":1,"ok":true}"#.to_string(), false)
        }
        "agent.awaitHuman" => (200, json!({"ok": true, "reply": "Parked for human."}).to_string(), false),
        "agent.requestDirectory" => (
            200,
            json!({"ok": false, "reply": "Operator declined write access."}).to_string(),
            false,
        ),
        "agent.land" => (
            200,
            json!({
                "ok": true,
                "landedSha": "1234567890abcdef",
                "branch": "warmstart/t10",
                "target": "main",
                "nextBranch": "warmstart/t10-2"
            })
            .to_string(),
            false,
        ),
        "agent.createTask" => (
            200,
            json!({
                "ok": true,
                "seq": 99,
                "projectName": "demo",
                "status": "scheduled",
                "notBefore": 1_798_394_400_000_i64,
                "landingTarget": "main"
            })
            .to_string(),
            false,
        ),
        "agent.split" => (200, json!({"ok": true, "reply": "Filed t100, t101."}).to_string(), false),
        "agent.depend" => (200, json!({"ok": true}).to_string(), false),
        _ => (200, r#"{"id":1,"ok":false,"error":{"message":"unexpected method"}}"#.to_string(), false),
    });

    let frames = run_session(
        &mock,
        Tier::Worker,
        "sess-w1",
        Duration::from_secs(60),
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"ping"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}),
            // approve allow
            json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"approve","arguments":{"tool_name":"Bash","input":{"command":"ls"}}}}),
            // approve deny
            json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"approve","arguments":{"tool_name":"Dangerous","input":{}}}}),
            // approve AskUserQuestion native routing
            json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"approve","arguments":{"tool_name":"AskUserQuestion","input":{"questions":[{"question":"Which db?","options":[{"label":"Postgres","description":"existing"}]}]}}}}),
            // ask_human (chunked response)
            json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"ask_human","arguments":{"question":"Pick one","options":"[\"Postgres\", \"SQLite\"]"}}}),
            // request_directory (daemon refusal must NOT set isError)
            json!({"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"request_directory","arguments":{"path":"C:\\Dev\\other","reason":"read config"}}}),
            // land_work
            json!({"jsonrpc":"2.0","id":15,"method":"tools/call","params":{"name":"land_work","arguments":{"summary":"feat"}}}),
            // task_create with relative schedule
            json!({"jsonrpc":"2.0","id":16,"method":"tools/call","params":{"name":"task_create","arguments":{"title":"later","not_before":"+2h","priority":"P1"}}}),
            // task_split mapping
            json!({"jsonrpc":"2.0","id":17,"method":"tools/call","params":{"name":"task_split","arguments":{"pieces":[{"instruction":"Do A","class":"low","depends_on":[]}]}}}),
            // task_complete (void response without "result")
            json!({"jsonrpc":"2.0","id":18,"method":"tools/call","params":{"name":"task_complete","arguments":{"summary":"done"}}}),
            // await_human
            json!({"jsonrpc":"2.0","id":19,"method":"tools/call","params":{"name":"await_human","arguments":{"reason":"needs review"}}}),
            // handoff (void response)
            json!({"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":"handoff","arguments":{"note":"all green"}}}),
            // task_delete and controller-tier escalation must fail
            json!({"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"task_delete","arguments":{"id":"t1"}}}),
            json!({"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"fleet_status","arguments":{"tier":"controller"}}}),
        ],
    );

    assert_eq!(find_by_id(&frames, 1)["result"]["serverInfo"]["name"], "warmstart");
    assert_eq!(find_by_id(&frames, 2)["result"], json!({}));

    let tools: Vec<&str> = find_by_id(&frames, 3)["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tools.len(), 24);
    assert!(tools.contains(&"task_list"));
    assert!(tools.contains(&"task_resume"));
    assert!(tools.contains(&"task_modify"));
    assert!(!tools.contains(&"task_delete"));
    assert!(!tools.contains(&"task_cancel"));
    assert!(!tools.contains(&"fleet_status"));

    let approve_allow: Value =
        serde_json::from_str(find_by_id(&frames, 10)["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(approve_allow, json!({"behavior": "allow", "updatedInput": {"command": "ls"}}));

    let approve_deny: Value =
        serde_json::from_str(find_by_id(&frames, 11)["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(approve_deny, json!({"behavior": "deny", "message": "blocked by rule"}));

    let native_q: Value =
        serde_json::from_str(find_by_id(&frames, 12)["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(native_q, json!({"behavior": "deny", "message": "Postgres"}));

    assert_eq!(find_by_id(&frames, 13)["result"]["content"][0]["text"], "Postgres");

    // request_directory refusal is NOT marked isError.
    let req_dir = &find_by_id(&frames, 14)["result"];
    assert_eq!(req_dir["content"][0]["text"], "Operator declined write access.");
    assert!(req_dir.get("isError").is_none());

    assert_eq!(
        find_by_id(&frames, 15)["result"]["content"][0]["text"],
        "Landed 12345678 from `warmstart/t10` onto main. This conversation continues on warmstart/t10-2 \u{2014} commit any further work there. The task is not finished; carry on."
    );
    assert_eq!(
        find_by_id(&frames, 16)["result"]["content"][0]["text"],
        "Filed as t99 in demo (scheduled for 2026-12-27T18:00:00.000Z). Landing into main."
    );
    assert_eq!(find_by_id(&frames, 17)["result"]["content"][0]["text"], "Filed t100, t101.");
    assert_eq!(
        find_by_id(&frames, 18)["result"]["content"][0]["text"],
        "Recorded. The controller is landing the work."
    );
    assert_eq!(find_by_id(&frames, 19)["result"]["content"][0]["text"], "Parked for human.");
    assert_eq!(find_by_id(&frames, 20)["result"]["content"][0]["text"], "Handoff recorded.");
    assert_eq!(find_by_id(&frames, 21)["result"]["isError"], true);
    assert_eq!(find_by_id(&frames, 22)["result"]["isError"], true);

    let recorded = mock.take_requests();
    assert_eq!(recorded.len(), 11);
    for r in &recorded {
        assert_eq!(r.method_line, "POST /rpc HTTP/1.1");
        assert_eq!(r.auth.as_deref(), Some("Bearer worker-secret"));
    }
    let split_req = recorded.iter().find(|r| r.rpc_method == "agent.split").unwrap();
    assert_eq!(split_req.params.as_ref().unwrap()["pieces"][0]["title"], "Do A");
    assert_eq!(split_req.params.as_ref().unwrap()["pieces"][0]["modelClass"], "low");
}

#[test]
fn controller_tier_end_to_end_against_mock_rpc() {
    let mock = MockRpcServer::start("ctrl-secret", |method, params| match method {
        "fleet.list" => (200, json!([{"id": "w1", "sampledAt": 100}]).to_string(), false),
        "task.list" => (200, json!([{"id": "t1"}]).to_string(), false),
        "task.create" => (
            200,
            json!({"seq": 50, "status": "scheduled", "notBefore": params.unwrap()["notBefore"]})
                .to_string(),
            false,
        ),
        "task.update" => (
            200,
            json!({"id": "t1", "notBefore": params.unwrap()["notBefore"]}).to_string(),
            false,
        ),
        "task.cancel" => (200, json!({"seq": 50, "status": "paused_user"}).to_string(), false),
        "project.create" => (
            200,
            json!({"project": {"id": "p1", "name": "new"}, "created": true}).to_string(),
            false,
        ),
        "project.setPostLanding" => (
            200,
            json!({"id": "p1", "name": "new", "postLanding": ["echo hi"]}).to_string(),
            false,
        ),
        "project.rename" => (200, json!({"id": "p1", "name": "renamed"}).to_string(), false),
        "project.setPolicy" => (
            200,
            json!({"id": "p1", "name": "renamed", "finish": "commit-only"}).to_string(),
            false,
        ),
        _ => (200, r#"{"id":1,"ok":false,"error":{"message":"unexpected method"}}"#.to_string(), false),
    });

    let future_ms = now_epoch_ms() + 3_600_000;
    let past_ms = now_epoch_ms() - 3_600_000;

    let frames = run_session(
        &mock,
        Tier::Controller,
        "sess-c1",
        Duration::from_secs(60),
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"fleet_status","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"task_list","arguments":{"project_id":"p1"}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"task_create","arguments":{"title":"future","not_before": future_ms}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"task_create","arguments":{"title":"past","not_before": past_ms}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"task_update","arguments":{"id":"t1","not_before": null}}}),
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"task_cancel","arguments":{"id":"t1","resting_state":"paused_user"}}}),
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"project_add","arguments":{"root":"/tmp/p","post_landing":["echo hi"]}}}),
            json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"project_settings_update","arguments":{"id":"p1","name":"renamed","finish":"commit-only"}}}),
            json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"project_settings_update","arguments":{"id":"p1"}}}),
            json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"task_delete","arguments":{"id":"t1"}}}),
            json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"task_complete","arguments":{"summary":"nope"}}}),
        ],
    );

    let tools: Vec<&str> = find_by_id(&frames, 1)["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tools.len(), 14);
    assert!(!tools.contains(&"task_delete"));
    assert!(!tools.contains(&"task_complete"));

    assert!(find_by_id(&frames, 2)["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("sampledAt"));
    assert!(find_by_id(&frames, 4)["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .starts_with("Filed as t50 (scheduled for "));
    assert!(find_by_id(&frames, 5)["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("must be in the future"));
    assert!(find_by_id(&frames, 6)["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("\"notBefore\": null"));
    assert_eq!(
        find_by_id(&frames, 7)["result"]["content"][0]["text"],
        "t50 is paused_user."
    );
    assert!(find_by_id(&frames, 8)["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("postLanding"));
    assert!(find_by_id(&frames, 9)["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("commit-only"));
    assert_eq!(find_by_id(&frames, 10)["result"]["isError"], true);
    assert_eq!(find_by_id(&frames, 11)["result"]["isError"], true);
    assert_eq!(find_by_id(&frames, 12)["result"]["isError"], true);

    for r in mock.take_requests() {
        assert_eq!(r.auth.as_deref(), Some("Bearer ctrl-secret"));
    }
}

#[test]
fn held_calls_emit_progress_heartbeats_only_when_token_present() {
    let mock = MockRpcServer::start("hb-secret", |method, _params| {
        thread::sleep(Duration::from_millis(120));
        match method {
            "question.ask" => (200, json!({"reply": "answered"}).to_string(), false),
            "agent.awaitHuman" => (200, json!({"ok": true, "reply": "parked"}).to_string(), false),
            "agent.requestDirectory" => (200, json!({"ok": true, "reply": "granted"}).to_string(), false),
            _ => (200, r#"{"id":1,"ok":false,"error":{"message":"unexpected"}}"#.to_string(), false),
        }
    });

    // Run each held call one at a time so frame ordering relative to its response is deterministic.
    for (token, name, args) in [
        (Some(json!(7)), "ask_human", json!({"question": "Wait?"})),
        (Some(json!("tok-await")), "await_human", json!({"reason": "hold"})),
        (Some(json!("tok-dir")), "request_directory", json!({"path": "/tmp/x", "reason": "need"})),
        (None, "ask_human", json!({"question": "Silent?"})),
    ] {
        let mut params = json!({ "name": name, "arguments": args });
        if let Some(ref t) = token {
            params["_meta"] = json!({ "progressToken": t });
        }
        let frames = run_session(
            &mock,
            Tier::Worker,
            "sess-hb",
            Duration::from_millis(30),
            &[json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params})],
        );

        let progress_frames: Vec<&Value> = frames
            .iter()
            .filter(|f| f.get("method").and_then(Value::as_str) == Some("notifications/progress"))
            .collect();
        let resp_idx = frames
            .iter()
            .position(|f| f.get("id").and_then(Value::as_i64) == Some(1))
            .expect("response frame present");

        if let Some(expected_tok) = token {
            assert!(
                progress_frames.len() >= 2,
                "expected >= 2 heartbeats for {name}, got {}",
                progress_frames.len()
            );
            // Every progress notification must precede the final response.
            assert_eq!(resp_idx, frames.len() - 1);
            for (idx, pf) in progress_frames.iter().enumerate() {
                assert_eq!(pf["params"]["progressToken"], expected_tok);
                assert_eq!(pf["params"]["progress"], (idx + 1) as u64);
                assert_eq!(pf["params"]["message"], "still waiting");
            }
        } else {
            assert!(
                progress_frames.is_empty(),
                "expected zero heartbeats without progressToken"
            );
        }
    }
}

#[test]
fn binary_stdio_smoke_test_with_env_vars() {
    let mock = MockRpcServer::start("bin-secret", |method, _params| match method {
        "fleet.list" => (200, json!([{"id": "w-bin", "sampledAt": 999}]).to_string(), false),
        _ => (200, r#"{"id":1,"ok":false,"error":{"message":"unexpected"}}"#.to_string(), false),
    });

    let bin = env!("CARGO_BIN_EXE_warmstart-mcp");
    let mut child = Command::new(bin)
        .env("WARMSTART_DATA_DIR", &mock.temp_dir)
        .env("WARMSTART_TIER", "controller")
        .env("WARMSTART_SESSION_ID", "bin-sess")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05","capabilities":{{}},"clientInfo":{{"name":"bin","version":"0"}}}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"fleet_status","arguments":{{}}}}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    drop(child.stdin.take());

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let frames: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(find_by_id(&frames, 1)["result"]["serverInfo"]["name"], "warmstart");
    assert!(find_by_id(&frames, 2)["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("w-bin"));
}
