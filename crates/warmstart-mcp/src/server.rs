//! JSON-RPC 2.0 MCP server over newline-delimited stdio with `notifications/progress` heartbeats.

use std::io::{self, BufRead, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};

use crate::config::Tier;
use crate::rpc::RpcClient;
use crate::tools::{call_tool, list_tools, HoldController, ToolContext};

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];
const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

const ERR_PARSE_ERROR: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;

/// Configuration for [`McpServer`].
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub tier: Tier,
    pub session_id: String,
    pub heartbeat_interval: Duration,
    pub server_version: String,
}

/// Stateful-free stdio MCP server that forwards every tool call to `orchestratord` over RPC.
pub struct McpServer {
    config: ServerConfig,
    rpc: Arc<dyn RpcClient>,
}

impl McpServer {
    pub fn new(config: ServerConfig, rpc: Arc<dyn RpcClient>) -> Self {
        Self { config, rpc }
    }

    /// Run the newline-delimited JSON-RPC 2.0 loop until `reader` reaches EOF.
    ///
    /// Tool calls run on spawned worker threads so `ping` and concurrent requests stay responsive
    /// while a held RPC waits on a person or checks. All in-flight calls are joined before return.
    pub fn serve<R: BufRead, W: Write + Send + 'static>(
        &self,
        mut reader: R,
        writer: W,
    ) -> io::Result<()> {
        let writer = Arc::new(Mutex::new(writer));
        let mut handles: Vec<JoinHandle<()>> = Vec::new();
        let mut line = String::new();

        loop {
            line.clear();
            let bytes = reader.read_line(&mut line)?;
            if bytes == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            if trimmed.trim().is_empty() {
                continue;
            }

            let msg: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(err) => {
                    let _ = write_error(
                        &writer,
                        Value::Null,
                        ERR_PARSE_ERROR,
                        &format!("Parse error: {err}"),
                    );
                    continue;
                }
            };

            let Some(obj) = msg.as_object() else {
                let _ = write_error(&writer, Value::Null, ERR_INVALID_REQUEST, "Invalid Request");
                continue;
            };

            let id = obj.get("id").cloned();
            let Some(method) = obj.get("method").and_then(Value::as_str) else {
                // Ignore stray responses or malformed notifications with no method.
                if let Some(req_id) = id {
                    let _ = write_error(&writer, req_id, ERR_INVALID_REQUEST, "Invalid Request");
                }
                continue;
            };

            // Notifications carry no `id` and expect no reply.
            let Some(req_id) = id else {
                // `notifications/initialized`, `notifications/cancelled`, etc. are accepted silently.
                continue;
            };

            let params = obj.get("params");

            match method {
                "initialize" => {
                    let requested = params
                        .and_then(|p| p.get("protocolVersion"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let protocol_version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                        requested
                    } else {
                        LATEST_PROTOCOL_VERSION
                    };
                    let result = json!({
                        "protocolVersion": protocol_version,
                        "capabilities": {
                            "tools": {
                                "listChanged": true
                            }
                        },
                        "serverInfo": {
                            "name": "warmstart",
                            "version": self.config.server_version
                        }
                    });
                    let _ = write_result(&writer, req_id, result);
                }
                "ping" => {
                    let _ = write_result(&writer, req_id, json!({}));
                }
                "tools/list" => {
                    let tools = list_tools(self.config.tier);
                    let _ = write_result(&writer, req_id, json!({ "tools": tools }));
                }
                "tools/call" => {
                    let Some(tool_name) = params
                        .and_then(|p| p.get("name"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                    else {
                        let _ = write_error(
                            &writer,
                            req_id,
                            ERR_INVALID_PARAMS,
                            "Invalid tools/call request: missing string `name`",
                        );
                        continue;
                    };
                    let tool_args = params.and_then(|p| p.get("arguments")).cloned();
                    let progress_token = params
                        .and_then(|p| p.get("_meta"))
                        .and_then(|m| m.get("progressToken"))
                        .filter(|v| v.is_string() || v.is_number())
                        .cloned();

                    let tier = self.config.tier;
                    let session_id = self.config.session_id.clone();
                    let interval = self.config.heartbeat_interval;
                    let rpc = Arc::clone(&self.rpc);
                    let w = Arc::clone(&writer);

                    let handle = thread::spawn(move || {
                        let hold = ProgressHold {
                            writer: Arc::clone(&w),
                            progress_token,
                            interval,
                        };
                        let ctx = ToolContext {
                            tier,
                            session_id: &session_id,
                            request_id: Some(&req_id),
                            rpc,
                            hold: &hold,
                        };
                        let tool_result = call_tool(&ctx, &tool_name, tool_args.as_ref());
                        let result_value = serde_json::to_value(tool_result).unwrap_or_else(|e| {
                            json!({
                                "content": [{ "type": "text", "text": e.to_string() }],
                                "isError": true
                            })
                        });
                        let _ = write_result(&w, req_id, result_value);
                    });
                    // Reap completed handles opportunistically so long-lived sessions don't accumulate them.
                    handles.retain(|h| !h.is_finished());
                    handles.push(handle);
                }
                _ => {
                    let _ = write_error(
                        &writer,
                        req_id,
                        ERR_METHOD_NOT_FOUND,
                        &format!("Method not found: {method}"),
                    );
                }
            }
        }

        for handle in handles {
            let _ = handle.join();
        }
        Ok(())
    }
}

struct ProgressHold<W: Write + Send + 'static> {
    writer: Arc<Mutex<W>>,
    progress_token: Option<Value>,
    interval: Duration,
}

impl<W: Write + Send + 'static> HoldController for ProgressHold<W> {
    fn run_held(
        &self,
        f: Box<dyn FnOnce() -> Result<Value, String> + Send>,
    ) -> Result<Value, String> {
        let _guard = self.progress_token.as_ref().and_then(|token| {
            if self.interval.is_zero() {
                None
            } else {
                Some(KeepAliveGuard::start(
                    Arc::clone(&self.writer),
                    token.clone(),
                    self.interval,
                ))
            }
        });
        f()
    }
}

struct KeepAliveGuard {
    state: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl KeepAliveGuard {
    fn start<W: Write + Send + 'static>(
        writer: Arc<Mutex<W>>,
        progress_token: Value,
        interval: Duration,
    ) -> Self {
        let state = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_state = Arc::clone(&state);
        let thread = thread::spawn(move || {
            let (lock, cvar) = &*worker_state;
            let mut progress: u64 = 0;
            loop {
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                let (guard, timeout) = cvar
                    .wait_timeout_while(guard, interval, |stopped| !*stopped)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                drop(guard);
                if timeout.timed_out() {
                    progress += 1;
                    let note = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/progress",
                        "params": {
                            "progressToken": progress_token,
                            "progress": progress,
                            "message": "still waiting"
                        }
                    });
                    // Best effort: a beat that fails to write must not disturb the held RPC.
                    let _ = write_json_line(&writer, &note);
                }
            }
        });
        Self {
            state,
            thread: Some(thread),
        }
    }
}

impl Drop for KeepAliveGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        {
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn write_result<W: Write>(writer: &Arc<Mutex<W>>, id: Value, result: Value) -> io::Result<()> {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    });
    write_json_line(writer, &frame)
}

fn write_error<W: Write>(
    writer: &Arc<Mutex<W>>,
    id: Value,
    code: i64,
    message: &str,
) -> io::Result<()> {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    });
    write_json_line(writer, &frame)
}

fn write_json_line<W: Write>(writer: &Arc<Mutex<W>>, value: &Value) -> io::Result<()> {
    let mut encoded = serde_json::to_vec(value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    encoded.push(b'\n');
    let mut out = writer
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    out.write_all(&encoded)?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct DummyRpc;

    impl RpcClient for DummyRpc {
        fn call(&self, _method: &str, _params: Option<Value>) -> Result<Value, String> {
            Ok(json!({ "ok": true, "reply": "ok" }))
        }
    }

    #[derive(Clone)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn run_frames(tier: Tier, lines: &[&str]) -> Vec<Value> {
        let input = format!("{}\n", lines.join("\n"));
        let out = Arc::new(Mutex::new(Vec::new()));
        let server = McpServer::new(
            ServerConfig {
                tier,
                session_id: "sess-1".into(),
                heartbeat_interval: Duration::from_secs(60),
                server_version: "0.3.18".into(),
            },
            Arc::new(DummyRpc),
        );
        server
            .serve(Cursor::new(input.into_bytes()), SharedBuf(out.clone()))
            .unwrap();
        let text = String::from_utf8(out.lock().unwrap().clone()).unwrap();
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn handles_handshake_ping_list_errors_and_notifications() {
        let frames = run_frames(
            Tier::Worker,
            &[
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}"#,
                r#"{"jsonrpc":"2.0","id":4,"method":"unknown/method"}"#,
                r#"not valid json"#,
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{}}"#,
            ],
        );
        assert_eq!(frames.len(), 6);
        assert_eq!(frames[0]["id"], 1);
        assert_eq!(frames[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(frames[0]["result"]["serverInfo"]["name"], "warmstart");
        assert_eq!(frames[0]["result"]["serverInfo"]["version"], "0.3.18");
        assert_eq!(frames[1]["id"], 2);
        assert_eq!(frames[1]["result"], json!({}));
        assert_eq!(frames[2]["id"], 3);
        assert_eq!(frames[2]["result"]["tools"].as_array().unwrap().len(), 24);
        assert_eq!(frames[3]["error"]["code"], ERR_METHOD_NOT_FOUND);
        assert_eq!(frames[4]["error"]["code"], ERR_PARSE_ERROR);
        assert_eq!(frames[5]["error"]["code"], ERR_INVALID_PARAMS);
    }

    #[test]
    fn initialize_falls_back_to_latest_for_unknown_protocol_version() {
        let frames = run_frames(
            Tier::Controller,
            &[
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
            ],
        );
        assert_eq!(frames[0]["result"]["protocolVersion"], LATEST_PROTOCOL_VERSION);
    }
}
