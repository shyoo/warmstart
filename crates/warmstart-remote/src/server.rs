//! Axum HTTP router for the remote/mobile surface: pairing handshake, bearer-authenticated
//! RPC gateway with policy/scope enforcement, clean HTTP 413 body limit, and static mobile PWA
//! asset serving with MIME types and path-traversal protection.
//!
//! Ported from `src/daemon/remote/server.ts`.

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use warmstart_os::fspath::within_path;
use warmstart_protocol::{RpcRequest, RpcResponse};

use crate::desktoppolicy::{
    desktop_gate, desktop_refusal, DesktopGateResult, DesktopRequestFacts, RPC_VERSION,
    RPC_VERSION_HEADER,
};
use crate::devices::{
    subscribe_push, touch_device, unsubscribe_push, verify_device, PushSubscription, RemoteDevice,
    RemoteDeviceKind,
};
use crate::pairing::PairingRateLimiter;
use crate::policy::{in_scope, remote_method_access, within_remote_projects, RemoteAccess};
use crate::state::RemoteStateManager;
use crate::{now_ms, Result, MAX_REMOTE_BODY_BYTES};

/// Handler trait invoked after authentication, policy, and project-scope checks pass.
pub trait RpcDispatcher: Send + Sync {
    fn has_method(&self, method: &str) -> bool;
    fn call(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<Value, String>> + Send + '_>>;
}

#[derive(Debug, Clone)]
pub struct RemoteServerConfig {
    pub mobile_dir: Option<PathBuf>,
    pub app_version: String,
    /// True only when this listener terminates TLS (required for desktop pairing and RPC).
    pub encrypted: bool,
}

impl Default for RemoteServerConfig {
    fn default() -> Self {
        Self {
            mobile_dir: None,
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            encrypted: false,
        }
    }
}

pub struct RemoteServerState {
    pub manager: Arc<RemoteStateManager>,
    pub dispatcher: Arc<dyn RpcDispatcher>,
    pub config: RemoteServerConfig,
    pub rate_limiter: PairingRateLimiter,
}

impl RemoteServerState {
    pub fn new(
        manager: Arc<RemoteStateManager>,
        dispatcher: Arc<dyn RpcDispatcher>,
        config: RemoteServerConfig,
    ) -> Self {
        Self {
            manager,
            dispatcher,
            config,
            rate_limiter: PairingRateLimiter::new(),
        }
    }
}

/// Build the axum HTTP router with `MAX_REMOTE_BODY_BYTES` enforced explicitly (HTTP 413 JSON).
pub fn build_router(state: Arc<RemoteServerState>) -> Router {
    Router::new()
        .route("/remote/hello", get(handle_hello))
        .route("/remote/pair", post(handle_pair))
        .route("/remote/health", get(handle_health))
        .route("/remote/rpc", post(handle_rpc))
        .fallback(handle_static)
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

/// Bind an ephemeral loopback listener (`127.0.0.1:0`) and spawn `axum::serve`.
/// Never hard-codes a port.
pub async fn spawn_ephemeral_loopback(
    state: Arc<RemoteServerState>,
) -> Result<(SocketAddr, JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = build_router(state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    Ok((addr, handle))
}

fn json_response(status: StatusCode, body: &Value) -> Response {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::new(Body::from(payload));
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp
}

fn client_address<B>(req: &Request<B>) -> String {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip().to_string())
        .unwrap_or_else(|| "unknown".into())
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .filter(|t| !t.is_empty())
}

fn rpc_version_header(headers: &HeaderMap) -> Option<&str> {
    headers.get(RPC_VERSION_HEADER).and_then(|v| v.to_str().ok())
}

async fn read_json_body(headers: &HeaderMap, body: Body) -> std::result::Result<Value, Response> {
    if let Some(len_val) = headers.get(CONTENT_LENGTH) {
        if let Ok(len_str) = len_val.to_str() {
            if let Ok(len) = len_str.trim().parse::<usize>() {
                if len > MAX_REMOTE_BODY_BYTES {
                    return Err(json_response(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        &json!({ "error": "request body too large" }),
                    ));
                }
            }
        }
    }

    let bytes = match to_bytes(body, MAX_REMOTE_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return Err(json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                &json!({ "error": "request body too large" }),
            ));
        }
    };

    serde_json::from_slice::<Value>(&bytes)
        .map_err(|_| json_response(StatusCode::BAD_REQUEST, &json!({ "error": "malformed json" })))
}

fn authenticate(
    state: &RemoteServerState,
    headers: &HeaderMap,
) -> std::result::Result<RemoteDevice, Response> {
    let Some(token) = extract_bearer(headers) else {
        return Err(json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "unauthorized" }),
        ));
    };
    let device = match verify_device(state.manager.db(), token) {
        Ok(Some(d)) => d,
        Ok(None) => {
            return Err(json_response(
                StatusCode::UNAUTHORIZED,
                &json!({ "error": "unauthorized" }),
            ));
        }
        Err(_) => {
            tracing::error!("device authentication database lookup failed");
            return Err(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": "internal error" }),
            ));
        }
    };

    let Ok(cfg) = state.manager.config() else {
        return Err(json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": "internal error" }),
        ));
    };
    let admitted = match device.kind {
        RemoteDeviceKind::Desktop => cfg.desktops_enabled,
        RemoteDeviceKind::Phone => cfg.enabled,
    };
    if !admitted {
        return Err(json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "unauthorized" }),
        ));
    }
    Ok(device)
}

async fn handle_hello(State(state): State<Arc<RemoteServerState>>) -> Response {
    json_response(
        StatusCode::OK,
        &json!({
            "app": "warmstart",
            "appVersion": state.config.app_version,
            "rpc": RPC_VERSION,
        }),
    )
}

#[derive(Deserialize)]
struct PairRequestBody {
    code: Option<String>,
    label: Option<String>,
    kind: Option<String>,
}

async fn handle_pair(
    State(state): State<Arc<RemoteServerState>>,
    req: Request<Body>,
) -> Response {
    let address = client_address(&req);
    let (parts, body) = req.into_parts();
    let now = now_ms();

    let raw_json = match read_json_body(&parts.headers, body).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    if state.rate_limiter.is_limited(&address, now) {
        return json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({ "error": "too many pairing attempts" }),
        );
    }

    let parsed: PairRequestBody = match serde_json::from_value(raw_json) {
        Ok(p) => p,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "malformed json" }),
            );
        }
    };
    let code = parsed.code.as_deref().unwrap_or("").trim();
    let label = parsed.label.as_deref().unwrap_or("").trim();
    if code.is_empty() || label.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "code and label required" }),
        );
    }

    let kind = if parsed.kind.as_deref() == Some("desktop") {
        RemoteDeviceKind::Desktop
    } else {
        RemoteDeviceKind::Phone
    };

    let Ok(cfg) = state.manager.config() else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": "internal error" }),
        );
    };

    if kind == RemoteDeviceKind::Desktop && (!cfg.desktops_enabled || !state.config.encrypted) {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": "desktop pairing needs Allow paired desktops on, over HTTPS" }),
        );
    }
    if kind == RemoteDeviceKind::Phone && !cfg.enabled {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": "paired phones are switched off on this computer" }),
        );
    }

    match state
        .manager
        .redeem_pairing_code(code, label, &address, now, kind)
    {
        Ok(Some(minted)) => json_response(
            StatusCode::OK,
            &json!({
                "token": minted.token,
                "deviceId": minted.device.id,
                "kind": minted.device.kind,
            }),
        ),
        Ok(None) => {
            state.rate_limiter.record_failure(&address, now);
            json_response(
                StatusCode::UNAUTHORIZED,
                &json!({ "error": "invalid pairing code" }),
            )
        }
        Err(_) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": "internal error" }),
        ),
    }
}

async fn handle_health(
    State(state): State<Arc<RemoteServerState>>,
    req: Request<Body>,
) -> Response {
    let address = client_address(&req);
    let device = match authenticate(&state, req.headers()) {
        Ok(d) => d,
        Err(resp) => return resp,
    };

    if device.kind == RemoteDeviceKind::Desktop {
        let Ok(cfg) = state.manager.config() else {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": "internal error" }),
            );
        };
        let gate = desktop_gate(&DesktopRequestFacts {
            desktops_enabled: cfg.desktops_enabled,
            encrypted: state.config.encrypted,
            rpc_version: rpc_version_header(req.headers()),
        });
        match gate {
            DesktopGateResult::Refused { status, error } => {
                let code = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
                return json_response(code, &json!({ "error": error }));
            }
            DesktopGateResult::Ok { version } => {
                let _ = touch_device(state.manager.db(), &device.id, &address, now_ms());
                return json_response(
                    StatusCode::OK,
                    &json!({
                        "ok": true,
                        "appVersion": state.config.app_version,
                        "rpc": version,
                    }),
                );
            }
        }
    }

    let _ = touch_device(state.manager.db(), &device.id, &address, now_ms());
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn handle_rpc(
    State(state): State<Arc<RemoteServerState>>,
    req: Request<Body>,
) -> Response {
    let address = client_address(&req);
    let (parts, body) = req.into_parts();

    // Enforce body limit before parsing JSON so oversized payloads always get clean HTTP 413 JSON.
    let raw_json = match read_json_body(&parts.headers, body).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let device = match authenticate(&state, &parts.headers) {
        Ok(d) => d,
        Err(resp) => return resp,
    };

    let rpc_req: RpcRequest = match serde_json::from_value(raw_json) {
        Ok(r) => r,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "malformed json" }),
            );
        }
    };

    if device.kind == RemoteDeviceKind::Desktop {
        return handle_desktop_rpc(&state, &device, &address, &parts.headers, rpc_req).await;
    }

    let _ = touch_device(state.manager.db(), &device.id, &address, now_ms());
    let method = rpc_req.method.as_str();

    // Fail closed on unknown methods; deny explicitly disallowed methods.
    match remote_method_access(method) {
        None => {
            return json_response(
                StatusCode::NOT_FOUND,
                &json!({ "error": "unknown method" }),
            );
        }
        Some(RemoteAccess::Deny) => {
            return json_response(
                StatusCode::FORBIDDEN,
                &json!({ "error": format!("remote access denied for '{method}'") }),
            );
        }
        Some(RemoteAccess::Read | RemoteAccess::Write) => {}
    }

    // Per-project scoping: 404 (not 403) so unexposed projects are indistinguishable from absent ones.
    let allowed_scope = in_scope(state.manager.db(), method, rpc_req.params.as_ref()).unwrap_or(false);
    if !allowed_scope {
        return json_response(StatusCode::NOT_FOUND, &json!({ "error": "not found" }));
    }

    // Special device-bound push subscription handlers.
    if method == "remote.subscribe" {
        let Some(params) = rpc_req.params else {
            return json_response(
                StatusCode::OK,
                &serde_json::to_value(RpcResponse::err(
                    rpc_req.id,
                    "subscription params required",
                    None,
                ))
                .unwrap_or_default(),
            );
        };
        let sub: PushSubscription = match serde_json::from_value(params) {
            Ok(s) => s,
            Err(err) => {
                return json_response(
                    StatusCode::OK,
                    &serde_json::to_value(RpcResponse::err(
                        rpc_req.id,
                        format!("invalid push subscription: {err}"),
                        None,
                    ))
                    .unwrap_or_default(),
                );
            }
        };
        return match subscribe_push(state.manager.db(), &device.id, &sub, now_ms()) {
            Ok(()) => json_response(
                StatusCode::OK,
                &serde_json::to_value(RpcResponse::ok(rpc_req.id, json!({ "ok": true })))
                    .unwrap_or_default(),
            ),
            Err(err) => json_response(
                StatusCode::OK,
                &serde_json::to_value(RpcResponse::err(rpc_req.id, err.to_string(), None))
                    .unwrap_or_default(),
            ),
        };
    }

    if method == "remote.unsubscribe" {
        let endpoint = rpc_req
            .params
            .as_ref()
            .and_then(|p| p.get("endpoint"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return match unsubscribe_push(state.manager.db(), endpoint) {
            Ok(_) => json_response(
                StatusCode::OK,
                &serde_json::to_value(RpcResponse::ok(rpc_req.id, json!({ "ok": true })))
                    .unwrap_or_default(),
            ),
            Err(err) => json_response(
                StatusCode::OK,
                &serde_json::to_value(RpcResponse::err(rpc_req.id, err.to_string(), None))
                    .unwrap_or_default(),
            ),
        };
    }

    if !state.dispatcher.has_method(method) {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "unknown method" }),
        );
    }

    match state.dispatcher.call(method, rpc_req.params).await {
        Ok(raw) => match within_remote_projects(state.manager.db(), method, raw) {
            Ok(filtered) => json_response(
                StatusCode::OK,
                &serde_json::to_value(RpcResponse::ok(rpc_req.id, filtered)).unwrap_or_default(),
            ),
            Err(err) => json_response(
                StatusCode::OK,
                &serde_json::to_value(RpcResponse::err(rpc_req.id, err.to_string(), None))
                    .unwrap_or_default(),
            ),
        },
        Err(message) => json_response(
            StatusCode::OK,
            &serde_json::to_value(RpcResponse::err(rpc_req.id, message, None)).unwrap_or_default(),
        ),
    }
}

async fn handle_desktop_rpc(
    state: &RemoteServerState,
    device: &RemoteDevice,
    address: &str,
    headers: &HeaderMap,
    rpc_req: RpcRequest,
) -> Response {
    let Ok(cfg) = state.manager.config() else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": "internal error" }),
        );
    };
    let gate = desktop_gate(&DesktopRequestFacts {
        desktops_enabled: cfg.desktops_enabled,
        encrypted: state.config.encrypted,
        rpc_version: rpc_version_header(headers),
    });
    if let DesktopGateResult::Refused { status, error } = gate {
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
        return json_response(code, &json!({ "error": error }));
    }

    let _ = touch_device(state.manager.db(), &device.id, address, now_ms());
    let method = rpc_req.method.as_str();

    if let Some(refusal) = desktop_refusal(method) {
        return json_response(StatusCode::FORBIDDEN, &json!({ "error": refusal }));
    }
    if !state.dispatcher.has_method(method) {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "unknown method" }),
        );
    }

    match state.dispatcher.call(method, rpc_req.params).await {
        Ok(result) => json_response(
            StatusCode::OK,
            &serde_json::to_value(RpcResponse::ok(rpc_req.id, result)).unwrap_or_default(),
        ),
        Err(message) => json_response(
            StatusCode::OK,
            &serde_json::to_value(RpcResponse::err(rpc_req.id, message, None)).unwrap_or_default(),
        ),
    }
}

async fn handle_static(
    State(state): State<Arc<RemoteServerState>>,
    req: Request<Body>,
) -> Response {
    let path = req.uri().path();
    // Never fall through to SPA HTML for `/remote` or `/remote/*`.
    if path == "/remote" || path.starts_with("/remote/") {
        return json_response(StatusCode::NOT_FOUND, &json!({ "error": "not found" }));
    }

    let Some(ref mobile_dir) = state.config.mobile_dir else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(CONTENT_TYPE, "text/plain; charset=utf-8")],
            "mobile app has not been built",
        )
            .into_response();
    };
    if !mobile_dir.is_dir() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(CONTENT_TYPE, "text/plain; charset=utf-8")],
            "mobile app has not been built",
        )
            .into_response();
    }

    let decoded = match percent_decode_path(path) {
        Ok(d) => d,
        Err(()) => {
            return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "invalid path" }));
        }
    };

    if decoded.contains('\0') {
        return json_response(StatusCode::FORBIDDEN, &json!({ "error": "forbidden" }));
    }

    // Normalize slashes before checking traversal segments.
    let normalized = decoded.replace('\\', "/");
    let relative = if normalized == "/" || normalized.is_empty() {
        "index.html".to_string()
    } else {
        normalized.trim_start_matches('/').to_string()
    };

    // Explicitly reject any path-traversal component.
    for segment in Path::new(&relative).components() {
        match segment {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return json_response(StatusCode::FORBIDDEN, &json!({ "error": "forbidden" }));
            }
            _ => {}
        }
    }
    if relative.split('/').any(|s| s == "..") {
        return json_response(StatusCode::FORBIDDEN, &json!({ "error": "forbidden" }));
    }

    let candidate = mobile_dir.join(&relative);
    if !within_path(mobile_dir, &candidate) {
        return json_response(StatusCode::FORBIDDEN, &json!({ "error": "forbidden" }));
    }

    let target = if candidate.is_file() {
        // Also guard against symlink escapes.
        match (std::fs::canonicalize(mobile_dir), std::fs::canonicalize(&candidate)) {
            (Ok(canon_base), Ok(canon_target)) if within_path(&canon_base, &canon_target) => {
                canon_target
            }
            _ => {
                return json_response(StatusCode::FORBIDDEN, &json!({ "error": "forbidden" }));
            }
        }
    } else {
        let index_path = mobile_dir.join("index.html");
        if !index_path.is_file() {
            return json_response(StatusCode::NOT_FOUND, &json!({ "error": "not found" }));
        }
        index_path
    };

    let bytes = match tokio::fs::read(&target).await {
        Ok(b) => b,
        Err(_) => {
            return json_response(StatusCode::NOT_FOUND, &json!({ "error": "not found" }));
        }
    };

    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("index.html");
    let cache_control =
        if file_name == "index.html" || file_name == "sw.js" || file_name.ends_with(".webmanifest")
        {
            "no-cache"
        } else {
            "public, max-age=31536000, immutable"
        };
    let mime = static_content_type(file_name);

    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(mime));
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
    resp
}

fn percent_decode_path(input: &str) -> std::result::Result<String, ()> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hi = hex_digit(bytes[i + 1]).ok_or(())?;
                let lo = hex_digit(bytes[i + 2]).ok_or(())?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'%' => return Err(()),
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Map mobile PWA asset extensions to HTTP `Content-Type` headers (including `.woff2` / `.woff` per `t1416`).
pub fn static_content_type(file: &str) -> &'static str {
    let lower = file.to_ascii_lowercase();
    if let Some((_, ext)) = lower.rsplit_once('.') {
        match ext {
            "js" | "mjs" => return "text/javascript; charset=utf-8",
            "css" => return "text/css; charset=utf-8",
            "json" | "webmanifest" => return "application/manifest+json; charset=utf-8",
            "svg" => return "image/svg+xml",
            "png" => return "image/png",
            "woff2" => return "font/woff2",
            "woff" => return "font/woff",
            _ => {}
        }
    }
    "text/html; charset=utf-8"
}
