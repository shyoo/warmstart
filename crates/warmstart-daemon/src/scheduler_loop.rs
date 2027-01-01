//! Zero-token background scheduler loop and shared account-eligibility builder.
//!
//! Mirrors `src/daemon/scheduler.ts`:
//! - Every account eligibility gate flows through `warmstart_scheduler::eligibility::check_eligibility`.
//! - Never invokes an LLM or spends tokens inside the loop.
//! - Uses `tokio::time::interval` + `Arc<tokio::sync::Notify>` for wakeups and `watch::Receiver<bool>`
//!   for clean shutdown on `daemon.stop` / `daemon.shutdown`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;
use warmstart_adapters::capabilities::StreamPrompts;
use warmstart_adapters::{AdapterRegistry, HeadlessAuthority, Transport};
use warmstart_core::credits::CreditStatus;
use warmstart_core::modelroutes::{
    read_auto_model_tiers, read_routes, route_effort_for, routes_from_auto_model_tiers,
    routes_from_legacy, AutoModelTier, ModelRoute, WorkerRouteView,
};
use warmstart_core::modeltags::{clean_tags_json, upgrade_legacy_class};
use warmstart_core::orchestrator::{
    is_orchestrator_model_id, is_orchestrator_preset_id, read_orchestrator_presets,
    OrchestratorPreset,
};
use warmstart_core::tasks::{pool_default_effort, resolve_model_choice, ModelChoiceWorker};
use warmstart_cost::catalog::{PriceVerdict, RunUsage};
use warmstart_cost::quota::{
    pool_verdict, select_session_rate_limit, windows_for_pool, LiveRateLimit,
    QUOTA_STALE_AFTER_MS,
};
use warmstart_cost::{stamp_quota_freshness, CostModel};
use warmstart_db::{Db, Worker};
use warmstart_protocol::{Objective, TaskStatus};
use warmstart_scheduler::eligibility::{
    AccountEligibilityInput, AdapterEligibility, UnattendedAuthority, WorkerHealth,
    WorkerHealthState, WorkerIdentityCheck, WorkerRole,
};
use warmstart_scheduler::objective::{
    normalise_objective, resolve_objective, weight_formulas_map, weights, DEFAULT_OBJECTIVE,
};
use warmstart_scheduler::prepaid::{
    normalize_prepaid_field, prepaid_evidence, PrepaidEvidenceInput, PrepaidRawRecord,
};
use warmstart_scheduler::reserve::{
    evaluate_reserve, remaining_tokens_from, required_reserve, CalibrationSample, ReserveSession,
};
use warmstart_scheduler::scheduler::{
    plan_tick, CandidateModelSlot, Priority, SchedulerSettings, TaskCandidate, TickAction, TickPlan,
    WorkerCandidate,
};
use warmstart_scheduler::scoring::{HeldSessionInfo, PrepaidTermInput};
use warmstart_workflow::lifecycle::{admit, admit_blocked, admit_scheduled, set_status, StatusExtra};

use crate::performance::now_ms;
use crate::rpc::RpcState;

/// Default interval between background zero-token scheduler ticks.
pub const DEFAULT_SCHEDULER_INTERVAL_MS: u64 = 10_000;

const MEDIAN_TOKENS_MAX_AGE_MS: i64 = 5 * 60 * 1_000;
const MEDIAN_TOKENS_MIN_REFRESH_MS: i64 = 30 * 1_000;

fn cached_hist_median_tokens(state: &RpcState, now: i64) -> i64 {
    let epoch = state.db.pricing_epoch();
    if let Ok(guard) = state.hist_median_cache.lock() {
        if let Some((cached_epoch, cached_at, val)) = *guard {
            let age = now.saturating_sub(cached_at);
            if age < MEDIAN_TOKENS_MAX_AGE_MS
                && (cached_epoch == epoch || age < MEDIAN_TOKENS_MIN_REFRESH_MS)
            {
                return val;
            }
        }
    }
    let median = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select input_tokens + output_tokens from runs
                  where outcome = 'completed' and (input_tokens + output_tokens) > 0",
            )?;
            let mut rows = stmt.query(())?;
            let mut vals = Vec::new();
            while let Some(r) = rows.next()? {
                vals.push(r.get::<_, i64>(0)?);
            }
            if vals.is_empty() {
                return Ok(40_000_i64);
            }
            vals.sort_unstable();
            Ok(vals[vals.len() / 2])
        })
        .unwrap_or(40_000);
    if let Ok(mut guard) = state.hist_median_cache.lock() {
        *guard = Some((epoch, now, median));
    }
    median
}

/// Default timeout per check command when executing post-turn auto-land verification.
/// Matches `DEFAULT_CHECK_TIMEOUT_MS` (30 minutes) in `src/daemon/landing.ts`.
pub const DEFAULT_CHECK_TIMEOUT_MS: u64 = 30 * 60 * 1_000;

/// Result of a single scheduler tick.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TickOutcome {
    pub dispatched: usize,
    pub held: usize,
    pub admitted: usize,
    pub decomposed: usize,
    pub note: String,
    pub plan: TickPlan,
}

/// Build the single authoritative [`AccountEligibilityInput`] for `worker`.
///
/// Used identically by the scheduler loop, controller report/drain, chat refusal, and doctor so
/// account eligibility gates can never drift across call sites.
pub fn build_account_eligibility(
    worker: &Worker,
    adapters: &AdapterRegistry,
) -> AccountEligibilityInput {
    let role = match worker.role.trim().to_ascii_lowercase().as_str() {
        "worker" => WorkerRole::Worker,
        "controller" => WorkerRole::Controller,
        "none" => WorkerRole::None,
        _ => WorkerRole::Both,
    };

    let identity = worker
        .identity_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .map(|v| WorkerIdentityCheck {
            logged_in: v
                .get("loggedIn")
                .and_then(Value::as_bool)
                .or_else(|| v.get("signedIn").and_then(Value::as_bool)),
            subscription_expired: v.get("subscriptionExpired").and_then(Value::as_bool),
            setup_complete: v.get("setupComplete").and_then(Value::as_bool),
        });

    let health = worker
        .health_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|v| {
            let state = match v.get("state").and_then(Value::as_str)? {
                "suspect" => WorkerHealthState::Suspect,
                "ok" => WorkerHealthState::Ok,
                _ => return None,
            };
            let reason = v
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some(WorkerHealth { state, reason })
        });

    let unattended_authority = match worker
        .unattended_authority
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("sandboxed-only") => UnattendedAuthority::SandboxedOnly,
        Some("full-user") => UnattendedAuthority::FullUser,
        _ => {
            if adapters.get(&worker.adapter_id).is_ok_and(|ad| {
                ad.info().policy.headless_authority
                    == warmstart_adapters::spec::HeadlessAuthority::Sandboxed
            }) {
                UnattendedAuthority::SandboxedOnly
            } else {
                UnattendedAuthority::FullUser
            }
        }
    };

    let adapter = match adapters.get(&worker.adapter_id) {
        Ok(ad) => {
            let info = ad.info();
            let caps = &info.capabilities;
            let mut cap_set = BTreeSet::new();
            if caps.supports(Transport::Stream) {
                cap_set.insert("stream".to_string());
            }
            if caps.supports(Transport::Pty) {
                cap_set.insert("pty".to_string());
            }
            if caps.mcp.value {
                cap_set.insert("mcp".to_string());
            }
            if caps.agent_cli.value {
                cap_set.insert("agentCli".to_string());
            }
            if caps.manual_compact.value {
                cap_set.insert("manualCompact".to_string());
            }
            if caps.resume_session.value {
                cap_set.insert("resumeSession".to_string());
            }
            if caps.fork_session.value {
                cap_set.insert("forkSession".to_string());
            }
            if caps.native_worktree.value {
                cap_set.insert("nativeWorktree".to_string());
            }
            if caps.selectable_effort.value {
                cap_set.insert("selectableEffort".to_string());
            }
            if caps.mints_session_id.value {
                cap_set.insert("mintsSessionId".to_string());
            }

            let installed = ad.resolve_command().is_some();
            AdapterEligibility {
                label: info.label.clone(),
                installed,
                headless_sandboxed: info.policy.headless_authority == HeadlessAuthority::Sandboxed,
                selectable_effort: caps.selectable_effort.value,
                capabilities: cap_set,
            }
        }
        Err(_) => AdapterEligibility {
            label: worker.adapter_id.clone(),
            installed: false,
            headless_sandboxed: false,
            selectable_effort: false,
            capabilities: BTreeSet::new(),
        },
    };

    AccountEligibilityInput {
        id: worker.id.clone(),
        label: worker.label.clone(),
        role,
        enabled: worker.enabled,
        human_occupied: worker.human_occupied,
        retired_at: worker.retired_at,
        identity,
        health,
        adapter,
        unattended_authority,
    }
}

/// Build the strict [`AccountEligibilityInput`] used by both work dispatch and judgment routing.
///
/// For adapters with an isolatable credential root (`isolation_env_var.is_some()`), anything other
/// than `Some(true)` (including unprobed `None`) is treated as not signed in so an un-commissioned
/// seat is never dispatched to or selected as a controller. OS-keyring adapters
/// (`isolation_env_var.is_none()`) preserve `None` (unknown) by design.
pub(crate) fn build_dispatch_eligibility(
    worker: &Worker,
    adapters: &AdapterRegistry,
) -> AccountEligibilityInput {
    let mut account = build_account_eligibility(worker, adapters);
    let isolatable = adapters
        .get(&worker.adapter_id)
        .ok()
        .is_some_and(|ad| ad.info().isolation_env_var.is_some());
    if isolatable && account.identity.as_ref().and_then(|id| id.logged_in) != Some(true) {
        let mut id = account.identity.unwrap_or_default();
        id.logged_in = Some(false);
        account.identity = Some(id);
    }
    account
}

/// Read the active default objective from `settings`, falling back to `DEFAULT_OBJECTIVE`.
pub fn load_default_objective(db: &Db) -> Objective {
    if let Ok(Some((val, _))) = db.get_setting::<Value>("defaultObjective") {
        if let Ok(obj) = serde_json::from_value::<Objective>(val) {
            return normalise_objective(obj);
        }
    }
    DEFAULT_OBJECTIVE
}

fn parse_priority(raw: &str) -> Priority {
    match raw.trim().to_ascii_uppercase().as_str() {
        "P0" => Priority::P0,
        "P1" => Priority::P1,
        "P3" => Priority::P3,
        _ => Priority::P2,
    }
}

fn parse_objective_opt(raw: Option<&str>) -> Option<Objective> {
    raw.and_then(|s| serde_json::from_str::<Objective>(s).ok())
        .map(normalise_objective)
}

/// Execute one deterministic, zero-token scheduler tick.
pub fn run_tick_once(state: &RpcState) -> Result<TickOutcome, String> {
    run_tick_once_inner(state, false)
}

fn run_tick_once_inner(state: &RpcState, defer_landings: bool) -> Result<TickOutcome, String> {
    let tick_lock = state.runtime_tracker.scheduler_tick_lock();
    let _tick_guard = tick_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = now_ms();
    let timer = state.timings.begin("scheduler.tick");

    let admitted_sched = admit_scheduled(&state.db, now).map_err(|e| e.to_string())?;
    let admitted_blocked = admit_blocked(&state.db, now).map_err(|e| e.to_string())?;
    let admitted_recurring =
        crate::runtime::recurring::fire_due_recurring_tasks(state, now).unwrap_or(0);
    let admitted = admitted_sched + admitted_blocked + admitted_recurring;

    if defer_landings {
        let _ = crate::runtime::auto_land::spawn_queued_landings(
            state,
            &state.runtime_tracker,
            &state.check_cache,
            DEFAULT_CHECK_TIMEOUT_MS,
            now,
        );
    } else {
        let _ = crate::runtime::auto_land::retry_queued_landings(
            state,
            &state.runtime_tracker,
            &state.check_cache,
            DEFAULT_CHECK_TIMEOUT_MS,
            now,
        );
    }

    let _ = crate::runtime::subtask_brief::check_subtask_brief_alarms(state, now);

    let ready_ids: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from tasks where deleted_at is null and status = 'ready' order by seq asc",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(row.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .map_err(|e| e.to_string())?;

    let smart_route_enabled = crate::rpc::system::load_smart_route_enabled(&state.db);
    let smart_route_policy = crate::rpc::system::load_smart_route_policy(&state.db);
    let mut smart_route_controller_available: Option<bool> = None;
    let smart_route_used_this_hour = crate::runtime::controller::smart_route_consults_started_since(
        state,
        now - crate::runtime::controller::HOUR_MS,
    );

    let mut decomposed = 0usize;
    let mut task_candidates = Vec::new();
    let mut active_epochs_by_task: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut notes = Vec::new();
    let mut dispatched = 0usize;

    for tid in ready_ids {
        let Some(task) = state.db.get_task(&tid).map_err(|e| e.to_string())? else {
            continue;
        };

        let admitted_status = admit(&state.db, &task.id, now).map_err(|e| e.to_string())?;
        if admitted_status != TaskStatus::Ready {
            if let Ok(Some(updated)) = state.db.get_task(&task.id) {
                let task_json = crate::rpc::tasks::task_to_json(state, &updated);
                state.broadcast(&json!({ "type": "task.changed", "task": task_json }));
            }
            continue;
        }

        if task.kind == "plan" && task.project_id.is_none() {
            let question = crate::runtime::controller::decompose_question(state, &task);
            let queued = state
                .db
                .write(|tx| {
                    let status: Option<String> = tx
                        .query_row(
                            "select status from tasks where id = ? and deleted_at is null",
                            (&task.id,),
                            |r| r.get(0),
                        )
                        .ok();
                    if status.as_deref() != Some("ready") {
                        return Ok(false);
                    }
                    let mut stmt = tx.prepare(
                        "select 1 from consults where kind = 'decompose' and subject_id = ? and status = 'pending' limit 1",
                    )?;
                    let mut rows = stmt.query((&task.id,))?;
                    if rows.next()?.is_some() {
                        return Ok(false);
                    }
                    drop(rows);
                    drop(stmt);

                    let consult_id = format!("consult-{}", Uuid::new_v4().simple());
                    tx.execute(
                        "insert into consults (id, kind, subject_id, status, question, created_at)
                         values (?, 'decompose', ?, 'pending', ?, ?)",
                        (&consult_id, &task.id, &question, now),
                    )?;
                    Ok(true)
                })
                .map_err(|e| e.to_string())?;

            if queued {
                let updated = set_status(
                    &state.db,
                    &task.id,
                    TaskStatus::Assigned,
                    StatusExtra {
                        assignee: Some(Some("controller".to_string())),
                        hold_reason: Some(None),
                        hold_until: Some(None),
                        ..Default::default()
                    },
                    now,
                )
                .map_err(|e| e.to_string())?;
                decomposed += 1;
                notes.push(format!("queued decomposition for t{}", updated.seq));
                let task_json = crate::rpc::tasks::task_to_json(state, &updated);
                state.broadcast(&json!({
                    "type": "task.changed",
                    "task": task_json,
                }));
            }
            continue;
        }

        let mut constraints: Value =
            serde_json::from_str(&task.constraints_json).unwrap_or_else(|_| json!({}));
        constraints = upgrade_legacy_class(constraints, "modelClass", "modelTags");
        let requires: Vec<String> =
            serde_json::from_str(&task.requires_json).unwrap_or_default();

        // Smart Route pre-dispatch triage: runs once before first dispatch when no worker/model is pinned.
        let is_smart = constraints.get("modelPolicy").and_then(Value::as_str) == Some("smart");
        let has_manual_pin = constraints
            .get("workerId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
            || constraints
                .get("model")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
        let sr_status = constraints
            .get("smartRoute")
            .and_then(|v| v.get("status"))
            .and_then(Value::as_str);

        if is_smart && !has_manual_pin && !matches!(sr_status, Some("decided" | "fallback")) {
            let pending_sr: Option<(String, i64)> = state
                .db
                .read(|conn| {
                    let mut stmt = conn.prepare(
                        "select id, created_at from consults
                          where kind = 'smart_route' and subject_id = ? and status = 'pending'
                          order by created_at desc limit 1",
                    )?;
                    let mut rows = stmt.query((&task.id,))?;
                    if let Some(r) = rows.next()? {
                        Ok(Some((r.get(0)?, r.get(1)?)))
                    } else {
                        Ok(None)
                    }
                })
                .ok()
                .flatten();

            if let Some((_cid, created_at)) = pending_sr {
                let deadline = crate::runtime::controller::consult_deadline_for(
                    state,
                    "smart_route",
                    created_at,
                );
                let hold_reason = "Smart Route: choosing tier…".to_string();
                let changed = state
                    .db
                    .write(|tx| {
                        let rows = tx.execute(
                            "update tasks set hold_reason = ?, hold_until = ?, updated_at = ?
                              where id = ? and (hold_reason is not ? or hold_until is not ?)",
                            (&hold_reason, deadline, now, &task.id, &hold_reason, deadline),
                        )?;
                        Ok(rows > 0)
                    })
                    .unwrap_or(false);
                if changed {
                    if let Ok(Some(updated)) = state.db.get_task(&task.id) {
                        let task_json = crate::rpc::tasks::task_to_json(state, &updated);
                        state.broadcast(&json!({ "type": "task.changed", "task": task_json }));
                    }
                }
                notes.push(format!("t{} held: {hold_reason}", task.seq));
                continue;
            }

            let controller_ready = *smart_route_controller_available.get_or_insert_with(|| {
                crate::runtime::controller::choose_controller(state, Some("smart_route"), now)
                    .worker
                    .is_some()
            });
            let fallback_reason = if !smart_route_enabled {
                Some("Smart Route is disabled in settings")
            } else if !controller_ready {
                Some("no controller account is available")
            } else if smart_route_used_this_hour >= smart_route_policy.hourly_cap {
                Some("Smart Route hourly cap reached")
            } else {
                None
            };

            if let Some(reason) = fallback_reason {
                let _ = crate::runtime::controller::apply_immediate_smart_route_fallback(
                    state,
                    &task,
                    &smart_route_policy,
                    reason,
                    now,
                );
                if let Ok(Some(refreshed)) = state.db.get_task(&task.id) {
                    constraints = serde_json::from_str(&refreshed.constraints_json)
                        .unwrap_or_else(|_| json!({}));
                    constraints = upgrade_legacy_class(constraints, "modelClass", "modelTags");
                }
            } else {
                let ctx = crate::runtime::controller::collect_smart_route_context(
                    state,
                    &smart_route_policy,
                    now,
                );
                let (question, detail) = crate::runtime::controller::smart_route_question(
                    state,
                    &task,
                    &smart_route_policy,
                    &ctx,
                );
                if let Some(consult_id) = crate::runtime::controller::enqueue_consult(
                    state,
                    "smart_route",
                    Some(&task.id),
                    &question,
                    Some(&detail),
                    now,
                ) {
                    let deadline = crate::runtime::controller::consult_deadline_for(
                        state,
                        "smart_route",
                        now,
                    );
                    let mut map = constraints.as_object().cloned().unwrap_or_default();
                    map.insert(
                        "smartRoute".to_string(),
                        json!({
                            "status": "pending",
                            "why": "Waiting for judgment model to select an Auto tier…",
                            "basis": "controller",
                            "consultId": consult_id,
                        }),
                    );
                    let next_json = serde_json::to_string(&Value::Object(map))
                        .unwrap_or_else(|_| task.constraints_json.clone());
                    let hold_reason = "Smart Route: choosing tier…".to_string();
                    let _ = state.db.write(|tx| {
                        tx.execute(
                            "update tasks
                                set constraints_json = ?,
                                    hold_reason = ?,
                                    hold_until = ?,
                                    updated_at = ?
                              where id = ?",
                            (&next_json, &hold_reason, deadline, now, &task.id),
                        )?;
                        Ok(())
                    });
                    if let Ok(Some(updated)) = state.db.get_task(&task.id) {
                        let task_json = crate::rpc::tasks::task_to_json(state, &updated);
                        state.broadcast(&json!({ "type": "task.changed", "task": task_json }));
                    }
                    state.nudge_controller();
                    notes.push(format!("t{} held: {hold_reason}", task.seq));
                    continue;
                }
            }
        }

        let att_count = state
            .db
            .read(|conn| {
                let n: i64 = conn.query_row(
                    "select count(*) from attachments where task_id = ?",
                    (&task.id,),
                    |r| r.get(0),
                )?;
                Ok(n.max(0) as usize)
            })
            .unwrap_or(0);
        let fan_out = state
            .db
            .read(|conn| {
                let n: i64 = conn.query_row(
                    "select count(*) from task_deps where depends_on = ?",
                    (&task.id,),
                    |r| r.get(0),
                )?;
                Ok(n.max(0) as usize)
            })
            .unwrap_or(0);
        let cx = warmstart_scheduler::complexity::complexity_of(
            &warmstart_scheduler::complexity::ComplexityInput {
                title: &task.title,
                kind: &task.kind,
                est_tokens: task.est_tokens,
                needs_count: requires.len(),
                attachment_count: att_count,
                fan_out,
            },
        );

        let project_objective = task
            .project_id
            .as_deref()
            .and_then(|pid| state.db.get_project(pid).ok().flatten())
            .and_then(|p| serde_json::from_str::<Value>(&p.config_json).ok())
            .and_then(|cfg| cfg.get("objective").cloned())
            .and_then(|o| serde_json::from_value::<Objective>(o).ok())
            .map(normalise_objective);

        let active_epoch_id: Option<String> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select id from task_epochs
                      where task_id = ? and status = 'active'
                      order by epoch_num desc
                      limit 1",
                )?;
                let mut rows = stmt.query((&task.id,))?;
                Ok(rows.next()?.map(|r| r.get::<_, String>(0)).transpose()?)
            })
            .ok()
            .flatten();
        active_epochs_by_task.insert(task.id.clone(), active_epoch_id.clone());

        let sticky_reset_at = constraints.get("stickyResetAt").and_then(Value::as_i64);
        let sticky_worker_id = if task.kind == "conversation" {
            state
                .db
                .read(|conn| {
                    let mut stmt = conn.prepare(
                        "select s.worker_id
                           from runs r
                           join sessions s on s.id = r.session_id
                          where r.task_id = ?
                            and r.session_id is not null
                            and (? is null or r.epoch_id = ?)
                            and (? is null or r.started_at > ?)
                          order by r.started_at desc
                          limit 1",
                    )?;
                    let mut rows = stmt.query((
                        &task.id,
                        active_epoch_id.as_deref(),
                        active_epoch_id.as_deref(),
                        sticky_reset_at,
                        sticky_reset_at,
                    ))?;
                    Ok(rows.next()?.map(|r| r.get::<_, String>(0)).transpose()?)
                })
                .ok()
                .flatten()
        } else {
            None
        };

        task_candidates.push(TaskCandidate {
            id: task.id,
            seq: task.seq,
            project_id: task.project_id,
            priority: parse_priority(&task.priority),
            deadline: task.deadline,
            created_at: task.created_at,
            objective: parse_objective_opt(task.objective_json.as_deref()),
            project_objective,
            complexity_band: cx.band,
            quota_override_until: task.quota_override_until,
            is_landing: false,
            sticky_worker_id,
            pinned_worker_id: constraints
                .get("workerId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            allowed_worker_ids: serde_json::from_value(constraints["workerIds"].clone())
                .unwrap_or_default(),
            pinned_adapter_id: constraints
                .get("adapterId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            pinned_model: constraints
                .get("model")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            pinned_effort: constraints
                .get("effort")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            models_by_worker: serde_json::from_value(constraints["modelsByWorker"].clone())
                .unwrap_or_default(),
            efforts_by_worker: serde_json::from_value(constraints["effortsByWorker"].clone())
                .unwrap_or_default(),
            model_tags: clean_tags_json(&constraints["modelTags"]),
            inherit_model: constraints["modelPolicy"] == "inherit",
            needs: requires,
        });
    }

    let worker_ids: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from workers where retired_at is null order by sort_order asc, created_at asc",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(row.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .map_err(|e| e.to_string())?;

    let tiers = state
        .db
        .get_setting::<Value>("autoModelTiers")
        .map_err(|e| e.to_string())?
        .filter(|(v, _)| v.is_array())
        .map(|(v, _)| read_auto_model_tiers(&v));
    // Eligibility and dispatch must see the same executable, including a fixture override.
    let opts = state
        .dispatch_override
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_default();
    let default_objective = load_default_objective(&state.db);
    let spend_credits_past_limit = state
        .db
        .get_setting::<bool>("spendCreditsPastLimit")
        .ok()
        .flatten()
        .map(|(v, _)| v)
        .unwrap_or(false);

    // Hoist fleet-wide historical analytics once per tick (zero LLM calls).
    let completed_workers: HashSet<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select distinct worker_id from runs where outcome = 'completed'",
            )?;
            let mut rows = stmt.query(())?;
            let mut set = HashSet::new();
            while let Some(r) = rows.next()? {
                set.insert(r.get::<_, String>(0)?);
            }
            Ok(set)
        })
        .unwrap_or_default();
    let pace_factors = crate::rpc::analytics_ext::compute_pace_factors(state, now);
    let benchmarks = crate::rpc::analytics_ext::load_benchmarks(state);
    let quality_keys = crate::rpc::analytics_ext::load_quality_key_aggs(state).unwrap_or_default();
    let hist_median_tokens: i64 = cached_hist_median_tokens(state, now);
    let est_input_tokens = ((hist_median_tokens as f64) * 0.75).round().max(1.0) as u64;
    let est_output_tokens = (hist_median_tokens.max(1) as u64).saturating_sub(est_input_tokens);
    let rate_limit_cutoff = now.saturating_sub(24 * 60 * 60 * 1_000);

    // Collect (worker_idx, slot_idx) prepaid raw records so we normalize across the whole field.
    let mut prepaid_records: Vec<(usize, usize, PrepaidRawRecord)> = Vec::new();
    let mut worker_candidates = Vec::with_capacity(worker_ids.len());
    for wid in worker_ids {
        let Some(w) = state.db.get_worker(&wid).map_err(|e| e.to_string())? else {
            continue;
        };
        let mut account = build_dispatch_eligibility(&w, &state.adapters);
        if let Some(binary) = &opts.binary_override {
            account.adapter.installed = binary.is_file();
        }
        let live_sessions = state.sessions.sessions_for_worker(&w.id);
        let slots_in_use = live_sessions.len();
        let quota = state
            .db
            .latest_quota_snapshot(&w.id)
            .ok()
            .flatten()
            .map(|snap| stamp_quota_freshness(snap, false, now));

        let credits: Option<CreditStatus> = w
            .credits_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<CreditStatus>(raw).ok());

        let info = state.adapters.get(&w.adapter_id).ok().map(|a| a.info());
        let custom_orchestrator = info
            .as_ref()
            .is_some_and(|i| i.capabilities.custom_orchestrator.value);
        let worker_presets: Vec<OrchestratorPreset> = if custom_orchestrator {
            w.orchestrator_presets_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .map(|v| read_orchestrator_presets(&v))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let cm = info
            .as_ref()
            .and_then(|i| state.cost_models.get(&i.policy.cost_model_id));
        let (mut models, model_routes, inherited_model) = worker_models(
            &w,
            cm,
            tiers.as_deref(),
            custom_orchestrator,
            account.adapter.selectable_effort,
            quota.as_ref().map(|q| &q.snapshot),
        );

        let ever_worked = completed_workers.contains(&w.id);

        // Load recent live vendor rate-limit samples for this worker.
        let rate_limits: Vec<LiveRateLimit> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select window_id, status, resets_at, sampled_at
                       from rate_limit_samples
                      where worker_id = ? and sampled_at >= ?
                      order by sampled_at desc, id desc
                      limit 20",
                )?;
                let mut rows = stmt.query((&w.id, rate_limit_cutoff))?;
                let mut out = Vec::new();
                while let Some(r) = rows.next()? {
                    out.push(LiveRateLimit {
                        window_id: r.get(0)?,
                        status: r.get(1)?,
                        resets_at: r.get(2)?,
                        sampled_at: r.get(3)?,
                    });
                }
                Ok(out)
            })
            .unwrap_or_default();
        let fresh_rate_limit: Option<LiveRateLimit> =
            select_session_rate_limit(&rate_limits, now)
                .and_then(|c| {
                    if c.age_ms < QUOTA_STALE_AFTER_MS {
                        let target_sampled_at = now.saturating_sub(c.age_ms);
                        rate_limits
                            .iter()
                            .find(|r| r.window_id == c.window_id && (r.sampled_at - target_sampled_at).abs() <= 1)
                            .cloned()
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    rate_limits
                        .iter()
                        .find(|r| now.saturating_sub(r.sampled_at) < QUOTA_STALE_AFTER_MS)
                        .cloned()
                });

        // Evaluate compaction reserve across live work sessions on this worker.
        let reserve_sessions: Vec<ReserveSession> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select adapter_id, coalesce(context_tokens, 0), model
                       from sessions
                      where worker_id = ?
                        and purpose = 'work'
                        and closed_at is null
                        and state not in ('closed', 'exited', 'failed')",
                )?;
                let mut rows = stmt.query((&w.id,))?;
                let mut out = Vec::new();
                while let Some(r) = rows.next()? {
                    let model: Option<String> = r.get(2)?;
                    let pool = cm
                        .and_then(|c| model.as_deref().and_then(|m| c.model_spec(m)))
                        .and_then(|s| s.pool);
                    out.push(ReserveSession {
                        adapter_id: r.get(0)?,
                        context_tokens: r.get::<_, i64>(1)?.max(0) as u64,
                        model,
                        pool,
                    });
                }
                Ok(out)
            })
            .unwrap_or_default();
        let req_reserve = required_reserve(&reserve_sessions, |aid| {
            state
                .adapters
                .get(aid)
                .ok()
                .and_then(|a| state.cost_models.get(&a.info().policy.cost_model_id))
        });
        let calibration: Option<CalibrationSample> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select tokens_per_percent, samples from calibration
                      where worker_id = ? order by updated_at desc limit 1",
                )?;
                let mut rows = stmt.query((&w.id,))?;
                if let Some(r) = rows.next()? {
                    Ok(Some(CalibrationSample {
                        tokens_per_percent: r.get(0)?,
                        samples: r.get::<_, i64>(1)?.max(0) as u64,
                    }))
                } else {
                    Ok(None)
                }
            })
            .ok()
            .flatten();
        let fresh_session_pct = quota
            .as_ref()
            .filter(|q| !q.stale)
            .and_then(|q| {
                warmstart_cost::quota::session_window_for(&q.snapshot.windows, None)
                    .or_else(|| q.snapshot.windows.first())
                    .map(|win| (win.percent, q.snapshot.sampled_at))
            });
        let remaining_tok =
            remaining_tokens_from(fresh_session_pct, ever_worked, calibration, now);
        let reserve_verdict = evaluate_reserve(
            &w.id,
            req_reserve,
            &remaining_tok,
            quota.as_ref(),
            &reserve_sessions,
            fresh_rate_limit.as_ref(),
            now,
        )
        .verdict;

        // Per-task warm & resumable session maps for reuse scoring and slot exemption.
        let mut warm_sessions_by_task: BTreeMap<String, HeldSessionInfo> = BTreeMap::new();
        let mut resumable_sessions_by_task: BTreeMap<String, HeldSessionInfo> = BTreeMap::new();
        let supports_warm_stream = info
            .as_ref()
            .is_some_and(|i| i.capabilities.stream_prompts.value != StreamPrompts::Once);
        let supports_resume = info
            .as_ref()
            .is_some_and(|i| i.capabilities.resume_session.value);
        let cache_ttl_ms = cm.and_then(|c| c.cache_ttl_ms());
        for tc in &task_candidates {
            let tid = &tc.id;
            let active_epoch_id = active_epochs_by_task.get(tid).and_then(Option::as_deref);
            let pin_model = tc.models_by_worker.get(&w.id).or(tc.pinned_model.as_ref());
            let pin_effort = tc
                .efforts_by_worker
                .get(&w.id)
                .or(tc.pinned_effort.as_ref());
            if supports_warm_stream {
                if let Some(live_info) = state
                    .db
                    .read(|conn| {
                        let mut stmt = conn.prepare(
                            "select s.id, s.project_id, s.cache_expires_at,
                                    coalesce(s.context_tokens, 0), s.model, s.effort
                               from runs r
                               join sessions s on s.id = r.session_id
                              where r.task_id = ?
                                and s.worker_id = ?
                                and (? is null or r.epoch_id = ?)
                                and s.closed_at is null
                                and s.state not in ('closed', 'exited', 'failed')
                                and not exists (
                                    select 1 from runs r2
                                     where r2.session_id = s.id and r2.ended_at is null
                                )
                              order by r.started_at desc
                              limit 1",
                        )?;
                        let mut rows = stmt.query((tid, &w.id, active_epoch_id, active_epoch_id))?;
                        if let Some(r) = rows.next()? {
                            let model: Option<String> = r.get(4)?;
                            let effort: Option<String> = r.get(5)?;
                            if pin_model.is_some_and(|pin| model.as_deref() != Some(pin.as_str()))
                                || pin_effort
                                    .is_some_and(|eff| effort.as_deref() != Some(eff.as_str()))
                            {
                                return Ok(None);
                            }
                            let ctx_win = resolve_session_context_window(
                                cm,
                                &worker_presets,
                                model.as_deref(),
                            )
                            .unwrap_or(0);
                            Ok(Some(HeldSessionInfo {
                                project_id: r.get(1)?,
                                cache_expires_at: r.get(2)?,
                                cache_ttl_ms,
                                context_tokens: r.get::<_, i64>(3)?.max(0) as u64,
                                context_window: ctx_win,
                                live: true,
                            }))
                        } else {
                            Ok(None)
                        }
                    })
                    .ok()
                    .flatten()
                {
                    warm_sessions_by_task.insert(tid.clone(), live_info);
                    continue;
                }
            }
            if supports_resume {
                if let Some(res_info) = state
                    .db
                    .read(|conn| {
                        let mut stmt = conn.prepare(
                            "select s.project_id, s.cache_expires_at,
                                    coalesce(s.context_tokens, 0), s.model, s.effort
                               from runs r
                               join sessions s on s.id = r.session_id
                              where r.task_id = ?
                                and s.worker_id = ?
                                and (? is null or r.epoch_id = ?)
                                and s.vendor_session_id is not null
                                and s.vendor_session_id <> ''
                              order by r.started_at desc
                              limit 1",
                        )?;
                        let mut rows = stmt.query((tid, &w.id, active_epoch_id, active_epoch_id))?;
                        if let Some(r) = rows.next()? {
                            let model: Option<String> = r.get(3)?;
                            let effort: Option<String> = r.get(4)?;
                            if pin_model.is_some_and(|pin| model.as_deref() != Some(pin.as_str()))
                                || pin_effort
                                    .is_some_and(|eff| effort.as_deref() != Some(eff.as_str()))
                            {
                                return Ok(None);
                            }
                            let ctx_win = resolve_session_context_window(
                                cm,
                                &worker_presets,
                                model.as_deref(),
                            )
                            .unwrap_or(0);
                            Ok(Some(HeldSessionInfo {
                                project_id: r.get(0)?,
                                cache_expires_at: r.get(1)?,
                                cache_ttl_ms,
                                context_tokens: r.get::<_, i64>(2)?.max(0) as u64,
                                context_window: ctx_win,
                                live: false,
                            }))
                        } else {
                            Ok(None)
                        }
                    })
                    .ok()
                    .flatten()
                {
                    resumable_sessions_by_task.insert(tid.clone(), res_info);
                }
            }
        }

        // Populate pace, blended fitness, price estimates, and raw prepaid evidence per slot.
        let sub_type: Option<String> = w
            .identity_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|v| {
                v.get("subscriptionType")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            });
        let pricing_override: Option<(String, f64)> = w
            .pricing_override_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|v| {
                let monthly = v.get("monthlyUsd").and_then(Value::as_f64)?;
                let label = v
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("Custom")
                    .to_string();
                Some((label, monthly))
            });
        let fresh_quota_opt = quota
            .as_ref()
            .filter(|q| !q.stale && !q.snapshot.windows.is_empty());
        let stale_evidence = quota
            .as_ref()
            .is_some_and(|q| q.stale && !q.snapshot.windows.is_empty());
        let on_credits = spend_credits_past_limit
            && credits.as_ref().is_some_and(|c| {
                c.enabled && !warmstart_core::credits::credits_purse_empty(Some(c))
            });
        let w_idx = worker_candidates.len();
        for (s_idx, slot) in models.iter_mut().enumerate() {
            let pace = crate::rpc::analytics_ext::pace_for(
                &pace_factors,
                &w.adapter_id,
                slot.model.as_deref(),
            );
            slot.pace_factor = (pace.samples > 0).then_some(pace.factor);
            slot.pace_basis = pace.basis;

            let fit = crate::rpc::analytics_ext::fitness_for(
                &benchmarks,
                &quality_keys,
                &w.adapter_id,
                slot.model.as_deref(),
            );
            slot.blended_fitness = fit.value.map(|v| (v, fit.basis));

            if let Some(cm) = cm {
                if let Some(model_id) = slot.model.as_deref() {
                    if let PriceVerdict::Priced { value, .. } = cm.list_price_usd(
                        model_id,
                        RunUsage {
                            input_tokens: est_input_tokens,
                            output_tokens: est_output_tokens,
                            cache_read_tokens: 0,
                            cache_write_tokens: 0,
                        },
                    ) {
                        slot.estimated_usd = Some(value);
                    }
                    slot.estimated_priced_tokens = Some(hist_median_tokens as f64);
                }
            }

            let trusted_pool_windows: Vec<warmstart_protocol::QuotaWindow> =
                if let Some(fq) = fresh_quota_opt {
                    let pool_wins: Vec<warmstart_protocol::QuotaWindow> =
                        windows_for_pool(&fq.snapshot.windows, slot.pool.as_deref())
                            .into_iter()
                            .cloned()
                            .collect();
                    pool_verdict(&pool_wins, now).active
                } else {
                    Vec::new()
                };
            let blocking_window = quota
                .as_ref()
                .filter(|q| !q.snapshot.windows.is_empty())
                .is_some_and(|q| {
                    let pool_wins: Vec<warmstart_protocol::QuotaWindow> =
                        windows_for_pool(&q.snapshot.windows, slot.pool.as_deref())
                            .into_iter()
                            .cloned()
                            .collect();
                    pool_verdict(&pool_wins, now).blocking.is_some()
                });
            let rec = prepaid_evidence(&PrepaidEvidenceInput {
                cost_model: cm,
                subscription_type: sub_type.as_deref(),
                pricing_override: pricing_override
                    .as_ref()
                    .map(|(lbl, usd)| (lbl.as_str(), *usd)),
                pool: slot.pool.as_deref(),
                trusted_windows: &trusted_pool_windows,
                inferred_ids: &[],
                stale_evidence,
                pay_now_blocking: on_credits && blocking_window,
                now_ms: now,
            });
            prepaid_records.push((w_idx, s_idx, rec));
        }

        worker_candidates.push(WorkerCandidate {
            model_routes,
            inherited_model,
            account,
            adapter_id: w.adapter_id,
            max_concurrent: w.max_concurrent.max(1) as usize,
            slots_in_use,
            ever_worked,
            quota: quota.clone(),
            last_known_quota: quota,
            quota_pacing: warmstart_core::quotapace::QuotaPacingMode::parse_json(
                w.quota_pacing_json.as_deref(),
            ),
            rate_limits,
            fresh_rate_limit,
            reserve_verdict,
            credits,
            warm_session: None,
            resumable_session: None,
            warm_sessions_by_task,
            resumable_sessions_by_task,
            models,
        });
    }

    // Finalize prepaid expiry pressure across the entire candidate field.
    let raw_prepaid_slice: Vec<PrepaidRawRecord> =
        prepaid_records.iter().map(|(_, _, r)| r.clone()).collect();
    let finalized_prepaid = normalize_prepaid_field(&raw_prepaid_slice);
    for ((w_idx, s_idx, _), term) in prepaid_records.into_iter().zip(finalized_prepaid) {
        if let Some(slot) = worker_candidates
            .get_mut(w_idx)
            .and_then(|wc| wc.models.get_mut(s_idx))
        {
            slot.prepaid = term;
        }
    }

    let settings = SchedulerSettings {
        default_objective,
        spend_credits_past_limit,
        model_routing_active: worker_candidates
            .iter()
            .any(|wc| wc.model_routes.iter().any(|r| r.auto)),
    };

    let plan = plan_tick(&task_candidates, &worker_candidates, &settings, now);

    // Zero-token tick: record holds and routing decisions without spawning paid CLIs.
    for action in &plan.actions {
        match action {
            TickAction::Hold {
                task_id,
                task_seq,
                reason,
                hold_until,
                ..
            } => {
                let changed = state
                    .db
                    .write(|tx| {
                        let rows = tx.execute(
                            "update tasks set hold_reason = ?, hold_until = ?, updated_at = ?
                              where id = ? and (hold_reason is not ? or hold_until is not ?)",
                            (reason, hold_until, now, task_id, reason, hold_until),
                        )?;
                        Ok(rows > 0)
                    })
                    .unwrap_or(false);
                if changed {
                    if let Ok(Some(updated)) = state.db.get_task(task_id) {
                        let task_json = crate::rpc::tasks::task_to_json(state, &updated);
                        state.broadcast(&json!({ "type": "task.changed", "task": task_json }));
                    }
                }
                notes.push(format!("t{task_seq} held: {reason}"));
            }
            TickAction::Dispatch {
                task_id,
                task_seq,
                choice,
            } => {
                let Some(worker_id) = choice.worker_id.as_deref() else {
                    notes.push(format!("t{task_seq} held: scheduler chose no worker id"));
                    continue;
                };
                match crate::runtime::prompt_dispatch::dispatch_planned_task(
                    state,
                    &state.runtime_tracker,
                    task_id,
                    worker_id,
                    choice.model.as_deref(),
                    choice.effort.as_deref(),
                    opts.clone(),
                ) {
                    Ok(outcome) => {
                        let decision_id = format!("rd-{}", Uuid::new_v4().simple());
                        let basis = choice
                            .routed_by
                            .map(|b| format!("{b:?}").to_ascii_lowercase())
                            .unwrap_or_else(|| "score".to_string());
                        let effective_objective = task_candidates
                            .iter()
                            .find(|t| t.id == *task_id)
                            .map(|t| {
                                resolve_objective(
                                    t.project_objective,
                                    t.objective,
                                    default_objective,
                                )
                            })
                            .unwrap_or(default_objective);
                        let obj_json = serde_json::to_string(&effective_objective)
                            .unwrap_or_else(|_| "{}".into());
                        let weights_json = serde_json::to_string(
                            &weights(effective_objective).as_map(),
                        )
                        .unwrap_or_else(|_| "{}".into());
                        let formulas_json = serde_json::to_string(&weight_formulas_map())
                            .unwrap_or_else(|_| "{}".into());
                        let cands_json =
                            serde_json::to_string(&choice.scored).unwrap_or_else(|_| "[]".into());
                        let _ = state.db.write(|tx| {
                            tx.execute(
                                "insert into routing_decisions
                                    (id, task_id, task_seq, task_title, project_id, chosen_worker_id, chosen_label,
                                     objective_json, weights_json, formulas_json, candidates_json,
                                     epsilon, basis, warm, decided_at)
                                 select ?, id, seq, title, project_id, ?, ?, ?, ?, ?, ?, 0.1, ?, ?, ?
                                   from tasks where id = ?",
                                (
                                    &decision_id,
                                    &choice.worker_id,
                                    &choice.worker_label,
                                    &obj_json,
                                    &weights_json,
                                    &formulas_json,
                                    &cands_json,
                                    &basis,
                                    if choice.warm { 1i64 } else { 0i64 },
                                    now,
                                    task_id,
                                ),
                            )?;
                            tx.execute(
                                "update tasks set hold_reason = null, hold_until = null, updated_at = ? where id = ?",
                                (now, task_id),
                            )?;
                            Ok(())
                        });
                        if let Ok(Some(current)) = state.db.get_task(task_id) {
                            let mut map =
                                serde_json::from_str::<serde_json::Map<String, Value>>(
                                    &current.constraints_json,
                                )
                                .unwrap_or_default();
                            let mut constraints_dirty = false;
                            let mut smart_rationale: Option<String> = None;

                            if map.remove("stickyResetAt").is_some() {
                                constraints_dirty = true;
                            }
                            if map.get("modelPolicy").and_then(Value::as_str) == Some("smart") {
                                if let Some(sr) = map.get_mut("smartRoute").and_then(Value::as_object_mut) {
                                    let status_ready = matches!(
                                        sr.get("status").and_then(Value::as_str),
                                        Some("decided" | "fallback")
                                    );
                                    let missing_why = sr
                                        .get("dispatchWhy")
                                        .and_then(Value::as_str)
                                        .is_none_or(|s| s.trim().is_empty());
                                    if status_ready && missing_why {
                                        let rationale =
                                            warmstart_scheduler::scheduler::format_dispatch_rationale(
                                                choice,
                                            );
                                        if let Some(ref lbl) = choice.worker_label {
                                            sr.insert("workerLabel".to_string(), json!(lbl));
                                        }
                                        if let Some(ref m) = choice.model {
                                            sr.insert("model".to_string(), json!(m));
                                        }
                                        if let Some(ref eff) = choice.effort {
                                            sr.insert("effort".to_string(), json!(eff));
                                        }
                                        sr.insert("dispatchWhy".to_string(), json!(rationale));
                                        constraints_dirty = true;
                                        smart_rationale = Some(rationale);
                                    }
                                }
                            }
                            if constraints_dirty {
                                if let Ok(next_json) = serde_json::to_string(&Value::Object(map)) {
                                    let _ = state.db.write(|tx| {
                                        tx.execute(
                                            "update tasks set constraints_json = ?, updated_at = ? where id = ?",
                                            (&next_json, now, task_id),
                                        )?;
                                        Ok(())
                                    });
                                }
                            }
                            if let Some(ref rationale) = smart_rationale {
                                let _ = state.db.write(|tx| {
                                    let latest: Option<(i64, String)> = {
                                        let mut stmt = tx.prepare(
                                            "select id, text from task_messages
                                              where task_id = ? and event = 'smart_route.decided'
                                              order by ts desc, id desc
                                              limit 1",
                                        )?;
                                        let mut rows = stmt.query((task_id,))?;
                                        match rows.next()? {
                                            Some(r) => Some((r.get(0)?, r.get(1)?)),
                                            None => None,
                                        }
                                    };
                                    if let Some((msg_id, text)) = latest {
                                        if !text.contains(rationale) {
                                            let next_text = format!("{text}\n{rationale}");
                                            tx.execute(
                                                "update task_messages set text = ? where id = ?",
                                                (&next_text, msg_id),
                                            )?;
                                        }
                                    }
                                    Ok(())
                                });
                            }
                            if constraints_dirty || smart_rationale.is_some() {
                                if let Ok(Some(updated)) = state.db.get_task(task_id) {
                                    let task_json = crate::rpc::tasks::task_to_json(state, &updated);
                                    state.broadcast(&json!({ "type": "task.changed", "task": task_json }));
                                }
                            }
                        }
                        dispatched += 1;
                        notes.push(format!(
                            "t{task_seq} dispatched to {} (run {})",
                            choice.worker_label.as_deref().unwrap_or("worker"),
                            outcome.run_id
                        ));
                    }
                    Err(reason) => {
                        let hold_until = now + 30_000;
                        let changed = state
                            .db
                            .write(|tx| {
                                let rows = tx.execute(
                                    "update tasks set hold_reason = ?, hold_until = ?, updated_at = ?
                                      where id = ? and status = 'ready' and (hold_reason is not ? or hold_until is not ?)",
                                    (&reason, hold_until, now, task_id, &reason, hold_until),
                                )?;
                                Ok(rows > 0)
                            })
                            .unwrap_or(false);
                        if changed {
                            if let Ok(Some(updated)) = state.db.get_task(task_id) {
                                let task_json = crate::rpc::tasks::task_to_json(state, &updated);
                                state.broadcast(&json!({ "type": "task.changed", "task": task_json }));
                            }
                        }
                        notes.push(format!("t{task_seq} held: {reason}"));
                    }
                }
            }
        }
    }

    let note = if notes.is_empty() {
        if task_candidates.is_empty() {
            "nothing ready".to_string()
        } else {
            "tick complete".to_string()
        }
    } else {
        notes.join("; ")
    };

    timer.finish(false, None);
    Ok(TickOutcome {
        dispatched,
        held: plan.held_count,
        admitted,
        decomposed,
        note,
        plan,
    })
}

fn resolve_session_context_window(
    cm: Option<&CostModel>,
    presets: &[OrchestratorPreset],
    model: Option<&str>,
) -> Option<u64> {
    let (Some(cm), Some(m)) = (cm, model) else {
        return None;
    };
    if let Some(w) = cm
        .model_spec(m)
        .and_then(|s| s.context_window)
        .or_else(|| {
            cm.discovered_model_spec(m, Vec::new())
                .and_then(|s| s.context_window)
        })
    {
        return Some(w);
    }
    if is_orchestrator_preset_id(Some(m)) {
        let preset = presets.iter().find(|p| p.id == m)?;
        return [&preset.planner_model, &preset.executor_model]
            .into_iter()
            .filter_map(|role| {
                cm.model_spec(role)
                    .and_then(|s| s.context_window)
                    .or_else(|| {
                        cm.discovered_model_spec(role, Vec::new())
                            .and_then(|s| s.context_window)
                    })
            })
            .min();
    }
    None
}

/// Keep the catalog for explicit pins, separately from the pairs Auto may score.
fn worker_models(
    w: &Worker,
    cm: Option<&CostModel>,
    tiers: Option<&[AutoModelTier]>,
    custom_orchestrator: bool,
    selectable_effort: bool,
    quota: Option<&warmstart_protocol::QuotaSnapshot>,
) -> (Vec<CandidateModelSlot>, Vec<ModelRoute>, Option<String>) {
    let identity = w
        .identity_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or_default();
    let plan =
        serde_json::from_value::<warmstart_core::modelroutes::WorkerRouteIdentity>(identity.clone()).ok();
    let offered = |id: &str| {
        plan.as_ref()
            .and_then(|p| p.available_models.as_ref())
            .is_none_or(|ids| ids.is_empty() || ids.iter().any(|v| v == id))
    };
    let mut slots = Vec::new();
    let presets = w
        .orchestrator_presets_json
        .as_deref()
        .filter(|_| custom_orchestrator)
        .and_then(|raw| serde_json::from_str(raw).ok())
        .map(|v| read_orchestrator_presets(&v))
        .unwrap_or_default();

    if let Some(cm) = cm {
        let slot_for = |spec: warmstart_cost::ModelSpec| {
            let mut slot = model_slot(Some(spec.id.clone()));
            slot.offered = offered(&spec.id);
            slot.pool = spec.pool;
            if !is_orchestrator_model_id(Some(&spec.id)) {
                slot.supported_efforts = Some(spec.effort_levels);
            }
            slot.pace_basis = "no live usage pace".into();
            slot
        };
        slots.extend(
            cm.offered_model_ids()
                .into_iter()
                .filter_map(|id| cm.model_spec(id))
                .map(slot_for),
        );

        for item in identity["discoveredModels"].as_array().into_iter().flatten() {
            let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            let efforts = serde_json::from_value::<Vec<String>>(item["effortLevels"].clone()).ok();
            if let Some(slot) = slots.iter_mut().find(|s| s.model.as_deref() == Some(id)) {
                // Live capabilities can change before the bundled catalog is updated.
                if efforts.is_some() && !is_orchestrator_model_id(Some(id)) {
                    slot.supported_efforts = efforts;
                }
            } else if let Some(spec) = cm.discovered_model_spec(id, efforts.unwrap_or_default()) {
                slots.push(slot_for(spec));
            }
        }

        for p in &presets {
            let role = |id: &str, effort: Option<&String>| {
                slots.iter().find(|s| {
                    s.model.as_deref() == Some(id) && s.offered && effort.is_none_or(|e| s.supports_effort(e))
                })
            };
            let planner = role(&p.planner_model, p.planner_effort.as_ref());
            let executor = role(&p.executor_model, p.executor_effort.as_ref());
            let mut slot = model_slot(Some(p.id.clone()));
            slot.offered = planner.is_some() && executor.is_some();
            slot.pool = planner
                .and_then(|s| s.pool.clone())
                .or_else(|| executor.and_then(|s| s.pool.clone()));
            slot.pace_basis = "no live usage pace".into();
            slots.push(slot);
        }
    }

    let stored = match w
        .model_routes_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .map(|v| read_routes(&v))
        .filter(|rows| !rows.is_empty())
    {
        Some(rows) => rows,
        None => {
            let legacy_routable: Option<Vec<String>> = w
                .routable_models_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok());
            let legacy_efforts: Option<std::collections::BTreeMap<String, Option<String>>> = w
                .model_efforts_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok());
            let legacy_classes: Option<
                std::collections::BTreeMap<String, warmstart_core::modelclass::ModelClass>,
            > = w
                .model_classes_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok());
            routes_from_legacy(
                legacy_routable.as_deref(),
                legacy_efforts.as_ref(),
                legacy_classes.as_ref(),
            )
        }
    };
    let routes = if let Some(tiers) = tiers {
        // Settings can be newer than the worker table. Retain feature tags on the same pair.
        let known = slots.iter().filter_map(|s| s.model.clone()).collect();
        routes_from_auto_model_tiers(tiers, Some(&known), Some(&stored))
    } else {
        stored
    };
    let worker = ModelChoiceWorker {
        identity: plan.clone(),
        default_model: w.default_model.clone(),
        default_effort: w.default_effort.clone(),
        default_models: w
            .default_models_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok()),
        default_efforts: w
            .default_efforts_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok()),
        model_routes: Some(routes),
        orchestrator_presets: Some(presets),
        ..Default::default()
    };
    let inherited = resolve_model_choice(None, Some(&worker), selectable_effort, quota);
    let route_view = WorkerRouteView {
        label: Some(w.label.clone()),
        model_routes: worker.model_routes.clone(),
        default_model: worker.default_model.clone(),
        default_effort: worker.default_effort.clone(),
        default_models: worker.default_models.clone(),
        identity: worker.identity.clone(),
        orchestrator_presets: worker.orchestrator_presets.clone(),
    };
    if let Some(ref inh_model) = inherited.model {
        if !slots.iter().any(|s| s.model.as_deref() == Some(inh_model.as_str())) {
            let mut slot = model_slot(Some(inh_model.clone()));
            slot.offered = offered(inh_model);
            slots.push(slot);
        }
    }
    if slots.is_empty() || inherited.model.is_none() {
        slots.push(model_slot(inherited.model.clone()));
    }
    for slot in &mut slots {
        if slot.model.is_some()
            && selectable_effort
            && !is_orchestrator_model_id(slot.model.as_deref())
            && slot.supported_efforts.as_ref().is_none_or(|v| !v.is_empty())
        {
            let candidate_effort = if slot.model == inherited.model {
                inherited.effort.clone()
            } else {
                pool_default_effort(
                    worker.default_models.as_ref(),
                    worker.default_efforts.as_ref(),
                    None,
                    slot.model.as_deref(),
                )
                .or_else(|| route_effort_for(Some(&route_view), slot.model.as_deref()))
                .or_else(|| w.default_effort.clone())
            };
            slot.effort = candidate_effort.filter(|e| slot.supports_effort(e));
        }
    }
    (slots, worker.model_routes.unwrap_or_default(), inherited.model)
}

fn model_slot(model: Option<String>) -> CandidateModelSlot {
    let is_orch = is_orchestrator_model_id(model.as_deref());
    CandidateModelSlot {
        model,
        effort: None,
        pool: None,
        offered: true,
        priceable: true,
        supported_efforts: if is_orch { Some(Vec::new()) } else { None },
        estimated_usd: None,
        estimated_priced_tokens: None,
        blended_fitness: None,
        pace_factor: None,
        pace_basis: "no cost model loaded".to_string(),
        prepaid: PrepaidTermInput::default(),
    }
}

/// Handle to the background zero-token scheduler loop.
pub struct SchedulerLoop {
    handle: JoinHandle<()>,
}

impl SchedulerLoop {
    /// Start the periodic + `Notify`-wakeable scheduler loop.
    pub fn spawn(
        state: RpcState,
        interval_duration: Duration,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Self {
        let notify = state.scheduler_notify.clone();
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval_duration);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate first tick at startup so booting does not race tests.
            ticker.tick().await;
            let watchdog_state = Arc::new(std::sync::Mutex::new(
                crate::runtime::watchdogs::WatchdogState::default(),
            ));
            let quota_sweep_in_flight = Arc::new(AtomicBool::new(false));
            let mut ticks_since_shrink: u32 = 0;

            loop {
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = notify.notified() => {}
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                }
                if *shutdown_rx.borrow() {
                    break;
                }
                if !quota_sweep_in_flight.swap(true, Ordering::AcqRel) {
                    let sweep_state = state.clone();
                    let in_flight = Arc::clone(&quota_sweep_in_flight);
                    tokio::task::spawn_blocking(move || {
                        let _ = crate::runtime::quota_poller::sweep_once(
                            &sweep_state,
                            &sweep_state.quota_poller,
                            now_ms(),
                        );
                        in_flight.store(false, Ordering::Release);
                    });
                }
                ticks_since_shrink = ticks_since_shrink.saturating_add(1);
                let do_shrink = ticks_since_shrink >= 30;
                if do_shrink {
                    ticks_since_shrink = 0;
                }
                let tick_state = state.clone();
                let tick_watchdogs = Arc::clone(&watchdog_state);
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = crate::runtime::transcript_tailer::poll_all_live(
                        &tick_state,
                        &tick_state.transcript_tailer,
                        now_ms(),
                    );
                    if let Ok(mut ws) = tick_watchdogs.lock() {
                        let _ = crate::runtime::watchdogs::run_watchdogs_once(
                            &tick_state,
                            &tick_state.runtime_tracker,
                            &mut ws,
                            now_ms(),
                        );
                    }
                    if let Err(err) = run_tick_once_inner(&tick_state, true) {
                        tracing::warn!("scheduler tick failed: {err}");
                    }
                    let _ = crate::runtime::review_runner::drain_pending_reviews_once(
                        &tick_state,
                        now_ms(),
                    );
                    if do_shrink {
                        tick_state.db.shrink_memory();
                    }
                })
                .await;
            }
        });
        Self { handle }
    }

    /// Wait for the scheduler loop to exit after shutdown has been signaled.
    pub async fn stop(self) {
        let _ = self.handle.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use warmstart_scheduler::eligibility::{check_eligibility, EligibilityPurpose};

    fn sample_worker(adapter_id: &str, enabled: bool, identity_json: Option<&str>) -> Worker {
        Worker {
            id: "w-test".to_string(),
            adapter_id: adapter_id.to_string(),
            label: "fresh seat".to_string(),
            isolation_root: "/tmp/iso".to_string(),
            created_at: 0,
            enabled,
            human_occupied: false,
            max_concurrent: 1,
            identity_json: identity_json.map(ToOwned::to_owned),
            policy_json: "{}".to_string(),
            retired_at: None,
            role: "both".to_string(),
            health_json: None,
            default_model: None,
            default_effort: None,
            default_models_json: None,
            default_efforts_json: None,
            sort_order: 0,
            grading_model: None,
            grading_enabled: true,
            routable_models_json: None,
            credits_json: None,
            credits_intent_json: None,
            grading_effort: None,
            summarising_model: None,
            unattended_authority: None,
            model_classes_json: None,
            model_efforts_json: None,
            model_routes_json: None,
            judgment_model: None,
            judgment_effort: None,
            summarising_effort: None,
            outage_json: None,
            pricing_override_json: None,
            orchestrator_presets_json: None,
            quota_pacing_json: None,
        }
    }

    #[test]
    fn live_model_and_effort_lists_constrain_the_bundled_catalog() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels");
        let catalog = warmstart_cost::CostModelCatalog::load_from_dir(&dir).unwrap();
        let cm = catalog.get("google.antigravity.2026-08").unwrap();
        let identity = json!({
            "availableModels": ["gemini-4-hydrogen"],
            "discoveredModels": [{"id":"gemini-4-hydrogen", "effortLevels":["high"]}]
        });
        let mut worker = sample_worker("antigravity-cli", true, Some(&identity.to_string()));
        worker.default_model = Some("gemini-4-argon".into());
        worker.default_effort = Some("medium".into());
        worker.model_routes_json = Some(json!([
            {"model":"gemini-4-hydrogen", "auto":true, "tags":["Med"], "effort":"high"}
        ]).to_string());
        let (slots, routes, inherited) = worker_models(&worker, Some(cm), None, true, true, None);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].effort.as_deref(), Some("high"));
        assert_eq!(inherited, None);
        let slot = |id| slots.iter().find(|s| s.model.as_deref() == id).unwrap();
        assert!(!slot(Some("gemini-4-argon")).offered);
        assert!(!slot(Some("gemini-4-hydrogen")).supports_effort("medium"));
        assert!(slot(Some("gemini-4-hydrogen")).supports_effort("high"));
        assert_eq!(slot(Some("gemini-4-hydrogen")).effort.as_deref(), Some("high"));
        assert_eq!(slot(None).effort, None);
    }

    #[test]
    fn worker_models_sanitizes_default_effort_folds_legacy_routes_and_keeps_custom_default() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels");
        let catalog = warmstart_cost::CostModelCatalog::load_from_dir(&dir).unwrap();
        let cm = catalog.get("google.antigravity.2026-08").unwrap();
        let identity = json!({
            "availableModels": ["gemini-4-hydrogen", "custom-local-default"],
            "discoveredModels": [
                {"id": "gemini-4-hydrogen", "effortLevels": ["high"]}
            ]
        });
        let mut worker = sample_worker("antigravity-cli", true, Some(&identity.to_string()));
        worker.default_model = Some("custom-local-default".into());
        worker.default_effort = Some("medium".into());
        worker.routable_models_json = Some(json!(["gemini-4-hydrogen"]).to_string());
        worker.model_efforts_json =
            Some(json!({"gemini-4-hydrogen": "high"}).to_string());
        worker.model_classes_json =
            Some(json!({"gemini-4-hydrogen": "low"}).to_string());

        let (slots, routes, inherited) = worker_models(&worker, Some(cm), None, true, true, None);
        assert_eq!(inherited.as_deref(), Some("custom-local-default"));
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].model, "gemini-4-hydrogen");
        assert!(routes[0].auto);
        assert_eq!(routes[0].effort.as_deref(), Some("high"));
        assert_eq!(routes[0].tags, vec!["Low"]);
        let custom = slots
            .iter()
            .find(|s| s.model.as_deref() == Some("custom-local-default"))
            .expect("custom default model slot preserved");
        assert!(custom.offered);
        let hydrogen = slots
            .iter()
            .find(|s| s.model.as_deref() == Some("gemini-4-hydrogen"))
            .unwrap();
        assert_eq!(hydrogen.effort.as_deref(), Some("high"));

        // Without any route effort, an incompatible worker.default_effort must drop to None.
        worker.routable_models_json = None;
        worker.model_efforts_json = None;
        worker.model_classes_json = None;
        let (slots_no_routes, _, _) = worker_models(&worker, Some(cm), None, true, true, None);
        let h2 = slots_no_routes
            .iter()
            .find(|s| s.model.as_deref() == Some("gemini-4-hydrogen"))
            .unwrap();
        assert_eq!(h2.effort, None);
    }

    #[test]
    fn dispatch_eligibility_gates_disabled_and_uninstalled() {
        let adapters = AdapterRegistry::builtin();

        let disabled = sample_worker("claude-code", false, None);
        let acc = build_dispatch_eligibility(&disabled, &adapters);
        let why = check_eligibility(&acc, EligibilityPurpose::Work)
            .expect("disabled refused")
            .why;
        assert!(why.contains("disabled"), "got: {why}");

        let unknown = sample_worker("no-such-cli", true, None);
        let acc = build_dispatch_eligibility(&unknown, &adapters);
        let why = check_eligibility(&acc, EligibilityPurpose::Judgment)
            .expect("uninstalled refused")
            .why;
        assert!(why.contains("not installed"), "got: {why}");
    }

    #[test]
    fn dispatch_eligibility_checks_signed_in_for_isolatable_adapters() {
        let adapters = AdapterRegistry::builtin();
        let claude_installed = adapters
            .get("claude-code")
            .ok()
            .is_some_and(|a| a.resolve_command().is_some());

        let unprobed = sample_worker("claude-code", true, None);
        let acc = build_dispatch_eligibility(&unprobed, &adapters);
        let why = check_eligibility(&acc, EligibilityPurpose::Work)
            .expect("unprobed isolated seat refused")
            .why;
        if claude_installed {
            assert!(why.contains("not signed in"), "got: {why}");
        } else {
            assert!(why.contains("not installed"), "got: {why}");
        }

        let signed_out = sample_worker("claude-code", true, Some(r#"{"signedIn":false}"#));
        let acc = build_dispatch_eligibility(&signed_out, &adapters);
        let why = check_eligibility(&acc, EligibilityPurpose::Judgment)
            .expect("signedIn:false refused")
            .why;
        if claude_installed {
            assert!(why.contains("not signed in"), "got: {why}");
        } else {
            assert!(why.contains("not installed"), "got: {why}");
        }

        let signed_in = sample_worker("claude-code", true, Some(r#"{"loggedIn":true}"#));
        let acc = build_dispatch_eligibility(&signed_in, &adapters);
        let ref_work = check_eligibility(&acc, EligibilityPurpose::Work);
        if claude_installed {
            assert!(ref_work.is_none(), "unexpected refusal: {ref_work:?}");
        } else {
            assert!(ref_work.unwrap().why.contains("not installed"));
        }
    }

    #[test]
    fn dispatch_eligibility_allows_unknown_identity_on_keyring_adapter() {
        let adapters = AdapterRegistry::builtin();
        let agy = sample_worker("antigravity-cli", true, None);
        let acc = build_dispatch_eligibility(&agy, &adapters);
        if let Some(refusal) = check_eligibility(&acc, EligibilityPurpose::Work) {
            assert!(
                !refusal.why.contains("not signed in"),
                "keyring adapter should not be refused as not signed in: {}",
                refusal.why
            );
        }
    }

    #[test]
    fn account_eligibility_honors_fallback_command_paths() {
        use warmstart_adapters::capabilities::{AdapterCapabilities, Verification};
        use warmstart_adapters::registry::Adapter;
        use warmstart_adapters::spawn::{InlineImage, PlanContext, SpawnPlan, SpawnRequest};
        use warmstart_adapters::spec::{AdapterInfo, AdapterLogin, AdapterPolicy};
        use warmstart_adapters::stream::{DecodeOptions, StreamDecoder};
        use warmstart_adapters::AdapterError;

        struct FallbackTestAdapter {
            info: AdapterInfo,
            fallbacks: Vec<std::path::PathBuf>,
        }

        impl Adapter for FallbackTestAdapter {
            fn info(&self) -> &AdapterInfo {
                &self.info
            }
            fn build_plan(
                &self,
                _req: &SpawnRequest,
                _ctx: &PlanContext,
            ) -> Result<SpawnPlan, AdapterError> {
                unreachable!()
            }
            fn stream_decoder(&self, _opts: DecodeOptions) -> Box<dyn StreamDecoder> {
                unreachable!()
            }
            fn encode_stream_prompt(&self, text: &str, _images: &[InlineImage]) -> String {
                text.into()
            }
            fn fallback_command_paths(&self) -> Vec<std::path::PathBuf> {
                self.fallbacks.clone()
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "warmstart-elig-fallback-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fallback = dir.join("fake-fallback-cli.exe");
        std::fs::write(&fallback, b"stub").unwrap();

        let info = AdapterInfo {
            id: "fallback-elig-test".into(),
            label: "Fallback Elig Test".into(),
            command: "warmstart-definitely-nonexistent-elig-bin-xyz".into(),
            isolation_env_var: None,
            capabilities: AdapterCapabilities::default(),
            policy: AdapterPolicy::default(),
            verification: Verification::default(),
            login: AdapterLogin::External {
                reason: "external".into(),
            },
            usage_refresh: None,
            trust_prompt_markers: Vec::new(),
            headless_markers: Vec::new(),
        };

        let mut adapters = AdapterRegistry::builtin();
        adapters
            .register(Arc::new(FallbackTestAdapter {
                info,
                fallbacks: vec![fallback.clone()],
            }))
            .unwrap();

        let worker = sample_worker("fallback-elig-test", true, None);
        let acc = build_account_eligibility(&worker, &adapters);
        assert!(acc.adapter.installed, "expected fallback path to satisfy installed check");
        let refusal = check_eligibility(&acc, EligibilityPurpose::Work);
        if let Some(r) = refusal {
            assert!(
                !r.why.contains("is not installed"),
                "unexpected not-installed refusal: {}",
                r.why
            );
        }

        let _ = std::fs::remove_file(&fallback);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
