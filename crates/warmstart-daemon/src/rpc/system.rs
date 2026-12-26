//! System, daemon lifecycle, settings, adapters, fleet, models, cost, resources, doctor, vcs,
//! and scheduler RPC handlers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{json, Value};
use warmstart_adapters::capabilities::Metering;
use warmstart_cost::{
    stamp_quota_freshness, CostModelCatalog, CostModelSource, PriceVerdict, RunUsage,
};
use warmstart_protocol::ObjectivePreset;
use warmstart_scheduler::eligibility::{check_eligibility, EligibilityPurpose};
use warmstart_scheduler::reserve::{
    evaluate_reserve, remaining_tokens_from, RequiredReserve,
};
use warmstart_vcs::{GitBackend, VcsBackend};

use super::workers::worker_to_json;
use super::{err_str, opt_str, opt_u64, req_str, RpcState};
use crate::performance::now_ms;
use crate::scheduler_loop::{build_account_eligibility, load_default_objective, run_tick_once};

const DEFAULT_HUMAN_LATENCY_MS: i64 = 5 * 60 * 1_000;

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        "health" => Ok(json!({
            "ok": true,
            "version": state.version,
            "uptimeMs": (now_ms() - state.started_at).max(0),
        })),
        "daemon.stop" | "daemon.shutdown" => {
            let live_sessions = state.sessions.list_live().len();
            state.request_shutdown();
            Ok(json!({ "stopping": true, "liveSessions": live_sessions }))
        }
        "daemon.timings" => serde_json::to_value(state.timings.snapshot()).map_err(err_str),
        "settings.get" => rpc_settings_get(state, params),
        "settings.set" | "settings.update" => rpc_settings_set(state, params),
        "settings.delete" => rpc_settings_delete(state, params),
        "adapter.list" => rpc_adapter_list(state),
        "adapter.detect" => rpc_adapter_detect(state),
        "fleet.list" => rpc_fleet_list(state),
        "model.options" => rpc_model_options(state),
        "costmodel.list" | "cost.models" => rpc_cost_models(state),
        "cost.lookup" => rpc_cost_lookup(state, params),
        "cost.priceWindow" => rpc_cost_price_window(state, params),
        "cost.listPrice" => rpc_cost_list_price(state, params),
        "cost.objectives" => rpc_cost_objectives(),
        "cost.report" => rpc_cost_report(state),
        "resource.list" => rpc_resource_list(state),
        "doctor.run" => rpc_doctor_run(state),
        "vcs.status" => rpc_vcs_status(params),
        "vcs.cowProbe" => rpc_vcs_cow_probe(params),
        "vcs.adapters" => rpc_vcs_adapters(state),
        "scheduler.tick" => {
            let outcome = run_tick_once(state)?;
            serde_json::to_value(outcome).map_err(err_str)
        }
        other => Err(format!("unknown system method '{other}'")),
    }
}

// --------------------------------------------------------------------------- settings

fn default_settings_map() -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    map.insert("autoCompact".to_string(), json!(true));
    map.insert("autoPreempt".to_string(), json!(true));
    map.insert("autoOverrunPreempt".to_string(), json!(true));
    map.insert("spendCreditsPastLimit".to_string(), json!(false));
    map.insert("autoRunawayStop".to_string(), json!(false));
    map.insert("summariseTitles".to_string(), json!(false));
    map.insert("autoWarmUsage".to_string(), json!(true));
    map.insert("autoResolveRetry".to_string(), json!(true));
    map.insert("directoryAccessMode".to_string(), json!("confirm"));
    map.insert("finishPolicy".to_string(), json!("commit-and-merge"));
    map.insert("sessionSharing".to_string(), json!("on"));
    map.insert("completionMode".to_string(), json!("autonomous"));
    map.insert(
        "objective".to_string(),
        json!({ "cost": 0.3, "velocity": 0.3, "quality": 0.4 }),
    );
    map.insert("probeIntervalMinutes".to_string(), json!(5));
    map.insert("idleProbeIntervalMinutes".to_string(), json!(20));
    map.insert("modelExploration".to_string(), json!(false));
    map.insert("modelExplorationRate".to_string(), json!(0.1));
    map.insert("liveNarration".to_string(), json!("summary"));
    map.insert("autoModelTiers".to_string(), Value::Null);
    map
}

pub(crate) fn load_all_settings(state: &RpcState) -> Result<Value, String> {
    let rows = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select key, value from settings order by key asc")?;
            let mut list = Vec::new();
            let mut iter =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for item in &mut iter {
                list.push(item?);
            }
            Ok(list)
        })
        .map_err(err_str)?;
    let mut map = default_settings_map();
    for (k, raw) in rows {
        let val = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
        map.insert(k, val);
    }
    serde_json::to_value(map).map_err(err_str)
}

fn rpc_settings_get(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    if let Some(key) = opt_str(params, "key") {
        let entry: Option<(Value, i64)> = state.db.get_setting(key).map_err(err_str)?;
        return Ok(match entry {
            Some((value, updated_at)) => {
                json!({ "key": key, "value": value, "updatedAt": updated_at })
            }
            None => json!({ "key": key, "value": Value::Null, "updatedAt": Value::Null }),
        });
    }
    load_all_settings(state)
}

fn rpc_settings_set(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let obj = params
        .and_then(Value::as_object)
        .ok_or_else(|| "settings.set expects an object param".to_string())?;
    let now = now_ms();

    // Support both legacy `{ key, value }` calls and renderer `Partial<Settings>` patches.
    if obj.len() == 2 && obj.get("key").and_then(Value::as_str).is_some() && obj.contains_key("value")
    {
        let key = obj.get("key").and_then(Value::as_str).unwrap();
        let value = obj.get("value").unwrap();
        state.db.put_setting(key, value, now).map_err(err_str)?;
        let out = json!({ "key": key, "value": value, "updatedAt": now });
        state.broadcast(&json!({ "type": "settings.changed", "key": key, "value": value }));
        return Ok(out);
    }

    for (k, v) in obj {
        let sanitized = if k == "directoryAccessMode" {
            if v.as_str() == Some("trust") {
                json!("trust")
            } else {
                json!("confirm")
            }
        } else {
            v.clone()
        };
        state.db.put_setting(k, &sanitized, now).map_err(err_str)?;
        state.broadcast(&json!({ "type": "settings.changed", "key": k, "value": sanitized }));
    }
    load_all_settings(state)
}

fn rpc_settings_delete(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let key = req_str(params, "key")?;
    let deleted = state.db.delete_setting(key).map_err(err_str)?;
    if deleted {
        state.broadcast(&json!({ "type": "settings.changed", "key": key, "value": Value::Null }));
    }
    Ok(json!({ "deleted": deleted }))
}

// --------------------------------------------------------------------------- adapters, fleet, models

fn adapter_to_json(ad: &dyn warmstart_adapters::Adapter) -> Value {
    let info = ad.info();
    let caps = &info.capabilities;
    json!({
        "id": info.id,
        "label": info.label,
        "command": info.command,
        "isolationEnvVar": info.isolation_env_var,
        "capabilities": {
            "transports": caps.transports.value,
            "permissionModes": caps.permission_modes.value,
            "readOnlyPermissionMode": caps.read_only_permission_mode.value,
            "classifierBackedAuto": caps.classifier_backed_auto.value,
            "approvalChannel": caps.approval_channel.value,
            "manualCompact": caps.manual_compact.value,
            "compactTransport": caps.compact_transport.value,
            "resumeSession": caps.resume_session.value,
            "forkSession": caps.fork_session.value,
            "nativeWorktree": caps.native_worktree.value,
            "imageInput": caps.image_input.value,
            "mcp": caps.mcp.value,
            "agentCli": caps.agent_cli.value,
            "selectableEffort": caps.selectable_effort.value,
            "customOrchestrator": caps.custom_orchestrator.value,
            "quotaProbe": caps.quota_probe.value,
            "spendProbe": caps.spend_probe.value,
            "streamPrompts": caps.stream_prompts.value,
            "promptDuringTurn": caps.prompt_during_turn.value,
            "outputFraming": caps.output_framing.value,
            "streamsPartialOutput": caps.streams_partial_output.value,
            "mintsSessionId": caps.mints_session_id.value,
            "metering": caps.metering.value,
            "maxAccounts": caps.max_accounts.value,
        },
        "policy": info.policy,
        "verification": info.verification,
        "login": info.login,
        "usageRefresh": Value::Null,
        "firstRun": Value::Null,
        "trustPromptMarkers": info.trust_prompt_markers,
    })
}

fn rpc_adapter_list(state: &RpcState) -> Result<Value, String> {
    let out: Vec<Value> = state.adapters.iter().map(adapter_to_json).collect();
    Ok(Value::Array(out))
}

fn probe_cli_version(path: &Path, command: &str) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let args: &[&str] = if cfg!(windows) && command.eq_ignore_ascii_case("cmd") {
        &["/d", "/c", "ver"]
    } else if command == "sh" {
        &["-c", "echo sh"]
    } else {
        &["--version"]
    };

    let launch = warmstart_os::launchable(path);
    let mut cmd = Command::new(&launch.command);
    cmd.args(&launch.prefix_args);
    cmd.args(args);
    cmd.env_clear();
    cmd.envs(warmstart_os::spawn_env());
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    warmstart_os::hide_window(&mut cmd);

    let mut child = cmd.spawn().ok()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut buf = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    let _ = stdout.read_to_string(&mut buf);
                }
                if buf.trim().is_empty() {
                    if let Some(mut stderr) = child.stderr.take() {
                        let _ = stderr.read_to_string(&mut buf);
                    }
                }
                if !status.success() && buf.trim().is_empty() {
                    return None;
                }
                return buf
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .map(ToOwned::to_owned);
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn rpc_adapter_detect(state: &RpcState) -> Result<Value, String> {
    let mut out = Vec::new();
    for ad in state.adapters.iter() {
        let info = ad.info();
        match warmstart_os::which(&info.command) {
            Some(path) => {
                let version = probe_cli_version(&path, &info.command)
                    .map(Value::String)
                    .unwrap_or(Value::Null);
                out.push(json!({
                    "adapterId": info.id,
                    "found": true,
                    "path": path.to_string_lossy().into_owned(),
                    "version": version,
                }));
            }
            None => out.push(json!({
                "adapterId": info.id,
                "found": false,
                "error": format!("'{}' is not on PATH", info.command),
            })),
        }
    }
    Ok(Value::Array(out))
}

fn rpc_fleet_list(state: &RpcState) -> Result<Value, String> {
    let now = now_ms();
    let ids = active_worker_ids(state)?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(worker) = state.db.get_worker(&id).map_err(err_str)? else {
            continue;
        };
        let quota = state
            .db
            .latest_quota_snapshot(&worker.id)
            .ok()
            .flatten()
            .map(|snap| {
                let dated = stamp_quota_freshness(snap, false, now);
                super::workers::dated_quota_to_flat_json(&dated)
            });
        let sessions = state.sessions.sessions_for_worker(&worker.id);
        let adapter_json = state
            .adapters
            .get(&worker.adapter_id)
            .ok()
            .map(adapter_to_json);
        out.push(json!({
            "worker": worker_to_json(&worker),
            "quota": quota,
            "liveSessions": sessions.len(),
            "sessions": sessions,
            "adapter": adapter_json,
        }));
    }
    Ok(Value::Array(out))
}

fn rpc_model_options(state: &RpcState) -> Result<Value, String> {
    let mut out = Vec::new();
    for ad in state.adapters.iter() {
        let info = ad.info();
        let cm_id = &info.policy.cost_model_id;
        let models: Vec<Value> = match state.cost_models.get(cm_id) {
            Some(cm) => cm
                .offered_model_ids()
                .into_iter()
                .filter_map(|mid| cm.model_spec(mid))
                .map(|spec| {
                    json!({
                        "id": spec.id,
                        "effortLevels": spec.effort_levels,
                        "contextWindow": spec.context_window,
                        "pool": spec.pool,
                    })
                })
                .collect(),
            None => Vec::new(),
        };
        out.push(json!({
            "adapterId": info.id,
            "label": info.label,
            "costModelId": cm_id,
            "selectableEffort": info.capabilities.selectable_effort.value,
            "models": models,
        }));
    }
    Ok(Value::Array(out))
}

// --------------------------------------------------------------------------- cost

static BUNDLED_COST_MODELS: OnceLock<CostModelCatalog> = OnceLock::new();

fn discover_bundled_costmodels_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push_unique = |candidate: PathBuf| {
        if !candidate.is_dir() {
            return;
        }
        if dirs
            .iter()
            .any(|existing| warmstart_os::same_path(existing, &candidate))
        {
            return;
        }
        dirs.push(candidate);
    };

    if let Some(env_dir) = std::env::var_os("WARMSTART_COSTMODELS_DIR") {
        if !env_dir.is_empty() {
            push_unique(PathBuf::from(env_dir));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        push_unique(cwd.join("costmodels"));
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cursor = exe.parent();
        for _ in 0..6 {
            let Some(dir) = cursor else { break };
            push_unique(dir.join("costmodels"));
            push_unique(dir.join("resources").join("costmodels"));
            cursor = dir.parent();
        }
    }
    dirs
}

fn load_bundled_cost_models() -> CostModelCatalog {
    let dirs = discover_bundled_costmodels_dirs();
    if dirs.is_empty() {
        return CostModelCatalog::default();
    }
    let sources: Vec<_> = dirs
        .into_iter()
        .map(|d| (d, CostModelSource::Bundled))
        .collect();
    CostModelCatalog::load_from_dirs(sources).unwrap_or_default()
}

fn effective_cost_models(state: &RpcState) -> &CostModelCatalog {
    if !state.cost_models.all().is_empty() {
        &state.cost_models
    } else {
        BUNDLED_COST_MODELS.get_or_init(load_bundled_cost_models)
    }
}

fn rpc_cost_models(state: &RpcState) -> Result<Value, String> {
    let summaries: Vec<_> = effective_cost_models(state)
        .all()
        .into_iter()
        .map(|m| m.summary())
        .collect();
    serde_json::to_value(summaries).map_err(err_str)
}

fn rpc_cost_lookup(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let cost_model_id = req_str(params, "costModelId")?;
    let model_id = req_str(params, "modelId")?;
    let verdict: PriceVerdict<_> = effective_cost_models(state).lookup_model(cost_model_id, model_id);
    serde_json::to_value(verdict).map_err(err_str)
}

fn rpc_cost_price_window(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let cost_model_id = req_str(params, "costModelId")?;
    let plan_id = req_str(params, "planId")?;
    let percent = params
        .and_then(|p| p.get("percent"))
        .and_then(Value::as_f64)
        .ok_or_else(|| "missing numeric 'percent' param".to_string())?;
    let pool = opt_str(params, "pool");
    let Some(cm) = effective_cost_models(state).get(cost_model_id) else {
        return serde_json::to_value(PriceVerdict::<f64>::unpriced(
            warmstart_cost::UnpricedReason::UnknownAdapter,
            format!("no cost model '{cost_model_id}' is loaded"),
        ))
        .map_err(err_str);
    };
    serde_json::to_value(cm.price_of_window_percent(plan_id, percent, pool)).map_err(err_str)
}

fn rpc_cost_list_price(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let cost_model_id = req_str(params, "costModelId")?;
    let model_id = req_str(params, "modelId")?;
    let usage = RunUsage {
        input_tokens: opt_u64(params, "inputTokens").unwrap_or(0),
        output_tokens: opt_u64(params, "outputTokens").unwrap_or(0),
        cache_read_tokens: opt_u64(params, "cacheReadTokens").unwrap_or(0),
        cache_write_tokens: opt_u64(params, "cacheWriteTokens").unwrap_or(0),
    };
    let Some(cm) = effective_cost_models(state).get(cost_model_id) else {
        return serde_json::to_value(PriceVerdict::<f64>::unpriced(
            warmstart_cost::UnpricedReason::UnknownAdapter,
            format!("no cost model '{cost_model_id}' is loaded"),
        ))
        .map_err(err_str);
    };
    serde_json::to_value(cm.list_price_usd(model_id, usage)).map_err(err_str)
}

fn rpc_cost_objectives() -> Result<Value, String> {
    let presets = [
        ("economy", ObjectivePreset::Economy.weights()),
        ("balanced", ObjectivePreset::Balanced.weights()),
        ("velocity", ObjectivePreset::Velocity.weights()),
        ("quality", ObjectivePreset::Quality.weights()),
    ];
    let map: BTreeMap<&str, _> = presets.into_iter().collect();
    serde_json::to_value(map).map_err(err_str)
}

fn rpc_cost_report(state: &RpcState) -> Result<Value, String> {
    let now = now_ms();
    let objective = load_default_objective(&state.db);
    let ids = active_worker_ids(state)?;

    let mut reserves = Vec::with_capacity(ids.len());
    let mut workers_report = Vec::with_capacity(ids.len());

    for id in ids {
        let Some(w) = state.db.get_worker(&id).map_err(err_str)? else {
            continue;
        };
        let quota = state
            .db
            .latest_quota_snapshot(&w.id)
            .ok()
            .flatten()
            .map(|snap| stamp_quota_freshness(snap, false, now));
        let fresh_pct = quota
            .as_ref()
            .filter(|q| !q.stale)
            .and_then(|q| q.snapshot.windows.first().map(|win| (win.percent, q.snapshot.sampled_at)));
        let remaining = remaining_tokens_from(fresh_pct, false, None, now);
        let live_sessions = state.sessions.sessions_for_worker(&w.id).len();
        let req = RequiredReserve {
            tokens: 0,
            sessions: live_sessions,
            unpriced: live_sessions,
        };
        let reserve = evaluate_reserve(&w.id, req, &remaining, quota.as_ref(), &[], None, now);
        reserves.push(serde_json::to_value(&reserve).map_err(err_str)?);
        workers_report.push(json!({
            "workerId": w.id,
            "label": w.label,
            "remainingTokens": remaining.tokens,
            "remainingBasis": remaining.basis,
            "windowResetsAt": Value::Null,
            "windowResetSource": Value::Null,
            "liveRateLimitStatus": Value::Null,
            "quotaAgeMs": quota.as_ref().map(|q| q.age_ms),
            "quotaStale": quota.as_ref().map(|q| q.stale),
        }));
    }

    let latencies = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select answered_at - asked_at from questions where answered_at is not null and answered_at >= asked_at",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, i64>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default();
    let median_human_latency_ms = if latencies.is_empty() {
        DEFAULT_HUMAN_LATENCY_MS
    } else {
        let mut sorted = latencies;
        sorted.sort_unstable();
        let mid = sorted.len() / 2;
        if sorted.len() % 2 == 1 {
            sorted[mid]
        } else {
            (sorted[mid - 1] + sorted[mid]) / 2
        }
        .max(1)
    };

    let decisions: Vec<Value> = state
        .sessions
        .list_live()
        .into_iter()
        .map(|s| {
            json!({
                "sessionId": s.session_id,
                "workerId": s.worker_id,
                "move": "hold",
                "expiresAt": Value::Null,
                "reason": "no cached prefix tracked",
            })
        })
        .collect();

    let settings = load_all_settings(state).unwrap_or_else(|_| json!({}));

    Ok(json!({
        "generatedAt": now,
        "objective": objective,
        "reserves": reserves,
        "decisions": decisions,
        "recent": [],
        "medianHumanLatencyMs": median_human_latency_ms,
        "settings": settings,
        "costFactors": {
            "keys": [],
            "warmFactor": 1.0,
            "coldFactor": 1.0,
            "warmSamples": 0,
            "coldSamples": 0,
            "neutralPriced": 0,
            "neutralRaw": 0,
            "neutralUsd": Value::Null,
            "samples": 0,
            "usdSamples": 0,
            "assumed": true,
        },
        "spend": [],
        "workers": workers_report,
    }))
}

// --------------------------------------------------------------------------- resources & doctor

fn rpc_resource_list(state: &RpcState) -> Result<Value, String> {
    let rows = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select r.id, r.project_id, r.kind, r.label, r.capacity, r.members_json, r.meta_json,
                        (select count(*) from resource_claims c where c.resource_id = r.id and c.released_at is null)
                   from resources r
                  order by r.id asc",
            )?;
            let mut list = Vec::new();
            let mut iter = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, i64>(7)?,
                ))
            })?;
            for item in &mut iter {
                list.push(item?);
            }
            Ok(list)
        })
        .map_err(err_str)?;

    let out: Vec<Value> = rows
        .into_iter()
        .map(|(id, project_id, kind, label, capacity, members_raw, meta_raw, in_use)| {
            let members: Value = serde_json::from_str(&members_raw).unwrap_or_else(|_| json!([]));
            let meta: Value = serde_json::from_str(&meta_raw).unwrap_or_else(|_| json!({}));
            json!({
                "resource": {
                    "id": id,
                    "projectId": project_id,
                    "kind": kind,
                    "label": label,
                    "capacity": capacity,
                    "members": members,
                    "meta": meta,
                },
                "inUse": in_use,
                "free": (capacity - in_use).max(0),
            })
        })
        .collect();
    Ok(Value::Array(out))
}

fn rpc_doctor_run(state: &RpcState) -> Result<Value, String> {
    let now = now_ms();
    let ids = active_worker_ids(state)?;
    let mut workers = Vec::with_capacity(ids.len());
    let mut warnings = Vec::new();

    for id in ids {
        let Some(w) = state.db.get_worker(&id).map_err(err_str)? else {
            continue;
        };
        let account = build_account_eligibility(&w, &state.adapters);
        let work_refusal = check_eligibility(&account, EligibilityPurpose::Work);
        let quota = state
            .db
            .latest_quota_snapshot(&w.id)
            .ok()
            .flatten()
            .map(|snap| stamp_quota_freshness(snap, false, now));

        let mut issues = Vec::new();
        if let Some(r) = &work_refusal {
            issues.push(r.why.clone());
        }
        if account.identity.as_ref().and_then(|i| i.logged_in) == Some(false) {
            warnings.push(format!("{} is not logged in", w.label));
        }
        if quota.is_none() {
            warnings.push(format!("{} has no quota reading yet", w.label));
        }

        if let Ok(ad) = state.adapters.get(&w.adapter_id) {
            let info = ad.info();
            if info.capabilities.metering.value == Metering::Stream {
                warnings.push(format!(
                    "{} ({}) is metered from its live stream rather than a transcript file",
                    w.label, info.id
                ));
            }
            if !info.capabilities.mints_session_id.value {
                warnings.push(format!(
                    "{} ({}) cannot mint session IDs, so orphaned processes will not be stopped automatically",
                    w.label, info.id
                ));
            }
        }

        let last_quota = quota.as_ref().map(super::workers::dated_quota_to_flat_json);
        let logged_in = account.identity.as_ref().and_then(|i| i.logged_in);
        let root_exists = Path::new(&w.isolation_root).is_dir();

        workers.push(json!({
            "workerId": w.id,
            "label": w.label,
            "adapterId": w.adapter_id,
            "eligible": work_refusal.is_none(),
            "refusal": work_refusal,
            "issues": issues,
            "quota": quota,
            "isolationRootExists": root_exists,
            "loggedIn": logged_in,
            "lastQuota": last_quota,
        }));
    }

    let adapters = rpc_adapter_detect(state)?;
    let tools: Vec<Value> = [
        ("git", "Git", "git", "required"),
        ("gh", "GitHub CLI", "gh", "pull-request"),
        ("jj", "Jujutsu", "jj", "remote"),
    ]
    .into_iter()
    .map(|(id, label, cmd, need)| {
        let found = warmstart_os::which(cmd);
        json!({
            "id": id,
            "label": label,
            "command": cmd,
            "need": need,
            "found": found.is_some(),
            "path": found.map(|p| p.to_string_lossy().into_owned()),
            "version": Value::Null,
            "error": Value::Null,
        })
    })
    .collect();

    let projects: Vec<Value> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, name, root from projects where deleted_at is null and archived_at is null order by sort_order asc, created_at asc",
            )?;
            let mut out = Vec::new();
            let mut iter = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for item in &mut iter {
                out.push(item?);
            }
            Ok(out)
        })
        .unwrap_or_default()
        .into_iter()
        .map(|(id, name, root)| {
            let root_exists = Path::new(&root).is_dir();
            json!({
                "projectId": id,
                "name": name,
                "root": root,
                "rootExists": root_exists,
            })
        })
        .collect();

    let cost_models = rpc_cost_models(state).unwrap_or_else(|_| json!([]));
    let db_path = state
        .data_dir
        .join("warmstart.db")
        .to_string_lossy()
        .into_owned();
    let port = std::fs::read_to_string(state.data_dir.join("orchestratord.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("port").and_then(Value::as_u64))
        .unwrap_or(0);

    Ok(json!({
        "generatedAt": now,
        "ok": warnings.is_empty(),
        "daemon": {
            "version": state.version,
            "pid": std::process::id(),
            "port": port,
            "uptimeMs": (now - state.started_at).max(0),
            "dbPath": db_path,
        },
        "adapters": adapters,
        "tools": tools,
        "workers": workers,
        "projects": projects,
        "costModels": cost_models,
        "warnings": warnings,
    }))
}

// --------------------------------------------------------------------------- vcs / adapters

fn rpc_vcs_status(params: Option<&Value>) -> Result<Value, String> {
    let path_str = req_str(params, "path")?;
    let path = Path::new(path_str);
    let backend = GitBackend;
    let branch = backend.current_branch(path).map_err(err_str)?;
    let changes = backend.changes(path).map_err(err_str)?;
    let dirty: Vec<String> = changes
        .dirty_files
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let untracked: Vec<String> = changes
        .untracked_files
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    Ok(json!({
        "branch": branch,
        "dirtyFiles": dirty,
        "untrackedFiles": untracked,
    }))
}

fn rpc_vcs_cow_probe(params: Option<&Value>) -> Result<Value, String> {
    let target = req_str(params, "targetDir")?;
    let source = opt_str(params, "sourceDir").map(Path::new);
    let capability = warmstart_os::probe_cow_support(target, source);
    serde_json::to_value(capability).map_err(err_str)
}

fn rpc_vcs_adapters(state: &RpcState) -> Result<Value, String> {
    let ids: Vec<&str> = state.adapters.ids();
    serde_json::to_value(ids).map_err(err_str)
}

fn active_worker_ids(state: &RpcState) -> Result<Vec<String>, String> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from workers where retired_at is null order by sort_order asc, created_at asc",
            )?;
            let mut rows = Vec::new();
            let mut iter = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for item in &mut iter {
                rows.push(item?);
            }
            Ok(rows)
        })
        .map_err(err_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_cost_models_are_discoverable_from_repo() {
        let dirs = discover_bundled_costmodels_dirs();
        assert!(!dirs.is_empty(), "expected at least one costmodels directory");
        let catalog = load_bundled_cost_models();
        let all = catalog.all();
        assert!(!all.is_empty(), "expected at least one loaded cost model");
        assert!(!all[0].summary().id.is_empty());
    }
}
