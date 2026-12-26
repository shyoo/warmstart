//! Worker and quota RPC handlers (`worker.*`, `quota.*`).

use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_cost::stamp_quota_freshness;
use warmstart_db::{NewWorker, Worker};
use warmstart_os::{hide_window, launchable, spawn_env, which};
use warmstart_protocol::{QuotaSnapshot, QuotaSource};

use super::{err_str, opt_bool, opt_i64, opt_str, req_str, RpcState};
use crate::performance::now_ms;

const IDENTITY_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        "worker.list" => rpc_worker_list(state, params),
        "worker.get" => rpc_worker_get(state, params),
        "worker.create" => rpc_worker_create(state, params),
        "worker.update" => rpc_worker_update(state, params),
        "worker.retire" => rpc_worker_retire(state, params),
        "worker.probe" => rpc_worker_probe(state, params),
        "worker.warmUsage" => rpc_worker_warm_usage(state, params),
        "quota.record" => rpc_quota_record(state, params),
        "quota.latest" => rpc_quota_latest(state, params),
        other => Err(format!("unknown worker method '{other}'")),
    }
}

fn rpc_worker_list(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let include_retired = opt_bool(params, "includeRetired").unwrap_or(false);
    let ids = state
        .db
        .read(|conn| {
            let sql = if include_retired {
                "select id from workers order by sort_order asc, created_at asc"
            } else {
                "select id from workers where retired_at is null order by sort_order asc, created_at asc"
            };
            let mut stmt = conn.prepare(sql)?;
            let mut rows = Vec::new();
            let mut iter = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for item in &mut iter {
                rows.push(item?);
            }
            Ok(rows)
        })
        .map_err(err_str)?;

    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(w) = state.db.get_worker(&id).map_err(err_str)? {
            out.push(worker_to_json(&w));
        }
    }
    Ok(Value::Array(out))
}

fn rpc_worker_get(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let w = state
        .db
        .get_worker(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("worker '{id}' not found"))?;
    Ok(worker_to_json(&w))
}

fn rpc_worker_create(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let adapter_id = req_str(params, "adapterId")?.to_string();
    let label = req_str(params, "label")?.to_string();

    if let Ok(ad) = state.adapters.get(&adapter_id) {
        if let Some(max) = ad.info().capabilities.max_accounts.value {
            let existing = state
                .db
                .read(|conn| {
                    let count: i64 = conn.query_row(
                        "select count(*) from workers where adapter_id = ? and retired_at is null",
                        (&adapter_id,),
                        |r| r.get(0),
                    )?;
                    Ok(count)
                })
                .map_err(err_str)?;
            if existing >= max as i64 {
                return Err(format!(
                    "{} allows only {max} account(s) because credentials live in the OS keyring — retire the existing account before adding another",
                    ad.info().label
                ));
            }
        }
    }

    let id = opt_str(params, "id")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let explicit_isolation_root = opt_str(params, "isolationRoot").map(ToOwned::to_owned);
    let isolation_root = explicit_isolation_root.clone().unwrap_or_else(|| {
        state
            .data_dir
            .join("workers")
            .join(&id)
            .to_string_lossy()
            .into_owned()
    });
    if explicit_isolation_root.is_none() {
        let _ = std::fs::create_dir_all(&isolation_root);
    }
    let enabled = opt_bool(params, "enabled").unwrap_or(true);
    let role = opt_str(params, "role").unwrap_or("both").to_string();
    let max_concurrent = opt_i64(params, "maxConcurrent").unwrap_or(1).max(1);
    let default_model = opt_str(params, "defaultModel").map(ToOwned::to_owned);
    let default_effort = opt_str(params, "defaultEffort").map(ToOwned::to_owned);
    let now = now_ms();

    let mut worker = state
        .db
        .insert_worker(&NewWorker {
            id,
            adapter_id,
            label,
            isolation_root,
            created_at: now,
        })
        .map_err(err_str)?;

    // Apply requested enabled/role/concurrency and initial identity immediately so a disabled
    // worker has zero dispatch window.
    if worker.enabled != enabled {
        worker.enabled = enabled;
    }
    if worker.role != role {
        worker.role = role;
    }
    if worker.max_concurrent != max_concurrent {
        worker.max_concurrent = max_concurrent;
    }
    if default_model.is_some() {
        worker.default_model = default_model;
    }
    if default_effort.is_some() {
        worker.default_effort = default_effort;
    }
    let identity = probe_identity_for_worker(state, &worker, None);
    worker.identity_json = Some(identity.to_string());
    state.db.update_worker(&worker).map_err(err_str)?;

    let out = worker_to_json(&worker);
    state.broadcast(&json!({ "type": "worker.changed", "worker": out }));
    Ok(out)
}

fn rpc_worker_update(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut worker = state
        .db
        .get_worker(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("worker '{id}' not found"))?;

    if let Some(label) = opt_str(params, "label") {
        worker.label = label.to_string();
    }
    if let Some(enabled) = opt_bool(params, "enabled") {
        worker.enabled = enabled;
    }
    if let Some(occupied) = opt_bool(params, "humanOccupied") {
        worker.human_occupied = occupied;
    }
    if let Some(max_c) = opt_i64(params, "maxConcurrent") {
        worker.max_concurrent = max_c.max(1);
    }
    if let Some(v) = params.and_then(|p| p.get("defaultModel")) {
        worker.default_model = v.as_str().map(ToOwned::to_owned);
    }
    if let Some(v) = params.and_then(|p| p.get("defaultEffort")) {
        worker.default_effort = v.as_str().map(ToOwned::to_owned);
    }
    if let Some(role) = opt_str(params, "role") {
        match role {
            "worker" | "controller" | "both" | "none" => worker.role = role.to_string(),
            other => return Err(format!("invalid worker role '{other}'")),
        }
    }
    if let Some(v) = params.and_then(|p| p.get("unattendedAuthority")) {
        worker.unattended_authority = v.as_str().map(ToOwned::to_owned);
    }
    if let Some(grading) = opt_bool(params, "gradingEnabled") {
        worker.grading_enabled = grading;
    }
    state.db.update_worker(&worker).map_err(err_str)?;
    let out = worker_to_json(&worker);
    state.broadcast(&json!({ "type": "worker.changed", "worker": out }));
    state.nudge_scheduler();
    Ok(out)
}

fn rpc_worker_retire(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut worker = state
        .db
        .get_worker(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("worker '{id}' not found"))?;
    worker.retired_at = Some(now_ms());
    worker.enabled = false;
    state.db.update_worker(&worker).map_err(err_str)?;
    let out = worker_to_json(&worker);
    state.broadcast(&json!({ "type": "worker.changed", "worker": out }));
    Ok(out)
}

fn rpc_worker_probe(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut worker = state
        .db
        .get_worker(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("worker '{id}' not found"))?;

    let now = now_ms();
    let existing = state.db.latest_quota_snapshot(id).map_err(err_str)?;
    let (snapshot, force_stale) = match existing {
        Some(snap) => {
            if snap.error.is_none() && worker.health_json.is_some() {
                worker.health_json = None;
                let _ = state.db.update_worker(&worker);
            }
            (snap, false)
        }
        None => (
            QuotaSnapshot {
                worker_id: id.to_string(),
                windows: Vec::new(),
                sampled_at: now,
                source: QuotaSource::Unknown,
                error: Some("no quota reading recorded yet".to_string()),
                vendor_silent: None,
            },
            true,
        ),
    };
    let dated = stamp_quota_freshness(snapshot, force_stale, now);
    Ok(json!({
        "workerId": dated.snapshot.worker_id,
        "sampledAt": dated.snapshot.sampled_at,
        "source": dated.snapshot.source,
        "windows": dated.snapshot.windows,
        "error": dated.snapshot.error,
        "vendorSilent": dated.snapshot.vendor_silent,
        "ageMs": dated.age_ms,
        "stale": dated.stale,
    }))
}

fn warm_usage_refusal(label: &str) -> String {
    format!(
        "{label} declares no usage warm-up: there is no turn this app can spend to make it publish a reading. Probe reads whatever it already reports."
    )
}

fn rpc_worker_warm_usage(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let worker = state
        .db
        .get_worker(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("worker '{id}' not found"))?;
    let label = state
        .adapters
        .get(&worker.adapter_id)
        .map(|a| a.info().label.clone())
        .unwrap_or_else(|_| worker.adapter_id.clone());
    Err(warm_usage_refusal(&label))
}

fn run_command_bounded(
    bin: &std::path::Path,
    args: &[&str],
    env_overrides: &[(&str, &str)],
    timeout: Duration,
) -> Result<(String, String), String> {
    let launch = launchable(bin);
    let mut cmd = Command::new(&launch.command);
    cmd.args(&launch.prefix_args);
    cmd.args(args);
    cmd.env_clear();
    let mut env = spawn_env();
    for (k, v) in env_overrides {
        env.insert((*k).to_string(), (*v).to_string());
    }
    cmd.envs(&env);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    hide_window(&mut cmd);

    let mut child = cmd.spawn().map_err(err_str)?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    return Err(format!("identity probe timed out after {}s", timeout.as_secs()));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Err(err.to_string());
            }
        }
    }

    let stdout_bytes = stdout_thread.join().unwrap_or_default();
    let stderr_bytes = stderr_thread.join().unwrap_or_default();
    Ok((
        String::from_utf8_lossy(&stdout_bytes).into_owned(),
        String::from_utf8_lossy(&stderr_bytes).into_owned(),
    ))
}

fn parse_claude_auth_status_json(stdout: &str, stderr: &str, checked_at: i64) -> Value {
    let trimmed = stdout.trim();
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
        let logged_in = map.get("loggedIn").and_then(Value::as_bool);
        let mut out = json!({
            "loggedIn": logged_in,
            "signedIn": logged_in,
            "checkedAt": checked_at,
            "raw": trimmed,
        });
        if logged_in == Some(false) {
            out["reason"] = Value::String("not signed in".to_string());
        }
        if let Some(email) = map.get("email").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            out["account"] = Value::String(email.to_string());
        }
        if let Some(org) = map.get("orgName").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            out["organization"] = Value::String(org.to_string());
        }
        if let Some(sub) = map
            .get("subscriptionType")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            out["subscriptionType"] = Value::String(sub.to_string());
        }
        return out;
    }

    let fallback = if !trimmed.is_empty() {
        trimmed.chars().take(400).collect::<String>()
    } else if !stderr.trim().is_empty() {
        stderr.trim().chars().take(400).collect::<String>()
    } else {
        "auth status returned no JSON output".to_string()
    };
    json!({
        "loggedIn": Value::Null,
        "signedIn": Value::Null,
        "checkedAt": checked_at,
        "raw": fallback,
    })
}

pub(crate) fn probe_identity_for_worker(
    state: &RpcState,
    worker: &Worker,
    prev_checked_at: Option<i64>,
) -> Value {
    let checked_at = prev_checked_at.map_or_else(now_ms, |prev| now_ms().max(prev + 1));
    let Ok(adapter) = state.adapters.get(&worker.adapter_id) else {
        return json!({
            "loggedIn": Value::Null,
            "signedIn": Value::Null,
            "checkedAt": checked_at,
            "raw": format!("adapter '{}' does not report sign-in state", worker.adapter_id),
        });
    };
    let info = adapter.info();
    let Some(bin) = which(&info.command) else {
        return json!({
            "loggedIn": Value::Null,
            "signedIn": Value::Null,
            "checkedAt": checked_at,
            "raw": format!("'{}' is not on PATH", info.command),
        });
    };

    if info.command == "claude" {
        let mut overrides: Vec<(&str, &str)> = Vec::new();
        if let Some(ref var) = info.isolation_env_var {
            overrides.push((var.as_str(), worker.isolation_root.as_str()));
        }
        return match run_command_bounded(
            &bin,
            &["auth", "status", "--json"],
            &overrides,
            IDENTITY_PROBE_TIMEOUT,
        ) {
            Ok((stdout, stderr)) => parse_claude_auth_status_json(&stdout, &stderr, checked_at),
            Err(err) => json!({
                "loggedIn": Value::Null,
                "signedIn": Value::Null,
                "checkedAt": checked_at,
                "raw": err,
            }),
        };
    }

    json!({
        "loggedIn": Value::Null,
        "signedIn": Value::Null,
        "checkedAt": checked_at,
        "raw": format!("{} identity probe not declared", info.label),
    })
}

pub(crate) fn refresh_worker_identity(
    state: &RpcState,
    worker_id: &str,
) -> Result<Option<Value>, String> {
    let Some(mut worker) = state.db.get_worker(worker_id).map_err(err_str)? else {
        return Ok(None);
    };
    if worker.retired_at.is_some() {
        return Ok(None);
    }
    let prev_checked_at = worker
        .identity_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("checkedAt").and_then(Value::as_i64));
    let identity = probe_identity_for_worker(state, &worker, prev_checked_at);
    worker.identity_json = Some(identity.to_string());
    state.db.update_worker(&worker).map_err(err_str)?;
    let out = worker_to_json(&worker);
    state.broadcast(&json!({ "type": "worker.changed", "worker": out }));
    Ok(Some(identity))
}

fn rpc_quota_record(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let raw = params.ok_or_else(|| "missing quota snapshot params".to_string())?;
    let snapshot: QuotaSnapshot = serde_json::from_value(raw.clone()).map_err(err_str)?;
    state.db.put_quota_snapshot(&snapshot).map_err(err_str)?;
    let dated = stamp_quota_freshness(snapshot, false, now_ms());
    let out = serde_json::to_value(&dated).map_err(err_str)?;
    state.broadcast(&json!({ "type": "quota.changed", "quota": out }));
    state.nudge_scheduler();
    Ok(out)
}

fn rpc_quota_latest(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let worker_id = req_str(params, "workerId")?;
    let snap = state
        .db
        .latest_quota_snapshot(worker_id)
        .map_err(err_str)?;
    let Some(snapshot) = snap else {
        return Ok(Value::Null);
    };
    let now = now_ms();
    let verdict = warmstart_cost::pool_verdict(&snapshot.windows, now);
    let dated = stamp_quota_freshness(snapshot, false, now);
    Ok(json!({
        "quota": dated,
        "verdict": verdict,
    }))
}

pub(crate) fn worker_to_json(w: &Worker) -> Value {
    let identity: Value = w
        .identity_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let health: Value = w
        .health_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    json!({
        "id": w.id,
        "adapterId": w.adapter_id,
        "label": w.label,
        "isolationRoot": w.isolation_root,
        "enabled": w.enabled,
        "humanOccupied": w.human_occupied,
        "maxConcurrent": w.max_concurrent,
        "defaultModel": w.default_model,
        "defaultEffort": w.default_effort,
        "role": w.role,
        "identity": identity,
        "health": health,
        "unattendedAuthority": w.unattended_authority,
        "gradingEnabled": w.grading_enabled,
        "createdAt": w.created_at,
        "retiredAt": w.retired_at,
        "sortOrder": w.sort_order,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_claude_auth_status_parses_logged_out_json_with_raw() {
        let raw = r#"{"loggedIn": false, "authMethod": "none"}"#;
        let parsed = parse_claude_auth_status_json(raw, "", 1234);
        assert_eq!(parsed["loggedIn"], false);
        assert_eq!(parsed["signedIn"], false);
        assert_eq!(parsed["reason"], "not signed in");
        assert_eq!(parsed["checkedAt"], 1234);
        assert!(parsed["raw"].as_str().unwrap().contains(r#""loggedIn": false"#));
    }

    #[test]
    fn parse_claude_auth_status_empty_or_non_json_is_unknown() {
        let empty = parse_claude_auth_status_json("", "boom", 42);
        assert!(empty["loggedIn"].is_null());
        assert!(empty["signedIn"].is_null());
        assert_eq!(empty["raw"], "boom");

        let garbage = parse_claude_auth_status_json("not json", "", 43);
        assert!(garbage["loggedIn"].is_null());
        assert_eq!(garbage["raw"], "not json");
    }

    #[test]
    fn warm_usage_refusal_mentions_no_usage_warm_up() {
        let msg = warm_usage_refusal("Claude Code");
        assert!(msg.contains("no usage warm-up"), "msg: {msg}");
    }
}
