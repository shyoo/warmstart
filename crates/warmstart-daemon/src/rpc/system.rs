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
    map.insert("epochRolloutMode".to_string(), json!("conversations"));
    map.insert("epochThresholdTokens".to_string(), json!(500_000));
    map.insert("epochThresholdPct".to_string(), json!(0.65));
    map.insert("epochRolloutOnVendorCompact".to_string(), json!(true));
    map.insert("epochBriefMode".to_string(), json!("hybrid"));
    map.insert("epochInstructions".to_string(), json!(""));
    map.insert("smartRouteEnabled".to_string(), json!(false));
    map.insert(
        "smartRoutePolicy".to_string(),
        serde_json::to_value(warmstart_core::smartroute::default_smart_route_policy())
            .unwrap_or_else(|_| json!({})),
    );
    map
}

pub(crate) fn load_smart_route_enabled(db: &warmstart_db::Db) -> bool {
    db.get_setting::<bool>("smartRouteEnabled")
        .ok()
        .flatten()
        .map(|(v, _)| v)
        .unwrap_or(false)
}

pub(crate) fn load_smart_route_policy(
    db: &warmstart_db::Db,
) -> warmstart_core::smartroute::SmartRoutePolicy {
    db.get_setting::<Value>("smartRoutePolicy")
        .ok()
        .flatten()
        .map(|(v, _)| warmstart_core::smartroute::sanitize_smart_route_policy(&v))
        .unwrap_or_else(warmstart_core::smartroute::default_smart_route_policy)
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
        } else if k == "epochRolloutMode" {
            match v.as_str().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
                Some("all") => json!("all"),
                Some("off") => json!("off"),
                _ => json!("conversations"),
            }
        } else if k == "epochThresholdTokens" {
            let n = v
                .as_u64()
                .unwrap_or(crate::runtime::epoch::DEFAULT_EPOCH_THRESHOLD_TOKENS);
            json!(crate::runtime::epoch::clamp_threshold_tokens(n))
        } else if k == "epochThresholdPct" {
            let f = v
                .as_f64()
                .unwrap_or(crate::runtime::epoch::DEFAULT_EPOCH_THRESHOLD_PCT);
            json!(crate::runtime::epoch::clamp_threshold_pct(f))
        } else if k == "epochBriefMode" {
            match v.as_str().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
                Some("daemon") => json!("daemon"),
                _ => json!("hybrid"),
            }
        } else if k == "epochInstructions" {
            json!(v.as_str().unwrap_or("").trim())
        } else if k == "smartRouteEnabled" {
            json!(v.as_bool().unwrap_or(false))
        } else if k == "smartRoutePolicy" {
            serde_json::to_value(warmstart_core::smartroute::sanitize_smart_route_policy(v))
                .unwrap_or_else(|_| json!({}))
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
            "autocompactCeiling": caps.autocompact_ceiling.value,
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
        "usageRefresh": info.usage_refresh,
        "firstRun": ad.first_run(),
        "trustPromptMarkers": info.trust_prompt_markers,
        "installHint": ad.install_hint(),
    })
}

fn rpc_adapter_list(state: &RpcState) -> Result<Value, String> {
    let out: Vec<Value> = state.adapters.iter().map(adapter_to_json).collect();
    Ok(Value::Array(out))
}

fn probe_cli_version(path: &Path, command: &str) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let args: &[&str] = if cfg!(windows) && command.eq_ignore_ascii_case("cmd") {
        &["/d", "/c", "ver"]
    } else if command == "sh" {
        &["-c", "echo sh"]
    } else {
        &["--version"]
    };

    let launch = warmstart_os::launchable(path);
    let mut all_args = launch.prefix_args;
    all_args.extend(args.iter().map(|a| (*a).to_string()));
    let mut cmd = warmstart_os::std_command_for(&launch.command, &all_args);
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
        match ad.resolve_command() {
            Some((path, on_path)) => {
                let version = probe_cli_version(&path, &info.command)
                    .map(Value::String)
                    .unwrap_or(Value::Null);
                let mut entry = json!({
                    "adapterId": info.id,
                    "found": true,
                    "path": path.to_string_lossy().into_owned(),
                    "version": version,
                });
                if !on_path {
                    entry["error"] = Value::String(format!(
                        "'{}' is not on PATH (found at {})",
                        info.command,
                        path.display()
                    ));
                }
                out.push(entry);
            }
            None => out.push(json!({
                "adapterId": info.id,
                "found": false,
                "path": Value::Null,
                "version": Value::Null,
                "error": format!("'{}' is not on PATH", info.command),
                "installHint": ad.install_hint(),
            })),
        }
    }
    Ok(Value::Array(out))
}

fn status_facts_for_adapter(adapter: &dyn warmstart_adapters::Adapter) -> Value {
    let info = adapter.info();
    let quota_probe = match info.capabilities.quota_probe.value {
        warmstart_adapters::capabilities::QuotaProbe::Cli => "cli",
        warmstart_adapters::capabilities::QuotaProbe::Api => "api",
        warmstart_adapters::capabilities::QuotaProbe::None => "none",
    };
    let login_kind = match info.login {
        warmstart_adapters::spec::AdapterLogin::Cli { .. } => "cli",
        warmstart_adapters::spec::AdapterLogin::External { .. } => "external",
    };
    json!({
        "quotaProbe": quota_probe,
        "loginKind": login_kind,
        "accountCheck": false,
    })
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
        let sessions: Vec<Value> = state
            .sessions
            .sessions_for_worker(&worker.id)
            .into_iter()
            .filter_map(|rec| {
                let db_row = state.db.get_session(&rec.session_id).ok().flatten();
                super::sessions::session_wire_json(state, db_row.as_ref(), Some(&rec))
            })
            .collect();
        let adapter = state.adapters.get(&worker.adapter_id).ok();
        let adapter_json = adapter.map(adapter_to_json);
        let status_facts = adapter.map(status_facts_for_adapter);
        let elig = build_account_eligibility(&worker, &state.adapters);
        let unavailable = warmstart_scheduler::eligibility::account_unavailability(&elig);
        let live_work_task_ids: std::collections::HashSet<String> = sessions
            .iter()
            .filter(|s| {
                s.get("purpose").and_then(Value::as_str) == Some("work")
                    && !matches!(
                        s.get("state").and_then(Value::as_str),
                        Some("exited" | "dead" | "ended")
                    )
            })
            .filter_map(|s| s.get("taskId").and_then(Value::as_str).map(ToOwned::to_owned))
            .collect();
        let live_work = sessions
            .iter()
            .filter(|s| {
                s.get("purpose").and_then(Value::as_str) == Some("work")
                    && !matches!(
                        s.get("state").and_then(Value::as_str),
                        Some("exited" | "dead" | "ended")
                    )
            })
            .count();
        let reserved_slots: usize = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select id, assignee, constraints_json from tasks
                      where deleted_at is null
                        and status in ('awaiting_human', 'finishing', 'landing')",
                )?;
                let mut rows = stmt.query(())?;
                let mut count = 0usize;
                while let Some(r) = rows.next()? {
                    let tid: String = r.get(0)?;
                    if live_work_task_ids.contains(&tid) {
                        continue;
                    }
                    let assignee: Option<String> = r.get(1)?;
                    let cjson: String = r.get(2)?;
                    let pinned = serde_json::from_str::<Value>(&cjson)
                        .ok()
                        .and_then(|v| v.get("workerId").and_then(Value::as_str).map(ToOwned::to_owned));
                    if assignee.as_deref() == Some(worker.id.as_str())
                        || pinned.as_deref() == Some(worker.id.as_str())
                    {
                        count += 1;
                    }
                }
                Ok(count)
            })
            .unwrap_or(0);
        let at_capacity = (live_work + reserved_slots) >= (worker.max_concurrent.max(1) as usize);
        out.push(json!({
            "worker": super::workers::worker_to_json_with_adapters(&worker, &state.adapters),
            "quota": quota,
            "liveSessions": sessions.len(),
            "sessions": sessions,
            "unavailable": unavailable,
            "atCapacity": at_capacity,
            "reservedSlots": reserved_slots,
            "adapter": adapter_json,
            "statusFacts": status_facts,
        }));
    }
    Ok(Value::Array(out))
}

fn rpc_model_options(state: &RpcState) -> Result<Value, String> {
    let catalog = effective_cost_models(state);
    let mut out = Vec::new();
    for ad in state.adapters.iter() {
        let info = ad.info();
        let cm_id = &info.policy.cost_model_id;
        let Some(cm) = catalog.get(cm_id) else {
            out.push(json!({
                "adapterId": info.id,
                "label": info.label,
                "costModelId": cm_id,
                "selectableEffort": info.capabilities.selectable_effort.value,
                "models": [],
            }));
            continue;
        };

        let live_workers = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select id from workers where adapter_id = ? and retired_at is null order by sort_order asc, created_at asc",
                )?;
                let mut rows = stmt.query((&info.id,))?;
                let mut ids = Vec::new();
                while let Some(r) = rows.next()? {
                    ids.push(r.get::<_, String>(0)?);
                }
                Ok(ids)
            })
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| state.db.get_worker(&id).ok().flatten())
            .collect::<Vec<_>>();

        // 1. Merge discovered models across live workers for this adapter.
        let mut discovered_order: Vec<String> = Vec::new();
        let mut discovered_map: BTreeMap<String, (Option<String>, Vec<String>, i64)> = BTreeMap::new();
        for w in &live_workers {
            let Some(raw_ident) = w.identity_json.as_deref() else {
                continue;
            };
            let Ok(ident) = serde_json::from_str::<Value>(raw_ident) else {
                continue;
            };
            let seen_at = ident
                .get("discoveredAt")
                .and_then(Value::as_i64)
                .or_else(|| ident.get("checkedAt").and_then(Value::as_i64))
                .unwrap_or_else(now_ms);
            let Some(arr) = ident.get("discoveredModels").and_then(Value::as_array) else {
                continue;
            };
            for item in arr {
                let Some(id) = item.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let label = item
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let efforts: Vec<String> = item
                    .get("effortLevels")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let entry = discovered_map.entry(id.to_string()).or_insert_with(|| {
                    discovered_order.push(id.to_string());
                    (label.clone(), Vec::new(), seen_at)
                });
                if entry.0.is_none() && label.is_some() {
                    entry.0 = label;
                }
                for e in efforts {
                    if !entry.1.iter().any(|x| x == &e) {
                        entry.1.push(e);
                    }
                }
                if seen_at > entry.2 {
                    entry.2 = seen_at;
                }
            }
        }

        let mut discovered_specs: BTreeMap<String, (warmstart_cost::ModelSpec, Option<String>, i64)> =
            BTreeMap::new();
        for id in &discovered_order {
            if let Some((label, efforts, seen_at)) = discovered_map.get(id) {
                if let Some(spec) = cm.discovered_model_spec(id, efforts.clone()) {
                    discovered_specs.insert(id.clone(), (spec, label.clone(), *seen_at));
                }
            }
        }

        // 2. Collect custom orchestrator presets across live workers for this adapter.
        let supports_custom = info.capabilities.custom_orchestrator.value;
        let presets_for = |w: &warmstart_db::Worker| -> Vec<warmstart_core::orchestrator::OrchestratorPreset> {
            if !supports_custom {
                return Vec::new();
            }
            w.orchestrator_presets_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .map(|v| warmstart_core::orchestrator::read_orchestrator_presets(&v))
                .unwrap_or_default()
        };

        let spec_for_model = |mid: &str| -> Option<warmstart_cost::ModelSpec> {
            cm.model_spec(mid)
                .or_else(|| discovered_specs.get(mid).map(|(s, _, _)| s.clone()))
        };

        let mut extra_pools: Vec<(String, Option<String>)> = Vec::new();
        for (id, (spec, _, _)) in &discovered_specs {
            extra_pools.push((id.clone(), spec.pool.clone()));
        }

        let mut all_presets: Vec<warmstart_core::orchestrator::OrchestratorPreset> = Vec::new();
        for w in &live_workers {
            for p in presets_for(w) {
                if !all_presets.iter().any(|existing| existing.id == p.id) {
                    let planner_spec = spec_for_model(&p.planner_model);
                    let exec_spec = spec_for_model(&p.executor_model);
                    let pool = planner_spec
                        .as_ref()
                        .and_then(|s| s.pool.clone())
                        .or_else(|| exec_spec.as_ref().and_then(|s| s.pool.clone()));
                    extra_pools.push((p.id.clone(), pool));
                    all_presets.push(p);
                }
            }
        }

        let extra_pool_refs: Vec<(&str, Option<&str>)> = extra_pools
            .iter()
            .map(|(id, p)| (id.as_str(), p.as_deref()))
            .collect();
        let pools = cm.pools_with_extras(&extra_pool_refs);

        let static_offered = cm.offered_model_ids();
        let preferred_families: Vec<String> = static_offered
            .iter()
            .map(|id| warmstart_core::modelsort::model_family(id))
            .collect();

        let format_preset_detail = |p: &warmstart_core::orchestrator::OrchestratorPreset| -> String {
            let fmt_role = |m: &str, e: Option<&str>| match e {
                Some(eff) if !eff.is_empty() => format!("{m} ({eff})"),
                _ => m.to_string(),
            };
            format!(
                "Planner: {} · Executor: {}",
                fmt_role(&p.planner_model, p.planner_effort.as_deref()),
                fmt_role(&p.executor_model, p.executor_effort.as_deref())
            )
        };

        let build_options = |worker_filter: Option<&warmstart_db::Worker>| -> Value {
            let mut ids: Vec<String> = static_offered.iter().map(|s| (*s).to_string()).collect();
            for id in &discovered_order {
                if discovered_specs.contains_key(id) && !ids.iter().any(|x| x == id) {
                    ids.push(id.clone());
                }
            }

            let worker_presets = match worker_filter {
                Some(w) => presets_for(w),
                None => all_presets.clone(),
            };
            let mut preset_meta: BTreeMap<String, (String, String, Option<u64>, Option<String>)> =
                BTreeMap::new();
            for p in &worker_presets {
                let planner_spec = spec_for_model(&p.planner_model);
                let exec_spec = spec_for_model(&p.executor_model);
                let pool = planner_spec
                    .as_ref()
                    .and_then(|s| s.pool.clone())
                    .or_else(|| exec_spec.as_ref().and_then(|s| s.pool.clone()));
                let windows: Vec<u64> = [
                    planner_spec.as_ref().and_then(|s| s.context_window),
                    exec_spec.as_ref().and_then(|s| s.context_window),
                ]
                .into_iter()
                .flatten()
                .filter(|&w| w > 0)
                .collect();
                let ctx_win = windows.into_iter().min();
                preset_meta.insert(
                    p.id.clone(),
                    (p.label.clone(), format_preset_detail(p), ctx_win, pool),
                );
                if !ids.iter().any(|x| x == &p.id) {
                    ids.push(p.id.clone());
                }
            }

            if let Some(w) = worker_filter {
                let avail: Option<Vec<String>> = w
                    .identity_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .and_then(|v| v.get("availableModels").cloned())
                    .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
                    .filter(|v| !v.is_empty());
                if let Some(ref avail_list) = avail {
                    ids.retain(|id| {
                        if warmstart_core::orchestrator::is_orchestrator_preset_id(Some(id)) {
                            worker_presets.iter().any(|p| {
                                p.id == *id
                                    && avail_list.iter().any(|a| a == &p.planner_model)
                                    && avail_list.iter().any(|a| a == &p.executor_model)
                            })
                        } else {
                            avail_list.iter().any(|a| a == id)
                        }
                    });
                }
            }

            if cm.dynamic_model_prefix().is_some() {
                for w in &live_workers {
                    if let Some(wf) = worker_filter {
                        if wf.id != w.id {
                            continue;
                        }
                    }
                    if let Some(served) = w
                        .identity_json
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                        .and_then(|v| v.get("servedModels").cloned())
                        .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
                    {
                        for sid in served {
                            if !ids.iter().any(|x| x == &sid) {
                                ids.push(sid);
                            }
                        }
                    }
                }
            }

            let sorted_ids = warmstart_core::modelsort::sort_model_ids(
                &ids,
                Some(preferred_families.as_slice()),
            );

            let models: Vec<Value> = sorted_ids
                .into_iter()
                .map(|mid| {
                    if let Some((label, detail, ctx_win, pool)) = preset_meta.get(&mid) {
                        let mut obj = json!({
                            "id": mid,
                            "label": label,
                            "detail": detail,
                            "contextWindow": ctx_win,
                            "effortLevels": [],
                        });
                        if let Some(p) = pool {
                            obj["pool"] = json!(p);
                        }
                        return obj;
                    }
                    if let Some((spec, label, seen_at)) = discovered_specs.get(&mid) {
                        let effort_levels =
                            if warmstart_core::orchestrator::is_orchestrator_model_id(Some(
                                &spec.id,
                            )) {
                                Vec::new()
                            } else {
                                spec.effort_levels.clone()
                            };
                        let mut obj = json!({
                            "id": spec.id,
                            "effortLevels": effort_levels,
                            "contextWindow": spec.context_window,
                            "discovered": format!("listed by the CLI, last seen {}", chrono_iso(*seen_at)),
                        });
                        if let Some(l) = label {
                            obj["label"] = json!(l);
                        }
                        if let Some(p) = &spec.pool {
                            obj["pool"] = json!(p);
                        }
                        return obj;
                    }
                    if let Some(spec) = cm.model_spec(&mid) {
                        let effort_levels =
                            if warmstart_core::orchestrator::is_orchestrator_model_id(Some(
                                &spec.id,
                            )) {
                                Vec::new()
                            } else {
                                spec.effort_levels
                            };
                        let mut obj = json!({
                            "id": spec.id,
                            "effortLevels": effort_levels,
                            "contextWindow": spec.context_window,
                        });
                        if let Some(p) = spec.pool {
                            obj["pool"] = json!(p);
                        }
                        return obj;
                    }
                    json!({
                        "id": mid,
                        "effortLevels": [],
                        "contextWindow": Value::Null,
                    })
                })
                .collect();

            let mut entry = json!({
                "adapterId": info.id,
                "label": info.label,
                "costModelId": cm_id,
                "selectableEffort": info.capabilities.selectable_effort.value,
                "models": models,
            });
            if let Some(w) = worker_filter {
                entry["workerId"] = json!(w.id);
            }
            if supports_custom {
                entry["customOrchestrator"] = json!(true);
            }
            if !pools.is_empty() {
                let filtered_pools: Vec<Value> = pools
                    .iter()
                    .map(|p| {
                        let pool_models: Vec<&String> = p
                            .models
                            .iter()
                            .filter(|m| {
                                !warmstart_core::orchestrator::is_orchestrator_preset_id(Some(m))
                                    || preset_meta.contains_key(*m)
                            })
                            .collect();
                        json!({
                            "id": p.id,
                            "label": p.label,
                            "models": pool_models,
                        })
                    })
                    .collect();
                entry["pools"] = json!(filtered_pools);
            }
            entry
        };

        out.push(build_options(None));
        for w in &live_workers {
            let has_avail = w
                .identity_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|v| v.get("availableModels").and_then(Value::as_array).map(|a| !a.is_empty()))
                .unwrap_or(false);
            let has_presets = !presets_for(w).is_empty();
            if cm.dynamic_model_prefix().is_some() || has_avail || has_presets {
                out.push(build_options(Some(w)));
            }
        }
    }
    Ok(Value::Array(out))
}

fn chrono_iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let nanos = (ms.rem_euclid(1000) * 1_000_000) as u32;
    let dt = std::time::UNIX_EPOCH + std::time::Duration::new(secs.max(0) as u64, nanos);
    let _ = dt;
    // Simple UTC ISO-8601 formatter without external chrono dependency.
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + if m <= 2 { 1 } else { 0 }, m as u32, d as u32)
}

// --------------------------------------------------------------------------- cost

static BUNDLED_COST_MODELS: OnceLock<CostModelCatalog> = OnceLock::new();

fn discover_bundled_costmodels_dirs(
    override_dir: Option<&Path>,
    cwd: Option<&Path>,
    exe: Option<&Path>,
) -> Vec<PathBuf> {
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

    if let Some(dir) = override_dir.filter(|dir| !dir.as_os_str().is_empty()) {
        push_unique(dir.to_path_buf());
    }
    if let Some(cwd) = cwd {
        push_unique(cwd.join("costmodels"));
    }
    if let Some(exe) = exe {
        let mut cursor = exe.parent();
        for _ in 0..6 {
            let Some(dir) = cursor else { break };
            push_unique(dir.join("costmodels"));
            push_unique(dir.join("resources").join("costmodels"));
            push_unique(dir.join("Resources").join("costmodels"));
            cursor = dir.parent();
        }
    }
    dirs
}

fn load_bundled_cost_models() -> CostModelCatalog {
    let override_dir = std::env::var_os("WARMSTART_COSTMODELS_DIR");
    let dirs = discover_bundled_costmodels_dirs(
        override_dir.as_deref().map(Path::new),
        std::env::current_dir().ok().as_deref(),
        std::env::current_exe().ok().as_deref(),
    );
    if dirs.is_empty() {
        return CostModelCatalog::default();
    }
    let sources: Vec<_> = dirs
        .into_iter()
        .map(|d| (d, CostModelSource::Bundled))
        .collect();
    CostModelCatalog::load_from_dirs(sources).unwrap_or_default()
}

pub(crate) fn effective_cost_models(state: &RpcState) -> &CostModelCatalog {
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
        let live_rate_limit_status: Option<String> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select status, sampled_at from rate_limit_samples
                      where worker_id = ?
                      order by sampled_at desc, id desc limit 1",
                )?;
                let mut rows = stmt.query((&w.id,))?;
                if let Some(row) = rows.next()? {
                    let status: String = row.get(0)?;
                    let sampled_at: i64 = row.get(1)?;
                    if now.saturating_sub(sampled_at) < warmstart_cost::quota::QUOTA_STALE_AFTER_MS {
                        return Ok(Some(status));
                    }
                }
                Ok(None)
            })
            .ok()
            .flatten();
        workers_report.push(json!({
            "workerId": w.id,
            "label": w.label,
            "remainingTokens": remaining.tokens,
            "remainingBasis": remaining.basis,
            "windowResetsAt": Value::Null,
            "windowResetSource": Value::Null,
            "liveRateLimitStatus": live_rate_limit_status,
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

    let cost_factors = crate::pricing::compute_cost_factors(state);
    let spend = crate::pricing::load_latest_spend_readings(state);

    Ok(json!({
        "generatedAt": now,
        "objective": objective,
        "reserves": reserves,
        "decisions": decisions,
        "recent": [],
        "medianHumanLatencyMs": median_human_latency_ms,
        "settings": settings,
        "costFactors": cost_factors,
        "spend": spend,
        "workers": workers_report,
    }))
}

// --------------------------------------------------------------------------- resources & doctor

pub(crate) fn resource_availability_json(state: &RpcState, resource_id: &str) -> Option<Value> {
    let result = state.db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id, project_id, kind, label, capacity, members_json, meta_json
               from resources
              where id = ?",
        )?;
        let mut iter = stmt.query_map([resource_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;
        let Some(row) = iter.next() else {
            return Ok(None);
        };
        let (id, project_id, kind, label, capacity, members_raw, meta_raw) = row?;

        let mut claim_stmt = conn.prepare(
            "select id, resource_id, member, holder, amount, acquired_at, released_at
               from resource_claims
              where resource_id = ? and released_at is null
              order by acquired_at asc, id asc",
        )?;
        let mut claims = Vec::new();
        let mut in_use = 0i64;
        let mut claim_iter = claim_stmt.query_map([&id], |r| {
            let claim_id = r.get::<_, String>(0)?;
            let resource_id = r.get::<_, String>(1)?;
            let member = r.get::<_, Option<String>>(2)?;
            let holder = r.get::<_, String>(3)?;
            let amount = r.get::<_, i64>(4)?;
            let acquired_at = r.get::<_, i64>(5)?;
            let released_at = r.get::<_, Option<i64>>(6)?;
            Ok((
                json!({
                    "id": claim_id,
                    "resourceId": resource_id,
                    "member": member,
                    "holder": holder,
                    "amount": amount,
                    "acquiredAt": acquired_at,
                    "releasedAt": released_at,
                }),
                amount,
            ))
        })?;
        for item in &mut claim_iter {
            let (claim_json, amount) = item?;
            in_use += amount;
            claims.push(claim_json);
        }

        let members: Value = serde_json::from_str(&members_raw).unwrap_or_else(|_| json!([]));
        let meta: Value = serde_json::from_str(&meta_raw).unwrap_or_else(|_| json!({}));
        Ok(Some(json!({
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
            "claims": claims,
        })))
    });
    result.ok().flatten()
}

pub(crate) fn broadcast_resource_changed(state: &RpcState, resource_id: &str) {
    if let Some(availability) = resource_availability_json(state, resource_id) {
        state.broadcast(&json!({
            "type": "resource.changed",
            "availability": availability,
        }));
    }
}

fn rpc_resource_list(state: &RpcState) -> Result<Value, String> {
    let (rows, claims_by_resource) = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select r.id, r.project_id, r.kind, r.label, r.capacity, r.members_json, r.meta_json
                   from resources r
                  where not (
                    r.id like 'session:%'
                    and not exists (
                      select 1 from resource_claims c
                       where c.resource_id = r.id and c.released_at is null
                    )
                  )
                  order by r.label asc, r.id asc",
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
                ))
            })?;
            for item in &mut iter {
                list.push(item?);
            }

            let mut claim_stmt = conn.prepare(
                "select id, resource_id, member, holder, amount, acquired_at, released_at
                   from resource_claims
                  where released_at is null
                  order by acquired_at asc, id asc",
            )?;
            let mut claims_map: BTreeMap<String, Vec<(Value, i64)>> = BTreeMap::new();
            let mut claim_iter = claim_stmt.query_map([], |r| {
                let claim_id = r.get::<_, String>(0)?;
                let resource_id = r.get::<_, String>(1)?;
                let member = r.get::<_, Option<String>>(2)?;
                let holder = r.get::<_, String>(3)?;
                let amount = r.get::<_, i64>(4)?;
                let acquired_at = r.get::<_, i64>(5)?;
                let released_at = r.get::<_, Option<i64>>(6)?;
                Ok((
                    resource_id.clone(),
                    json!({
                        "id": claim_id,
                        "resourceId": resource_id,
                        "member": member,
                        "holder": holder,
                        "amount": amount,
                        "acquiredAt": acquired_at,
                        "releasedAt": released_at,
                    }),
                    amount,
                ))
            })?;
            for item in &mut claim_iter {
                let (resource_id, claim_json, amount) = item?;
                claims_map
                    .entry(resource_id)
                    .or_default()
                    .push((claim_json, amount));
            }
            Ok((list, claims_map))
        })
        .map_err(err_str)?;

    let out: Vec<Value> = rows
        .into_iter()
        .map(|(id, project_id, kind, label, capacity, members_raw, meta_raw)| {
            let members: Value = serde_json::from_str(&members_raw).unwrap_or_else(|_| json!([]));
            let meta: Value = serde_json::from_str(&meta_raw).unwrap_or_else(|_| json!({}));
            let open_claims = claims_by_resource.get(&id);
            let in_use: i64 = open_claims
                .map(|list| list.iter().map(|(_, amt)| *amt).sum())
                .unwrap_or(0);
            let claims: Vec<Value> = open_claims
                .map(|list| list.iter().map(|(c, _)| c.clone()).collect())
                .unwrap_or_default();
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
                "claims": claims,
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
        ("tailscale", "Tailscale", "tailscale", "remote"),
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
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let exe = repo.join("target/debug/warmstart-daemon");
        let dirs = discover_bundled_costmodels_dirs(None, None, Some(&exe));
        assert!(
            dirs.contains(&repo.join("costmodels")),
            "expected the repo catalog"
        );
        let catalog = CostModelCatalog::load_from_dirs(
            dirs.into_iter()
                .map(|d| (d, CostModelSource::Bundled))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let all = catalog.all();
        assert!(!all.is_empty(), "expected at least one loaded cost model");
        assert!(!all[0].summary().id.is_empty());
    }
}
