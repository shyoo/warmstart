//! Loopback HTTP/1.1 mock integration tests for `warmstart-agent`.

use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use warmstart_agent::http::{HttpRpcClient, RpcClient, RpcTransportError};
use warmstart_agent::run_cli;

struct CapturedRequest {
    method_line: String,
    auth_header: Option<String>,
    body: Value,
}

fn read_http_request(stream: &mut std::net::TcpStream) -> CapturedRequest {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut method_line = String::new();
    reader.read_line(&mut method_line).unwrap();
    let method_line = method_line.trim_end_matches(&['\r', '\n'][..]).to_string();

    let mut content_length = 0usize;
    let mut auth_header = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => {
                    content_length = val.trim().parse().unwrap_or(0);
                }
                "authorization" => {
                    auth_header = Some(val.trim().to_string());
                }
                _ => {}
            }
        }
    }

    let mut buf = vec![0u8; content_length];
    reader.read_exact(&mut buf).unwrap();
    let body: Value = serde_json::from_slice(&buf).unwrap();

    CapturedRequest {
        method_line,
        auth_header,
        body,
    }
}

fn spawn_mock_once<F>(handler: F) -> (String, thread::JoinHandle<CapturedRequest>)
where
    F: FnOnce(&CapturedRequest) -> (u16, Vec<u8>, bool) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}/agent");
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let req = read_http_request(&mut stream);
        let (status, body, chunked) = handler(&req);
        let reason = if status == 200 { "OK" } else { "Error" };
        if chunked {
            let head = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(head.as_bytes()).unwrap();
            let mid = body.len() / 2;
            for part in [&body[..mid], &body[mid..]] {
                if !part.is_empty() {
                    write!(stream, "{:x}\r\n", part.len()).unwrap();
                    stream.write_all(part).unwrap();
                    stream.write_all(b"\r\n").unwrap();
                }
            }
            stream.write_all(b"0\r\n\r\n").unwrap();
        } else {
            let head = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&body).unwrap();
        }
        stream.flush().unwrap();
        req
    });
    (url, handle)
}

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|x| (*x).to_string()).collect()
}

#[test]
fn sends_bearer_auth_and_rpc_envelope_for_scheduled_task_create() {
    let scheduled_ms = 1_798_394_400_000_i64; // 2026-12-27T18:00:00.000Z
    let (url, server) = spawn_mock_once(move |req| {
        assert_eq!(req.method_line, "POST /agent HTTP/1.1");
        assert_eq!(req.auth_header.as_deref(), Some("Bearer session-tok-123"));
        assert_eq!(req.body["method"], "agent.createTask");
        assert!(req.body["id"].is_number());
        let resp = json!({
            "id": req.body["id"],
            "ok": true,
            "result": {
                "ok": true,
                "seq": 1615,
                "projectName": "taxreturn4all",
                "status": "scheduled",
                "notBefore": scheduled_ms
            }
        });
        (200, serde_json::to_vec(&resp).unwrap(), false)
    });

    let mut stdin = Cursor::new(b"");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_cli(
        &s(&[
            "task_create",
            "Post showcase",
            "--project",
            "taxreturn4all",
            "--priority",
            "P1",
            "--not-before",
            "2026-12-27T10:00:00-08:00",
        ]),
        &mut stdin,
        &mut stdout,
        &mut stderr,
        || Ok(Box::new(HttpRpcClient::new(url, "session-tok-123".into()))),
    );

    let captured = server.join().unwrap();
    assert_eq!(code, 0);
    assert_eq!(captured.body["params"]["title"], "Post showcase");
    assert_eq!(captured.body["params"]["project"], "taxreturn4all");
    assert_eq!(captured.body["params"]["priority"], "P1");
    assert_eq!(captured.body["params"]["notBefore"], scheduled_ms);
    assert_eq!(
        String::from_utf8(stdout).unwrap(),
        "Filed as t1615 in taxreturn4all (scheduled for 2026-12-27T18:00:00.000Z).\n"
    );
}

#[test]
fn decodes_chunked_response_and_handles_tool_refusal_exit_codes() {
    // 1. land_work refusal -> exit 1 + stderr waiting notice
    let (url, server) = spawn_mock_once(|req| {
        assert_eq!(req.body["method"], "agent.land");
        let resp = json!({
            "id": req.body["id"],
            "ok": true,
            "result": { "ok": false, "reason": "dirty workspace" }
        });
        (200, serde_json::to_vec(&resp).unwrap(), true)
    });

    let mut stdin = Cursor::new(b"");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_cli(
        &s(&["land_work", "--summary", "ship it", "--set-aside", "12"]),
        &mut stdin,
        &mut stdout,
        &mut stderr,
        || Ok(Box::new(HttpRpcClient::new(url, "tok".into()))),
    );
    let captured = server.join().unwrap();
    assert_eq!(code, 1);
    assert_eq!(captured.body["params"]["setAside"], json!([12]));
    assert_eq!(
        String::from_utf8(stdout).unwrap(),
        "Nothing was landed: dirty workspace\n"
    );
    assert!(String::from_utf8(stderr).unwrap().contains("Waiting for Warmstart"));

    // 2. task_create { ok: false } -> exit 0 with "Not filed:" matching workertools.ts
    let (url2, server2) = spawn_mock_once(|req| {
        let resp = json!({
            "id": req.body["id"],
            "ok": true,
            "result": { "ok": false, "reason": "not_before must be in the future" }
        });
        (200, serde_json::to_vec(&resp).unwrap(), false)
    });
    let mut stdout2 = Vec::new();
    let mut stderr2 = Vec::new();
    let code2 = run_cli(
        &s(&["task_create", "Past task"]),
        &mut stdin,
        &mut stdout2,
        &mut stderr2,
        || Ok(Box::new(HttpRpcClient::new(url2, "tok".into()))),
    );
    server2.join().unwrap();
    assert_eq!(code2, 0);
    assert_eq!(
        String::from_utf8(stdout2).unwrap(),
        "Not filed: not_before must be in the future\n"
    );
}

#[test]
fn daemon_rpc_error_returns_exit_one_with_tool_message() {
    let (url, server) = spawn_mock_once(|req| {
        let resp = json!({
            "id": req.body["id"],
            "ok": false,
            "error": { "message": "this session has no open run" }
        });
        (403, serde_json::to_vec(&resp).unwrap(), false)
    });

    let mut stdin = Cursor::new(b"");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_cli(
        &s(&["task_read"]),
        &mut stdin,
        &mut stdout,
        &mut stderr,
        || Ok(Box::new(HttpRpcClient::new(url, "tok".into()))),
    );
    server.join().unwrap();
    assert_eq!(code, 1);
    assert_eq!(
        String::from_utf8(stdout).unwrap(),
        "this session has no open run\n"
    );
}

#[test]
fn held_request_waits_without_timing_out() {
    let (url, server) = spawn_mock_once(|req| {
        assert_eq!(req.body["method"], "question.ask");
        assert_eq!(req.body["params"]["origin"], "ask_human");
        assert_eq!(req.body["params"]["kind"], "multi");
        thread::sleep(Duration::from_millis(350));
        let resp = json!({
            "id": req.body["id"],
            "ok": true,
            "result": { "status": "parked", "reply": "STOP HERE — waiting on operator." }
        });
        (200, serde_json::to_vec(&resp).unwrap(), false)
    });

    let start = Instant::now();
    let mut stdin = Cursor::new(b"");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_cli(
        &s(&[
            "ask_human",
            "Which options?",
            "--option",
            "A",
            "--option",
            "B",
            "--multi-select",
        ]),
        &mut stdin,
        &mut stdout,
        &mut stderr,
        || Ok(Box::new(HttpRpcClient::new(url, "tok".into()))),
    );
    let elapsed = start.elapsed();
    server.join().unwrap();
    assert_eq!(code, 0);
    assert!(elapsed >= Duration::from_millis(300));
    assert_eq!(
        String::from_utf8(stdout).unwrap(),
        "STOP HERE — waiting on operator.\n"
    );
}

#[test]
fn args_file_with_bom_merges_under_cli_flags_against_mock() {
    let (url, server) = spawn_mock_once(|req| {
        assert_eq!(req.body["method"], "agent.complete");
        let resp = json!({
            "id": req.body["id"],
            "ok": true,
            "result": { "ok": true }
        });
        (200, serde_json::to_vec(&resp).unwrap(), false)
    });

    let mut stdin = Cursor::new("\u{feff}{\"summary\":\"from file\",\"pr_title\":\"file title\"}");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_cli(
        &s(&["task_complete", "--args-file", "-", "--summary", "from flag"]),
        &mut stdin,
        &mut stdout,
        &mut stderr,
        || Ok(Box::new(HttpRpcClient::new(url, "tok".into()))),
    );
    let captured = server.join().unwrap();
    assert_eq!(code, 0);
    assert_eq!(captured.body["params"]["summary"], "from flag");
    assert_eq!(captured.body["params"]["prTitle"], "file title");
    assert_eq!(
        String::from_utf8(stdout).unwrap(),
        "Recorded. The controller is landing the work.\n"
    );
    assert!(String::from_utf8(stderr).unwrap().contains("Waiting for Warmstart"));
}

#[test]
fn non_json_unreachable_and_missing_env_return_exit_two() {
    // 1. Non-JSON 500 response
    let (url, server) = spawn_mock_once(|_req| (500, b"<html>boom</html>".to_vec(), false));
    let mut stdin = Cursor::new(b"");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_cli(&s(&["project_list"]), &mut stdin, &mut stdout, &mut stderr, || {
        Ok(Box::new(HttpRpcClient::new(url, "tok".into())))
    });
    server.join().unwrap();
    assert_eq!(code, 2);
    assert!(String::from_utf8(stdout)
        .unwrap()
        .contains("Warmstart answered 500 with something that is not JSON"));

    // 2. Unreachable loopback port
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);
    let closed_url = format!("http://127.0.0.1:{closed_port}/agent");
    let mut stdout2 = Vec::new();
    let mut stderr2 = Vec::new();
    let code2 = run_cli(&s(&["project_list"]), &mut stdin, &mut stdout2, &mut stderr2, || {
        Ok(Box::new(HttpRpcClient::new(closed_url.clone(), "tok".into())))
    });
    assert_eq!(code2, 2);
    assert!(String::from_utf8(stdout2)
        .unwrap()
        .contains("could not reach Warmstart"));

    // 3. Missing env error
    let mut stdout3 = Vec::new();
    let mut stderr3 = Vec::new();
    let code3 = run_cli(&s(&["project_list"]), &mut stdin, &mut stdout3, &mut stderr3, || {
        Err(RpcTransportError::MissingEnv(
            warmstart_agent::env::MISSING_ENV_MESSAGE.to_string(),
        ))
    });
    assert_eq!(code3, 2);
    assert!(String::from_utf8(stdout3)
        .unwrap()
        .contains("WARMSTART_AGENT_URL / WARMSTART_AGENT_TOKEN"));

    // Also verify direct HttpRpcClient::call returns InvalidResponse on bad JSON
    let (url_bad, server_bad) = spawn_mock_once(|_req| (502, b"bad".to_vec(), false));
    let client: Box<dyn RpcClient> = Box::new(HttpRpcClient::new(url_bad, "tok".into()));
    let err = client.call("agent.projectList", json!({})).unwrap_err();
    server_bad.join().unwrap();
    assert!(matches!(err, RpcTransportError::InvalidResponse(_)));
}
