//! Zero-token background scheduler loop and shared account-eligibility builder.
//!
//! Mirrors `src/daemon/scheduler.ts`:
//! - Every account eligibility gate flows through `warmstart_scheduler::eligibility::check_eligibility`.
//! - Never invokes an LLM or spends tokens inside the loop.
//! - Uses `tokio::time::interval` + `Arc<tokio::sync::Notify>` for wakeups and `watch::Receiver<bool>`
//!   for clean shutdown on `daemon.stop` / `daemon.shutdown`.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;
use warmstart_adapters::{AdapterRegistry, HeadlessAuthority, Transport};
use warmstart_core::credits::CreditStatus;
use warmstart_cost::stamp_quota_freshness;
use warmstart_db::{Db, Worker};
use warmstart_protocol::{Objective, TaskStatus};
use warmstart_scheduler::eligibility::{
    AccountEligibilityInput, AdapterEligibility, UnattendedAuthority, WorkerHealth,
    WorkerHealthState, WorkerIdentityCheck, WorkerRole,
};
use warmstart_scheduler::objective::{normalise_objective, DEFAULT_OBJECTIVE};
use warmstart_scheduler::reserve::ReserveVerdict;
use warmstart_scheduler::scheduler::{
    plan_tick, CandidateModelSlot, Priority, SchedulerSettings, TaskCandidate, TickAction, TickPlan,
    WorkerCandidate,
};
use warmstart_scheduler::scoring::{ComplexityBand, PrepaidTermInput};
use warmstart_workflow::lifecycle::{admit, admit_blocked, admit_scheduled, set_status, StatusExtra};

use crate::performance::now_ms;
use crate::rpc::RpcState;

/// Default interval between background zero-token scheduler ticks.
pub const DEFAULT_SCHEDULER_INTERVAL_MS: u64 = 10_000;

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
        _ => UnattendedAuthority::FullUser,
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

            let installed = warmstart_os::which(&info.command).is_some();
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
    let now = now_ms();
    let timer = state.timings.begin("scheduler.tick");

    let admitted_sched = admit_scheduled(&state.db, now).map_err(|e| e.to_string())?;
    let admitted_blocked = admit_blocked(&state.db, now).map_err(|e| e.to_string())?;
    let admitted = admitted_sched + admitted_blocked;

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

    let mut decomposed = 0usize;
    let mut task_candidates = Vec::new();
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
                    let question = format!("Decompose plan task t{}: {}", task.seq, task.title);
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

        let constraints: Value =
            serde_json::from_str(&task.constraints_json).unwrap_or_else(|_| json!({}));
        let requires: Vec<String> =
            serde_json::from_str(&task.requires_json).unwrap_or_default();
        let project_objective = task
            .project_id
            .as_deref()
            .and_then(|pid| state.db.get_project(pid).ok().flatten())
            .and_then(|p| serde_json::from_str::<Value>(&p.config_json).ok())
            .and_then(|cfg| cfg.get("objective").cloned())
            .and_then(|o| serde_json::from_value::<Objective>(o).ok())
            .map(normalise_objective);

        task_candidates.push(TaskCandidate {
            id: task.id,
            seq: task.seq,
            project_id: task.project_id,
            priority: parse_priority(&task.priority),
            deadline: task.deadline,
            created_at: task.created_at,
            objective: parse_objective_opt(task.objective_json.as_deref()),
            project_objective,
            complexity_band: ComplexityBand::Medium,
            quota_override_until: task.quota_override_until,
            is_landing: false,
            sticky_worker_id: None,
            pinned_worker_id: constraints
                .get("workerId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            allowed_worker_ids: Vec::new(),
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

    let mut worker_candidates = Vec::with_capacity(worker_ids.len());
    for wid in worker_ids {
        let Some(w) = state.db.get_worker(&wid).map_err(|e| e.to_string())? else {
            continue;
        };
        let account = build_dispatch_eligibility(&w, &state.adapters);
        let slots_in_use = state.sessions.sessions_for_worker(&w.id).len();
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

        let models = match state.adapters.get(&w.adapter_id) {
            Ok(ad) => {
                let info = ad.info();
                let cm_id = &info.policy.cost_model_id;
                match state.cost_models.get(cm_id) {
                    Some(cm) => {
                        let ident_json: Option<Value> = w
                            .identity_json
                            .as_deref()
                            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
                        let available_models: Option<Vec<String>> = ident_json
                            .as_ref()
                            .and_then(|v| v.get("availableModels"))
                            .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
                            .filter(|v| !v.is_empty());
                        let is_offered_to_worker = |mid: &str| -> bool {
                            available_models
                                .as_ref()
                                .is_none_or(|avail| avail.iter().any(|a| a == mid))
                        };

                        let mut slots: Vec<CandidateModelSlot> = cm
                            .offered_model_ids()
                            .into_iter()
                            .filter_map(|mid| {
                                let spec = cm.model_spec(mid)?;
                                let has_efforts = !spec.effort_levels.is_empty()
                                    && !warmstart_core::orchestrator::is_orchestrator_model_id(
                                        Some(mid),
                                    );
                                Some(CandidateModelSlot {
                                    model: Some(mid.to_string()),
                                    effort: if has_efforts {
                                        w.default_effort.clone()
                                    } else {
                                        None
                                    },
                                    pool: spec.pool.clone(),
                                    offered: is_offered_to_worker(mid),
                                    priceable: true,
                                    supported_efforts: Some(if has_efforts {
                                        spec.effort_levels
                                    } else {
                                        Vec::new()
                                    }),
                                    estimated_usd: None,
                                    estimated_priced_tokens: None,
                                    blended_fitness: None,
                                    pace_factor: None,
                                    pace_basis: "no live usage pace".to_string(),
                                    prepaid: PrepaidTermInput::default(),
                                })
                            })
                            .collect();

                        // Include CLI-discovered models from `worker.identity_json`.
                        if let Some(arr) = ident_json
                            .as_ref()
                            .and_then(|v| v.get("discoveredModels"))
                            .and_then(Value::as_array)
                        {
                            for item in arr {
                                let Some(mid) = item
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                else {
                                    continue;
                                };
                                if slots
                                    .iter()
                                    .any(|s| s.model.as_deref() == Some(mid))
                                {
                                    continue;
                                }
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
                                if let Some(spec) = cm.discovered_model_spec(mid, efforts) {
                                    let has_efforts = !spec.effort_levels.is_empty()
                                        && !warmstart_core::orchestrator::is_orchestrator_model_id(
                                            Some(&spec.id),
                                        );
                                    slots.push(CandidateModelSlot {
                                        model: Some(spec.id),
                                        effort: if has_efforts {
                                            w.default_effort.clone()
                                        } else {
                                            None
                                        },
                                        pool: spec.pool,
                                        offered: is_offered_to_worker(mid),
                                        priceable: true,
                                        supported_efforts: Some(if has_efforts {
                                            spec.effort_levels
                                        } else {
                                            Vec::new()
                                        }),
                                        estimated_usd: None,
                                        estimated_priced_tokens: None,
                                        blended_fitness: None,
                                        pace_factor: None,
                                        pace_basis: "no live usage pace".to_string(),
                                        prepaid: PrepaidTermInput::default(),
                                    });
                                }
                            }
                        }

                        // Include custom orchestrator presets from `worker.orchestrator_presets_json`.
                        if info.capabilities.custom_orchestrator.value {
                            if let Some(raw_presets) = w.orchestrator_presets_json.as_deref() {
                                if let Ok(v) = serde_json::from_str::<Value>(raw_presets) {
                                    for p in warmstart_core::orchestrator::read_orchestrator_presets(&v) {
                                        if slots
                                            .iter()
                                            .any(|s| s.model.as_deref() == Some(p.id.as_str()))
                                        {
                                            continue;
                                        }
                                        let planner_slot = slots
                                            .iter()
                                            .find(|s| s.model.as_deref() == Some(p.planner_model.as_str()));
                                        let exec_slot = slots
                                            .iter()
                                            .find(|s| s.model.as_deref() == Some(p.executor_model.as_str()));
                                        let offered = planner_slot.is_some_and(|s| s.offered)
                                            && exec_slot.is_some_and(|s| s.offered);
                                        let pool = planner_slot
                                            .and_then(|s| s.pool.clone())
                                            .or_else(|| exec_slot.and_then(|s| s.pool.clone()));
                                        slots.push(CandidateModelSlot {
                                            model: Some(p.id),
                                            effort: None,
                                            pool,
                                            offered,
                                            priceable: true,
                                            supported_efforts: Some(Vec::new()),
                                            estimated_usd: None,
                                            estimated_priced_tokens: None,
                                            blended_fitness: None,
                                            pace_factor: None,
                                            pace_basis: "no live usage pace".to_string(),
                                            prepaid: PrepaidTermInput::default(),
                                        });
                                    }
                                }
                            }
                        }

                        if slots.is_empty() {
                            vec![default_model_slot(w.default_model.clone(), w.default_effort.clone())]
                        } else {
                            slots
                        }
                    }
                    None => vec![default_model_slot(w.default_model.clone(), w.default_effort.clone())],
                }
            }
            Err(_) => vec![default_model_slot(w.default_model.clone(), w.default_effort.clone())],
        };

        worker_candidates.push(WorkerCandidate {
            account,
            adapter_id: w.adapter_id,
            max_concurrent: w.max_concurrent.max(1) as usize,
            slots_in_use,
            ever_worked: false,
            quota: quota.clone(),
            last_known_quota: quota,
            rate_limits: Vec::new(),
            fresh_rate_limit: None,
            reserve_verdict: ReserveVerdict::Unknown,
            credits,
            warm_session: None,
            resumable_session: None,
            models,
        });
    }

    let default_objective = load_default_objective(&state.db);
    let spend_credits_past_limit = state
        .db
        .get_setting::<bool>("spendCreditsPastLimit")
        .ok()
        .flatten()
        .map(|(v, _)| v)
        .unwrap_or(false);

    let settings = SchedulerSettings {
        default_objective,
        spend_credits_past_limit,
        model_routing_active: false,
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
                let opts = state
                    .dispatch_override
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .unwrap_or_default();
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
                    opts,
                ) {
                    Ok(outcome) => {
                        let decision_id = format!("rd-{}", Uuid::new_v4().simple());
                        let basis = choice
                            .routed_by
                            .map(|b| format!("{b:?}").to_ascii_lowercase())
                            .unwrap_or_else(|| "score".to_string());
                        let obj_json =
                            serde_json::to_string(&default_objective).unwrap_or_else(|_| "{}".into());
                        let cands_json =
                            serde_json::to_string(&choice.scored).unwrap_or_else(|_| "[]".into());
                        let _ = state.db.write(|tx| {
                            tx.execute(
                                "insert into routing_decisions
                                    (id, task_id, task_seq, task_title, chosen_worker_id, chosen_label,
                                     objective_json, weights_json, formulas_json, candidates_json,
                                     epsilon, basis, warm, decided_at)
                                 select ?, id, seq, title, ?, ?, ?, '{}', '{}', ?, 0.1, ?, ?, ?
                                   from tasks where id = ?",
                                (
                                    &decision_id,
                                    &choice.worker_id,
                                    &choice.worker_label,
                                    &obj_json,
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

fn default_model_slot(model: Option<String>, effort: Option<String>) -> CandidateModelSlot {
    let is_orch = warmstart_core::orchestrator::is_orchestrator_model_id(model.as_deref());
    CandidateModelSlot {
        model,
        effort: if is_orch { None } else { effort },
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
        }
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
            .is_some_and(|a| warmstart_os::which(&a.info().command).is_some());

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
}
