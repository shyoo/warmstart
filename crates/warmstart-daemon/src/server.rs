//! Loopback HTTP/WebSocket daemon server (`axum`).
//!
//! Mirrors `src/daemon/server.ts`:
//! - Bound strictly to loopback (`127.0.0.1`).
//! - `POST /agent` is checked **before** daemon token auth and never accepts the daemon token.
//! - `GET /health`, `POST /rpc`, and `GET /events` require constant-time bearer token auth.
//! - Enforces `MAX_BODY_BYTES` = 16 MB, returning HTTP `413` JSON.
//! - Sets `access-control-allow-origin: null` on all JSON responses.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::Router;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use warmstart_protocol::RpcRequest;

use crate::performance::now_ms;
use crate::rpc::{dispatch_rpc_async, AgentAuthHandler, DenyAllAgentAuth, RpcState};
use crate::DaemonError;

/// Maximum JSON request body accepted on `/rpc` and `/agent` (16 MB).
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone)]
struct ServerState {
    token: Arc<str>,
    rpc: RpcState,
    agent_auth: Arc<dyn AgentAuthHandler>,
    shutdown_rx: watch::Receiver<bool>,
}

/// Running loopback HTTP/WebSocket server handle.
pub struct DaemonServer {
    pub addr: SocketAddr,
    pub port: u16,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl DaemonServer {
    /// Build the `axum::Router` without binding (useful for direct tests).
    pub fn build_router(
        token: impl Into<Arc<str>>,
        rpc: RpcState,
        agent_auth: Option<Arc<dyn AgentAuthHandler>>,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Router {
        let state = ServerState {
            token: token.into(),
            rpc,
            agent_auth: agent_auth.unwrap_or_else(|| Arc::new(DenyAllAgentAuth)),
            shutdown_rx,
        };
        Router::new()
            // `/agent` MUST be routed and authenticated separately from the daemon token.
            .route("/agent", any(handle_agent))
            .route("/health", get(handle_health))
            .route("/rpc", post(handle_rpc))
            .route("/events", get(handle_events))
            .fallback(any(handle_fallback))
            // Disable axum's 2 MB default limit so our explicit 16 MB check emits 413 JSON.
            .layer(DefaultBodyLimit::disable())
            .with_state(state)
    }

    /// Bind strictly to a loopback address (`127.0.0.1:<port>`) and start serving.
    pub async fn bind(
        addr: SocketAddr,
        token: impl Into<Arc<str>>,
        rpc: RpcState,
        agent_auth: Option<Arc<dyn AgentAuthHandler>>,
        shutdown_tx: watch::Sender<bool>,
    ) -> Result<Self, DaemonError> {
        if !addr.ip().is_loopback() {
            return Err(DaemonError::NonLoopbackBind(addr));
        }
        let listener = TcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;
        let port = local_addr.port();

        let mut shutdown_rx = shutdown_tx.subscribe();
        let router = Self::build_router(token, rpc, agent_auth, shutdown_tx.subscribe());

        let task = tokio::spawn(async move {
            let shutdown_fut = async move {
                while !*shutdown_rx.borrow() {
                    if shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            };
            if let Err(err) = axum::serve(listener, router)
                .with_graceful_shutdown(shutdown_fut)
                .await
            {
                tracing::warn!("orchestratord server exited with error: {err}");
            }
        });

        tracing::info!("orchestratord listening on {local_addr}");
        Ok(Self {
            addr: local_addr,
            port,
            shutdown_tx,
            task,
        })
    }

    /// Trigger graceful shutdown and wait for the HTTP server task to finish.
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.task.await;
    }

    /// Wait until shutdown is requested (e.g. via `daemon.stop`), then drain and return.
    pub async fn wait_for_shutdown(self) {
        let mut rx = self.shutdown_tx.subscribe();
        while !*rx.borrow() {
            if rx.changed().await.is_err() {
                break;
            }
        }
        let _ = self.task.await;
    }
}

/// Constant-time byte slice equality check (avoids timing side channels on bearer tokens).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    raw.strip_prefix("Bearer ")
}

fn is_daemon_authorized(headers: &HeaderMap, expected: &str) -> bool {
    match extract_bearer(headers) {
        Some(given) => constant_time_eq(given.as_bytes(), expected.as_bytes()),
        None => false,
    }
}

fn json_response(status: StatusCode, body: &Value) -> Response {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::new(Body::from(payload));
    *resp.status_mut() = status;
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    // Nothing served here is meant for a browser origin to read.
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("null"),
    );
    resp
}

async fn read_rpc_body(body: Body) -> Result<RpcRequest, Response> {
    let bytes = match to_bytes(body, MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            let limit_mb = MAX_BODY_BYTES / (1024 * 1024);
            tracing::warn!("rpc body rejected (> {limit_mb} MB limit)");
            return Err(json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                &json!({ "error": format!("request too large (limit is {limit_mb} MB)") }),
            ));
        }
    };
    serde_json::from_slice::<RpcRequest>(&bytes).map_err(|_| {
        json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "malformed json" }),
        )
    })
}

async fn handle_agent(
    State(state): State<ServerState>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if method != Method::POST {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "id": Value::Null, "ok": false, "error": { "message": "not found" } }),
        );
    }

    // Never accept the daemon token on `/agent` — only per-session tokens via `AgentAuthHandler`.
    let bearer = extract_bearer(&headers);
    let session_id = bearer
        .filter(|tok| !constant_time_eq(tok.as_bytes(), state.token.as_bytes()))
        .and_then(|tok| state.agent_auth.authorize_token(tok));

    let Some(session_id) = session_id else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({
                "id": Value::Null,
                "ok": false,
                "error": {
                    "message": "warmstart-agent is not authorised here: its token belongs to no live Warmstart session."
                }
            }),
        );
    };

    let request = match read_rpc_body(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };

    let agent_auth = Arc::clone(&state.agent_auth);
    let rpc = state.rpc.clone();
    let req_id = request.id.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        agent_auth.handle_agent_rpc(&session_id, &request, &rpc)
    })
    .await;

    match outcome {
        Ok(Ok(result)) => json_response(
            StatusCode::OK,
            &json!({ "id": req_id, "ok": true, "result": result }),
        ),
        Ok(Err((code, message))) => {
            let status = StatusCode::from_u16(code).unwrap_or(StatusCode::OK);
            json_response(
                status,
                &json!({ "id": req_id, "ok": false, "error": { "message": message } }),
            )
        }
        Err(join_err) => {
            tracing::error!("agent RPC worker panicked: {join_err}");
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({
                    "id": req_id,
                    "ok": false,
                    "error": { "message": "internal error handling agent request" }
                }),
            )
        }
    }
}

async fn handle_health(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    if !is_daemon_authorized(&headers, &state.token) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "unauthorized" }),
        );
    }
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "version": state.rpc.version,
            "uptimeMs": (now_ms() - state.rpc.started_at).max(0),
        }),
    )
}

async fn handle_rpc(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !is_daemon_authorized(&headers, &state.token) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "unauthorized" }),
        );
    }
    let request = match read_rpc_body(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };

    let method = request.method.clone();
    let total_guard = state.rpc.timings.begin(&format!("RPC total {method}"));
    let (code, rpc_resp) = dispatch_rpc_async(&state.rpc, &request).await;
    let failed = !rpc_resp.is_ok();

    let encode_guard = state.rpc.timings.begin(&format!("RPC encode {method}"));
    let payload = serde_json::to_vec(&rpc_resp).unwrap_or_else(|_| b"{}".to_vec());
    let bytes = payload.len() as u64;
    encode_guard.finish(false, Some(bytes));
    total_guard.finish(failed, Some(bytes));

    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut resp = Response::new(Body::from(payload));
    *resp.status_mut() = status;
    let resp_headers = resp.headers_mut();
    resp_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp_headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("null"),
    );
    resp
}

async fn handle_events(
    State(state): State<ServerState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !is_daemon_authorized(&headers, &state.token) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "unauthorized" }),
        );
    }
    let rx = state.rpc.events_tx.subscribe();
    let shutdown_rx = state.shutdown_rx.clone();
    ws.on_upgrade(move |socket| pump_events(socket, rx, shutdown_rx))
        .into_response()
}

async fn pump_events(
    mut socket: WebSocket,
    mut events_rx: tokio::sync::broadcast::Receiver<Arc<str>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            msg = events_rx.recv() => {
                match msg {
                    Ok(payload) => {
                        if socket.send(Message::Text(payload.as_ref().into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "events websocket lagged; closing connection so client resyncs"
                        );
                        let _ = socket.send(Message::Close(None)).await;
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = socket.next() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            }
        }
    }
}

async fn handle_fallback(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    if !is_daemon_authorized(&headers, &state.token) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "unauthorized" }),
        );
    }
    json_response(StatusCode::NOT_FOUND, &json!({ "error": "not found" }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::broadcast;
    use warmstart_adapters::AdapterRegistry;
    use warmstart_cost::CostModelCatalog;
    use warmstart_db::Db;
    use warmstart_runner::{AgentTokenStore, SessionRegistry};

    use crate::performance::TimingMetrics;

    #[test]
    fn constant_time_eq_compares_bytes_accurately() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreu"));
        assert!(!constant_time_eq(b"secret", b"secret2"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[tokio::test]
    async fn events_websocket_closes_on_broadcast_lag() {
        let dir = std::env::temp_dir()
            .join(format!("warmstart-server-lag-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db = Arc::new(Db::open(dir.join("warmstart.db")).expect("open db"));
        let cost_models = Arc::new(CostModelCatalog::default());
        let adapters = Arc::new(AdapterRegistry::builtin());
        let tokens = Arc::new(AgentTokenStore::new());
        let sessions = Arc::new(SessionRegistry::new(tokens, Some(Arc::clone(&db))));
        let timings = Arc::new(TimingMetrics::default());
        let (events_tx, _) = broadcast::channel(2);
        let (shutdown_tx, _) = watch::channel(false);
        let rpc = RpcState::new(
            db,
            cost_models,
            adapters,
            sessions,
            timings,
            events_tx.clone(),
            "lag-test".to_string(),
            1_000,
            shutdown_tx.clone(),
            dir.clone(),
        );
        let server = DaemonServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            "tok",
            rpc,
            None,
            shutdown_tx.clone(),
        )
        .await
        .expect("bind server");

        let mut ws = TcpStream::connect(server.addr).await.expect("connect ws");
        let req = format!(
            "GET /events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer tok\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            server.port
        );
        ws.write_all(req.as_bytes()).await.expect("write upgrade");
        let mut handshake = Vec::new();
        let mut byte = [0u8; 1];
        while !handshake.ends_with(b"\r\n\r\n") {
            ws.read_exact(&mut byte).await.expect("read handshake");
            handshake.push(byte[0]);
        }
        assert!(String::from_utf8_lossy(&handshake).starts_with("HTTP/1.1 101"));

        // Overflow the 2-slot broadcast buffer without draining the socket.
        for i in 0..64 {
            let _ = events_tx.send(Arc::from(json!({ "type": "task.activity", "i": i }).to_string()));
        }

        let closed = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let mut hdr = [0u8; 2];
                match ws.read_exact(&mut hdr).await {
                    Ok(_) => {
                        let opcode = hdr[0] & 0x0f;
                        if opcode == 0x8 {
                            return true;
                        }
                        let mut len = (hdr[1] & 0x7f) as usize;
                        if len == 126 {
                            let mut ext = [0u8; 2];
                            if ws.read_exact(&mut ext).await.is_err() {
                                return true;
                            }
                            len = u16::from_be_bytes(ext) as usize;
                        } else if len == 127 {
                            let mut ext = [0u8; 8];
                            if ws.read_exact(&mut ext).await.is_err() {
                                return true;
                            }
                            len = u64::from_be_bytes(ext) as usize;
                        }
                        let mut payload = vec![0u8; len];
                        if ws.read_exact(&mut payload).await.is_err() {
                            return true;
                        }
                    }
                    Err(_) => return true,
                }
            }
        })
        .await;

        let _ = shutdown_tx.send(true);
        let _ = server.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(closed, Ok(true), "lagged /events websocket must close");
    }
}
