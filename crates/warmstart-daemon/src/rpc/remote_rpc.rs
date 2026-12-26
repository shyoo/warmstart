//! Isolated remote-access RPC helper module (`remote.*`).
//!
//! Backed by the existing `remote_config`, `remote_projects`, and `remote_devices` tables in
//! `warmstart-db` and typed against `warmstart_remote::RemoteStatus` so Wave 5 can attach the
//! dedicated remote HTTP/PWA listener without changing the daemon RPC surface.

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_remote::RemoteStatus;

use super::{err_str, opt_bool, opt_str, opt_u64, req_str, RpcState};
use crate::performance::now_ms;

#[derive(Debug, Default)]
pub struct RemoteRpcState {
    pairing_codes: Mutex<HashMap<String, String>>,
    listening: Mutex<bool>,
}

impl RemoteRpcState {
    pub fn snapshot(&self, enabled: bool) -> RemoteStatus {
        let running = self.listening.lock().map(|g| *g).unwrap_or(false);
        RemoteStatus {
            enabled,
            desktops_enabled: false,
            bind: warmstart_remote::config::RemoteBind::Lan,
            port: 8787,
            listening: running,
            secure: false,
            urls: Vec::new(),
            tailscale: None,
            projects: Vec::new(),
            devices: Vec::new(),
        }
    }
}

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        "remote.status" => rpc_remote_status(state),
        "remote.setEnabled" => rpc_remote_set_enabled(state, params),
        "remote.setBind" => rpc_remote_set_bind(state, params),
        "remote.setDesktopsEnabled" => rpc_remote_set_desktops_enabled(state, params),
        "remote.setProject" => rpc_remote_set_project(state, params),
        "remote.pairingCode" => rpc_remote_pairing_code(state, params),
        "remote.revokeDevice" => rpc_remote_revoke_device(state, params),
        "remote.recheck" => rpc_remote_recheck(state),
        other => Err(format!("unknown remote method '{other}'")),
    }
}

fn get_cfg(state: &RpcState, key: &str) -> Option<String> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select value from remote_config where key = ?")?;
            let mut rows = stmt.query((key,))?;
            match rows.next()? {
                Some(row) => Ok(Some(row.get::<_, String>(0)?)),
                None => Ok(None),
            }
        })
        .ok()
        .flatten()
}

fn set_cfg(state: &RpcState, key: &str, value: &str) -> Result<(), String> {
    let now = now_ms();
    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into remote_config (key, value, updated_at) values (?, ?, ?)
                 on conflict(key) do update set value = excluded.value, updated_at = excluded.updated_at",
                (key, value, now),
            )?;
            Ok(())
        })
        .map_err(err_str)
}

fn rpc_remote_status(state: &RpcState) -> Result<Value, String> {
    let enabled = get_cfg(state, "enabled").as_deref() == Some("true");
    let bind = get_cfg(state, "bind").unwrap_or_else(|| "lan".to_string());
    let port: u16 = get_cfg(state, "port")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(8787);
    let desktops_enabled = get_cfg(state, "desktopsEnabled").as_deref() == Some("true");
    let https_url = get_cfg(state, "httpsUrl");
    let typed: RemoteStatus = state.remote_state.snapshot(enabled);

    let projects: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt =
                conn.prepare("select project_id from remote_projects where enabled = 1 order by project_id asc")?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default();

    let devices: Vec<Value> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, label, kind, created_at, last_seen_at, revoked_at from remote_devices where revoked_at is null order by created_at asc",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(json!({
                    "id": r.get::<_, String>(0)?,
                    "label": r.get::<_, String>(1)?,
                    "kind": r.get::<_, String>(2)?,
                    "createdAt": r.get::<_, i64>(3)?,
                    "lastSeenAt": r.get::<_, Option<i64>>(4)?,
                    "revokedAt": r.get::<_, Option<i64>>(5)?,
                }));
            }
            Ok(out)
        })
        .unwrap_or_default();

    Ok(json!({
        "enabled": typed.enabled,
        "listening": typed.listening,
        "running": typed.listening,
        "bind": bind,
        "port": port,
        "desktopsEnabled": desktops_enabled,
        "httpsUrl": https_url,
        "projects": projects,
        "devices": devices,
    }))
}

fn rpc_remote_set_enabled(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let enabled = opt_bool(params, "enabled")
        .ok_or_else(|| "missing boolean 'enabled' param".to_string())?;
    set_cfg(state, "enabled", if enabled { "true" } else { "false" })?;
    if let Ok(mut guard) = state.remote_state.listening.lock() {
        *guard = enabled;
    }
    let out = rpc_remote_status(state)?;
    state.broadcast(&json!({ "type": "remote.changed", "status": out }));
    Ok(out)
}

fn rpc_remote_set_bind(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    if let Some(bind) = opt_str(params, "bind") {
        if bind != "lan" && bind != "tailscale" && bind != "loopback" {
            return Err(format!("unsupported remote bind mode '{bind}'"));
        }
        set_cfg(state, "bind", bind)?;
    }
    if let Some(port) = opt_u64(params, "port") {
        if port == 0 || port > u16::MAX as u64 {
            return Err(format!("invalid remote port {port}"));
        }
        set_cfg(state, "port", &port.to_string())?;
    }
    if let Some(https_url) = opt_str(params, "httpsUrl") {
        set_cfg(state, "httpsUrl", https_url)?;
    }
    let out = rpc_remote_status(state)?;
    state.broadcast(&json!({ "type": "remote.changed", "status": out }));
    Ok(out)
}

fn rpc_remote_set_desktops_enabled(
    state: &RpcState,
    params: Option<&Value>,
) -> Result<Value, String> {
    let enabled = opt_bool(params, "enabled")
        .ok_or_else(|| "missing boolean 'enabled' param".to_string())?;
    set_cfg(
        state,
        "desktopsEnabled",
        if enabled { "true" } else { "false" },
    )?;
    let out = rpc_remote_status(state)?;
    state.broadcast(&json!({ "type": "remote.changed", "status": out }));
    Ok(out)
}

fn rpc_remote_set_project(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = req_str(params, "projectId")?;
    let enabled = opt_bool(params, "enabled")
        .ok_or_else(|| "missing boolean 'enabled' param".to_string())?;
    let now = now_ms();
    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into remote_projects (project_id, enabled, updated_at) values (?, ?, ?)
                 on conflict(project_id) do update set enabled = excluded.enabled, updated_at = excluded.updated_at",
                (project_id, if enabled { 1i64 } else { 0i64 }, now),
            )?;
            Ok(())
        })
        .map_err(err_str)?;
    let out = rpc_remote_status(state)?;
    state.broadcast(&json!({ "type": "remote.changed", "status": out }));
    Ok(out)
}

fn rpc_remote_pairing_code(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let kind = opt_str(params, "kind").unwrap_or("phone");
    if kind != "phone" && kind != "desktop" {
        return Err(format!("invalid pairing device kind '{kind}'"));
    }

    let https_url = get_cfg(state, "httpsUrl").filter(|s| !s.is_empty());
    if kind == "desktop" {
        let desktops_enabled = get_cfg(state, "desktopsEnabled").as_deref() == Some("true");
        if !desktops_enabled {
            return Err("Allow paired desktops must be enabled before issuing a desktop pairing code".to_string());
        }
        if https_url.is_none() {
            return Err("A Tailscale HTTPS address is required before issuing a desktop pairing code".to_string());
        }
    }

    let code = Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(8)
        .collect::<String>()
        .to_ascii_uppercase();
    if let Ok(mut map) = state.remote_state.pairing_codes.lock() {
        map.insert(code.clone(), kind.to_string());
    }

    let port: u16 = get_cfg(state, "port")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(8787);
    let base = https_url.unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
    let url = format!("{base}/#/pair?code={code}");
    Ok(json!({
        "code": code,
        "kind": kind,
        "url": url,
    }))
}

fn rpc_remote_revoke_device(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let now = now_ms();
    let changed = state
        .db
        .write(|tx| {
            Ok(tx.execute(
                "update remote_devices set revoked_at = ? where id = ? and revoked_at is null",
                (now, id),
            )?)
        })
        .map_err(err_str)?;
    let out = rpc_remote_status(state)?;
    state.broadcast(&json!({ "type": "remote.changed", "status": out }));
    Ok(json!({ "ok": true, "revoked": changed > 0, "id": id }))
}

fn rpc_remote_recheck(state: &RpcState) -> Result<Value, String> {
    let enabled = get_cfg(state, "enabled").as_deref() == Some("true");
    if let Ok(mut guard) = state.remote_state.listening.lock() {
        *guard = enabled;
    }
    rpc_remote_status(state)
}
