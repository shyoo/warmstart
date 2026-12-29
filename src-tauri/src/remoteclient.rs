//! Remote desktop target HTTPS/WSS transport, pairing exchange, protocol negotiation,
//! and credential-isolated RPC dispatch.
//!
//! Mirrors `src/main/remoteclient.ts` and `src/shared/rpcversion.ts`.
//!
//! Security boundary: `SecretToken` and `PairedRemoteCredentials` omit `Serialize` and redact
//! `fmt::Debug`; bearer tokens are never interpolated into URLs, errors, or logs.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{header::AUTHORIZATION, HeaderValue, Request};
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use crate::daemon::{EventsStreamHandle, SecretToken};

/// Active RPC protocol version range matching `RPC_VERSION` in `src/shared/rpcversion.ts`.
pub const RPC_VERSION: RpcVersionRange = RpcVersionRange { min: 1, max: 1 };
/// Protocol negotiation header sent on every desktop HTTP request and WS upgrade.
pub const RPC_VERSION_HEADER: &str = "x-warmstart-rpc";
/// Bounded remote reconnect backoff steps (milliseconds).
pub const REMOTE_RECONNECT_BACKOFF_MS: [u64; 4] = [2_000, 5_000, 15_000, 30_000];

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RpcVersionRange {
    pub min: u32,
    pub max: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteHello {
    pub app: String,
    pub app_version: String,
    pub rpc: RpcVersionRange,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RpcNegotiation {
    Ok {
        version: u32,
        remote_needs_upgrade: bool,
    },
    Err {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopPairingInput {
    pub origin: String,
    pub code: String,
}

/// Newly paired remote desktop credential. Intentionally NOT `Serialize` and redacts `Debug`.
#[derive(Clone)]
pub struct PairedRemoteCredentials {
    pub token: SecretToken,
    pub device_id: String,
    pub hello: RemoteHello,
}

impl fmt::Debug for PairedRemoteCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairedRemoteCredentials")
            .field("token", &"[REDACTED]")
            .field("device_id", &self.device_id)
            .field("hello", &self.hello)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteClientState {
    Disconnected,
    Connecting,
    Connected {
        app_version: String,
        rpc_version: u32,
        remote_needs_upgrade: bool,
        connected_at: u64,
    },
    Refused {
        message: String,
        app_version: Option<String>,
    },
    Error {
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteRpcError {
    Unauthorized(String),
    UpgradeRequired(String),
    Refused(String),
    Transport(String),
}

impl fmt::Display for RemoteRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized(m)
            | Self::UpgradeRequired(m)
            | Self::Refused(m)
            | Self::Transport(m) => f.write_str(m),
        }
    }
}

fn valid_range(range: RpcVersionRange) -> bool {
    range.min >= 1 && range.min <= range.max
}

pub fn negotiate_rpc_version(
    local: RpcVersionRange,
    remote: Option<RpcVersionRange>,
) -> RpcNegotiation {
    let Some(remote) = remote.filter(|r| valid_range(*r)) else {
        return RpcNegotiation::Err {
            reason: "The remote did not say which protocol versions it speaks. Upgrade Warmstart on that machine."
                .to_string(),
        };
    };
    let version = local.max.min(remote.max);
    if version < local.min.max(remote.min) {
        let reason = if remote.max < local.min {
            format!(
                "The remote speaks protocol v{}–v{}; this app needs at least v{}. Upgrade Warmstart on the remote.",
                remote.min, remote.max, local.min
            )
        } else {
            format!(
                "The remote needs protocol v{} or newer; this app speaks up to v{}. Upgrade Warmstart on this computer.",
                remote.min, local.max
            )
        };
        return RpcNegotiation::Err { reason };
    }
    RpcNegotiation::Ok {
        version,
        remote_needs_upgrade: remote.max < local.max,
    }
}

/// Strictly parse a pasted desktop pairing link or origin + code pair.
///
/// Refuses non-`https://` addresses and strips any path/query leaving only `origin`.
pub fn parse_desktop_pairing(
    address: &str,
    code: Option<&str>,
) -> Result<DesktopPairingInput, String> {
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return Err(
            "Paste the pairing link, or type the address shown on the other computer.".to_string(),
        );
    }
    let with_scheme = if has_url_scheme(trimmed) {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let url = Url::parse(&with_scheme).map_err(|_| "That is not an address.".to_string())?;
    if url.scheme() != "https" {
        return Err(
            "A remote Warmstart is reached over HTTPS only. Use the https://…ts.net address it shows."
                .to_string(),
        );
    }
    let origin = url.origin().ascii_serialization();

    let from_link = url
        .fragment()
        .and_then(|frag| frag.split_once('?').map(|(_, q)| q))
        .and_then(|query| {
            query.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                (k == "code").then_some(v)
            })
        });
    let chosen = code
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(from_link)
        .unwrap_or("")
        .to_ascii_uppercase();
    if chosen.len() != 8 || !chosen.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(
            "Enter the eight-character pairing code shown on the other computer.".to_string(),
        );
    }
    Ok(DesktopPairingInput {
        origin,
        code: chosen,
    })
}

fn has_url_scheme(input: &str) -> bool {
    let Some((scheme, _)) = input.split_once("://") else {
        return false;
    };
    let mut chars = scheme.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

pub fn remote_events_ws_url(origin: &str) -> Result<String, String> {
    let parsed = Url::parse(origin).map_err(|_| "invalid remote origin URL".to_string())?;
    let ws_scheme = match parsed.scheme() {
        "https" => "wss",
        _ => return Err("remote event socket requires HTTPS origin".to_string()),
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| "remote origin URL is missing a host".to_string())?;
    let port_part = parsed
        .port()
        .map(|p| format!(":{p}"))
        .unwrap_or_default();
    Ok(format!("{ws_scheme}://{host}{port_part}/remote/events"))
}

/// Build an authenticated WebSocket upgrade request for `/remote/events`.
///
/// Errors NEVER interpolate the bearer token.
pub fn build_remote_ws_request(
    origin: &str,
    token: &SecretToken,
    rpc_version: u32,
) -> Result<Request<()>, String> {
    let url = remote_events_ws_url(origin)?;
    build_remote_ws_request_for_url(&url, token, rpc_version)
}

fn build_remote_ws_request_for_url(
    ws_url: &str,
    token: &SecretToken,
    rpc_version: u32,
) -> Result<Request<()>, String> {
    let mut req = ws_url
        .into_client_request()
        .map_err(|_| "failed to construct remote /remote/events WebSocket request".to_string())?;
    let auth = HeaderValue::from_str(&format!("Bearer {}", token.as_str()))
        .map_err(|_| "invalid remote authorization header value".to_string())?;
    let ver = HeaderValue::from_str(&rpc_version.to_string())
        .map_err(|_| "invalid remote RPC version header".to_string())?;
    req.headers_mut().insert(AUTHORIZATION, auth);
    req.headers_mut().insert(RPC_VERSION_HEADER, ver);
    Ok(req)
}

pub async fn hello_remote(
    http: &reqwest::Client,
    origin: &str,
) -> Result<(RemoteHello, RpcNegotiation), String> {
    let url = format!("{}/remote/hello", origin.trim_end_matches('/'));
    let res = http
        .get(&url)
        .timeout(HELLO_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("Could not reach {origin} ({e}). Both computers must be signed in to the same tailnet."))?;

    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(format!(
            "{origin} is not a Warmstart that accepts desktops. Upgrade Warmstart on that computer."
        ));
    }
    if !res.status().is_success() {
        return Err(format!(
            "{origin} did not answer as a Warmstart that accepts desktops (HTTP {}).",
            res.status().as_u16()
        ));
    }
    let body: Value = res.json().await.map_err(|_| {
        format!("{origin} did not answer as a Warmstart that accepts desktops.")
    })?;
    if body.get("app").and_then(Value::as_str) != Some("warmstart") {
        return Err(format!(
            "{origin} did not answer as a Warmstart that accepts desktops."
        ));
    }
    let app_version = body
        .get("appVersion")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let rpc_range = body
        .get("rpc")
        .and_then(|v| serde_json::from_value::<RpcVersionRange>(v.clone()).ok());
    let negotiation = negotiate_rpc_version(RPC_VERSION, rpc_range);
    let rpc = rpc_range.unwrap_or(RpcVersionRange { min: 0, max: 0 });
    Ok((
        RemoteHello {
            app: "warmstart".to_string(),
            app_version,
            rpc,
        },
        negotiation,
    ))
}

/// Handshake first (so incompatible peers never consume a code), then redeem a desktop pairing code.
pub async fn pair_remote_exchange(
    http: &reqwest::Client,
    origin: &str,
    code: &str,
    device_label: &str,
) -> Result<PairedRemoteCredentials, String> {
    let (hello, negotiation) = hello_remote(http, origin).await?;
    if let RpcNegotiation::Err { reason } = negotiation {
        return Err(reason);
    }

    let url = format!("{}/remote/pair", origin.trim_end_matches('/'));
    let res = http
        .post(&url)
        .timeout(HELLO_TIMEOUT)
        .json(&json!({
            "code": code,
            "label": device_label,
            "kind": "desktop",
        }))
        .send()
        .await
        .map_err(|e| format!("Could not reach {origin} to pair ({e})."))?;

    let status = res.status();
    let body: Value = res.json().await.unwrap_or(Value::Null);

    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(
            "That pairing code was not accepted. Codes work once and last two minutes — generate a new one."
                .to_string(),
        );
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(
            "Too many pairing attempts from this computer. Wait a minute and try again."
                .to_string(),
        );
    }
    if !status.is_success() {
        let msg = crate::daemon::extract_rpc_error_message(&body)
            .unwrap_or_else(|| format!("pairing failed with HTTP {}", status.as_u16()));
        return Err(msg);
    }

    let kind = body.get("kind").and_then(Value::as_str);
    if kind != Some("desktop") {
        return Err(
            "The remote did not issue a desktop credential. Upgrade Warmstart on that computer."
                .to_string(),
        );
    }
    let token = body
        .get("token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "The remote pairing response omitted a token.".to_string())?;
    let device_id = body
        .get("deviceId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "The remote pairing response omitted a device id.".to_string())?;

    Ok(PairedRemoteCredentials {
        token: SecretToken::new(token),
        device_id: device_id.to_string(),
        hello,
    })
}

/// Dispatch one authenticated remote RPC call, keeping `SecretToken` strictly inside Rust.
#[allow(clippy::too_many_arguments)]
pub async fn remote_rpc(
    http: &reqwest::Client,
    origin: &str,
    token: &SecretToken,
    rpc_version: u32,
    id: u64,
    method: &str,
    params: Option<Value>,
    timeout: Option<Duration>,
) -> Result<Value, RemoteRpcError> {
    let url = format!("{}/remote/rpc", origin.trim_end_matches('/'));
    let payload = json!({
        "id": id,
        "method": method,
        "params": params.unwrap_or(Value::Null),
    });
    let mut req = http
        .post(&url)
        .bearer_auth(token.as_str())
        .header(RPC_VERSION_HEADER, rpc_version.to_string())
        .json(&payload);
    if let Some(t) = timeout {
        req = req.timeout(t);
    }
    let res = req.send().await.map_err(|e| {
        RemoteRpcError::Transport(format!("could not reach {origin} for '{method}' ({e})"))
    })?;

    let status = res.status();
    if status == reqwest::StatusCode::UPGRADE_REQUIRED {
        return Err(RemoteRpcError::UpgradeRequired(format!(
            "{origin} was upgraded and no longer speaks this protocol version. Reconnecting…"
        )));
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(RemoteRpcError::Unauthorized(
            "That computer no longer recognises this one.".to_string(),
        ));
    }
    let body: Value = res.json().await.map_err(|e| {
        RemoteRpcError::Transport(format!("invalid RPC response for '{method}': {e}"))
    })?;
    if !status.is_success() {
        let msg = crate::daemon::extract_rpc_error_message(&body)
            .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
        return Err(RemoteRpcError::Refused(format!(
            "{origin} refused '{method}': {msg}"
        )));
    }
    if body.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = body
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("RPC call failed")
            .to_string();
        return Err(RemoteRpcError::Refused(msg));
    }
    Ok(body.get("result").cloned().unwrap_or(Value::Null))
}

pub trait RemoteEventsSink: Send + Sync {
    fn on_state(&self, state: RemoteClientState);
    fn on_event(&self, event: Value);
}

#[derive(Clone)]
pub struct RemoteEventsConfig {
    pub origin: String,
    pub token: SecretToken,
    pub http: reqwest::Client,
    pub sink: Arc<dyn RemoteEventsSink>,
    pub backoff_ms: Vec<u64>,
}

/// Spawn the background remote HTTPS/WSS event loop with handshake + health verification
/// and bounded reconnect backoff.
pub fn spawn_remote_events_loop(config: RemoteEventsConfig) -> EventsStreamHandle {
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let backoff = if config.backoff_ms.is_empty() {
        REMOTE_RECONNECT_BACKOFF_MS.to_vec()
    } else {
        config.backoff_ms
    };

    let join = tokio::spawn(async move {
        let mut attempt = 0usize;
        loop {
            if *cancel_rx.borrow() {
                break;
            }
            config.sink.on_state(RemoteClientState::Connecting);

            let (hello, negotiation) = match tokio::select! {
                _ = cancel_rx.changed() => return,
                res = hello_remote(&config.http, &config.origin) => res,
            } {
                Ok(pair) => pair,
                Err(msg) => {
                    config.sink.on_state(RemoteClientState::Error { message: msg });
                    let wait = Duration::from_millis(backoff[attempt.min(backoff.len() - 1)]);
                    attempt += 1;
                    tokio::select! {
                        _ = cancel_rx.changed() => return,
                        _ = tokio::time::sleep(wait) => continue,
                    }
                }
            };

            let (rpc_version, remote_needs_upgrade) = match negotiation {
                RpcNegotiation::Ok {
                    version,
                    remote_needs_upgrade,
                } => (version, remote_needs_upgrade),
                RpcNegotiation::Err { reason } => {
                    config.sink.on_state(RemoteClientState::Refused {
                        message: reason,
                        app_version: Some(hello.app_version),
                    });
                    return;
                }
            };

            let health_url = format!("{}/remote/health", config.origin.trim_end_matches('/'));
            let health = tokio::select! {
                _ = cancel_rx.changed() => return,
                res = config
                    .http
                    .get(&health_url)
                    .bearer_auth(config.token.as_str())
                    .header(RPC_VERSION_HEADER, rpc_version.to_string())
                    .timeout(HELLO_TIMEOUT)
                    .send() => res,
            };

            let health_resp = match health {
                Ok(r) => r,
                Err(e) => {
                    config.sink.on_state(RemoteClientState::Error {
                        message: format!("Could not verify remote health ({e})"),
                    });
                    let wait = Duration::from_millis(backoff[attempt.min(backoff.len() - 1)]);
                    attempt += 1;
                    tokio::select! {
                        _ = cancel_rx.changed() => return,
                        _ = tokio::time::sleep(wait) => continue,
                    }
                }
            };
            if health_resp.status() == reqwest::StatusCode::UNAUTHORIZED {
                config.sink.on_state(RemoteClientState::Refused {
                    message: "That computer no longer recognises this one — its pairing was revoked there. Forget it here and pair again."
                        .to_string(),
                    app_version: Some(hello.app_version),
                });
                return;
            }
            if health_resp.status() == reqwest::StatusCode::FORBIDDEN {
                let body: Value = health_resp.json().await.unwrap_or(Value::Null);
                let err_msg = body
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("forbidden");
                config.sink.on_state(RemoteClientState::Error {
                    message: format!("That computer refused the connection: {err_msg}."),
                });
                let wait = Duration::from_millis(backoff[attempt.min(backoff.len() - 1)]);
                attempt += 1;
                tokio::select! {
                    _ = cancel_rx.changed() => return,
                    _ = tokio::time::sleep(wait) => continue,
                }
            }
            if !health_resp.status().is_success() {
                config.sink.on_state(RemoteClientState::Error {
                    message: format!("the remote answered HTTP {}", health_resp.status().as_u16()),
                });
                let wait = Duration::from_millis(backoff[attempt.min(backoff.len() - 1)]);
                attempt += 1;
                tokio::select! {
                    _ = cancel_rx.changed() => return,
                    _ = tokio::time::sleep(wait) => continue,
                }
            }

            let ws_req = match build_remote_ws_request(&config.origin, &config.token, rpc_version) {
                Ok(r) => r,
                Err(msg) => {
                    config.sink.on_state(RemoteClientState::Error { message: msg });
                    return;
                }
            };

            let ws_stream = match tokio::select! {
                _ = cancel_rx.changed() => return,
                res = tokio_tungstenite::connect_async(ws_req) => res,
            } {
                Ok((stream, _)) => stream,
                Err(e) => {
                    config.sink.on_state(RemoteClientState::Error {
                        message: format!("remote event socket failed ({e})"),
                    });
                    let wait = Duration::from_millis(backoff[attempt.min(backoff.len() - 1)]);
                    attempt += 1;
                    tokio::select! {
                        _ = cancel_rx.changed() => return,
                        _ = tokio::time::sleep(wait) => continue,
                    }
                }
            };

            attempt = 0;
            config.sink.on_state(RemoteClientState::Connected {
                app_version: hello.app_version.clone(),
                rpc_version,
                remote_needs_upgrade,
                connected_at: unix_now_ms(),
            });

            let (_, mut read) = ws_stream.split();
            loop {
                tokio::select! {
                    _ = cancel_rx.changed() => return,
                    frame = read.next() => match frame {
                        Some(Ok(Message::Text(text))) => {
                            if let Ok(val) = serde_json::from_str::<Value>(text.as_str()) {
                                config.sink.on_event(val);
                            }
                        }
                        Some(Ok(Message::Binary(bytes))) => {
                            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                                config.sink.on_event(val);
                            }
                        }
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                        Some(Ok(_)) => {}
                    }
                }
            }

            if *cancel_rx.borrow() {
                break;
            }
            config.sink.on_state(RemoteClientState::Error {
                message: "The connection to that computer dropped. Reconnecting…".to_string(),
            });
            let wait = Duration::from_millis(backoff[attempt.min(backoff.len() - 1)]);
            attempt += 1;
            tokio::select! {
                _ = cancel_rx.changed() => return,
                _ = tokio::time::sleep(wait) => {}
            }
        }
    });

    EventsStreamHandle::new(cancel_tx, join)
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn parse_desktop_pairing_enforces_https_and_extracts_code() {
        let parsed = parse_desktop_pairing(
            "https://desk.tail.ts.net:8787/extra/path/#/desktop-pair?code=ab12cd34",
            None,
        )
        .unwrap();
        assert_eq!(parsed.origin, "https://desk.tail.ts.net:8787");
        assert_eq!(parsed.code, "AB12CD34");

        // Explicit code overrides fragment.
        let over = parse_desktop_pairing("desk.tail.ts.net:8787", Some("zx98yw76")).unwrap();
        assert_eq!(over.origin, "https://desk.tail.ts.net:8787");
        assert_eq!(over.code, "ZX98YW76");

        // Plain HTTP MUST be refused.
        assert!(parse_desktop_pairing("http://desk.tail.ts.net:8787", Some("AB12CD34")).is_err());
        // Short code refused.
        assert!(parse_desktop_pairing("https://desk.tail.ts.net:8787", Some("SHORT")).is_err());
    }

    #[test]
    fn ws_request_and_paired_credentials_never_leak_token() {
        const SECRET: &str = "remote-super-secret-token-xyz";
        let tok = SecretToken::new(SECRET);
        let creds = PairedRemoteCredentials {
            token: tok.clone(),
            device_id: "dev-1".into(),
            hello: RemoteHello {
                app: "warmstart".into(),
                app_version: "0.3.18".into(),
                rpc: RPC_VERSION,
            },
        };
        assert!(!format!("{creds:?}").contains(SECRET));
        assert!(format!("{creds:?}").contains("[REDACTED]"));

        // WS URL enforces HTTPS -> WSS.
        assert_eq!(
            remote_events_ws_url("https://desk.tail.ts.net:8787").unwrap(),
            "wss://desk.tail.ts.net:8787/remote/events"
        );
        assert!(remote_events_ws_url("http://desk.tail.ts.net:8787").is_err());

        // Invalid header char error never leaks token.
        let bad = SecretToken::new("bad\nsecret-val");
        let err = build_remote_ws_request("https://desk.tail.ts.net:8787", &bad, 1).unwrap_err();
        assert!(!err.contains("secret-val"));
    }

    #[tokio::test]
    async fn remote_rpc_sends_bearer_and_version_header_and_maps_statuses() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        const TOK: &str = "tok-never-leak-777";

        let server = tokio::spawn(async move {
            // Request 1: expect valid headers and reply ok.
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("POST /remote/rpc"));
            assert!(req.to_ascii_lowercase().contains(&format!("authorization: bearer {TOK}")));
            assert!(req.to_ascii_lowercase().contains("x-warmstart-rpc: 1"));
            let ok_body = r#"{"id":1,"ok":true,"result":{"hello":"world"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok_body}",
                ok_body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();

            // Request 2: 401 Unauthorized.
            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = s2.read(&mut buf).await.unwrap();
            let b2 = r#"{"error":"revoked"}"#;
            let r2 = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b2}",
                b2.len()
            );
            s2.write_all(r2.as_bytes()).await.unwrap();

            // Request 3: 426 Upgrade Required.
            let (mut s3, _) = listener.accept().await.unwrap();
            let _ = s3.read(&mut buf).await.unwrap();
            let b3 = r#"{"error":"upgrade"}"#;
            let r3 = format!(
                "HTTP/1.1 426 Upgrade Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b3}",
                b3.len()
            );
            s3.write_all(r3.as_bytes()).await.unwrap();

            // Request 4: 404 with daemon object error envelope.
            let (mut s4, _) = listener.accept().await.unwrap();
            let _ = s4.read(&mut buf).await.unwrap();
            let b4 = r#"{"ok":false,"error":{"message":"unknown method: bogus.rpc"}}"#;
            let r4 = format!(
                "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b4}",
                b4.len()
            );
            s4.write_all(r4.as_bytes()).await.unwrap();
        });

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let token = SecretToken::new(TOK);

        let res = remote_rpc(&http, &origin, &token, 1, 1, "health", None, None)
            .await
            .unwrap();
        assert_eq!(res["hello"], "world");

        let e401 = remote_rpc(&http, &origin, &token, 1, 2, "health", None, None)
            .await
            .unwrap_err();
        assert!(matches!(e401, RemoteRpcError::Unauthorized(_)));
        assert!(!e401.to_string().contains(TOK));

        let e426 = remote_rpc(&http, &origin, &token, 1, 3, "health", None, None)
            .await
            .unwrap_err();
        assert!(matches!(e426, RemoteRpcError::UpgradeRequired(_)));
        assert!(!e426.to_string().contains(TOK));

        let e404 = remote_rpc(&http, &origin, &token, 1, 4, "bogus.rpc", None, None)
            .await
            .unwrap_err();
        assert!(matches!(e404, RemoteRpcError::Refused(_)));
        assert!(e404.to_string().contains("unknown method: bogus.rpc"), "got: {e404}");

        server.abort();
    }
}
