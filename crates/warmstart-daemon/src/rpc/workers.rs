//! Worker and quota RPC handlers (`worker.*`, `quota.*`).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_cost::stamp_quota_freshness;
use warmstart_db::{NewWorker, Worker};
use warmstart_os::{hide_window, launchable, spawn_env, which};
use warmstart_protocol::QuotaSnapshot;

use super::{err_str, opt_bool, opt_i64, opt_str, req_str, RpcState};
use crate::performance::now_ms;

const IDENTITY_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const AGY_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);
const AGY_DISCOVERY_TTL_MS: i64 = 60 * 60 * 1000;
const AGY_EFFORT_SUFFIXES: &[&str] = &["low", "medium", "high", "xhigh", "max"];

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveredModelEntry {
    id: String,
    label: Option<String>,
    effort_levels: Vec<String>,
}

static AGY_DISCOVERY_CACHE: Mutex<Option<(i64, Vec<DiscoveredModelEntry>)>> = Mutex::new(None);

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
        "quota.resetSummary" => rpc_quota_reset_summary(state, params),
        "quota.history" => rpc_quota_history(state, params),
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
            out.push(worker_to_json_with_adapters(&w, &state.adapters));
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
    Ok(worker_to_json_with_adapters(&w, &state.adapters))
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
    let default_models_json = match params.and_then(|p| p.get("defaultModels")) {
        Some(v) => parse_default_string_map_json(v, "defaultModels")?,
        None => None,
    };
    let default_efforts_json = match params.and_then(|p| p.get("defaultEfforts")) {
        Some(v) => parse_default_string_map_json(v, "defaultEfforts")?,
        None => None,
    };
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
    if default_models_json.is_some() {
        worker.default_models_json = default_models_json;
    }
    if default_efforts_json.is_some() {
        worker.default_efforts_json = default_efforts_json;
    }
    let unattended_authority = match opt_str(params, "unattendedAuthority") {
        Some("sandboxed-only") => Some("sandboxed-only".to_string()),
        Some("full-user") => Some("full-user".to_string()),
        Some(other) => {
            return Err(format!(
                "invalid unattendedAuthority '{other}'; expected 'full-user' or 'sandboxed-only'"
            ))
        }
        None => Some(default_unattended_authority(&state.adapters, &worker.adapter_id).to_string()),
    };
    worker.unattended_authority = unattended_authority;
    let identity = probe_identity_for_worker(state, &worker, None);
    worker.identity_json = Some(identity.to_string());
    state.db.update_worker(&worker).map_err(err_str)?;

    let out = worker_to_json_with_adapters(&worker, &state.adapters);
    state.broadcast(&json!({ "type": "worker.changed", "worker": out }));
    Ok(out)
}

fn parse_default_string_map_json(v: &Value, field: &str) -> Result<Option<String>, String> {
    match v {
        Value::Null => Ok(None),
        Value::Object(obj) => {
            let mut cleaned = BTreeMap::new();
            for (pool, val) in obj {
                match val {
                    Value::Null => {}
                    Value::String(s) => {
                        let trimmed = s.trim();
                        if !trimmed.is_empty() {
                            cleaned.insert(pool.clone(), trimmed.to_string());
                        }
                    }
                    _ => {
                        return Err(format!(
                            "{field}.{pool} must be a string or null"
                        ));
                    }
                }
            }
            if cleaned.is_empty() {
                Ok(None)
            } else {
                serde_json::to_string(&cleaned).map(Some).map_err(err_str)
            }
        }
        _ => Err(format!("{field} must be an object or null")),
    }
}

fn opt_nullable_trimmed(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_pricing_override_json(v: &Value) -> Result<Option<String>, String> {
    match v {
        Value::Null => Ok(None),
        Value::Object(obj) => {
            let label = obj
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.chars().count() <= 100)
                .ok_or_else(|| {
                    "Custom pricing needs a plan label and a positive monthly USD price".to_string()
                })?;
            let monthly_usd = obj
                .get("monthlyUsd")
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite() && *n > 0.0)
                .ok_or_else(|| {
                    "Custom pricing needs a plan label and a positive monthly USD price".to_string()
                })?;
            serde_json::to_string(&json!({
                "label": label,
                "monthlyUsd": monthly_usd,
            }))
            .map(Some)
            .map_err(err_str)
        }
        _ => Err("pricingOverride must be an object or null".to_string()),
    }
}

fn parse_quota_pacing_json(v: &Value) -> Result<Option<String>, String> {
    match v {
        Value::Null => Ok(None),
        Value::Object(obj) => {
            let mode = obj
                .get("mode")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    "quotaPacing.mode must be 'steady', 'front_loaded', or 'aggressive'".to_string()
                })?;
            match mode {
                "steady" => Ok(None),
                "front_loaded" => Ok(Some(r#"{"mode":"front_loaded"}"#.to_string())),
                "aggressive" => Ok(Some(r#"{"mode":"aggressive"}"#.to_string())),
                _ => Err(
                    "quotaPacing.mode must be 'steady', 'front_loaded', or 'aggressive'".to_string(),
                ),
            }
        }
        _ => Err("quotaPacing must be an object or null".to_string()),
    }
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
        worker.default_model = opt_nullable_trimmed(v);
    }
    if let Some(v) = params.and_then(|p| p.get("defaultEffort")) {
        worker.default_effort = opt_nullable_trimmed(v);
    }
    if let Some(v) = params.and_then(|p| p.get("defaultModels")) {
        worker.default_models_json = parse_default_string_map_json(v, "defaultModels")?;
    }
    if let Some(v) = params.and_then(|p| p.get("defaultEfforts")) {
        worker.default_efforts_json = parse_default_string_map_json(v, "defaultEfforts")?;
    }
    if let Some(v) = params.and_then(|p| p.get("modelRoutes")) {
        match v {
            Value::Null => {
                worker.model_routes_json = None;
            }
            Value::Array(arr) => {
                if arr.is_empty() {
                    worker.model_routes_json = None;
                } else {
                    worker.model_routes_json = Some(serde_json::to_string(arr).map_err(err_str)?);
                }
            }
            _ => return Err("modelRoutes must be an array or null".to_string()),
        }
    }
    if let Some(v) = params.and_then(|p| p.get("judgmentModel")) {
        worker.judgment_model = opt_nullable_trimmed(v);
    }
    if let Some(v) = params.and_then(|p| p.get("judgmentEffort")) {
        worker.judgment_effort = opt_nullable_trimmed(v);
    }
    if let Some(v) = params.and_then(|p| p.get("gradingModel")) {
        worker.grading_model = opt_nullable_trimmed(v);
    }
    if let Some(v) = params.and_then(|p| p.get("gradingEffort")) {
        worker.grading_effort = opt_nullable_trimmed(v);
    }
    if let Some(v) = params.and_then(|p| p.get("summarisingModel")) {
        worker.summarising_model = opt_nullable_trimmed(v);
    }
    if let Some(v) = params.and_then(|p| p.get("summarisingEffort")) {
        worker.summarising_effort = opt_nullable_trimmed(v);
    }
    if let Some(v) = params.and_then(|p| p.get("pricingOverride")) {
        worker.pricing_override_json = parse_pricing_override_json(v)?;
    }
    if let Some(v) = params.and_then(|p| p.get("quotaPacing")) {
        worker.quota_pacing_json = parse_quota_pacing_json(v)?;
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
    if let Some(v) = params.and_then(|p| p.get("orchestratorPresets")) {
        let old_preset_ids: std::collections::HashSet<String> = worker
            .orchestrator_presets_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .map(|parsed| {
                warmstart_core::orchestrator::read_orchestrator_presets(&parsed)
                    .into_iter()
                    .map(|p| p.id)
                    .collect()
            })
            .unwrap_or_default();
        let next_preset_ids: std::collections::HashSet<String>;
        match v {
            Value::Null => {
                worker.orchestrator_presets_json = None;
                next_preset_ids = std::collections::HashSet::new();
            }
            Value::Array(arr) => {
                if arr.is_empty() {
                    worker.orchestrator_presets_json = None;
                    next_preset_ids = std::collections::HashSet::new();
                } else {
                    let supports_custom = state
                        .adapters
                        .get(&worker.adapter_id)
                        .map(|a| a.info().capabilities.custom_orchestrator.value)
                        .unwrap_or(false);
                    if !supports_custom {
                        return Err(format!(
                            "adapter '{}' does not support custom orchestrator presets",
                            worker.adapter_id
                        ));
                    }
                    let presets = warmstart_core::orchestrator::read_orchestrator_presets(v);
                    if presets.len() != arr.len() {
                        return Err(
                            "orchestratorPresets contains an invalid or duplicate preset entry"
                                .to_string(),
                        );
                    }
                    next_preset_ids = presets.iter().map(|p| p.id.clone()).collect();
                    worker.orchestrator_presets_json =
                        Some(serde_json::to_string(&presets).map_err(err_str)?);
                }
            }
            _ => return Err("orchestratorPresets must be an array or null".to_string()),
        }
        let removed_preset_ids: std::collections::HashSet<&str> = old_preset_ids
            .iter()
            .filter(|pid| !next_preset_ids.contains(*pid))
            .map(String::as_str)
            .collect();
        if !removed_preset_ids.is_empty() {
            if worker
                .default_model
                .as_deref()
                .is_some_and(|m| removed_preset_ids.contains(m))
            {
                worker.default_model = None;
                worker.default_effort = None;
            }
            let mut removed_pools = std::collections::HashSet::new();
            if let Some(raw) = worker.default_models_json.take() {
                if let Ok(mut map) = serde_json::from_str::<BTreeMap<String, String>>(&raw) {
                    for (pool, m) in &map {
                        if removed_preset_ids.contains(m.as_str()) {
                            removed_pools.insert(pool.clone());
                        }
                    }
                    map.retain(|_, m| !removed_preset_ids.contains(m.as_str()));
                    if !map.is_empty() {
                        worker.default_models_json = serde_json::to_string(&map).ok();
                    }
                }
            }
            if !removed_pools.is_empty() {
                if let Some(raw) = worker.default_efforts_json.take() {
                    if let Ok(mut map) = serde_json::from_str::<BTreeMap<String, String>>(&raw) {
                        map.retain(|pool, _| !removed_pools.contains(pool));
                        if !map.is_empty() {
                            worker.default_efforts_json = serde_json::to_string(&map).ok();
                        }
                    }
                }
            }
            if let Some(raw) = worker.model_routes_json.take() {
                if let Ok(mut arr) = serde_json::from_str::<Vec<Value>>(&raw) {
                    arr.retain(|row| {
                        row.get("model")
                            .and_then(Value::as_str)
                            .is_none_or(|m| !removed_preset_ids.contains(m))
                    });
                    if !arr.is_empty() {
                        worker.model_routes_json = serde_json::to_string(&arr).ok();
                    }
                }
            }
            if worker
                .judgment_model
                .as_deref()
                .is_some_and(|m| removed_preset_ids.contains(m))
            {
                worker.judgment_model = None;
                worker.judgment_effort = None;
            }
            if worker
                .grading_model
                .as_deref()
                .is_some_and(|m| removed_preset_ids.contains(m))
            {
                worker.grading_model = None;
                worker.grading_effort = None;
            }
            if worker
                .summarising_model
                .as_deref()
                .is_some_and(|m| removed_preset_ids.contains(m))
            {
                worker.summarising_model = None;
                worker.summarising_effort = None;
            }
        }
    }
    state.db.update_worker(&worker).map_err(err_str)?;
    let out = worker_to_json_with_adapters(&worker, &state.adapters);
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
    let out = worker_to_json_with_adapters(&worker, &state.adapters);
    state.broadcast(&json!({ "type": "worker.changed", "worker": out }));
    Ok(out)
}

fn rpc_worker_probe(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    crate::runtime::quota_poller::probe_worker_live(state, &state.quota_poller, id, true, now_ms())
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
    let mut all_args = launch.prefix_args;
    all_args.extend(args.iter().map(|a| (*a).to_string()));
    let mut cmd = warmstart_os::std_command_for(&launch.command, &all_args);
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

fn decode_base64_url_str(input: &str) -> Option<String> {
    let mut val = 0u32;
    let mut bits = -8i32;
    let mut out = Vec::new();
    for b in input.bytes() {
        let d = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ if b.is_ascii_whitespace() => continue,
            _ => return None,
        };
        val = (val << 6) | u32::from(d);
        bits += 6;
        if bits >= 0 {
            out.push(((val >> bits) & 0xff) as u8);
            bits -= 8;
        }
    }
    String::from_utf8(out).ok()
}

fn parse_jwt_payload_json(jwt: &str) -> Option<Value> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let decoded = decode_base64_url_str(payload_b64)?;
    serde_json::from_str(&decoded).ok()
}

fn email_from_jwt(jwt: &str) -> Option<String> {
    let v = parse_jwt_payload_json(jwt)?;
    v.get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.contains('@'))
        .map(ToOwned::to_owned)
}

fn format_codex_plan(plan: Option<&str>) -> Option<String> {
    let trimmed = plan?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let formatted = match trimmed.to_ascii_lowercase().as_str() {
        "plus" => "Plus".to_string(),
        "pro" => "Pro".to_string(),
        "free" => "Free".to_string(),
        "team" => "Team".to_string(),
        "enterprise" => "Enterprise".to_string(),
        "business" => "Business".to_string(),
        _ => {
            let mut chars = trimmed.chars();
            let first = chars.next()?;
            format!("{}{}", first.to_ascii_uppercase(), chars.as_str())
        }
    };
    Some(formatted)
}

fn parse_rfc3339_ms(v: Option<&Value>) -> Option<i64> {
    let raw = v?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn codex_billing_from_claim(auth_claim: Option<&serde_json::Map<String, Value>>) -> Option<Value> {
    let claim = auth_claim?;
    let period_ends_at = parse_rfc3339_ms(claim.get("chatgpt_subscription_active_until"))?;
    let vendor_checked_at = parse_rfc3339_ms(claim.get("chatgpt_subscription_last_checked"));
    Some(json!({
        "basis": "published",
        "periodEndsAt": period_ends_at,
        "monthlyFrom": Value::Null,
        "source": "The end of the paid period, as ChatGPT states it in the sign-in token (chatgpt_subscription_active_until).",
        "vendorCheckedAt": vendor_checked_at,
    }))
}

#[derive(Debug, Clone)]
struct CodexAuthIdentity {
    logged_in: bool,
    account: Option<String>,
    subscription_type: Option<String>,
    billing: Option<Value>,
}

fn parse_codex_auth_identity(isolation_root: &std::path::Path) -> Option<CodexAuthIdentity> {
    let auth_path = isolation_root.join("auth.json");
    let raw = std::fs::read_to_string(&auth_path).ok()?;
    let auth: Value = serde_json::from_str(&raw).ok()?;
    if auth
        .get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return Some(CodexAuthIdentity {
            logged_in: true,
            account: None,
            subscription_type: Some("API Key".to_string()),
            billing: None,
        });
    }
    let tokens = auth.get("tokens");
    let id_payload = tokens
        .and_then(|t| t.get("id_token"))
        .and_then(Value::as_str)
        .and_then(parse_jwt_payload_json);
    let access_payload = tokens
        .and_then(|t| t.get("access_token"))
        .and_then(Value::as_str)
        .and_then(parse_jwt_payload_json);

    let profile = access_payload
        .as_ref()
        .and_then(|p| p.get("https://api.openai.com/profile"))
        .and_then(Value::as_object);
    let auth_claim = id_payload
        .as_ref()
        .and_then(|p| p.get("https://api.openai.com/auth"))
        .and_then(Value::as_object)
        .or_else(|| {
            access_payload
                .as_ref()
                .and_then(|p| p.get("https://api.openai.com/auth"))
                .and_then(Value::as_object)
        });

    let account = id_payload
        .as_ref()
        .and_then(|p| p.get("email"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            profile
                .and_then(|p| p.get("email"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(ToOwned::to_owned);

    let raw_plan = auth_claim
        .and_then(|c| c.get("chatgpt_plan_type"))
        .and_then(Value::as_str);
    let subscription_type = format_codex_plan(raw_plan);
    let billing = codex_billing_from_claim(auth_claim);

    Some(CodexAuthIdentity {
        logged_in: true,
        account,
        subscription_type,
        billing,
    })
}

fn is_valid_codex_slug(slug: &str) -> bool {
    let mut chars = slug.bytes();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && chars.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

fn is_valid_codex_effort(effort: &str) -> bool {
    let mut chars = effort.bytes();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && chars.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn parse_codex_models(raw: &str) -> Vec<DiscoveredModelEntry> {
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(models) = data.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut order: Vec<String> = Vec::new();
    let mut by_id: BTreeMap<String, DiscoveredModelEntry> = BTreeMap::new();
    for entry in models {
        let Some(m) = entry.as_object() else {
            continue;
        };
        if m.get("visibility").and_then(Value::as_str) != Some("list") {
            continue;
        }
        let Some(slug) = m
            .get("slug")
            .and_then(Value::as_str)
            .filter(|s| is_valid_codex_slug(s))
        else {
            continue;
        };
        let label = m
            .get("display_name")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let mut efforts = Vec::new();
        if let Some(levels) = m.get("supported_reasoning_levels").and_then(Value::as_array) {
            for level in levels {
                if let Some(eff) = level
                    .get("effort")
                    .and_then(Value::as_str)
                    .filter(|e| is_valid_codex_effort(e))
                {
                    if !efforts.iter().any(|existing: &String| existing == eff) {
                        efforts.push(eff.to_string());
                    }
                }
            }
        }
        if !by_id.contains_key(slug) {
            order.push(slug.to_string());
        }
        by_id.insert(
            slug.to_string(),
            DiscoveredModelEntry {
                id: slug.to_string(),
                label,
                effort_levels: efforts,
            },
        );
    }
    order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect()
}

fn is_codex_paid_tier_model(slug: &str) -> bool {
    let lower = slug.to_ascii_lowercase();
    if lower.starts_with("gpt-7") {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("gpt-6") {
        let after_ver = if let Some(after_dot) = rest.strip_prefix('.') {
            let digits_end = after_dot
                .bytes()
                .position(|b| !b.is_ascii_digit())
                .unwrap_or(after_dot.len());
            if digits_end == 0 {
                return false;
            }
            &after_dot[digits_end..]
        } else {
            rest
        };
        return after_ver.starts_with("-sol")
            || after_ver.starts_with("-astra")
            || after_ver.starts_with("-terra");
    }
    false
}

fn read_codex_available_models(
    isolation_root: &std::path::Path,
    subscription_type: Option<&str>,
) -> Option<Vec<String>> {
    let path = isolation_root.join("models_cache.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let cache: Value = serde_json::from_str(&raw).ok()?;
    let models = cache.get("models").and_then(Value::as_array)?;
    let slugs: Vec<String> = models
        .iter()
        .filter(|m| m.get("visibility").and_then(Value::as_str) == Some("list"))
        .filter_map(|m| {
            m.get("slug")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .collect();
    if slugs.is_empty() {
        return None;
    }
    let is_paid = subscription_type
        .map(|s| !s.to_ascii_lowercase().contains("free") && s != "API Key")
        .unwrap_or(false);
    if is_paid && !slugs.iter().any(|s| is_codex_paid_tier_model(s)) {
        return None;
    }
    Some(slugs)
}

fn read_codex_discovered_models(
    isolation_root: &std::path::Path,
) -> Option<(i64, Vec<DiscoveredModelEntry>)> {
    let path = isolation_root.join("models_cache.json");
    let raw = std::fs::read_to_string(&path).ok()?;
    let models = parse_codex_models(&raw);
    if models.is_empty() {
        return None;
    }
    let mtime_ms = std::fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(now_ms);
    Some((mtime_ms, models))
}

fn probe_codex_identity(worker: &Worker, checked_at: i64, force_discovery: bool) -> Value {
    let iso_root = std::path::Path::new(&worker.isolation_root);
    let auth_ident = parse_codex_auth_identity(iso_root);
    let env_overrides = [("CODEX_HOME", worker.isolation_root.as_str())];
    let codex_bin = which("codex");

    let mut cli_version: Option<String> = None;
    if let Some(ref bin) = codex_bin {
        if let Ok((stdout, _)) =
            run_command_bounded(bin, &["doctor", "--json"], &env_overrides, IDENTITY_PROBE_TIMEOUT)
        {
            if let Ok(report) = serde_json::from_str::<Value>(&stdout) {
                cli_version = report
                    .get("codexVersion")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
            }
        }
    }

    if let Some(ident) = auth_ident {
        let cached_available =
            read_codex_available_models(iso_root, ident.subscription_type.as_deref());
        let mut discovery: Option<(i64, Vec<DiscoveredModelEntry>)> = if cached_available.is_some()
        {
            read_codex_discovered_models(iso_root)
        } else {
            None
        };

        if ident.logged_in && (force_discovery || discovery.is_none()) {
            if let Some(ref bin) = codex_bin {
                if let Ok((stdout, _)) = run_command_bounded(
                    bin,
                    &["debug", "models"],
                    &env_overrides,
                    IDENTITY_PROBE_TIMEOUT,
                ) {
                    let models = parse_codex_models(&stdout);
                    if !models.is_empty() {
                        discovery = Some((checked_at, models));
                    }
                }
            }
        }
        if discovery.is_none() {
            discovery = prior_discovery_from_worker(worker);
        }

        let mut out = json!({
            "loggedIn": ident.logged_in,
            "signedIn": ident.logged_in,
            "checkedAt": checked_at,
            "billing": ident.billing,
            "raw": json!({
                "loggedIn": ident.logged_in,
                "account": ident.account,
                "subscriptionType": ident.subscription_type,
                "source": "auth.json",
            }).to_string(),
        });
        if let Some(account) = ident.account {
            out["account"] = Value::String(account);
        }
        if let Some(sub) = ident.subscription_type {
            out["subscriptionType"] = Value::String(sub);
        }
        if let Some(ver) = cli_version {
            out["cliVersion"] = Value::String(ver);
        }
        if let Some((at, models)) = discovery {
            let available: Vec<String> = models.iter().map(|m| m.id.clone()).collect();
            out["discoveredModels"] = serde_json::to_value(&models).unwrap_or(Value::Null);
            out["discoveredAt"] = json!(at);
            out["availableModels"] = serde_json::to_value(&available).unwrap_or(Value::Null);
        } else if let Some(available) = cached_available {
            out["availableModels"] = serde_json::to_value(&available).unwrap_or(Value::Null);
        }
        return out;
    }

    let auth_exists = iso_root.join("auth.json").is_file();
    if auth_exists {
        let mut out = json!({
            "loggedIn": true,
            "signedIn": true,
            "checkedAt": checked_at,
            "raw": json!({ "loggedIn": true, "source": "auth.json exists" }).to_string(),
        });
        if let Some(ver) = cli_version {
            out["cliVersion"] = Value::String(ver);
        }
        out
    } else {
        json!({
            "loggedIn": false,
            "signedIn": false,
            "checkedAt": checked_at,
            "raw": json!({
                "loggedIn": false,
                "reason": format!("no auth.json in {}", worker.isolation_root),
            }).to_string(),
        })
    }
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
}

fn resolve_agy_bin() -> Option<PathBuf> {
    if let Some(bin) = which("agy") {
        return Some(bin);
    }
    let mut candidates = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        let base = PathBuf::from(local).join("agy").join("bin");
        candidates.push(base.join("agy.exe"));
        candidates.push(base.join("agy"));
    }
    if let Some(home) = user_home_dir() {
        candidates.push(home.join("AppData").join("Local").join("agy").join("bin").join("agy.exe"));
        candidates.push(home.join(".agy").join("bin").join("agy"));
        candidates.push(home.join(".local").join("bin").join("agy"));
    }
    candidates.push(PathBuf::from("/opt/homebrew/bin/agy"));
    candidates.push(PathBuf::from("/usr/local/bin/agy"));
    candidates.into_iter().find(|p| p.is_file())
}

fn read_antigravity_identity(gemini_dir: &std::path::Path) -> (Option<bool>, Option<String>, Option<String>) {
    let mut account: Option<String> = None;
    let mut logged_in: Option<bool> = None;

    if let Ok(raw) = std::fs::read_to_string(gemini_dir.join("google_accounts.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(active) = v.get("active").and_then(Value::as_str).map(str::trim) {
                if active.contains('@') {
                    account = Some(active.to_string());
                    logged_in = Some(true);
                }
            }
        }
    }

    if account.is_none() {
        if let Ok(raw) = std::fs::read_to_string(gemini_dir.join("oauth_creds.json")) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(id_token) = v.get("id_token").and_then(Value::as_str) {
                    if let Some(email) = email_from_jwt(id_token) {
                        account = Some(email);
                        logged_in = Some(true);
                    }
                }
            }
        }
    }

    for jetski_path in [
        gemini_dir.join("jetski-standalone-oauth-token"),
        gemini_dir.join("antigravity-cli").join("jetski-standalone-oauth-token"),
    ] {
        if let Ok(raw) = std::fs::read_to_string(&jetski_path) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(tok) = v.get("token") {
                    let has_tok = tok.get("access_token").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
                        || tok.get("refresh_token").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
                        || tok.get("id_token").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
                    if has_tok {
                        logged_in = Some(true);
                        if account.is_none() {
                            if let Some(id_token) = tok.get("id_token").and_then(Value::as_str) {
                                account = email_from_jwt(id_token);
                            }
                        }
                        break;
                    }
                }
            }
        }
    }

    let subscription_type = if account.is_some() || logged_in == Some(true) {
        Some("Google AI Pro".to_string())
    } else {
        if gemini_dir.join("antigravity-cli").join("settings.json").is_file()
            || gemini_dir.join("settings.json").is_file()
        {
            logged_in = Some(false);
        }
        None
    };

    (logged_in, account, subscription_type)
}

fn strip_effort_suffix<'a>(id: &'a str, label: Option<&'a str>) -> (&'a str, Option<&'static str>, Option<String>) {
    for &eff in AGY_EFFORT_SUFFIXES {
        let suffix_id = format!("-{eff}");
        if !id.ends_with(&suffix_id) {
            continue;
        }
        let Some(lbl) = label else {
            continue;
        };
        let lower = lbl.to_ascii_lowercase();
        let paren = format!("({eff})");
        if lower.ends_with(&paren) {
            let cut = lbl.len() - paren.len();
            let base_lbl = lbl[..cut].trim();
            let base_id = &id[..id.len() - suffix_id.len()];
            return (
                base_id,
                Some(eff),
                (!base_lbl.is_empty()).then(|| base_lbl.to_string()),
            );
        }
    }
    (id, None, label.map(ToOwned::to_owned))
}

fn parse_agy_models(stdout: &str) -> Vec<DiscoveredModelEntry> {
    let mut order: Vec<String> = Vec::new();
    let mut by_id: BTreeMap<String, (Option<String>, Vec<String>)> = BTreeMap::new();

    for raw in stdout.lines() {
        let Some((left, right)) = raw.split_once('\t') else {
            continue;
        };
        let id = left.trim();
        if id.is_empty()
            || !id.as_bytes()[0].is_ascii_alphanumeric()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            continue;
        }
        let lbl = right.trim();
        let label_opt = (!lbl.is_empty()).then_some(lbl);
        let (base_id, effort, base_label) = strip_effort_suffix(id, label_opt);

        let entry = by_id.entry(base_id.to_string()).or_insert_with(|| {
            order.push(base_id.to_string());
            (base_label.clone(), Vec::new())
        });
        if entry.0.is_none() && base_label.is_some() {
            entry.0 = base_label;
        }
        if let Some(e) = effort {
            if !entry.1.iter().any(|existing| existing == e) {
                entry.1.push(e.to_string());
            }
        }
    }

    order
        .into_iter()
        .filter_map(|id| {
            let (label, efforts) = by_id.remove(&id)?;
            let ordered_efforts: Vec<String> = AGY_EFFORT_SUFFIXES
                .iter()
                .filter(|&&e| efforts.iter().any(|x| x == e))
                .map(|&e| e.to_string())
                .collect();
            Some(DiscoveredModelEntry {
                id,
                label,
                effort_levels: ordered_efforts,
            })
        })
        .collect()
}

fn discover_agy_models(force: bool, now: i64) -> Option<(i64, Vec<DiscoveredModelEntry>)> {
    if !force {
        if let Ok(guard) = AGY_DISCOVERY_CACHE.lock() {
            if let Some((at, ref models)) = *guard {
                if now.saturating_sub(at) < AGY_DISCOVERY_TTL_MS {
                    return Some((at, models.clone()));
                }
            }
        }
    }
    let bin = resolve_agy_bin()?;
    let result = run_command_bounded(
        &bin,
        &["models"],
        &[("AGY_CLI_DISABLE_AUTO_UPDATE", "true")],
        AGY_DISCOVERY_TIMEOUT,
    );
    match result {
        Ok((stdout, _)) => {
            let models = parse_agy_models(&stdout);
            if models.is_empty() {
                AGY_DISCOVERY_CACHE.lock().ok().and_then(|g| g.clone())
            } else {
                let entry = (now_ms(), models);
                if let Ok(mut guard) = AGY_DISCOVERY_CACHE.lock() {
                    *guard = Some(entry.clone());
                }
                Some(entry)
            }
        }
        Err(_) => AGY_DISCOVERY_CACHE.lock().ok().and_then(|g| g.clone()),
    }
}

fn prior_discovery_from_worker(worker: &Worker) -> Option<(i64, Vec<DiscoveredModelEntry>)> {
    let raw = worker.identity_json.as_deref()?;
    let v: Value = serde_json::from_str(raw).ok()?;
    let models: Vec<DiscoveredModelEntry> =
        serde_json::from_value(v.get("discoveredModels")?.clone()).ok()?;
    if models.is_empty() {
        return None;
    }
    let at = v
        .get("discoveredAt")
        .and_then(Value::as_i64)
        .or_else(|| v.get("checkedAt").and_then(Value::as_i64))
        .unwrap_or(0);
    Some((at, models))
}

fn probe_antigravity_identity(worker: &Worker, checked_at: i64, force_discovery: bool) -> Value {
    let Some(home) = user_home_dir() else {
        return json!({
            "loggedIn": Value::Null,
            "signedIn": Value::Null,
            "checkedAt": checked_at,
            "raw": "home directory unavailable for Antigravity CLI probe",
        });
    };
    let gemini_dir = home.join(".gemini");
    let cli_home = gemini_dir.join("antigravity-cli");
    let (logged_in, account, subscription_type) = read_antigravity_identity(&gemini_dir);
    let discovery = discover_agy_models(force_discovery, checked_at)
        .or_else(|| prior_discovery_from_worker(worker));

    let setup_complete = std::fs::read_to_string(cli_home.join("cache").join("onboarding.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.get("onboardingComplete").and_then(Value::as_bool));

    let mut out = json!({
        "loggedIn": logged_in,
        "signedIn": logged_in,
        "checkedAt": checked_at,
        "setupComplete": setup_complete,
    });
    if let Some(acc) = &account {
        out["account"] = Value::String(acc.clone());
    }
    if let Some(sub) = &subscription_type {
        out["subscriptionType"] = Value::String(sub.clone());
    }
    let mut raw = format!(
        "Antigravity CLI is configured at {}. Active account: {}, tier: {}.",
        cli_home.display(),
        account.as_deref().unwrap_or("none"),
        subscription_type.as_deref().unwrap_or("unknown"),
    );
    if let Some((at, models)) = discovery {
        let available: Vec<String> = models.iter().map(|m| m.id.clone()).collect();
        raw.push_str(&format!(" `agy models` listed {} model(s).", models.len()));
        out["discoveredModels"] = serde_json::to_value(&models).unwrap_or(Value::Null);
        out["discoveredAt"] = json!(at);
        out["availableModels"] = serde_json::to_value(&available).unwrap_or(Value::Null);
    }
    out["raw"] = Value::String(raw);
    out
}

pub(crate) fn probe_identity_for_worker(
    state: &RpcState,
    worker: &Worker,
    prev_checked_at: Option<i64>,
) -> Value {
    probe_identity_for_worker_opts(state, worker, prev_checked_at, false)
}

fn probe_identity_for_worker_opts(
    state: &RpcState,
    worker: &Worker,
    prev_checked_at: Option<i64>,
    force_discovery: bool,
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
    if info.command == "agy" {
        return probe_antigravity_identity(worker, checked_at, force_discovery);
    }
    if info.command == "codex" {
        return probe_codex_identity(worker, checked_at, force_discovery);
    }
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
    refresh_worker_identity_opts(state, worker_id, false)
}

pub(crate) fn refresh_worker_identity_opts(
    state: &RpcState,
    worker_id: &str,
    force_discovery: bool,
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
    let identity = probe_identity_for_worker_opts(state, &worker, prev_checked_at, force_discovery);
    worker.identity_json = Some(identity.to_string());
    state.db.update_worker(&worker).map_err(err_str)?;
    let out = worker_to_json_with_adapters(&worker, &state.adapters);
    state.broadcast(&json!({ "type": "worker.changed", "worker": out }));
    Ok(Some(identity))
}

fn rpc_quota_record(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let raw = params.ok_or_else(|| "missing quota snapshot params".to_string())?;
    let snapshot: QuotaSnapshot = serde_json::from_value(raw.clone()).map_err(err_str)?;
    state.db.put_quota_snapshot(&snapshot).map_err(err_str)?;
    let dated = stamp_quota_freshness(snapshot, false, now_ms());
    let flat = dated_quota_to_flat_json(&dated);
    state.broadcast(&json!({ "type": "quota.changed", "quota": flat }));
    state.nudge_scheduler();
    serde_json::to_value(&dated).map_err(err_str)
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

fn rpc_quota_reset_summary(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    use warmstart_core::quotapace::{summarize_window_resets, window_duration_ms, QuotaResetSample};

    const DAY_MS: i64 = 24 * 3_600_000;
    let worker_filter = opt_str(params, "workerId").map(ToOwned::to_owned);
    let lookback_days = opt_i64(params, "lookbackDays").unwrap_or(90).clamp(1, 365);
    let now = now_ms();
    let cutoff = now.saturating_sub(lookback_days.saturating_mul(DAY_MS));

    let worker_ids: Vec<String> = match worker_filter {
        Some(id) => vec![id],
        None => state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select id from workers where retired_at is null order by sort_order asc, created_at asc",
                )?;
                let mut rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                let mut out = Vec::new();
                for r in &mut rows {
                    out.push(r?);
                }
                Ok(out)
            })
            .map_err(err_str)?,
    };

    if worker_ids.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }

    type WindowKey = (String, String);
    type WindowEntry = (String, Option<i64>, Vec<QuotaResetSample>);

    let grouped: BTreeMap<WindowKey, WindowEntry> = state
        .db
        .read(|conn| {
            let mut stmt = if worker_ids.len() == 1 {
                conn.prepare(
                    "select worker_id, window_id, label, percent, resets_at, sampled_at
                     from quota_samples
                     where worker_id = ?1 and sampled_at >= ?2 and window_id != '' and resets_at is not null
                     order by worker_id, window_id, sampled_at asc",
                )?
            } else {
                conn.prepare(
                    "select worker_id, window_id, label, percent, resets_at, sampled_at
                     from quota_samples
                     where sampled_at >= ?1 and window_id != '' and resets_at is not null
                     order by worker_id, window_id, sampled_at asc",
                )?
            };
            let mut map: BTreeMap<WindowKey, WindowEntry> = BTreeMap::new();
            let mut handle_row = |row: &warmstart_db::Row<'_>| -> Result<(), warmstart_db::DbError> {
                let wid: String = row.get(0)?;
                let win_id: String = row.get(1)?;
                let label: String = row.get(2)?;
                let percent: f64 = row.get(3)?;
                let resets_at: i64 = row.get(4)?;
                let sampled_at: i64 = row.get(5)?;
                let entry = map
                    .entry((wid, win_id.clone()))
                    .or_insert_with(|| {
                        let dur = window_duration_ms(&win_id, &label, None);
                        (label.clone(), dur, Vec::new())
                    });
                if !label.is_empty() {
                    entry.0 = label;
                    if entry.1.is_none() {
                        entry.1 = window_duration_ms(&win_id, &entry.0, None);
                    }
                }
                entry.2.push(QuotaResetSample {
                    percent,
                    resets_at,
                    sampled_at,
                });
                Ok(())
            };
            if worker_ids.len() == 1 {
                let mut rows = stmt.query((&worker_ids[0], cutoff))?;
                while let Some(row) = rows.next()? {
                    handle_row(row)?;
                }
            } else {
                let mut rows = stmt.query((cutoff,))?;
                while let Some(row) = rows.next()? {
                    handle_row(row)?;
                }
            }
            Ok(map)
        })
        .map_err(err_str)?;

    let mut by_worker: BTreeMap<String, Vec<(usize, usize, String, Value)>> = BTreeMap::new();
    for ((wid, win_id), (label, duration_opt, samples)) in grouped {
        let Some(duration_ms) = duration_opt.filter(|&d| d >= DAY_MS) else {
            continue;
        };
        let Some(stats) = summarize_window_resets(&samples, duration_ms) else {
            continue;
        };
        let display_label = if label.is_empty() {
            win_id.clone()
        } else {
            label
        };
        let item = json!({
            "windowId": win_id,
            "label": display_label,
            "durationMs": duration_ms,
            "totalCycles": stats.total_cycles,
            "earlyResets": stats.early_resets,
            "scheduledResets": stats.scheduled_resets,
            "medianEarlyDays": stats.median_early_days,
            "medianEarlyUsedPct": stats.median_early_used_pct,
        });
        by_worker
            .entry(wid)
            .or_default()
            .push((stats.early_resets, stats.total_cycles, display_label, item));
    }

    let mut out = Vec::with_capacity(worker_ids.len());
    for wid in worker_ids {
        let mut windows = by_worker.remove(&wid).unwrap_or_default();
        windows.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        out.push(json!({
            "workerId": wid,
            "lookbackDays": lookback_days,
            "windows": windows.into_iter().map(|(_, _, _, v)| v).collect::<Vec<_>>(),
        }));
    }
    Ok(Value::Array(out))
}

fn rpc_quota_history(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    use warmstart_core::quotapace::{
        detect_window_resets, downsample_quota_history, window_duration_ms, QuotaHistorySample,
    };

    const DAY_MS: i64 = 24 * 3_600_000;
    const WEEK_MS: i64 = 7 * DAY_MS;

    let worker_filter = opt_str(params, "workerId")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let now = now_ms();
    let until = opt_i64(params, "until").unwrap_or(now);
    let since = opt_i64(params, "since");
    let max_points = opt_i64(params, "maxPoints").unwrap_or(600).clamp(16, 2000) as usize;

    let workers: Vec<(String, String, String)> = match worker_filter.as_deref() {
        Some(id) => state
            .db
            .read(|conn| {
                let mut stmt = conn
                    .prepare("select id, label, adapter_id from workers where id = ?1")?;
                let mut rows = stmt.query((id,))?;
                let mut out = Vec::new();
                while let Some(r) = rows.next()? {
                    out.push((r.get(0)?, r.get(1)?, r.get(2)?));
                }
                Ok(out)
            })
            .map_err(err_str)?,
        None => state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select id, label, adapter_id from workers
                      where retired_at is null
                      order by sort_order asc, created_at asc",
                )?;
                let mut rows = stmt.query([])?;
                let mut out = Vec::new();
                while let Some(r) = rows.next()? {
                    out.push((r.get(0)?, r.get(1)?, r.get(2)?));
                }
                Ok(out)
            })
            .map_err(err_str)?,
    };

    if workers.is_empty() {
        return Ok(json!({
            "generatedAt": now,
            "since": since,
            "until": until,
            "workers": [],
        }));
    }

    type SeriesKey = (String, String);
    struct RawSeries {
        window_id: String,
        label: String,
        group: Option<String>,
        duration_ms: i64,
        samples: Vec<QuotaHistorySample>,
    }

    let grouped: BTreeMap<SeriesKey, RawSeries> = state
        .db
        .read(|conn| {
            let mut map: BTreeMap<SeriesKey, RawSeries> = BTreeMap::new();
            let since_bound = since.unwrap_or(0);
            let mut handle_row = |row: &warmstart_db::Row<'_>| -> Result<(), warmstart_db::DbError> {
                let wid: String = row.get(0)?;
                let win_id: String = row.get(1)?;
                let label: String = row.get(2)?;
                let percent: f64 = row.get(3)?;
                let resets_at: Option<i64> = row.get(4)?;
                let sampled_at: i64 = row.get(5)?;
                let group: Option<String> = row.get(6)?;

                let Some(duration_ms) = window_duration_ms(&win_id, &label, None) else {
                    return Ok(());
                };
                // Filter strictly to 7d/weekly windows so 5h bursts and context gauges stay out.
                if duration_ms != WEEK_MS {
                    return Ok(());
                }

                let normalized_group = group
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                // Antigravity may alias the busiest pool's window id between `weekly` and
                // `weekly:<pool>`; grouping by `window_group` keeps each pool continuous (t273).
                let series_id = match normalized_group.as_deref() {
                    Some(g) => format!("7d:{g}"),
                    None => win_id.clone(),
                };

                let entry = map
                    .entry((wid, series_id))
                    .or_insert_with(|| RawSeries {
                        window_id: win_id.clone(),
                        label: label.clone(),
                        group: normalized_group.clone(),
                        duration_ms,
                        samples: Vec::new(),
                    });
                if !label.is_empty() {
                    entry.label = label;
                }
                if !win_id.is_empty() {
                    entry.window_id = win_id;
                }
                if let Some(last) = entry.samples.last_mut() {
                    if last.sampled_at == sampled_at {
                        last.percent = percent;
                        last.resets_at = resets_at;
                        return Ok(());
                    }
                }
                entry.samples.push(QuotaHistorySample {
                    sampled_at,
                    percent,
                    resets_at,
                });
                Ok(())
            };

            if let Some(wid) = worker_filter.as_deref() {
                let mut stmt = conn.prepare(
                    "select worker_id, window_id, label, percent, resets_at, sampled_at, window_group
                       from quota_samples
                      where worker_id = ?1 and sampled_at >= ?2 and sampled_at <= ?3 and window_id != ''
                      order by worker_id, sampled_at asc, window_id asc",
                )?;
                let mut rows = stmt.query((wid, since_bound, until))?;
                while let Some(row) = rows.next()? {
                    handle_row(row)?;
                }
            } else {
                let mut stmt = conn.prepare(
                    "select worker_id, window_id, label, percent, resets_at, sampled_at, window_group
                       from quota_samples
                      where sampled_at >= ?1 and sampled_at <= ?2 and window_id != ''
                      order by worker_id, sampled_at asc, window_id asc",
                )?;
                let mut rows = stmt.query((since_bound, until))?;
                while let Some(row) = rows.next()? {
                    handle_row(row)?;
                }
            }
            Ok(map)
        })
        .map_err(err_str)?;

    let worker_ids: std::collections::HashSet<&str> =
        workers.iter().map(|(id, _, _)| id.as_str()).collect();
    let mut by_worker: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut earliest_sample: Option<i64> = None;
    for ((wid, series_id), raw) in grouped {
        if raw.samples.is_empty() || !worker_ids.contains(wid.as_str()) {
            continue;
        }
        if let Some(first) = raw.samples.first() {
            earliest_sample = Some(match earliest_sample {
                Some(prev) => prev.min(first.sampled_at),
                None => first.sampled_at,
            });
        }
        let resets = detect_window_resets(&raw.samples, raw.duration_ms);
        let reset_ts: Vec<i64> = resets.iter().map(|r| r.sampled_at).collect();
        let total_samples = raw.samples.len();
        let (points, downsampled) = downsample_quota_history(&raw.samples, &reset_ts, max_points);
        let display_label = if raw.label.is_empty() {
            raw.window_id.clone()
        } else {
            raw.label
        };
        let point_json: Vec<Value> = points
            .into_iter()
            .map(|p| {
                json!({
                    "sampledAt": p.sampled_at,
                    "percent": p.percent,
                    "resetsAt": p.resets_at,
                })
            })
            .collect();
        let series_val = json!({
            "seriesId": series_id,
            "windowId": raw.window_id,
            "label": display_label,
            "group": raw.group,
            "durationMs": raw.duration_ms,
            "totalSamples": total_samples,
            "downsampled": downsampled,
            "points": point_json,
            "resets": resets,
        });
        by_worker.entry(wid).or_default().push(series_val);
    }

    let mut out_workers = Vec::with_capacity(workers.len());
    for (wid, label, adapter_id) in workers {
        let mut series = by_worker.remove(&wid).unwrap_or_default();
        series.sort_by(|a, b| {
            let la = a.get("label").and_then(Value::as_str).unwrap_or("");
            let lb = b.get("label").and_then(Value::as_str).unwrap_or("");
            la.cmp(lb)
        });
        out_workers.push(json!({
            "workerId": wid,
            "workerLabel": label,
            "adapterId": adapter_id,
            "series": series,
        }));
    }

    Ok(json!({
        "generatedAt": now,
        "since": since.or(earliest_sample),
        "until": until,
        "workers": out_workers,
    }))
}

pub(crate) fn dated_quota_to_flat_json(dated: &warmstart_cost::DatedQuota) -> Value {
    let mut map = serde_json::to_value(&dated.snapshot)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    map.insert("ageMs".to_string(), json!(dated.age_ms));
    map.insert("stale".to_string(), json!(dated.stale));
    map.insert("basis".to_string(), json!(dated.basis));
    Value::Object(map)
}

pub(crate) fn default_unattended_authority(
    adapters: &warmstart_adapters::AdapterRegistry,
    adapter_id: &str,
) -> &'static str {
    if adapters.get(adapter_id).is_ok_and(|ad| {
        ad.info().policy.headless_authority == warmstart_adapters::spec::HeadlessAuthority::Sandboxed
    }) {
        "sandboxed-only"
    } else {
        "full-user"
    }
}

pub(crate) fn worker_to_json_with_adapters(
    w: &Worker,
    adapters: &warmstart_adapters::AdapterRegistry,
) -> Value {
    let mut out = worker_to_json(w);
    if let Some(obj) = out.as_object_mut() {
        let resolved = w
            .unattended_authority
            .as_deref()
            .filter(|s| matches!(*s, "full-user" | "sandboxed-only"))
            .unwrap_or_else(|| default_unattended_authority(adapters, &w.adapter_id));
        obj.insert("unattendedAuthority".to_string(), json!(resolved));
    }
    out
}

pub(crate) fn worker_to_json(w: &Worker) -> Value {
    let parse_opt = |s: &Option<String>| -> Value {
        s.as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or(Value::Null)
    };
    let mut map = serde_json::Map::with_capacity(32);
    map.insert("id".to_string(), json!(w.id));
    map.insert("adapterId".to_string(), json!(w.adapter_id));
    map.insert("label".to_string(), json!(w.label));
    map.insert("isolationRoot".to_string(), json!(w.isolation_root));
    map.insert("enabled".to_string(), json!(w.enabled));
    map.insert("humanOccupied".to_string(), json!(w.human_occupied));
    map.insert("maxConcurrent".to_string(), json!(w.max_concurrent));
    map.insert("defaultModel".to_string(), json!(w.default_model));
    map.insert("defaultEffort".to_string(), json!(w.default_effort));
    map.insert("defaultModels".to_string(), parse_opt(&w.default_models_json));
    map.insert("defaultEfforts".to_string(), parse_opt(&w.default_efforts_json));
    map.insert("role".to_string(), json!(w.role));
    map.insert("identity".to_string(), parse_opt(&w.identity_json));
    map.insert("health".to_string(), parse_opt(&w.health_json));
    map.insert("credits".to_string(), parse_opt(&w.credits_json));
    map.insert("creditsIntent".to_string(), parse_opt(&w.credits_intent_json));
    map.insert("routableModels".to_string(), parse_opt(&w.routable_models_json));
    map.insert("modelClasses".to_string(), parse_opt(&w.model_classes_json));
    map.insert("modelEfforts".to_string(), parse_opt(&w.model_efforts_json));
    map.insert("modelRoutes".to_string(), parse_opt(&w.model_routes_json));
    map.insert("orchestratorPresets".to_string(), parse_opt(&w.orchestrator_presets_json));
    map.insert("gradingModel".to_string(), json!(w.grading_model));
    map.insert("gradingEffort".to_string(), json!(w.grading_effort));
    map.insert("gradingEnabled".to_string(), json!(w.grading_enabled));
    map.insert("summarisingModel".to_string(), json!(w.summarising_model));
    map.insert("summarisingEffort".to_string(), json!(w.summarising_effort));
    map.insert("judgmentModel".to_string(), json!(w.judgment_model));
    map.insert("judgmentEffort".to_string(), json!(w.judgment_effort));
    map.insert("outage".to_string(), parse_opt(&w.outage_json));
    map.insert("pricingOverride".to_string(), parse_opt(&w.pricing_override_json));
    map.insert("quotaPacing".to_string(), parse_opt(&w.quota_pacing_json));
    map.insert("unattendedAuthority".to_string(), json!(w.unattended_authority));
    map.insert("createdAt".to_string(), json!(w.created_at));
    map.insert("retiredAt".to_string(), json!(w.retired_at));
    map.insert("sortOrder".to_string(), json!(w.sort_order));
    Value::Object(map)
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

    #[test]
    fn parse_agy_models_folds_efforts_and_keeps_orchestrator_whole() {
        let stdout = "\
Fetching available models...
gemini-4-neon-high\tGemini Neon (High)
gemini-4-neon-xhigh\tGemini Neon (XHigh)
gemini-4-neon-low\tGemini Neon (Low)
gemini-pro-orchestrator\tOrchestrator (Carbon)
gemini-pro-orchestrator-neon\tOrchestrator (Neon)
claude-opus-5-5-medium\tClaude Opus 5.5 (Medium)
";
        let parsed = parse_agy_models(stdout);
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].id, "gemini-4-neon");
        assert_eq!(parsed[0].label.as_deref(), Some("Gemini Neon"));
        assert_eq!(parsed[0].effort_levels, vec!["low", "high", "xhigh"]);
        assert_eq!(parsed[1].id, "gemini-pro-orchestrator");
        assert!(parsed[1].effort_levels.is_empty());
        assert_eq!(parsed[2].id, "gemini-pro-orchestrator-neon");
        assert!(parsed[2].effort_levels.is_empty());
        assert_eq!(parsed[3].id, "claude-opus-5-5");
        assert_eq!(parsed[3].effort_levels, vec!["medium"]);
    }

    fn fake_jwt(payload: &Value) -> String {
        use std::fmt::Write;
        const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let bytes = serde_json::to_vec(payload).unwrap();
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
            let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
            let n = (b0 << 16) | (b1 << 8) | b2;
            let _ = write!(out, "{}", TABLE[((n >> 18) & 63) as usize] as char);
            let _ = write!(out, "{}", TABLE[((n >> 12) & 63) as usize] as char);
            if chunk.len() > 1 {
                let _ = write!(out, "{}", TABLE[((n >> 6) & 63) as usize] as char);
            }
            if chunk.len() > 2 {
                let _ = write!(out, "{}", TABLE[(n & 63) as usize] as char);
            }
        }
        format!("hdr.{out}.sig")
    }

    #[test]
    fn codex_auth_identity_models_and_paid_stale_cache() {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-codex-probe-unit-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // Missing auth.json.
        assert!(parse_codex_auth_identity(&dir).is_none());

        // API key auth.
        std::fs::write(dir.join("auth.json"), r#"{"OPENAI_API_KEY":"sk-test"}"#).unwrap();
        let api_ident = parse_codex_auth_identity(&dir).expect("api key identity");
        assert!(api_ident.logged_in);
        assert_eq!(api_ident.subscription_type.as_deref(), Some("API Key"));

        // JWT Plus auth with billing period.
        let id_tok = fake_jwt(&json!({
            "email": "dev@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_plan_type": "plus",
                "chatgpt_subscription_active_until": "2027-01-15T00:00:00Z",
                "chatgpt_subscription_last_checked": "2026-12-20T12:00:00Z"
            }
        }));
        std::fs::write(
            dir.join("auth.json"),
            json!({ "tokens": { "id_token": id_tok } }).to_string(),
        )
        .unwrap();
        let ident = parse_codex_auth_identity(&dir).expect("jwt identity");
        assert!(ident.logged_in);
        assert_eq!(ident.account.as_deref(), Some("dev@example.com"));
        assert_eq!(ident.subscription_type.as_deref(), Some("Plus"));
        let billing = ident.billing.expect("billing");
        assert_eq!(billing["basis"], "published");
        assert!(billing["periodEndsAt"].as_i64().is_some());

        // Stale free-tier cache on paid Plus plan yields None.
        let free_cache = json!({
            "models": [
                { "slug": "gpt-6-luna", "visibility": "list", "display_name": "GPT-6 Luna" }
            ]
        });
        std::fs::write(dir.join("models_cache.json"), free_cache.to_string()).unwrap();
        assert!(read_codex_available_models(&dir, Some("Plus")).is_none());
        assert_eq!(
            read_codex_available_models(&dir, Some("Free")),
            Some(vec!["gpt-6-luna".to_string()])
        );

        // Plus cache with list/hide filtering and efforts.
        let plus_cache = json!({
            "models": [
                {
                    "slug": "gpt-6.2-sol",
                    "visibility": "list",
                    "display_name": "GPT-6.2-Sol",
                    "supported_reasoning_levels": [
                        { "effort": "medium" },
                        { "effort": "high" },
                        { "effort": "medium" },
                        { "effort": "INVALID" }
                    ]
                },
                { "slug": "hidden-model", "visibility": "hide" },
                { "slug": "gpt-6-luna", "visibility": "list", "display_name": "GPT-6-Luna" }
            ]
        });
        std::fs::write(dir.join("models_cache.json"), plus_cache.to_string()).unwrap();
        assert_eq!(
            read_codex_available_models(&dir, Some("Plus")),
            Some(vec!["gpt-6.2-sol".to_string(), "gpt-6-luna".to_string()])
        );
        let parsed = parse_codex_models(&plus_cache.to_string());
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "gpt-6.2-sol");
        assert_eq!(parsed[0].label.as_deref(), Some("GPT-6.2-Sol"));
        assert_eq!(parsed[0].effort_levels, vec!["medium", "high"]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
