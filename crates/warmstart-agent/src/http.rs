//! Lightweight HTTP/1.1 loopback client over `std::net::TcpStream`.
//!
//! Zero external HTTP dependencies, tiny startup cost, and no read/write timeout (`timeout: 0`)
//! so held calls (`ask_human`, `request_directory`, `task_complete`, `land_work`) wait cleanly
//! until the daemon responds.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use thiserror::Error;
use warmstart_protocol::{RpcId, RpcRequest};

#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum RpcTransportError {
    #[error("{0}")]
    MissingEnv(String),
    #[error("{0}")]
    Unreachable(String),
    #[error("{0}")]
    InvalidResponse(String),
    #[error("{0}")]
    DaemonError(String),
}

impl RpcTransportError {
    /// Transport/environment errors exit 2; daemon RPC errors are handled by each tool (exit 1).
    pub fn is_fatal_transport(&self) -> bool {
        !matches!(self, Self::DaemonError(_))
    }
}

pub trait RpcClient {
    fn call(&self, method: &str, params: Value) -> Result<Value, RpcTransportError>;
}

#[derive(Debug, Clone)]
pub struct HttpRpcClient {
    url: String,
    token: String,
}

impl HttpRpcClient {
    pub fn new(url: String, token: String) -> Self {
        Self { url, token }
    }

    pub fn from_env() -> Result<Self, RpcTransportError> {
        let (url, token) =
            crate::env::agent_endpoint().map_err(RpcTransportError::MissingEnv)?;
        Ok(Self::new(url, token))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedUrl {
    host: String,
    host_header: String,
    port: u16,
    path: String,
}

fn parse_http_url(raw: &str) -> Result<ParsedUrl, String> {
    let rest = raw
        .strip_prefix("http://")
        .ok_or_else(|| format!("unsupported URL scheme in '{raw}' (expected http://)"))?;

    let (authority, path_part) = match rest.find(|c| ['/', '?', '#'].contains(&c)) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };

    // Strip any fragment from request target.
    let path_no_frag = path_part.split('#').next().unwrap_or("/");
    let path = if path_no_frag.is_empty() {
        "/".to_string()
    } else if path_no_frag.starts_with('?') {
        format!("/{path_no_frag}")
    } else {
        path_no_frag.to_string()
    };

    if authority.is_empty() {
        return Err(format!("missing host in '{raw}'"));
    }

    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let close = after_bracket
            .find(']')
            .ok_or_else(|| format!("unclosed IPv6 host in '{raw}'"))?;
        let ipv6 = &after_bracket[..close];
        let tail = &after_bracket[close + 1..];
        let port = if tail.is_empty() {
            80
        } else if let Some(p) = tail.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| format!("invalid port in '{raw}'"))?
        } else {
            return Err(format!("invalid host/port in '{raw}'"));
        };
        (ipv6.to_string(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| format!("invalid port in '{raw}'"))?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), 80)
    };

    if host.is_empty() {
        return Err(format!("missing host in '{raw}'"));
    }

    let host_header = if host.contains(':') {
        if port == 80 {
            format!("[{host}]")
        } else {
            format!("[{host}]:{port}")
        }
    } else if port == 80 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };

    Ok(ParsedUrl {
        host,
        host_header,
        port,
        path,
    })
}

fn current_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn connect_stream(target: &ParsedUrl) -> std::io::Result<TcpStream> {
    let addr = if target.host.contains(':') {
        format!("[{}]:{}", target.host, target.port)
    } else {
        format!("{}:{}", target.host, target.port)
    };
    TcpStream::connect(&addr)
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let size_token = line
            .trim_end_matches(&['\r', '\n'][..])
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if size_token.is_empty() {
            continue;
        }
        let chunk_size = usize::from_str_radix(size_token, 16).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid chunk size '{size_token}'"),
            )
        })?;
        if chunk_size == 0 {
            // Drain optional trailer lines until empty line.
            loop {
                line.clear();
                let m = reader.read_line(&mut line)?;
                if m == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
            }
            break;
        }
        let mut buf = vec![0u8; chunk_size];
        reader.read_exact(&mut buf)?;
        out.extend_from_slice(&buf);
        // Consume trailing CRLF after chunk payload.
        line.clear();
        let _ = reader.read_line(&mut line)?;
    }
    Ok(out)
}

fn read_http_response<R: Read>(stream: R) -> std::io::Result<(String, Vec<u8>)> {
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line)?;
    if n == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "empty HTTP response",
        ));
    }
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("?")
        .to_string();

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut header_line = String::new();
    loop {
        header_line.clear();
        let read = reader.read_line(&mut header_line)?;
        if read == 0 {
            break;
        }
        let trimmed = header_line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let name_lower = name.trim().to_ascii_lowercase();
            let val_trimmed = value.trim();
            if name_lower == "content-length" {
                if let Ok(len) = val_trimmed.parse::<usize>() {
                    content_length = Some(len);
                }
            } else if name_lower == "transfer-encoding"
                && val_trimmed.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    let body = if is_chunked {
        read_chunked_body(&mut reader)?
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
        buf
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf)?;
        buf
    };

    Ok((status_code, body))
}

impl RpcClient for HttpRpcClient {
    fn call(&self, method: &str, params: Value) -> Result<Value, RpcTransportError> {
        let target = parse_http_url(&self.url)
            .map_err(|e| RpcTransportError::Unreachable(format!("could not reach Warmstart at {}: {e}", self.url)))?;

        let req_envelope = RpcRequest {
            id: RpcId::Number(current_epoch_ms()),
            method: method.to_string(),
            params: Some(params),
        };
        let payload = serde_json::to_vec(&req_envelope).map_err(|e| {
            RpcTransportError::Unreachable(format!("could not encode request for {method}: {e}"))
        })?;

        let mut stream = connect_stream(&target).map_err(|err| {
            RpcTransportError::Unreachable(format!(
                "could not reach Warmstart at {}: {err}",
                self.url
            ))
        })?;
        // Match Node's `timeout: 0`: held calls wait cleanly until the daemon answers.
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(None);

        let request_head = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            target.path,
            target.host_header,
            payload.len(),
            self.token
        );

        stream
            .write_all(request_head.as_bytes())
            .and_then(|()| stream.write_all(&payload))
            .and_then(|()| stream.flush())
            .map_err(|err| {
                RpcTransportError::Unreachable(format!(
                    "could not reach Warmstart at {}: {err}",
                    self.url
                ))
            })?;

        let (status_code, body) = read_http_response(&stream).map_err(|err| {
            RpcTransportError::Unreachable(format!(
                "could not reach Warmstart at {}: {err}",
                self.url
            ))
        })?;

        let parsed: Value = serde_json::from_slice(&body).map_err(|_| {
            RpcTransportError::InvalidResponse(format!(
                "Warmstart answered {status_code} with something that is not JSON"
            ))
        })?;

        let ok = parsed.get("ok").and_then(Value::as_bool);
        match ok {
            Some(true) => Ok(parsed.get("result").cloned().unwrap_or(Value::Null)),
            Some(false) => {
                let msg = parsed
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("request failed")
                    .to_string();
                Err(RpcTransportError::DaemonError(msg))
            }
            None => Err(RpcTransportError::InvalidResponse(format!(
                "Warmstart answered {status_code} with something that is not JSON"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_urls_ipv4_localhost_ipv6() {
        assert_eq!(
            parse_http_url("http://127.0.0.1:4567/agent").unwrap(),
            ParsedUrl {
                host: "127.0.0.1".into(),
                host_header: "127.0.0.1:4567".into(),
                port: 4567,
                path: "/agent".into(),
            }
        );
        assert_eq!(
            parse_http_url("http://localhost:80/agent?x=1#frag").unwrap(),
            ParsedUrl {
                host: "localhost".into(),
                host_header: "localhost".into(),
                port: 80,
                path: "/agent?x=1".into(),
            }
        );
        assert_eq!(
            parse_http_url("http://[::1]:9000/agent").unwrap(),
            ParsedUrl {
                host: "::1".into(),
                host_header: "[::1]:9000".into(),
                port: 9000,
                path: "/agent".into(),
            }
        );
        assert!(parse_http_url("https://127.0.0.1:1234/agent").is_err());
    }

    #[test]
    fn decodes_chunked_response() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10;ext=1\r\n{\"id\":1,\"ok\":tru\r\n10\r\ne,\"result\":true}\r\n0\r\n\r\n";
        let (status, body) = read_http_response(&raw[..]).unwrap();
        assert_eq!(status, "200");
        assert_eq!(body, br#"{"id":1,"ok":true,"result":true}"#);
    }

    #[test]
    fn decodes_eof_terminated_response() {
        let raw = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"ok\":true,\"result\":42}";
        let (status, body) = read_http_response(&raw[..]).unwrap();
        assert_eq!(status, "200");
        assert_eq!(body, br#"{"ok":true,"result":42}"#);
    }
}
