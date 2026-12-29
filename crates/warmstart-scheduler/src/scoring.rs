//! Transparent 12-term (+ fixed `unproven`) routing scorer matching `src/daemon/scoring.ts`.
//!
//! Every term publishes its `weight`, `weight_formula`, `value`, `basis`, `sign`, and
//! `contribution = sign * weight * value`, summing exactly to `total`.
//! - `unknown` is an explicit verdict and scores `0.0` (never `ok` or `0.5`).
//! - Quality `fitness` only adjusts preference — it NEVER excludes a candidate.
//! - Pace-aware spare-bucket routing reuses `warmstart_core::quotapace::pool_pace` (`t1611`).

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use warmstart_core::quotapace::{pool_pace_for, window_pace_for, QuotaPacingMode};
use warmstart_core::routing::{RoutingTerm, WeightName, WEIGHT_NAMES};
use warmstart_cost::quota::{is_session_rate_window, window_high_water, LiveRateLimit};
use warmstart_protocol::{Objective, QuotaWindow};

use crate::eligibility::WorkerIdentityCheck;
use crate::objective::{weights, Weights, DEFAULT_CACHE_TTL_MS};
use crate::reserve::ReserveVerdict;

/// Below this gap between top two scores, arithmetic cannot separate them.
pub const ROUTE_EPSILON: f64 = 0.1;

/// Below this share of a window, being partly spent is not yet a risk penalty.
pub const QUOTA_RISK_FLOOR: f64 = 50.0;

/// Cap for the raised `quotaRisk` soft floor on long windows with front-loaded pacing.
pub const QUOTA_RISK_FRONT_LOADED_FLOOR_CAP: f64 = 85.0;

/// Fixed penalty weight for unproven accounts (not derived from the objective vector).
pub const UNPROVEN_PENALTY: f64 = 0.35;

/// Cap candidate models scored per worker to bound fan-out.
pub const MAX_CANDIDATE_MODELS_PER_WORKER: usize = 8;

/// Basis printed for `fitness` and `price` while model-aware routing is inert.
pub const INERT_BASIS: &str =
    "model-aware routing is inert: no worker has a routable-model allowlist, so every candidate \
offers the single model it already uses and there is no model choice to score";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComplexityBand {
    Low,
    Medium,
    High,
}

impl ComplexityBand {
    pub fn required_fitness(self) -> f64 {
        match self {
            Self::Low => 0.35,
            Self::Medium => 0.55,
            Self::High => 0.75,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PriceUnit {
    Usd,
    PricedTokens,
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TermInput {
    pub value: f64,
    pub basis: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepaidTermInput {
    pub value: f64,
    pub basis: String,
    pub behind_schedule_window_ids: Vec<String>,
    pub skip_note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldSessionInfo {
    pub project_id: Option<String>,
    pub cache_expires_at: Option<i64>,
    pub cache_ttl_ms: Option<i64>,
    pub context_tokens: u64,
    pub context_window: u64,
    /// `true` for a live idle session; `false` for a closed-but-reopenable conversation.
    pub live: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScoreBreakdown {
    pub total: f64,
    pub terms: Vec<RoutingTerm>,
}

/// Complete inputs required to score one `(worker, model, effort)` candidate.
#[derive(Debug, Clone)]
pub struct ScoreCandidateInput {
    pub task_project_id: Option<String>,
    pub task_needs: Vec<String>,
    pub worker_capabilities: BTreeSet<String>,
    pub worker_identity: Option<WorkerIdentityCheck>,
    pub ever_worked: bool,
    pub held: Option<HeldSessionInfo>,
    pub trusted_windows: Vec<QuotaWindow>,
    pub quota_pacing: QuotaPacingMode,
    pub reserve_verdict: ReserveVerdict,
    pub fresh_rate_limit: Option<LiveRateLimit>,
    pub pace_factor: Option<f64>,
    pub pace_basis: String,
    pub prepaid: PrepaidTermInput,
    pub fitness: TermInput,
    pub price: TermInput,
}

/// Slope from `0` at `floor` (`50%`) to `1` at `high_water` (`92%` / `97%`).
pub fn window_risk(percent: f64, high_water: f64, floor: f64) -> f64 {
    if !percent.is_finite() || percent <= floor {
        return 0.0;
    }
    let base = if high_water <= floor {
        1.0
    } else {
        (percent - floor) / (high_water - floor)
    };
    base.min(1.0)
}

/// Binary evidence component of `quotaRisk`. `Unknown` scores `0.0` (never `0.5`).
pub fn quota_risk_of(
    reserve_verdict: ReserveVerdict,
    fresh_rate_limit: Option<&LiveRateLimit>,
) -> f64 {
    if reserve_verdict == ReserveVerdict::AtRisk
        || fresh_rate_limit.is_some_and(|r| r.status != "allowed")
    {
        1.0
    } else {
        0.0
    }
}

/// Convert a measured pace ratio (`duration / median`, < 1 is faster) into `[-1, +1]`.
pub fn pace_value(factor: Option<f64>) -> f64 {
    let Some(f) = factor else {
        return 0.0;
    };
    if !f.is_finite() || f <= 0.0 {
        return 0.0;
    }
    (-(f.ln()) / 4.0_f64.ln()).clamp(-1.0, 1.0)
}

/// Compute the sufficiency-bar `fitness` term. NEVER excludes a candidate.
pub fn fitness_term(
    model_routing_active: bool,
    band: ComplexityBand,
    blended_fitness: Option<(f64, &str)>,
) -> TermInput {
    if !model_routing_active {
        return TermInput {
            value: 0.0,
            basis: INERT_BASIS.to_string(),
        };
    }
    let Some((fit, fit_basis)) = blended_fitness else {
        return TermInput {
            value: 0.0,
            basis: "no public benchmark and no clean review covers this pair".to_string(),
        };
    };
    let required = band.required_fitness();
    let value = (1.0 - (required - fit).max(0.0) / 0.25).clamp(0.0, 1.0);
    TermInput {
        value,
        basis: format!(
            "{fit:.2} blended fitness (required {required:.2} for {} complexity); {fit_basis}",
            band.as_str()
        ),
    }
}

/// Compute relative price penalty (`0` = cheapest in field, `1` = 8x or more expensive).
pub fn price_term(
    model_routing_active: bool,
    this_cost: f64,
    cheapest_cost: f64,
    unit: PriceUnit,
) -> TermInput {
    if !model_routing_active {
        return TermInput {
            value: 0.0,
            basis: INERT_BASIS.to_string(),
        };
    }
    if unit == PriceUnit::None || cheapest_cost <= 0.0 || !this_cost.is_finite() {
        return TermInput {
            value: 0.0,
            basis: "unmeasurable (neither money nor priced tokens available)".to_string(),
        };
    }
    let ratio = (this_cost / cheapest_cost).max(1.0);
    let value = (ratio.ln() / 8.0_f64.ln()).clamp(0.0, 1.0);
    let basis = match unit {
        PriceUnit::Usd => {
            format!("${this_cost:.4} estimated (${cheapest_cost:.4} cheapest in field; 8× scale)")
        }
        PriceUnit::PricedTokens => format!(
            "{} priced tokens ({} cheapest in field; money unpriceable for at least one candidate)",
            this_cost.round() as i64,
            cheapest_cost.round() as i64
        ),
        PriceUnit::None => unreachable!(),
    };
    TermInput { value, basis }
}

/// Doubt score for an unproven account. `None` (unknown) is NEVER penalized.
pub fn unproven(identity: Option<&WorkerIdentityCheck>, ever_worked: bool) -> f64 {
    let mut doubt = if ever_worked { 0.0 } else { 0.5 };
    let Some(id) = identity else {
        return doubt + 1.0;
    };
    if id.setup_complete == Some(false) {
        doubt += 0.6;
    }
    if id.logged_in == Some(false) {
        doubt += 0.4;
    }
    doubt
}

fn format_reset_duration(ms: i64) -> String {
    if ms <= 0 {
        return "0m".to_string();
    }
    let total_minutes = ((ms as f64) / 60_000.0).round() as i64;
    if total_minutes < 60 {
        return format!("{total_minutes}m");
    }
    let total_hours = ((total_minutes as f64) / 60.0).round() as i64;
    if total_hours < 24 {
        return format!("{total_hours}h");
    }
    let days = total_hours / 24;
    let rem_hours = total_hours % 24;
    if rem_hours > 0 {
        format!("{days}d {rem_hours}h")
    } else {
        format!("{days}d")
    }
}

fn push_term(
    terms: &mut Vec<RoutingTerm>,
    name: &str,
    weight: f64,
    weight_formula: &str,
    value: f64,
    sign: i8,
    basis: String,
) {
    let contribution = (sign as f64) * weight * value;
    terms.push(RoutingTerm {
        name: name.to_string(),
        weight,
        weight_formula: weight_formula.to_string(),
        value,
        basis,
        sign,
        contribution,
    });
}

fn push_weighted(
    terms: &mut Vec<RoutingTerm>,
    name: WeightName,
    w: &Weights,
    value: f64,
    basis: String,
) {
    push_term(
        terms,
        name.as_str(),
        w.weight_for(name),
        name.formula(),
        value,
        name.sign(),
        basis,
    );
}

/// Score one candidate with all 12 objective-weighted terms plus fixed `unproven`.
pub fn score_candidate(
    input: &ScoreCandidateInput,
    w: &Weights,
    now_ms: i64,
) -> ScoreBreakdown {
    let held = input.held.as_ref();
    let reopened = held.is_some_and(|h| !h.live);

    // cacheWarmth (divided by provider's own TTL, never hardcoded to 1h for everyone).
    let ttl_ms = held
        .and_then(|h| h.cache_ttl_ms)
        .filter(|&t| t > 0)
        .unwrap_or(DEFAULT_CACHE_TTL_MS);
    let (warmth, warmth_basis) = match held.and_then(|h| h.cache_expires_at) {
        Some(expires_at) => {
            let left_ms = (expires_at - now_ms).max(0);
            let frac = ((expires_at - now_ms) as f64 / ttl_ms as f64).clamp(0.0, 1.0);
            let suffix = if reopened {
                ", on a conversation with no process (it would be reopened)"
            } else {
                ""
            };
            (
                frac,
                format!(
                    "{}m left of a {}m cache TTL{suffix}",
                    ((left_ms as f64) / 60_000.0).round() as i64,
                    ((ttl_ms as f64) / 60_000.0).round() as i64
                ),
            )
        }
        None if held.is_some() => (
            0.0,
            "this conversation has no cache clock — its cost model declares no TTL".to_string(),
        ),
        None => (0.0, "no session, so no live prompt cache".to_string()),
    };

    let (context_held, held_basis) = match held {
        Some(_) if reopened => (
            1.0,
            "this task's own closed conversation is on this account and can be reopened".to_string(),
        ),
        Some(_) => (1.0, "a session already holds this task".to_string()),
        None => (0.0, "no session to reuse".to_string()),
    };

    let (cold, cold_basis) = match held {
        None => (
            1.0,
            "no session to reuse, so a start pays a full cache write".to_string(),
        ),
        Some(_) if reopened => (
            0.0,
            "reopening a conversation that already holds the context".to_string(),
        ),
        Some(_) => (0.0, "reusing a live session".to_string()),
    };

    let project_switch = held
        .and_then(|h| h.project_id.as_deref())
        .is_some_and(|hp| Some(hp) != input.task_project_id.as_deref());

    let (rot, rot_basis) = match held.filter(|h| h.context_tokens > 0) {
        Some(h) if h.context_window == 0 => (
            0.0,
            format!(
                "{}k context used, but this model's context window is unknown — unknown scores 0, never a guess",
                ((h.context_tokens as f64) / 1_000.0).round() as i64
            ),
        ),
        Some(h) => {
            let window = h.context_window;
            let used = h.context_tokens as f64 / window as f64;
            let r = ((used - 0.5) * 2.0).max(0.0);
            (
                r,
                format!(
                    "{}k of {}k context used ({}%), and rot starts above 50%",
                    ((h.context_tokens as f64) / 1_000.0).round() as i64,
                    ((window as f64) / 1_000.0).round() as i64,
                    (used * 100.0).round() as i64
                ),
            )
        }
        None => (0.0, "no session, so no context to have rotted".to_string()),
    };

    // quotaRisk (skips billing windows prepaid found behind schedule).
    let behind_schedule: BTreeSet<&str> = input
        .prepaid
        .behind_schedule_window_ids
        .iter()
        .map(String::as_str)
        .collect();
    let mut evidence = quota_risk_of(input.reserve_verdict, input.fresh_rate_limit.as_ref());
    if !behind_schedule.is_empty()
        && evidence == 1.0
        && input.reserve_verdict != ReserveVerdict::AtRisk
    {
        if let Some(rate) = input.fresh_rate_limit.as_ref() {
            if rate.status == "allowed_warning" && !is_session_rate_window(&rate.window_id) {
                evidence = 0.0;
            }
        }
    }

    let considered: Vec<&QuotaWindow> = input
        .trusted_windows
        .iter()
        .filter(|w| !behind_schedule.contains(w.id.as_str()))
        .collect();
    let mut max_window_risk = 0.0_f64;
    let mut worst_window: Option<&QuotaWindow> = None;
    let mut worst_risk = 0.0_f64;
    let mut worst_floor = QUOTA_RISK_FLOOR;
    let mut raised_floors: std::collections::BTreeMap<&str, f64> = std::collections::BTreeMap::new();
    for win in &considered {
        let pace = window_pace_for(win, now_ms, input.quota_pacing);
        let floor = match pace {
            Some(ref p) if p.front_loaded => {
                p.target_pct.clamp(QUOTA_RISK_FLOOR, QUOTA_RISK_FRONT_LOADED_FLOOR_CAP)
            }
            _ => QUOTA_RISK_FLOOR,
        };
        if floor > QUOTA_RISK_FLOOR {
            raised_floors.insert(win.id.as_str(), floor);
        }
        let r = window_risk(win.percent, window_high_water(Some(win)), floor);
        if r > max_window_risk || worst_window.is_none() {
            max_window_risk = max_window_risk.max(r);
            worst_risk = r;
            worst_window = Some(win);
            worst_floor = floor;
        }
    }
    let quota_risk = evidence.max(max_window_risk);
    let mut quota_basis = if let Some(win) = worst_window.filter(|_| max_window_risk > 0.0) {
        let p = win.percent.round() as i64;
        let label = if win.label.is_empty() {
            win.id.as_str()
        } else {
            win.label.as_str()
        };
        let reset_info = match win.resets_at {
            Some(ts) if ts > now_ms => format!(", resets in {}", format_reset_duration(ts - now_ms)),
            _ => String::new(),
        };
        let floor_note = if worst_floor > QUOTA_RISK_FLOOR {
            format!(" (early-pacing floor {}%)", worst_floor.round() as i64)
        } else {
            String::new()
        };
        let override_note = if evidence > max_window_risk {
            let status_note = input
                .fresh_rate_limit
                .as_ref()
                .map(|r| r.status.as_str())
                .unwrap_or(match input.reserve_verdict {
                    ReserveVerdict::AtRisk => "at_risk",
                    ReserveVerdict::Ok => "ok",
                    ReserveVerdict::Unknown => "unknown",
                });
            format!(". Overridden to 1.0: vendor status {status_note}")
        } else {
            String::new()
        };
        format!("{p}% of {label}{reset_info}; risk {worst_risk:.2}{floor_note}{override_note}")
    } else if !considered.is_empty() {
        let any_raised_active = considered.iter().any(|win| {
            raised_floors.contains_key(win.id.as_str()) && win.percent >= QUOTA_RISK_FLOOR
        });
        let summary = considered
            .iter()
            .map(|win| {
                let label = if win.label.is_empty() {
                    win.id.as_str()
                } else {
                    win.label.as_str()
                };
                if let Some(&floor) = raised_floors
                    .get(win.id.as_str())
                    .filter(|_| win.percent >= QUOTA_RISK_FLOOR)
                {
                    format!(
                        "{label} {}% (< {}% early floor)",
                        win.percent.round() as i64,
                        floor.round() as i64
                    )
                } else {
                    format!("{label} {}%", win.percent.round() as i64)
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        if any_raised_active {
            format!("all windows below risk floor ({summary})")
        } else {
            format!("all windows below {}% ({summary})", QUOTA_RISK_FLOOR as i64)
        }
    } else if !behind_schedule.is_empty() {
        "no other trusted window: the only readings are billing windows behind their spend schedule, skipped below".to_string()
    } else {
        let verdict_str = match input.reserve_verdict {
            ReserveVerdict::Ok => "ok",
            ReserveVerdict::AtRisk => "at_risk",
            ReserveVerdict::Unknown => "unknown",
        };
        let rate_note = input
            .fresh_rate_limit
            .as_ref()
            .map(|r| format!(", vendor status {}", r.status))
            .unwrap_or_default();
        format!("no quota reading this fleet trusts (reserve verdict {verdict_str}){rate_note} — unknown scores 0, never a guess")
    };
    if !behind_schedule.is_empty() {
        let skipped = input
            .prepaid
            .behind_schedule_window_ids
            .iter()
            .map(|id| match input.trusted_windows.iter().find(|w| &w.id == id) {
                Some(win) => {
                    let label = if win.label.is_empty() {
                        id.as_str()
                    } else {
                        win.label.as_str()
                    };
                    format!("{label} {}%", win.percent.round() as i64)
                }
                None => id.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        quota_basis.push_str(&format!(
            "; skipped as behind schedule: {skipped} ({})",
            input.prepaid.skip_note
        ));
    }

    // Pace-aware spare-bucket routing via `warmstart_core::quotapace::pool_pace_for` (t1611, t1729).
    let quota_pace = pool_pace_for(&input.trusted_windows, now_ms, input.quota_pacing);

    let met = input
        .task_needs
        .iter()
        .filter(|n| input.worker_capabilities.contains(n.as_str()))
        .count();
    let (fit, fit_basis) = if input.task_needs.is_empty() {
        (
            1.0,
            "the task requires no specific capability, so every adapter fits".to_string(),
        )
    } else {
        (
            met as f64 / input.task_needs.len() as f64,
            format!("{met} of {} required capabilities present", input.task_needs.len()),
        )
    };

    let doubt = unproven(input.worker_identity.as_ref(), input.ever_worked);
    let unproven_basis = if input.ever_worked {
        "a metered turn has come out of this account".to_string()
    } else if input.worker_identity.is_some() {
        "no turn has ever come out of this account".to_string()
    } else {
        "no turn has ever come out of this account, and it has never been probed".to_string()
    };

    let mut terms = Vec::with_capacity(13);
    push_weighted(&mut terms, WeightName::CacheWarmth, w, warmth, warmth_basis);
    push_weighted(&mut terms, WeightName::ContextHeld, w, context_held, held_basis);
    push_weighted(&mut terms, WeightName::ContextRot, w, rot, rot_basis);
    push_weighted(
        &mut terms,
        WeightName::ProjectSwitch,
        w,
        if project_switch { 1.0 } else { 0.0 },
        if project_switch {
            "the reusable conversation is on another project".to_string()
        } else {
            "no project switch involved".to_string()
        },
    );
    push_weighted(&mut terms, WeightName::QuotaRisk, w, quota_risk, quota_basis);
    push_weighted(
        &mut terms,
        WeightName::Prepaid,
        w,
        input.prepaid.value,
        input.prepaid.basis.clone(),
    );
    push_weighted(
        &mut terms,
        WeightName::QuotaPace,
        w,
        quota_pace.value,
        quota_pace.basis,
    );
    push_weighted(&mut terms, WeightName::Cold, w, cold, cold_basis);
    push_weighted(&mut terms, WeightName::CapabilityFit, w, fit, fit_basis);
    push_weighted(
        &mut terms,
        WeightName::Pace,
        w,
        pace_value(input.pace_factor),
        input.pace_basis.clone(),
    );
    push_weighted(
        &mut terms,
        WeightName::Fitness,
        w,
        input.fitness.value,
        input.fitness.basis.clone(),
    );
    push_weighted(
        &mut terms,
        WeightName::Price,
        w,
        input.price.value,
        input.price.basis.clone(),
    );
    push_term(
        &mut terms,
        "unproven",
        UNPROVEN_PENALTY,
        "fixed, not from the objective",
        doubt,
        -1,
        unproven_basis,
    );

    let total = terms.iter().map(|t| t.contribution).sum();
    ScoreBreakdown { total, terms }
}

/// Break an ε-tie in favor of a candidate that already holds this task's conversation
/// — only when reuse actually separates the tied field. Returns the index inside `tied`.
pub fn reuse_tie_break(tied_warm_flags: &[bool]) -> Option<usize> {
    let reusing: Vec<usize> = tied_warm_flags
        .iter()
        .enumerate()
        .filter_map(|(i, &warm)| warm.then_some(i))
        .collect();
    if reusing.is_empty() || reusing.len() == tied_warm_flags.len() {
        return None;
    }
    reusing.first().copied()
}

/// Shared score legend matching `scoreLegend` in `src/daemon/scoring.ts`.
pub fn score_legend(objective: Objective, epsilon: f64) -> Vec<String> {
    let w = weights(objective);
    let mut lines = vec![
        "A score is the sum of (± weight × value). HIGHER WINS. The scale is linear and unitless —".to_string(),
        "nothing is logarithmic, normalised or capped — so a gap of 0.2 is exactly twice a gap of 0.1".to_string(),
        format!("and means only that one candidate is preferred by that much. A gap of {epsilon} or less counts"),
        "as no difference at all, which is why this question is being asked.".to_string(),
        String::new(),
        format!(
            "Weights come from the objective vector — cost {:.2} · velocity {:.2} · quality {:.2} — set in Settings > Global.",
            objective.cost, objective.velocity, objective.quality
        ),
        "They are IDENTICAL for every candidate below; only the values differ.".to_string(),
        String::new(),
        format!("  {:<14} {:<7} {:<38} value means", "term", "dir", "weight = f(objective)"),
    ];
    for name in WEIGHT_NAMES {
        let dir = if name.sign() > 0 { "bonus" } else { "penalty" };
        let w_expr = format!("{:.3} = {}", w.weight_for(name), name.formula());
        lines.push(format!(
            "  {:<14} {:<7} {:<38} {}",
            name.as_str(),
            dir,
            w_expr,
            value_means(name.as_str())
        ));
    }
    lines.push(format!(
        "  {:<14} {:<7} {:<38} {}",
        "unproven",
        "penalty",
        format!("{UNPROVEN_PENALTY:.3} = fixed, not from the objective"),
        value_means("unproven")
    ));
    lines
}

fn value_means(term: &str) -> &'static str {
    match term {
        "cacheWarmth" => "1 = a full TTL of prompt cache left",
        "contextHeld" => "1 = a conversation already holds this task, live or reopenable",
        "contextRot" => "1 = the context window is full",
        "projectSwitch" => "1 = the session is on another project",
        "quotaRisk" => "1 = at 92% of its window (0 below 50%, or min(85%, target%) on front-loaded long windows; skips billing windows behind their spend schedule)",
        "cold" => "1 = no conversation to reuse, live or reopenable",
        "capabilityFit" => "1 = every capability the task needs is present",
        "pace" => "+1 = measured 4x faster than the fleet median task, -1 = 4x slower, 0 = unmeasured",
        "fitness" => "1 = meets sufficiency bar for task complexity, 0 = 0.25 below bar or unmeasured",
        "price" => "0 = cheapest candidate in field, 1 = 8x or more expensive than cheapest",
        "prepaid" => "+1 = the fastest expiry pressure in the field (remaining prepaid $/h to reset), 0 = local/free/unknown or nothing measurable, -1 = paid now (credits or API rate)",
        "quotaPace" => "+1 = 100% spare (used far behind pace target), 0 = on pace or unmeasurable, -1 = 100% hot (ahead of pace target)",
        "unproven" => "1.5 max = never probed and never worked",
        _ => "",
    }
}

/// Full per-term table matching `formatScore` in `src/daemon/scoring.ts`.
pub fn format_score(b: &ScoreBreakdown) -> Vec<String> {
    let mut lines = vec![format!(
        "  {:<14} {:>6} × {:>6} = {:>7}   why the value is that",
        "term", "value", "weight", "contrib"
    )];
    for t in &b.terms {
        let sign_w = format!("{}{:.3}", if t.sign < 0 { "-" } else { "+" }, t.weight);
        let contrib = format!(
            "{}{:.3}",
            if t.contribution >= 0.0 { "+" } else { "-" },
            t.contribution.abs()
        );
        lines.push(format!(
            "  {:<14} {:>6.2} × {:>6} = {:>7}   {}",
            t.name, t.value, sign_w, contrib, t.basis
        ));
    }
    let total_str = format!(
        "{}{:.3}",
        if b.total >= 0.0 { "+" } else { "-" },
        b.total.abs()
    );
    lines.push(format!(
        "  {:<14} {:>6}   {:>6} = {:>7}",
        "TOTAL", "", "", total_str
    ));
    lines
}

/// One-line summary separating live terms from unmeasurable/zero terms.
pub fn brief_score(b: &ScoreBreakdown) -> String {
    let live: Vec<String> = b
        .terms
        .iter()
        .filter(|t| t.contribution.abs() >= 0.0005)
        .map(|t| {
            format!(
                "{} {}{:.3}",
                t.name,
                if t.contribution >= 0.0 { "+" } else { "-" },
                t.contribution.abs()
            )
        })
        .collect();
    let dead: Vec<&str> = b
        .terms
        .iter()
        .filter(|t| t.contribution.abs() < 0.0005)
        .map(|t| t.name.as_str())
        .collect();
    let head = if live.is_empty() {
        "nothing measurable".to_string()
    } else {
        live.join(", ")
    };
    if dead.is_empty() {
        head
    } else {
        format!("{head} (unmeasurable here: {})", dead.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use warmstart_protocol::ObjectivePreset;

    const NOW: i64 = 1_798_225_200_000;
    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 24 * HOUR;

    fn base_input() -> ScoreCandidateInput {
        ScoreCandidateInput {
            task_project_id: Some("p1".into()),
            task_needs: vec![],
            worker_capabilities: BTreeSet::new(),
            worker_identity: Some(WorkerIdentityCheck {
                logged_in: Some(true),
                subscription_expired: Some(false),
                setup_complete: Some(true),
            }),
            ever_worked: true,
            held: None,
            trusted_windows: vec![],
            quota_pacing: QuotaPacingMode::Steady,
            reserve_verdict: ReserveVerdict::Unknown,
            fresh_rate_limit: None,
            pace_factor: None,
            pace_basis: "no measured runs yet".into(),
            prepaid: PrepaidTermInput {
                value: 0.0,
                basis: "not applicable".into(),
                behind_schedule_window_ids: vec![],
                skip_note: String::new(),
            },
            fitness: fitness_term(false, ComplexityBand::Medium, None),
            price: price_term(false, 0.0, 0.0, PriceUnit::None),
        }
    }

    #[test]
    fn score_breakdown_sums_exactly_and_keeps_unknown_at_zero() {
        let obj = ObjectivePreset::Balanced.weights();
        let w = weights(obj);
        let input = base_input();
        let bd = score_candidate(&input, &w, NOW);
        assert_eq!(bd.terms.len(), 13);
        let recomputed: f64 = bd.terms.iter().map(|t| t.contribution).sum();
        assert!((bd.total - recomputed).abs() < 1e-12);
        let qr = bd.terms.iter().find(|t| t.name == "quotaRisk").unwrap();
        assert_eq!(qr.value, 0.0);
        assert!(qr.basis.contains("unknown scores 0"));
        assert!(format_score(&bd).len() >= 14);
        assert!(brief_score(&bd).contains("unmeasurable here"));
    }

    #[test]
    fn pace_aware_routing_prefers_spare_bucket_over_hot_bucket() {
        let w = weights(ObjectivePreset::Economy.weights());

        // Spare: 50% elapsed on 7d window, only 10% used (+40pp spare)
        let mut spare = base_input();
        spare.trusted_windows = vec![QuotaWindow {
            id: "weekly".into(),
            label: "7d".into(),
            percent: 10.0,
            resets_at: Some(NOW + (3.5 * DAY as f64) as i64),
            group: None,
            duration_ms: Some(7 * DAY),
        }];

        // Hot: 50% elapsed on 7d window, 80% used (-30pp hot)
        let mut hot = base_input();
        hot.trusted_windows = vec![QuotaWindow {
            id: "weekly".into(),
            label: "7d".into(),
            percent: 80.0,
            resets_at: Some(NOW + (3.5 * DAY as f64) as i64),
            group: None,
            duration_ms: Some(7 * DAY),
        }];

        let spare_bd = score_candidate(&spare, &w, NOW);
        let hot_bd = score_candidate(&hot, &w, NOW);
        let spare_qp = spare_bd.terms.iter().find(|t| t.name == "quotaPace").unwrap();
        let hot_qp = hot_bd.terms.iter().find(|t| t.name == "quotaPace").unwrap();

        assert!(spare_qp.contribution > 0.0);
        assert!(hot_qp.contribution < 0.0);
        assert!(spare_bd.total > hot_bd.total);
    }

    #[test]
    fn unproven_never_penalizes_unknown_keyring_identity() {
        let known_good = WorkerIdentityCheck {
            logged_in: Some(true),
            subscription_expired: Some(false),
            setup_complete: Some(true),
        };
        let keyring_unknown = WorkerIdentityCheck {
            logged_in: None,
            subscription_expired: None,
            setup_complete: None,
        };
        assert_eq!(unproven(Some(&known_good), true), 0.0);
        assert_eq!(unproven(Some(&keyring_unknown), true), 0.0);
        assert_eq!(unproven(None, false), 1.5);
        assert!((unproven(Some(&known_good), false) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn reuse_tie_break_only_fires_when_reuse_separates_field() {
        assert_eq!(reuse_tie_break(&[false, true, false]), Some(1));
        assert_eq!(reuse_tie_break(&[true, true]), None);
        assert_eq!(reuse_tie_break(&[false, false]), None);
    }

    #[test]
    fn front_loaded_pacing_raises_soft_risk_floor_and_keeps_5h_linear() {
        let w = weights(ObjectivePreset::Balanced.weights());

        // Day 2 of 7d: elapsed = 2/7 (~28.6%), sqrt target = ~53.5%. At 52% used:
        // - steady: quotaRisk > 0 (above 50%) and quotaPace negative (hot)
        // - front_loaded: quotaRisk == 0 (floor raised to ~53.5%) and quotaPace slightly positive
        let win_d2_52 = QuotaWindow {
            id: "7d".into(),
            label: "GPT 7d".into(),
            percent: 52.0,
            resets_at: Some(NOW + 5 * DAY),
            group: None,
            duration_ms: Some(7 * DAY),
        };
        let mut steady_d2 = base_input();
        steady_d2.trusted_windows = vec![win_d2_52.clone()];
        let mut front_d2 = base_input();
        front_d2.trusted_windows = vec![win_d2_52];
        front_d2.quota_pacing = QuotaPacingMode::FrontLoaded;

        let steady_bd = score_candidate(&steady_d2, &w, NOW);
        let front_bd = score_candidate(&front_d2, &w, NOW);
        let steady_qr = steady_bd.terms.iter().find(|t| t.name == "quotaRisk").unwrap();
        let front_qr = front_bd.terms.iter().find(|t| t.name == "quotaRisk").unwrap();
        assert!(steady_qr.value > 0.0);
        assert_eq!(front_qr.value, 0.0);
        assert!(front_qr.basis.contains("early floor"));
        assert!(front_bd.total > steady_bd.total);

        // Day 3 of 7d: sqrt target = ~65.5%. At 60% risk = 0; at 75% risk uses 65.5% floor.
        let mut front_d3_60 = base_input();
        front_d3_60.quota_pacing = QuotaPacingMode::FrontLoaded;
        front_d3_60.trusted_windows = vec![QuotaWindow {
            id: "7d".into(),
            label: "GPT 7d".into(),
            percent: 60.0,
            resets_at: Some(NOW + 4 * DAY),
            group: None,
            duration_ms: Some(7 * DAY),
        }];
        assert_eq!(
            score_candidate(&front_d3_60, &w, NOW)
                .terms
                .iter()
                .find(|t| t.name == "quotaRisk")
                .unwrap()
                .value,
            0.0
        );

        let mut front_d3_75 = front_d3_60.clone();
        front_d3_75.trusted_windows[0].percent = 75.0;
        let qr_75 = score_candidate(&front_d3_75, &w, NOW)
            .terms
            .into_iter()
            .find(|t| t.name == "quotaRisk")
            .unwrap();
        let expected_floor_d3 = (3.0_f64 / 7.0).sqrt() * 100.0;
        let expected_risk_75 = window_risk(75.0, 97.0, expected_floor_d3);
        assert!((qr_75.value - expected_risk_75).abs() < 1e-9);
        assert!(qr_75.basis.contains("early-pacing floor"));

        // Day 6 of 7d: target > 85%, floor caps at 85% so 88% used still incurs positive risk.
        let mut front_d6_88 = base_input();
        front_d6_88.quota_pacing = QuotaPacingMode::FrontLoaded;
        front_d6_88.trusted_windows = vec![QuotaWindow {
            id: "7d".into(),
            label: "GPT 7d".into(),
            percent: 88.0,
            resets_at: Some(NOW + DAY),
            group: None,
            duration_ms: Some(7 * DAY),
        }];
        let qr_88 = score_candidate(&front_d6_88, &w, NOW)
            .terms
            .into_iter()
            .find(|t| t.name == "quotaRisk")
            .unwrap();
        assert!((qr_88.value - window_risk(88.0, 97.0, 85.0)).abs() < 1e-9);

        // Short 5h window at 65% used under Aggressive STILL uses the 50% floor.
        let mut agg_5h = base_input();
        agg_5h.quota_pacing = QuotaPacingMode::Aggressive;
        agg_5h.trusted_windows = vec![QuotaWindow {
            id: "5h".into(),
            label: "GPT 5h".into(),
            percent: 65.0,
            resets_at: Some(NOW + 2 * HOUR),
            group: None,
            duration_ms: Some(5 * HOUR),
        }];
        let qr_5h = score_candidate(&agg_5h, &w, NOW)
            .terms
            .into_iter()
            .find(|t| t.name == "quotaRisk")
            .unwrap();
        assert!((qr_5h.value - window_risk(65.0, 92.0, 50.0)).abs() < 1e-9);
        assert!(!qr_5h.basis.contains("early-pacing floor"));
    }

    #[test]
    fn unknown_context_window_scores_zero_for_context_rot() {
        let w = weights(ObjectivePreset::Balanced.weights());
        let mut input = base_input();
        input.held = Some(HeldSessionInfo {
            project_id: Some("p1".into()),
            cache_expires_at: None,
            cache_ttl_ms: None,
            context_tokens: 148_000,
            context_window: 0,
            live: false,
        });
        let bd = score_candidate(&input, &w, NOW);
        let rot = bd.terms.iter().find(|t| t.name == "contextRot").unwrap();
        assert_eq!(rot.value, 0.0);
        assert_eq!(rot.contribution, 0.0);
        assert!(rot.basis.contains("unknown scores 0"), "{}", rot.basis);
    }
}
