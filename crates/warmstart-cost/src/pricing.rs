//! Layered money pricing, interval-sweep attribution, purse drawdown, and quota diffs.
//!
//! Mirrors `src/daemon/price.ts` and `docs/cost-model.md` §5 & §13:
//! - Money is layered: `usd = subscription_usd + overage_usd` (`list_usd` is carried separately
//!   and NEVER added to `usd`).
//! - `None` is absent, never `0.0`.
//! - A quota cost is a difference between **two** readings (or none).
//! - A falling spend series draws down a purse where a rise is a top-up baseline reset.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::catalog::{PlanSource, SpendMeterDirection};

/// Past this edge gap, an anchor reading is stale and the result is marked `estimated`.
pub const ANCHOR_STALE_MS: i64 = 10 * 60 * 1_000;

/// Past this edge gap or unmeasured duration, the honest verdict is `no_reading`.
pub const ANCHOR_MAX_MS: i64 = 12 * 60 * 60 * 1_000;

/// Downward movement threshold distinguishing a rollover/top-up from a minor panel correction.
pub const RESET_DROP_PERCENT: f64 = 2.0;

/// Floating-point slack for rounding noise.
pub const EPS: f64 = 0.001;

/// One reading of a quota window or spend meter at a specific timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    pub at: i64,
    pub value: f64,
    #[serde(default)]
    pub stale: bool,
}

/// Minimal run span required by `attribute()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttributionRun {
    pub id: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
}

/// Direction a series moves as consumption occurs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SeriesDirection {
    Rises,
    Falls,
}

impl From<SpendMeterDirection> for SeriesDirection {
    fn from(dir: SpendMeterDirection) -> Self {
        match dir {
            SpendMeterDirection::SpendRises => Self::Rises,
            SpendMeterDirection::BalanceFalls => Self::Falls,
        }
    }
}

/// Attribution verdict category matching `src/daemon/price.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionReason {
    Measured,
    SharedWindow,
    NoReading,
    WindowReset,
}

/// Options controlling `attribute()`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AttributeOptions {
    pub direction: SeriesDirection,
    /// Optional backward-movement threshold treated as a baseline reset (defaults to `RESET_DROP_PERCENT`).
    pub reset_threshold: Option<f64>,
}

impl Default for AttributeOptions {
    fn default() -> Self {
        Self {
            direction: SeriesDirection::Rises,
            reset_threshold: None,
        }
    }
}

/// Attributed share of a quota window or spend meter movement for one run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attribution {
    pub amount: Option<f64>,
    pub reason: AttributionReason,
    pub estimated: bool,
    pub unmeasured_ms: i64,
    pub parallel_run_ids: Vec<String>,
}

fn no_reading_attribution() -> Attribution {
    Attribution {
        amount: None,
        reason: AttributionReason::NoReading,
        estimated: false,
        unmeasured_ms: 0,
        parallel_run_ids: Vec::new(),
    }
}

fn dedupe_readings(readings: &[Reading]) -> Vec<Reading> {
    let mut out: Vec<Reading> = readings
        .iter()
        .copied()
        .filter(|r| r.value.is_finite())
        .collect();
    out.sort_by_key(|r| r.at);
    let mut write = 0usize;
    for read in 0..out.len() {
        let r = out[read];
        if write > 0 && out[write - 1].at == r.at {
            // Preserve the existing non-stale winning rule on duplicate timestamps.
            if out[write - 1].stale && !r.stale {
                out[write - 1] = r;
            }
        } else {
            out[write] = r;
            write += 1;
        }
    }
    out.truncate(write);
    out
}

fn last_at_or_before(series: &[Reading], at: i64) -> Option<Reading> {
    let idx = series.partition_point(|r| r.at <= at);
    if idx == 0 {
        None
    } else {
        Some(series[idx - 1])
    }
}

fn first_at_or_after(series: &[Reading], at: i64) -> Option<Reading> {
    let idx = series.partition_point(|r| r.at < at);
    series.get(idx).copied()
}

/// Split quota-window or spend-meter movement across runs overlapping each segment.
///
/// Mirrors `attribute()` in `src/daemon/price.ts`:
/// - `SeriesDirection::Rises`: rising quota window; a drop is a rollover.
/// - `SeriesDirection::Falls`: falling purse balance; a rise is a top-up baseline reset.
/// - Idle segments (no active run) are dropped, never redistributed.
pub fn attribute(
    runs: &[AttributionRun],
    readings: &[Reading],
    now_ms: i64,
    options: AttributeOptions,
) -> BTreeMap<String, Attribution> {
    let mut out: BTreeMap<String, Attribution> = BTreeMap::new();
    let series = dedupe_readings(readings);
    if series.len() < 2 {
        for r in runs {
            out.insert(r.id.clone(), no_reading_attribution());
        }
        return out;
    }

    let reset_threshold = options.reset_threshold.unwrap_or(RESET_DROP_PERCENT);
    let spent_across = |a: Reading, b: Reading| -> f64 {
        match options.direction {
            SeriesDirection::Rises => b.value - a.value,
            SeriesDirection::Falls => a.value - b.value,
        }
    };

    struct Span<'a> {
        run: &'a AttributionRun,
        order: usize,
        from: i64,
        to: i64,
        stale: bool,
        in_flight: bool,
        unmeasured_ms: i64,
    }

    struct Acc {
        amount: f64,
        shared: bool,
        parallel: BTreeSet<String>,
        reset: bool,
        corrected: bool,
    }

    let first = series[0];
    let last = series[series.len() - 1];
    let mut spans: Vec<Span<'_>> = Vec::new();

    for run in runs {
        let in_flight = run.ended_at.is_none();
        let end = match run.ended_at {
            Some(ended) => ended,
            None => now_ms.min(last.at),
        };
        let from = run.started_at.max(first.at);
        let to = end.min(last.at);
        if to <= from {
            out.insert(run.id.clone(), no_reading_attribution());
            continue;
        }
        let unmeasured = (from - run.started_at).max(0) + (end - to).max(0);
        if unmeasured > ANCHOR_MAX_MS {
            out.insert(run.id.clone(), no_reading_attribution());
            continue;
        }
        let Some(before) = last_at_or_before(&series, from) else {
            out.insert(run.id.clone(), no_reading_attribution());
            continue;
        };
        let Some(after) = first_at_or_after(&series, to) else {
            out.insert(run.id.clone(), no_reading_attribution());
            continue;
        };
        let gap_before = from - before.at;
        let gap_after = after.at - to;
        if gap_before > ANCHOR_MAX_MS || gap_after > ANCHOR_MAX_MS {
            out.insert(run.id.clone(), no_reading_attribution());
            continue;
        }
        let stale =
            gap_before > ANCHOR_STALE_MS || gap_after > ANCHOR_STALE_MS || before.stale || after.stale;
        let order = spans.len();
        spans.push(Span {
            run,
            order,
            from,
            to,
            stale,
            in_flight,
            unmeasured_ms: unmeasured,
        });
    }

    let mut acc: BTreeMap<usize, Acc> = BTreeMap::new();
    for s in &spans {
        acc.insert(
            s.order,
            Acc {
                amount: 0.0,
                shared: false,
                parallel: BTreeSet::new(),
                reset: false,
                corrected: false,
            },
        );
    }

    let mut incoming: Vec<&Span<'_>> = spans.iter().collect();
    incoming.sort_by_key(|s| (s.from, s.order));
    let mut live: BTreeMap<usize, &Span<'_>> = BTreeMap::new();
    let mut next = 0usize;

    for pair in series.windows(2) {
        let a = pair[0];
        let b = pair[1];
        while next < incoming.len() && incoming[next].from < b.at {
            let span = incoming[next];
            next += 1;
            if span.to > a.at {
                live.insert(span.order, span);
            }
        }
        live.retain(|_, span| span.to > a.at);
        if live.is_empty() {
            continue;
        }

        let active: Vec<(&Span<'_>, i64)> = live
            .values()
            .map(|&s| {
                let overlap = (s.to.min(b.at) - s.from.max(a.at)).max(0);
                (s, overlap)
            })
            .filter(|&(_, overlap)| overlap > 0)
            .collect();
        if active.is_empty() {
            continue;
        }

        let delta = spent_across(a, b);
        if delta <= -reset_threshold {
            for (s, _) in &active {
                if let Some(rec) = acc.get_mut(&s.order) {
                    rec.reset = true;
                }
            }
            continue;
        }
        if delta < -EPS {
            for (s, _) in &active {
                if let Some(rec) = acc.get_mut(&s.order) {
                    rec.corrected = true;
                }
            }
            continue;
        }

        let total_overlap: i64 = active.iter().map(|(_, ov)| *ov).sum();
        if total_overlap <= 0 {
            continue;
        }
        for &(s, overlap) in &active {
            let share = (delta * overlap as f64) / total_overlap as f64;
            if let Some(rec) = acc.get_mut(&s.order) {
                rec.amount += share;
                if active.len() > 1 {
                    rec.shared = true;
                    for &(other, _) in &active {
                        if other.order != s.order {
                            rec.parallel.insert(other.run.id.clone());
                        }
                    }
                }
            }
        }
    }

    for s in &spans {
        let Some(rec) = acc.remove(&s.order) else {
            continue;
        };
        let attribution = if rec.reset {
            Attribution {
                amount: None,
                reason: AttributionReason::WindowReset,
                estimated: false,
                unmeasured_ms: 0,
                parallel_run_ids: rec.parallel.into_iter().collect(),
            }
        } else {
            Attribution {
                amount: Some(rec.amount.max(0.0)),
                reason: if rec.shared {
                    AttributionReason::SharedWindow
                } else {
                    AttributionReason::Measured
                },
                estimated: rec.shared || s.stale || s.in_flight || rec.corrected || s.unmeasured_ms > 0,
                unmeasured_ms: s.unmeasured_ms,
                parallel_run_ids: rec.parallel.into_iter().collect(),
            }
        };
        out.insert(s.run.id.clone(), attribution);
    }

    for r in runs {
        out.entry(r.id.clone())
            .or_insert_with(no_reading_attribution);
    }
    out
}

/// Recorded balance increase on a falling spend series (a top-up baseline reset).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopUpEvent {
    pub at: i64,
    pub before: f64,
    pub after: f64,
    pub added: f64,
}

/// Aggregate drawdown summary for a falling purse balance series.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PurseSeriesSummary {
    pub total_spent: f64,
    pub top_ups: Vec<TopUpEvent>,
    pub current_balance: Option<f64>,
    pub readings_count: usize,
    pub basis: String,
}

/// Account a falling spend series (purse drawdown where any rise is a top-up baseline reset).
pub fn summarize_falling_spend_series(readings: &[Reading]) -> PurseSeriesSummary {
    let series = dedupe_readings(readings);
    if series.is_empty() {
        return PurseSeriesSummary {
            total_spent: 0.0,
            top_ups: Vec::new(),
            current_balance: None,
            readings_count: 0,
            basis: "no balance readings recorded".to_string(),
        };
    }

    let mut total_spent = 0.0;
    let mut top_ups = Vec::new();
    for pair in series.windows(2) {
        let prev = pair[0];
        let curr = pair[1];
        let diff = curr.value - prev.value;
        if diff > EPS {
            // Balance rose: top-up resets baseline; never count as negative spend.
            top_ups.push(TopUpEvent {
                at: curr.at,
                before: prev.value,
                after: curr.value,
                added: diff,
            });
        } else if -diff > EPS {
            total_spent += -diff;
        }
    }

    let current_balance = series.last().map(|r| r.value);
    let basis = if top_ups.is_empty() {
        format!(
            "purse drawdown across {} reading(s): {total_spent:.4} spent",
            series.len()
        )
    } else {
        let total_added: f64 = top_ups.iter().map(|t| t.added).sum();
        format!(
            "purse drawdown across {} reading(s): {total_spent:.4} spent with {} top-up baseline reset(s) totalling {total_added:.4}",
            series.len(),
            top_ups.len()
        )
    };

    PurseSeriesSummary {
        total_spent,
        top_ups,
        current_balance,
        readings_count: series.len(),
        basis,
    }
}

/// One window inside a run's before/after quota snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunQuotaWindow {
    pub id: String,
    pub label: String,
    pub percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// A quota reading taken before or after a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunQuotaSnapshot {
    pub sampled_at: i64,
    #[serde(default)]
    pub stale: bool,
    pub windows: Vec<RunQuotaWindow>,
}

/// Per-window quota delta computed from a before/after pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowQuotaDelta {
    pub id: String,
    pub label: String,
    pub group: Option<String>,
    pub before_percent: f64,
    pub after_percent: f64,
    pub delta_percent: Option<f64>,
    pub reset: bool,
    pub corrected: bool,
    pub basis: String,
}

/// Cost-as-difference verdict: a run gets two quota readings or none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuotaDiffVerdict {
    Measured {
        deltas: Vec<WindowQuotaDelta>,
        stale: bool,
        basis: String,
    },
    None {
        reason: String,
    },
}

fn quota_window_kind(id: &str) -> &str {
    let lower_is_weekly = id.to_ascii_lowercase().contains("weekly") || id.contains("7d");
    if lower_is_weekly {
        "weekly"
    } else if id.starts_with("5h") || id.eq_ignore_ascii_case("session") {
        "5h"
    } else {
        id
    }
}

fn pair_key(w: &RunQuotaWindow) -> String {
    match w.group.as_deref().filter(|g| !g.is_empty()) {
        Some(group) => format!("{group}::{}", quota_window_kind(&w.id)),
        None => w.id.clone(),
    }
}

/// Compute quota cost-as-difference across a run's before and after readings.
///
/// Requires BOTH readings; a single reading yields `QuotaDiffVerdict::None`.
/// Pairs windows by `(group, kind)` when `group` is present so aliased `5h` ids never mis-pair.
pub fn diff_run_quota(
    before: Option<&RunQuotaSnapshot>,
    after: Option<&RunQuotaSnapshot>,
) -> QuotaDiffVerdict {
    let (Some(b), Some(a)) = (before, after) else {
        return QuotaDiffVerdict::None {
            reason: match (before, after) {
                (None, None) => "neither before nor after quota reading was recorded".to_string(),
                (Some(_), None) => "missing closing quota reading (a run gets two readings or none)".to_string(),
                (None, Some(_)) => "missing opening quota reading (a run gets two readings or none)".to_string(),
                (Some(_), Some(_)) => unreachable!(),
            },
        };
    };

    let after_by_pair: BTreeMap<String, &RunQuotaWindow> =
        a.windows.iter().map(|w| (pair_key(w), w)).collect();
    let after_by_id: BTreeMap<&str, &RunQuotaWindow> =
        a.windows.iter().map(|w| (w.id.as_str(), w)).collect();

    let mut deltas = Vec::new();
    for bw in &b.windows {
        let key = pair_key(bw);
        let Some(aw) = after_by_pair
            .get(&key)
            .copied()
            .or_else(|| {
                if bw.group.is_none() {
                    after_by_id.get(bw.id.as_str()).copied()
                } else {
                    None
                }
            })
        else {
            continue;
        };

        let raw_delta = aw.percent - bw.percent;
        let reset = raw_delta <= -RESET_DROP_PERCENT;
        let corrected = !reset && raw_delta < -EPS;
        let (delta_percent, basis) = if reset {
            (
                None,
                format!(
                    "{}: {:.2}% → {:.2}% (window reset mid-run)",
                    aw.label, bw.percent, aw.percent
                ),
            )
        } else if corrected {
            (
                Some(0.0),
                format!(
                    "{}: {:.2}% → {:.2}% (minor downward correction ignored)",
                    aw.label, bw.percent, aw.percent
                ),
            )
        } else {
            let d = raw_delta.max(0.0);
            (
                Some(d),
                format!("{}: {:.2}% → {:.2}% (+{d:.2}%)", aw.label, bw.percent, aw.percent),
            )
        };

        deltas.push(WindowQuotaDelta {
            id: aw.id.clone(),
            label: aw.label.clone(),
            group: aw.group.clone(),
            before_percent: bw.percent,
            after_percent: aw.percent,
            delta_percent,
            reset,
            corrected,
            basis,
        });
    }

    if deltas.is_empty() {
        return QuotaDiffVerdict::None {
            reason: "no matching quota windows appeared in both readings".to_string(),
        };
    }

    let stale = b.stale || a.stale;
    let summary = deltas
        .iter()
        .map(|d| d.basis.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    QuotaDiffVerdict::Measured {
        deltas,
        stale,
        basis: if stale {
            format!("{summary} (at least one reading was stale)")
        } else {
            summary
        },
    }
}

/// Reason category for a layered `RunPrice`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriceReason {
    Measured,
    SharedWindow,
    NoReading,
    WindowReset,
    UnpricedPlan,
    NoWindow,
    NoPlan,
    NoMeter,
}

/// Subscription-allocation layer entering `combine_run_price`.
#[derive(Debug, Clone, PartialEq)]
pub struct SubscriptionLayer {
    pub usd: Option<f64>,
    pub percent: Option<f64>,
    pub estimated: bool,
    pub unmeasured_ms: i64,
    pub reason: PriceReason,
    pub basis: String,
    pub plan_id: Option<String>,
    pub plan_label: Option<String>,
    pub plan_source: Option<PlanSource>,
    pub window_id: Option<String>,
    pub parallel_run_ids: Vec<String>,
}

/// Directly-billed overage / credit layer entering `combine_run_price`.
#[derive(Debug, Clone, PartialEq)]
pub struct OverageLayer {
    pub usd: Option<f64>,
    pub estimated: bool,
    pub basis: String,
    pub parallel_run_ids: Vec<String>,
    pub meters_count: usize,
}

/// Layered run cost matching `RunPrice` in `src/shared/tasks.ts`.
///
/// `usd = subscription_usd + overage_usd` (`list_usd` is NEVER added to `usd`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunPrice {
    pub usd: Option<f64>,
    pub subscription_usd: Option<f64>,
    pub overage_usd: Option<f64>,
    pub list_usd: Option<f64>,
    pub on_overage: Option<bool>,
    pub percent: Option<f64>,
    pub estimated: bool,
    pub unmeasured_ms: Option<i64>,
    pub reason: PriceReason,
    pub basis: String,
    pub plan_id: Option<String>,
    pub plan_label: Option<String>,
    pub plan_source: Option<PlanSource>,
    pub window_id: Option<String>,
    pub parallel_run_ids: Vec<String>,
}

/// Combine subscription allocation, overage cash, and separately carried list price.
pub fn combine_run_price(
    sub: SubscriptionLayer,
    overage: OverageLayer,
    list_usd: Option<f64>,
    on_overage: Option<bool>,
) -> RunPrice {
    let mut parallel: BTreeSet<String> = sub.parallel_run_ids.into_iter().collect();
    parallel.extend(overage.parallel_run_ids);
    let estimated = sub.estimated || overage.estimated;

    let usd = match (sub.usd, overage.usd) {
        (None, None) => None,
        (s, o) => Some(s.unwrap_or(0.0) + o.unwrap_or(0.0)),
    };

    let mut parts = Vec::new();
    if sub.usd.is_some() {
        parts.push(format!("Subscription share: {}", sub.basis));
    }
    if overage.usd.is_some() && !overage.basis.is_empty() {
        parts.push(format!("Billed directly: {}", overage.basis));
    }
    if usd.is_some() && (sub.usd.is_none() || overage.usd.is_none()) {
        let missing = if sub.usd.is_none() {
            &sub.basis
        } else {
            &overage.basis
        };
        if !missing.is_empty() {
            parts.push(format!("Lower bound: {missing}"));
        }
    }
    if let Some(list) = list_usd {
        parts.push(format!(
            "Carried separately, and not part of this total: ${list:.4} at API list price."
        ));
    }

    let reason = if usd.is_some() {
        if estimated && !parallel.is_empty() {
            PriceReason::SharedWindow
        } else {
            PriceReason::Measured
        }
    } else if sub.reason == PriceReason::NoWindow && overage.meters_count == 0 {
        PriceReason::NoMeter
    } else {
        sub.reason
    };

    let basis = if parts.is_empty() {
        sub.basis
    } else {
        parts.join(" ")
    };

    RunPrice {
        usd,
        subscription_usd: sub.usd,
        overage_usd: overage.usd,
        list_usd,
        on_overage,
        percent: sub.percent,
        estimated,
        unmeasured_ms: usd.map(|_| sub.unmeasured_ms),
        reason,
        basis,
        plan_id: sub.plan_id,
        plan_label: sub.plan_label,
        plan_source: sub.plan_source,
        window_id: sub.window_id,
        parallel_run_ids: parallel.into_iter().collect(),
    }
}
