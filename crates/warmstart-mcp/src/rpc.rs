//! Lightweight synchronous HTTP/1.1 loopback client for `POST /rpc` over `std::net::TcpStream`.
//!
//! Uses zero external HTTP crates so `warmstart-mcp` startup is instant and dependencies stay
//! strictly limited to `warmstart-protocol`, `serde`, `serde_json`, and `thiserror`.

use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use warmstart_protocol::{RpcId, RpcRequest};

use crate::config::{endpoint_path, read_endpoint};

/// Abstraction over daemon RPC calls so tool dispatch can be unit-tested without a socket.
pub trait RpcClient: Send + Sync {
    fn call(&self, method: &str, params: Option<Value>) -> Result<Value, String>;
}

/// Real loopback client reading `<dataDir>/orchestratord.json` on every request so daemon restarts
/// on a new port are picked up automatically.
pub struct DaemonRpcClient {
    resolve_endpoint: Box<dyn Fn() -> PathBuf + Send + Sync>,
}

impl DaemonRpcClient {
    pub fn from_env() -> Self {
        Self {
            resolve_endpoint: Box::new(endpoint_path),
        }
    }

    pub fn with_endpoint_path(path: PathBuf) -> Self {
        Self {
            resolve_endpoint: Box::new(move || path.clone()),
        }
    }
}

impl RpcClient for DaemonRpcClient {
    fn call(&self, method: &str, params: Option<Value>) -> Result<Value, String> {
        let ep_path = (self.resolve_endpoint)();
        let ep = read_endpoint(&ep_path)?;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let req = RpcRequest {
            id: RpcId::Number(now_ms),
            method: method.to_string(),
            params,
        };
        let body = serde_json::to_vec(&req)
            .map_err(|err| format!("Failed to serialize RPC request: {err}"))?;
        let (status, resp_body) = post_rpc_http(ep.port, &ep.token, &body)?;
        parse_rpc_response(status, &resp_body)
    }
}

fn post_rpc_http(port: u16, token: &str, body: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect(addr).map_err(|err| err.to_string())?;
    // Held calls (ask_human, approval.request, request_directory, land_work, task_complete) can
    // legitimately wait up to an hour for a person or checks.
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(None);
    let _ = stream.set_nodelay(true);

    let header = format!(
        "POST /rpc HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Authorization: Bearer {token}\r\n\
         Connection: close\r\n\
         \r\n",
        body.len()
    );
    stream
        .write_all(header.as_bytes())
        .map_err(|err| err.to_string())?;
    stream.write_all(body).map_err(|err| err.to_string())?;
    stream.flush().map_err(|err| err.to_string())?;

    let mut reader = BufReader::new(stream);
    read_http_response(&mut reader).map_err(|err| err.to_string())
}

fn read_http_response<R: BufRead>(reader: &mut R) -> io::Result<(u16, Vec<u8>)> {
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "empty HTTP response from orchestratord",
        ));
    }
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("malformed HTTP status line: {}", status_line.trim()),
            )
        })?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF before end of HTTP headers",
            ));
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let name_lower = name.trim().to_ascii_lowercase();
            let value_trim = value.trim();
            if name_lower == "content-length" {
                if let Ok(len) = value_trim.parse::<usize>() {
                    content_length = Some(len);
                }
            } else if name_lower == "transfer-encoding"
                && value_trim
                    .split(',')
                    .any(|t| t.trim().eq_ignore_ascii_case("chunked"))
            {
                chunked = true;
            }
        }
    }

    let body = if chunked {
        read_chunked_body(reader)?
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
        buf
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf)?;
        buf
    };

    Ok((status, body))
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader.read_line(&mut size_line)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF while reading chunk size",
            ));
        }
        let size_token = size_line.trim().split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_token, 16).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid chunk size: {size_token}"),
            )
        })?;
        if size == 0 {
            // Drain trailing headers until empty line (or EOF).
            loop {
                let mut trailer = String::new();
                if reader.read_line(&mut trailer)? == 0 {
                    break;
                }
                if trailer.trim_end_matches(&['\r', '\n'][..]).is_empty() {
                    break;
                }
            }
            break;
        }
        let start = out.len();
        out.resize(start + size, 0);
        reader.read_exact(&mut out[start..])?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if &crlf != b"\r\n" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing CRLF after chunk payload",
            ));
        }
    }
    Ok(out)
}

/// Parse an RPC response body leniently into a `Value`.
///
/// Void RPCs (e.g. `agent.complete`, `agent.handoff`) serialize `{ "id": ..., "ok": true }` with
/// `"result"` omitted in JavaScript `JSON.stringify`, so we must not require `"result"`.
pub fn parse_rpc_response(status: u16, body: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(body)
        .map_err(|err| format!("Failed to parse RPC response: {err}"))?;
    let parsed: Value = serde_json::from_str(text)
        .map_err(|err| format!("Failed to parse RPC response: {err}"))?;

    if let Some(ok) = parsed.get("ok").and_then(Value::as_bool) {
        if ok {
            return Ok(parsed.get("result").cloned().unwrap_or(Value::Null));
        }
        let message = parsed
            .get("error")
            .and_then(|e| {
                e.get("message")
                    .and_then(Value::as_str)
                    .or_else(|| e.as_str())
            })
            .unwrap_or("RPC error");
        return Err(message.to_string());
    }

    if let Some(err) = parsed.get("error") {
        if let Some(msg) = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
        {
            return Err(msg.to_string());
        }
    }

    Err(format!("HTTP {status}: {text}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parse_rpc_response_handles_result_void_and_errors() {
        let ok_val = parse_rpc_response(200, br#"{"id":1,"ok":true,"result":{"seq":42}}"#).unwrap();
        assert_eq!(ok_val["seq"], 42);

        let void_val = parse_rpc_response(200, br#"{"id":1,"ok":true}"#).unwrap();
        assert_eq!(void_val, Value::Null);

        let rpc_err =
            parse_rpc_response(200, br#"{"id":1,"ok":false,"error":{"message":"boom"}}"#)
                .unwrap_err();
        assert_eq!(rpc_err, "boom");

        let unauth = parse_rpc_response(401, br#"{"error":"unauthorized"}"#).unwrap_err();
        assert_eq!(unauth, "unauthorized");

        let bad_json = parse_rpc_response(500, b"not json").unwrap_err();
        assert!(bad_json.starts_with("Failed to parse RPC response:"));
    }

    #[test]
    fn read_http_response_supports_content_length_chunked_and_eof() {
        let raw_cl = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 19\r\n\r\n{\"id\":1,\"ok\":true}\n";
        let (st, body) = read_http_response(&mut Cursor::new(&raw_cl[..])).unwrap();
        assert_eq!(st, 200);
        assert_eq!(body, br#"{"id":1,"ok":true}"#.to_vec().into_iter().chain(std::iter::once(b'\n')).collect::<Vec<_>>());

        let raw_chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n8\r\n{\"id\":1,\r\na\r\n\"ok\":true}\r\n0\r\n\r\n";
        let (st, body) = read_http_response(&mut Cursor::new(&raw_chunked[..])).unwrap();
        assert_eq!(st, 200);
        assert_eq!(body, br#"{"id":1,"ok":true}"#);

        let raw_eof = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\r\n{\"ok\":true}";
        let (st, body) = read_http_response(&mut Cursor::new(&raw_eof[..])).unwrap();
        assert_eq!(st, 200);
        assert_eq!(body, br#"{"ok":true}"#);
    }
}
