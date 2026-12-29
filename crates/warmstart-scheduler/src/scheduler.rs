//! Zero-token deterministic scheduling, candidate selection, and tick dispatch planning.
//!
//! Ported from `src/daemon/tasks.ts` (`schedulingOrder`), `src/daemon/scoring.ts` (`chooseTarget`),
//! and `src/daemon/scheduler.ts` (`tick`). Zero LLM calls; reads adapter capabilities and policy
//! data only — never branches on an adapter or mode name.

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use warmstart_core::capacity::capacity_hold_reason;
use warmstart_core::credits::{credits_purse_empty, CreditStatus};
use warmstart_core::modelroutes::ModelRoute;
use warmstart_core::modeltags::{inferred_tags, matches_model_tags, tags_label};
use warmstart_core::quotapace::QuotaPacingMode;
use warmstart_core::routing::{RoutingBasis, RoutingCandidate};
use warmstart_cost::quota::{
    pool_verdict, select_active_refusal, windows_for_pool, DatedQuota, LiveRateLimit,
};
use warmstart_protocol::Objective;

use crate::eligibility::{check_eligibility, AccountEligibilityInput, EligibilityPurpose, UnattendedAuthority};
use crate::objective::{resolve_objective, weights};
use crate::reserve::ReserveVerdict;
use crate::scoring::{
    fitness_term, price_term, reuse_tie_break, score_candidate, ComplexityBand, HeldSessionInfo,
    PrepaidTermInput, PriceUnit, ScoreBreakdown, ScoreCandidateInput,
    MAX_CANDIDATE_MODELS_PER_WORKER, ROUTE_EPSILON,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Priority {
    P0 = 0,
    P1 = 1,
    P2 = 2,
    P3 = 3,
}

/// A ready task waiting to be dispatched on a tick.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCandidate {
    pub id: String,
    pub seq: i64,
    pub project_id: Option<String>,
    pub priority: Priority,
    pub deadline: Option<i64>,
    pub created_at: i64,
    pub objective: Option<Objective>,
    pub project_objective: Option<Objective>,
    pub complexity_band: ComplexityBand,
    pub quota_override_until: Option<i64>,
    pub is_landing: bool,
    pub sticky_worker_id: Option<String>,
    pub pinned_worker_id: Option<String>,
    pub allowed_worker_ids: Vec<String>,
    pub pinned_adapter_id: Option<String>,
    pub pinned_model: Option<String>,
    pub pinned_effort: Option<String>,
    #[serde(default)]
    pub models_by_worker: BTreeMap<String, String>,
    #[serde(default)]
    pub efforts_by_worker: BTreeMap<String, String>,
    #[serde(default)]
    pub model_tags: Vec<String>,
    #[serde(default)]
    pub inherit_model: bool,
    pub needs: Vec<String>,
}

/// One routable `(model, effort)` option offered by a worker account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateModelSlot {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub pool: Option<String>,
    pub offered: bool,
    pub priceable: bool,
    pub supported_efforts: Option<Vec<String>>,
    pub estimated_usd: Option<f64>,
    pub estimated_priced_tokens: Option<f64>,
    pub blended_fitness: Option<(f64, String)>,
    pub pace_factor: Option<f64>,
    pub pace_basis: String,
    pub prepaid: PrepaidTermInput,
}

impl CandidateModelSlot {
    pub fn supports_effort(&self, effort: &str) -> bool {
        self.supported_efforts
            .as_ref()
            .is_none_or(|levels| levels.iter().any(|e| e == effort))
    }
}

/// All scheduling inputs for one worker account (already loaded by the caller/store).
#[derive(Debug, Clone)]
pub struct WorkerCandidate {
    pub account: AccountEligibilityInput,
    pub adapter_id: String,
    pub max_concurrent: usize,
    pub slots_in_use: usize,
    pub ever_worked: bool,
    pub quota: Option<DatedQuota>,
    pub last_known_quota: Option<DatedQuota>,
    pub quota_pacing: QuotaPacingMode,
    pub rate_limits: Vec<LiveRateLimit>,
    pub fresh_rate_limit: Option<LiveRateLimit>,
    pub reserve_verdict: ReserveVerdict,
    pub credits: Option<CreditStatus>,
    /// Live idle session that can be reused for the current task (exempts 1 concurrency slot).
    pub warm_session: Option<HeldSessionInfo>,
    /// Closed-but-reopenable conversation for the current task.
    pub resumable_session: Option<HeldSessionInfo>,
    /// Per-task live idle sessions (used by tick planning across multiple tasks in one pass).
    pub warm_sessions_by_task: BTreeMap<String, HeldSessionInfo>,
    /// Per-task closed-but-reopenable conversations.
    pub resumable_sessions_by_task: BTreeMap<String, HeldSessionInfo>,
    /// Catalog metadata, including models that can only be explicitly pinned.
    pub models: Vec<CandidateModelSlot>,
    pub model_routes: Vec<ModelRoute>,
    /// Resolved against this account's quota. None means the CLI default.
    pub inherited_model: Option<String>,
}

impl WorkerCandidate {
    /// Live idle session usable for `task_id` (falls back to global `warm_session` for single-task callers).
    pub fn warm_session_for(&self, task_id: &str) -> Option<&HeldSessionInfo> {
        self.warm_sessions_by_task
            .get(task_id)
            .or(self.warm_session.as_ref())
    }

    /// Closed-but-reopenable session usable for `task_id` (falls back to `resumable_session`).
    pub fn resumable_session_for(&self, task_id: &str) -> Option<&HeldSessionInfo> {
        self.resumable_sessions_by_task
            .get(task_id)
            .or(self.resumable_session.as_ref())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchedulerSettings {
    pub default_objective: Objective,
    pub spend_credits_past_limit: bool,
    pub model_routing_active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerRefusalKind {
    Account,
    Capacity,
    Quota,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerRefusal {
    pub worker_id: String,
    pub kind: WorkerRefusalKind,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchChoice {
    pub worker_id: Option<String>,
    pub worker_label: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub warm: bool,
    pub score: f64,
    pub routed_by: Option<RoutingBasis>,
    pub reason: String,
    pub refusals: Vec<WorkerRefusal>,
    pub quota_unverified: bool,
    pub hold_until: Option<i64>,
    pub standing: bool,
    pub breakdown: Option<ScoreBreakdown>,
    pub scored: Vec<RoutingCandidate>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TickAction {
    Dispatch {
        task_id: String,
        task_seq: i64,
        choice: DispatchChoice,
    },
    Hold {
        task_id: String,
        task_seq: i64,
        reason: String,
        hold_until: Option<i64>,
        standing: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TickPlan {
    pub actions: Vec<TickAction>,
    pub dispatched_count: usize,
    pub held_count: usize,
}

/// Deterministic queue ordering: priority -> nearest deadline -> FIFO created_at -> seq.
pub fn scheduling_order(a: &TaskCandidate, b: &TaskCandidate) -> Ordering {
    a.priority
        .cmp(&b.priority)
        .then_with(|| {
            let ad = a.deadline.unwrap_or(i64::MAX);
            let bd = b.deadline.unwrap_or(i64::MAX);
            ad.cmp(&bd)
        })
        .then_with(|| a.created_at.cmp(&b.created_at))
        .then_with(|| a.seq.cmp(&b.seq))
}

fn spending_credits_on(credits: Option<&CreditStatus>, switch_on: bool) -> bool {
    if !switch_on {
        return false;
    }
    let Some(c) = credits else {
        return false;
    };
    c.enabled && !credits_purse_empty(Some(c))
}

fn why_credits_did_not_lift(label: &str, credits: Option<&CreditStatus>, switch_on: bool) -> String {
    if !switch_on || spending_credits_on(credits, true) {
        return String::new();
    }
    let lead = " — \"spend credits past the plan limit\" is on, but ";
    let Some(c) = credits else {
        return format!("{lead}nothing has read this account's credit status yet, so it does not lift this");
    };
    if credits_purse_empty(Some(c)) {
        let used = c.used.unwrap_or(0.0);
        let curr = c
            .currency
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| format!(" {s}"))
            .unwrap_or_default();
        return format!(
            "{lead}{label} has spent all {used}{curr} of its monthly credits, so it does not lift this"
        );
    }
    let why = c
        .disabled_reason
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| format!(" ({s})"))
        .unwrap_or_default();
    format!("{lead}{label} reports usage credits off{why}, so it does not lift this")
}

struct RawCandidate<'a> {
    worker: &'a WorkerCandidate,
    slot: CandidateModelSlot,
    held: Option<HeldSessionInfo>,
    trusted_windows: Vec<warmstart_protocol::QuotaWindow>,
    quota_unverified: bool,
}

struct Ranked<'a> {
    worker: &'a WorkerCandidate,
    slot: &'a CandidateModelSlot,
    warm: bool,
    quota_unverified: bool,
    breakdown: ScoreBreakdown,
}

/// Resolve the task's pairs before quota, scoring or the per-worker candidate cap.
fn routable_slots(task: &TaskCandidate, worker: &WorkerCandidate) -> Result<Vec<CandidateModelSlot>, String> {
    let label = &worker.account.label;
    let pin = task
        .models_by_worker
        .get(&worker.account.id)
        .or(task.pinned_model.as_ref());
    let asked = task
        .efforts_by_worker
        .get(&worker.account.id)
        .or(task.pinned_effort.as_ref());
    let tags = &task.model_tags;
    let selectable = worker.account.adapter.selectable_effort;
    let routes = &worker.model_routes;
    let mut out: Vec<CandidateModelSlot> = Vec::new();
    if pin.is_none() && !task.inherit_model && routes.iter().any(|r| r.auto) {
        for row in routes
            .iter()
            .filter(|r| r.auto && matches_model_tags(Some(&r.tags), Some(tags)))
        {
            let Some(slot) = worker
                .models
                .iter()
                .find(|s| s.model.as_ref() == Some(&row.model) && s.offered && s.priceable)
            else {
                continue;
            };
            // A stale task effort may only win on a tagged task if its own row matched.
            let effort = if tags.is_empty() {
                asked.or(row.effort.as_ref())
            } else {
                row.effort.as_ref()
            };
            if effort.is_some_and(|e| !selectable || !slot.supports_effort(e)) {
                continue;
            }
            if let Some(existing) = out.iter_mut().find(|s| s.model == slot.model) {
                if asked.is_some() && asked == effort {
                    existing.effort = effort.cloned();
                }
            } else if out.len() < MAX_CANDIDATE_MODELS_PER_WORKER {
                out.push(CandidateModelSlot {
                    effort: effort.cloned(),
                    ..slot.clone()
                });
            }
        }
    } else {
        let model = pin.or(worker.inherited_model.as_ref());
        let name = model.map_or("CLI default", String::as_str);
        let slot = worker
            .models
            .iter()
            .find(|s| s.model.as_ref() == model && s.priceable)
            .ok_or_else(|| {
                format!(
                    "{label} cannot run model '{name}': model cannot be priced for {}",
                    worker.account.adapter.label
                )
            })?;
        if !slot.offered {
            return Err(format!("{label} does not offer model '{name}'"));
        }
        // Only enforce tags when no model was explicitly pinned and the task is not `inherit`.
        let enforce_tags = pin.is_none() && !task.inherit_model && !tags.is_empty();
        let effort = if enforce_tags {
            // No Auto rows: test the inherited pair itself, including its effort.
            slot.effort
                .as_ref()
                .filter(|e| selectable && slot.supports_effort(e))
        } else if let Some(eff) = asked {
            if !selectable {
                return Err(format!(
                    "{label} takes no effort flag, so '{name}' cannot run at effort '{eff}'"
                ));
            }
            if !slot.supports_effort(eff) {
                return Err(format!("{label} cannot run '{name}' at effort '{eff}'"));
            }
            Some(eff)
        } else {
            // An unpinned effort inherits the slot default only when the adapter/model supports it.
            slot.effort
                .as_ref()
                .filter(|e| selectable && slot.supports_effort(e))
        };
        let matches = !enforce_tags
            || model.is_some_and(|m| {
                if routes.iter().any(|r| &r.model == m) {
                    routes.iter().any(|r| {
                        &r.model == m
                            && r.effort.as_ref() == effort
                            && matches_model_tags(Some(&r.tags), Some(tags))
                    })
                } else {
                    matches_model_tags(Some(&inferred_tags(Some(m))), Some(tags))
                }
            });
        if matches {
            out.push(CandidateModelSlot {
                effort: effort.cloned(),
                ..slot.clone()
            });
        }
    }
    if !out.is_empty() {
        Ok(out)
    } else if tags.is_empty() {
        Err(format!("{label} has no routable model"))
    } else {
        Err(format!(
            "{label}: no routable model/effort pair with {}",
            tags_label(tags)
        ))
    }
}

/// Zero-token target selection matching `chooseTarget` in `src/daemon/scoring.ts`.
///
/// Key invariants:
/// - Reads the SINGLE shared [`check_eligibility`] gate for `EligibilityPurpose::Work`.
/// - Never branches on adapter id or mode name (capabilities & policy only).
/// - `fitness` never excludes a candidate — it only scores preference.
/// - Spare quota buckets beat hot ones through `warmstart_core::quotapace::pool_pace`.
pub fn select_target(
    task: &TaskCandidate,
    workers: &[WorkerCandidate],
    settings: &SchedulerSettings,
    now_ms: i64,
) -> DispatchChoice {
    let mut reasons: Vec<String> = Vec::new();
    let mut refusals: Vec<WorkerRefusal> = Vec::new();
    let mut standing = true;
    let mut quota_hold_until: Option<i64> = None;
    let mut quota_unverified_any = false;

    let mut refuse = |worker: &WorkerCandidate, kind: WorkerRefusalKind, why: String, is_standing: bool| {
        reasons.push(why.clone());
        refusals.push(WorkerRefusal {
            worker_id: worker.account.id.clone(),
            kind,
            why,
        });
        if !is_standing {
            standing = false;
        }
    };

    let override_active = task.quota_override_until.is_some_and(|until| until > now_ms);
    let objective = resolve_objective(
        task.project_objective,
        task.objective,
        settings.default_objective,
    );
    let w = weights(objective);

    let mut raw_candidates: Vec<RawCandidate<'_>> = Vec::new();

    for worker in workers {
        if let Some(ref pinned_w) = task.pinned_worker_id {
            if pinned_w != &worker.account.id {
                continue;
            }
        } else if !task.allowed_worker_ids.is_empty()
            && !task.allowed_worker_ids.contains(&worker.account.id)
        {
            continue;
        }
        if let Some(ref pinned_ad) = task.pinned_adapter_id {
            if pinned_ad != &worker.adapter_id {
                continue;
            }
        }

        // Shared authoritative eligibility gate list (work and judgment share this exact function).
        if let Some(unfit) = check_eligibility(&worker.account, EligibilityPurpose::Work) {
            let is_pinned = task.pinned_worker_id.as_deref() == Some(worker.account.id.as_str());
            let is_suspect = worker
                .account
                .health
                .as_ref()
                .is_some_and(|h| h.state == crate::eligibility::WorkerHealthState::Suspect);
            let is_standing = unfit.standing || (is_pinned && is_suspect);
            refuse(worker, WorkerRefusalKind::Account, unfit.why, is_standing);
            continue;
        }

        // Capability check — never branches on adapter id.
        let missing: Vec<&str> = task
            .needs
            .iter()
            .filter(|n| !worker.account.adapter.has_capability(n))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            refuse(
                worker,
                WorkerRefusalKind::Account,
                format!("{} lacks {}", worker.account.label, missing.join(", ")),
                true,
            );
            continue;
        }

        // Per-worker containment policy (reads `headless_sandboxed`, never adapter id).
        if worker.account.unattended_authority == UnattendedAuthority::SandboxedOnly
            && !worker.account.adapter.headless_sandboxed
        {
            refuse(
                worker,
                WorkerRefusalKind::Account,
                format!(
                    "{} is set to sandboxed adapters only, and it runs unattended work with full user authority",
                    worker.account.label
                ),
                true,
            );
            continue;
        }

        // Capacity gate (warm session reuse starts no process and is exempt).
        let reuse = worker.warm_session_for(&task.id);
        let max_c = worker.max_concurrent.max(1);
        let effective_in_use = if reuse.is_some() {
            worker.slots_in_use.saturating_sub(1)
        } else {
            worker.slots_in_use
        };
        if reuse.is_none() && worker.slots_in_use >= max_c {
            refuse(
                worker,
                WorkerRefusalKind::Capacity,
                capacity_hold_reason(&worker.account.label, effective_in_use, max_c),
                false,
            );
            continue;
        }

        let filtered_slots = match routable_slots(task, worker) {
            Ok(slots) => slots,
            Err(reason) => {
                refuse(worker, WorkerRefusalKind::Account, reason, true);
                continue;
            }
        };

        let fresh_quota = worker
            .quota
            .as_ref()
            .filter(|q| !q.stale && !q.snapshot.windows.is_empty());
        let last_known = worker
            .quota
            .as_ref()
            .filter(|q| !q.snapshot.windows.is_empty())
            .or_else(|| {
                worker
                    .last_known_quota
                    .as_ref()
                    .filter(|q| !q.snapshot.windows.is_empty())
            });
        let names_model = filtered_slots.len() > 1;
        let on_credits = spending_credits_on(worker.credits.as_ref(), settings.spend_credits_past_limit);

        for slot in filtered_slots {
            let mut trusted_windows = Vec::new();
            let mut slot_unverified = false;

            if let Some(known) = last_known {
                let pool_wins: Vec<warmstart_protocol::QuotaWindow> =
                    windows_for_pool(&known.snapshot.windows, slot.pool.as_deref())
                        .into_iter()
                        .cloned()
                        .collect();
                let verdict = pool_verdict(&pool_wins, now_ms);
                if verdict.turned_over {
                    slot_unverified = true;
                    quota_unverified_any = true;
                }
                if fresh_quota.is_some() {
                    trusted_windows = verdict.active;
                } else {
                    slot_unverified = true;
                    quota_unverified_any = true;
                }

                if let Some(blocking) = verdict.blocking {
                    let model_suffix = if names_model {
                        format!(" ({})", slot.model.as_deref().unwrap_or("default"))
                    } else {
                        String::new()
                    };
                    let label = if blocking.window.label.is_empty() {
                        "5h"
                    } else {
                        blocking.window.label.as_str()
                    };
                    if on_credits {
                        // Authorized usage credits lift even 100% blocking windows.
                    } else if override_active && !blocking.exhausted {
                        // Human override lifts high-water gate below 100%.
                    } else {
                        let stale_note = if fresh_quota.is_none() {
                            let mins = ((known.age_ms as f64) / 60_000.0).round().max(1.0) as i64;
                            format!(" (read {mins}m ago; a window that has not reset cannot have refilled)")
                        } else {
                            String::new()
                        };
                        let spent_note = if blocking.exhausted && override_active {
                            ", which no override can buy a turn on"
                        } else {
                            ""
                        };
                        refuse(
                            worker,
                            WorkerRefusalKind::Quota,
                            format!(
                                "{}{model_suffix} at {}% of its {label} window{spent_note}{stale_note}{}",
                                worker.account.label,
                                blocking.window.percent.round() as i64,
                                why_credits_did_not_lift(
                                    &worker.account.label,
                                    worker.credits.as_ref(),
                                    settings.spend_credits_past_limit
                                )
                            ),
                            false,
                        );
                        if let Some(resets_at) = blocking.window.resets_at.filter(|&r| r > now_ms) {
                            quota_hold_until = Some(match quota_hold_until {
                                Some(prev) => prev.min(resets_at),
                                None => resets_at,
                            });
                        }
                        continue;
                    }
                }
            } else {
                slot_unverified = true;
                quota_unverified_any = true;
            }

            // Pool-scoped vendor quota refusal outranks missing/stale readings and overrides.
            if !on_credits {
                if let Some(vendor_refused) =
                    select_active_refusal(&worker.rate_limits, now_ms, slot.pool.as_deref())
                {
                    let cleared_by_newer = fresh_quota.is_some_and(|fq| {
                        let pool_wins: Vec<warmstart_protocol::QuotaWindow> =
                            windows_for_pool(&fq.snapshot.windows, slot.pool.as_deref())
                                .into_iter()
                                .cloned()
                                .collect();
                        let refused_sampled_at = now_ms - vendor_refused.age_ms;
                        fq.snapshot.sampled_at > refused_sampled_at
                            && pool_verdict(&pool_wins, now_ms).blocking.is_none()
                    });
                    if !cleared_by_newer {
                        let model_suffix = if names_model {
                            format!(" ({})", slot.model.as_deref().unwrap_or("default"))
                        } else {
                            String::new()
                        };
                        let pool_label = match slot.pool.as_deref() {
                            Some(p) if !p.is_empty() => format!("its {p} pool"),
                            _ => format!("its {} window", vendor_refused.window_id),
                        };
                        let spent_note = if override_active {
                            ", which no override can buy a turn on"
                        } else {
                            ""
                        };
                        refuse(
                            worker,
                            WorkerRefusalKind::Quota,
                            format!(
                                "{}{model_suffix}: the vendor refused a turn on {pool_label}{spent_note}",
                                worker.account.label
                            ),
                            false,
                        );
                        if let Some(resets_at) = vendor_refused.resets_at.filter(|&r| r > now_ms) {
                            quota_hold_until = Some(match quota_hold_until {
                                Some(prev) => prev.min(resets_at),
                                None => resets_at,
                            });
                        }
                        continue;
                    }
                }
            }

            let held = worker
                .warm_session_for(&task.id)
                .cloned()
                .or_else(|| worker.resumable_session_for(&task.id).cloned());
            raw_candidates.push(RawCandidate {
                worker,
                slot,
                held,
                trusted_windows,
                quota_unverified: slot_unverified,
            });
        }
    }

    if raw_candidates.is_empty() {
        let is_standing = reasons.is_empty() || standing;
        return DispatchChoice {
            worker_id: None,
            worker_label: None,
            model: None,
            effort: None,
            warm: false,
            score: 0.0,
            routed_by: None,
            reason: if reasons.is_empty() {
                "no eligible worker".to_string()
            } else {
                reasons.join("; ")
            },
            refusals,
            quota_unverified: quota_unverified_any,
            hold_until: quota_hold_until,
            standing: is_standing,
            breakdown: None,
            scored: Vec::new(),
        };
    }

    // Field-wide price normalization.
    let all_have_usd = raw_candidates
        .iter()
        .all(|c| c.slot.estimated_usd.is_some_and(|v| v > 0.0));
    let (price_unit, cheapest_cost) = if all_have_usd {
        let min_usd = raw_candidates
            .iter()
            .filter_map(|c| c.slot.estimated_usd)
            .fold(f64::INFINITY, f64::min);
        (PriceUnit::Usd, min_usd)
    } else if raw_candidates
        .iter()
        .all(|c| c.slot.estimated_priced_tokens.is_some_and(|v| v > 0.0))
    {
        let min_tok = raw_candidates
            .iter()
            .filter_map(|c| c.slot.estimated_priced_tokens)
            .fold(f64::INFINITY, f64::min);
        (PriceUnit::PricedTokens, min_tok)
    } else {
        (PriceUnit::None, 0.0)
    };

    let mut ranked: Vec<Ranked<'_>> = raw_candidates
        .iter()
        .map(|c| {
            let cost = match price_unit {
                PriceUnit::Usd => c.slot.estimated_usd.unwrap_or(0.0),
                PriceUnit::PricedTokens => c.slot.estimated_priced_tokens.unwrap_or(0.0),
                PriceUnit::None => 0.0,
            };
            let fit = fitness_term(
                settings.model_routing_active,
                task.complexity_band,
                c.slot
                    .blended_fitness
                    .as_ref()
                    .map(|(v, b)| (*v, b.as_str())),
            );
            let price = price_term(settings.model_routing_active, cost, cheapest_cost, price_unit);
            let input = ScoreCandidateInput {
                task_project_id: task.project_id.clone(),
                task_needs: task.needs.clone(),
                worker_capabilities: c.worker.account.adapter.capabilities.clone(),
                worker_identity: c.worker.account.identity.clone(),
                ever_worked: c.worker.ever_worked,
                held: c.held.clone(),
                trusted_windows: c.trusted_windows.clone(),
                quota_pacing: c.worker.quota_pacing,
                reserve_verdict: c.worker.reserve_verdict,
                fresh_rate_limit: c.worker.fresh_rate_limit.clone(),
                pace_factor: c.slot.pace_factor,
                pace_basis: c.slot.pace_basis.clone(),
                prepaid: c.slot.prepaid.clone(),
                fitness: fit,
                price,
            };
            let breakdown = score_candidate(&input, &w, now_ms);
            Ranked {
                worker: c.worker,
                slot: &c.slot,
                warm: c.held.is_some(),
                quota_unverified: c.quota_unverified,
                breakdown,
            }
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.breakdown
            .total
            .partial_cmp(&a.breakdown.total)
            .unwrap_or(Ordering::Equal)
    });

    // Pick winner: sticky -> pinned/single -> reuse tie-break -> highest score.
    let (chosen_idx, routed_by) = if let Some(ref sticky_id) = task.sticky_worker_id {
        if let Some(pos) = ranked.iter().position(|r| &r.worker.account.id == sticky_id) {
            (pos, RoutingBasis::Sticky)
        } else {
            pick_from_ranked(&ranked, task.pinned_model.is_some())
        }
    } else {
        pick_from_ranked(&ranked, task.pinned_model.is_some())
    };

    let winner = &ranked[chosen_idx];
    let scored: Vec<RoutingCandidate> = ranked
        .iter()
        .take(8)
        .map(|r| RoutingCandidate {
            worker_id: r.worker.account.id.clone(),
            label: r.worker.account.label.clone(),
            adapter_id: r.worker.adapter_id.clone(),
            model: r.slot.model.clone(),
            warm: r.warm,
            quota_unverified: r.quota_unverified,
            score: r.breakdown.total,
            chosen: r.worker.account.id == winner.worker.account.id
                && r.slot.model == winner.slot.model,
            terms: r.breakdown.terms.clone(),
        })
        .collect();

    let model_suffix = winner
        .slot
        .model
        .as_deref()
        .map(|m| format!(" / {m}"))
        .unwrap_or_default();
    let reason = match routed_by {
        RoutingBasis::Pinned => format!("pinned to {}{model_suffix}", winner.worker.account.label),
        RoutingBasis::Sticky => format!("kept the live conversation on {}", winner.worker.account.label),
        RoutingBasis::Reuse => {
            "score tie within ε; this candidate already held the conversation".to_string()
        }
        RoutingBasis::Score => format!(
            "highest score of {} candidate{}",
            ranked.len(),
            if ranked.len() == 1 { "" } else { "s" }
        ),
        RoutingBasis::Controller => "controller judgment".to_string(),
        RoutingBasis::Explore => "exploration overrode the top score to gather data".to_string(),
    };

    DispatchChoice {
        worker_id: Some(winner.worker.account.id.clone()),
        worker_label: Some(winner.worker.account.label.clone()),
        model: winner.slot.model.clone(),
        effort: winner.slot.effort.clone(),
        warm: winner.warm,
        score: winner.breakdown.total,
        routed_by: Some(routed_by),
        reason,
        refusals,
        quota_unverified: winner.quota_unverified,
        hold_until: None,
        standing: false,
        breakdown: Some(winner.breakdown.clone()),
        scored,
    }
}

fn pick_from_ranked(ranked: &[Ranked<'_>], model_pinned: bool) -> (usize, RoutingBasis) {
    let unique_workers: BTreeSet<&str> = ranked
        .iter()
        .map(|r| r.worker.account.id.as_str())
        .collect();
    if unique_workers.len() <= 1 {
        let basis = if model_pinned || ranked.len() <= 1 {
            RoutingBasis::Pinned
        } else {
            RoutingBasis::Score
        };
        return (0, basis);
    }

    let best_score = ranked[0].breakdown.total;
    let tied_warm: Vec<bool> = ranked
        .iter()
        .take_while(|r| (best_score - r.breakdown.total).abs() <= ROUTE_EPSILON)
        .map(|r| r.warm)
        .collect();
    if tied_warm.len() > 1 {
        if let Some(idx) = reuse_tie_break(&tied_warm) {
            return (idx, RoutingBasis::Reuse);
        }
    }

    (0, RoutingBasis::Score)
}

fn rationale_term_label(name: &str) -> &str {
    match name {
        "prepaid" => "prepaid expiry",
        "quotaPace" => "more spare quota",
        "quotaRisk" => "lower quota risk",
        "cacheWarmth" => "warm prompt cache",
        "contextHeld" => "held session",
        "contextRot" => "fresher context",
        "pace" => "faster turnaround",
        "fitness" => "higher fitness",
        "price" => "lower cost",
        "cold" => "reuses session",
        "unproven" => "proven account",
        "projectSwitch" => "same project",
        "capabilityFit" => "capability fit",
        other => other,
    }
}

fn truncate_rationale(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

/// Produce a concise 1-line rationale explaining why a dispatch choice won.
pub fn format_dispatch_rationale(choice: &DispatchChoice) -> String {
    let worker_name = choice
        .worker_label
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(choice.worker_id.as_deref())
        .unwrap_or("worker");
    let model_suffix = choice
        .model
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|m| format!(" / {m}"))
        .unwrap_or_default();
    let effort_suffix = choice
        .effort
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|e| format!("·{e}"))
        .unwrap_or_default();
    let target = format!("{worker_name}{model_suffix}{effort_suffix}");

    let winner_opt = choice
        .scored
        .iter()
        .find(|c| c.chosen)
        .or_else(|| choice.scored.first());
    let runner_up_opt = winner_opt.and_then(|w| {
        choice
            .scored
            .iter()
            .find(|c| c.worker_id != w.worker_id || c.model != w.model)
    });
    let runner_up_name = |w: &RoutingCandidate, r: &RoutingCandidate| -> String {
        if r.worker_id == w.worker_id {
            r.model
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&r.label)
                .to_string()
        } else {
            r.label.clone()
        }
    };

    match choice.routed_by {
        Some(RoutingBasis::Score) if choice.scored.len() >= 2 => {
            if let (Some(winner), Some(runner_up)) = (winner_opt, runner_up_opt) {
                let gap = winner.score - runner_up.score;
                let mut diffs: Vec<(&str, f64)> = winner
                    .terms
                    .iter()
                    .filter_map(|wt| {
                        let rt = runner_up.terms.iter().find(|t| t.name == wt.name)?;
                        let diff = wt.contribution - rt.contribution;
                        (diff >= 0.05).then_some((wt.name.as_str(), diff))
                    })
                    .collect();
                diffs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal));
                let reasons: Vec<String> = diffs
                    .into_iter()
                    .take(2)
                    .map(|(name, diff)| format!("{} (+{diff:.2})", rationale_term_label(name)))
                    .collect();
                let ru = runner_up_name(winner, runner_up);
                if reasons.is_empty() {
                    format!("Picked {target} (+{gap:.2} over {ru}).")
                } else {
                    format!("Picked {target} (+{gap:.2} over {ru}): {}.", reasons.join(", "))
                }
            } else {
                format!("Picked {target} (highest score).")
            }
        }
        Some(RoutingBasis::Reuse) => {
            if let (Some(winner), Some(runner_up)) = (winner_opt, runner_up_opt) {
                let ru = runner_up_name(winner, runner_up);
                format!("Picked {target} (score tie within 0.10 with {ru}; reused existing session).")
            } else {
                format!("Picked {target} (score tie within 0.10; reused existing session).")
            }
        }
        Some(RoutingBasis::Sticky) => {
            format!("Picked {target} (continued active conversation session).")
        }
        Some(RoutingBasis::Controller) => {
            format!("Picked {target} (controller judgment).")
        }
        Some(RoutingBasis::Explore) => {
            format!("Picked {target} (model exploration sample).")
        }
        _ if matches!(choice.routed_by, Some(RoutingBasis::Pinned)) || choice.scored.len() <= 1 => {
            if let Some(first_refusal) = choice.refusals.first() {
                format!(
                    "Picked {target} (only eligible candidate; {}).",
                    truncate_rationale(&first_refusal.why, 120)
                )
            } else {
                format!("Picked {target} (only eligible candidate in tier).")
            }
        }
        _ => format!("Picked {target} (highest score)."),
    }
}

/// Zero-token tick dispatch planner: sorts ready tasks deterministically, skips landing tasks,
/// and tracks concurrency consumption across dispatches within one tick.
pub fn plan_tick(
    ready_tasks: &[TaskCandidate],
    workers: &[WorkerCandidate],
    settings: &SchedulerSettings,
    now_ms: i64,
) -> TickPlan {
    let mut ordered: Vec<&TaskCandidate> = ready_tasks.iter().filter(|t| !t.is_landing).collect();
    ordered.sort_by(|a, b| scheduling_order(a, b));

    let mut slot_usage: BTreeMap<String, usize> = workers
        .iter()
        .map(|w| (w.account.id.clone(), w.slots_in_use))
        .collect();

    let mut actions = Vec::with_capacity(ordered.len());
    let mut dispatched_count = 0usize;
    let mut held_count = 0usize;

    for task in ordered {
        let snapshot: Vec<WorkerCandidate> = workers
            .iter()
            .map(|w| {
                let mut copy = w.clone();
                copy.slots_in_use = *slot_usage.get(&w.account.id).unwrap_or(&w.slots_in_use);
                copy
            })
            .collect();

        let choice = select_target(task, &snapshot, settings, now_ms);
        if let Some(ref wid) = choice.worker_id {
            if !choice.warm {
                *slot_usage.entry(wid.clone()).or_insert(0) += 1;
            }
            dispatched_count += 1;
            actions.push(TickAction::Dispatch {
                task_id: task.id.clone(),
                task_seq: task.seq,
                choice,
            });
        } else {
            held_count += 1;
            actions.push(TickAction::Hold {
                task_id: task.id.clone(),
                task_seq: task.seq,
                reason: choice.reason,
                hold_until: choice.hold_until,
                standing: choice.standing,
            });
        }
    }

    TickPlan {
        actions,
        dispatched_count,
        held_count,
    }
}
