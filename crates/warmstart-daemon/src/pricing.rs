//! DB-backed layered money pricing engine mirroring `src/daemon/price.ts`.
//!
//! Invariants:
//! - Derived on read from `runs`, `quota_samples`, `spend_samples`, and `workers`, never stored on `tasks`.
//! - Cached against `Db::pricing_epoch()` with singleflight rebuild coordination (no TTL churn).
//! - Compact permanent cache (`run_usd` + `TaskPrice`, no retained `RunPrice` prose `String`s);
//!   full per-run `RunPrice` details use a bounded 64-entry `RunDetailCache`.
//! - Zero inline pricing math: delegates every formula to `warmstart_cost`.
//! - Layered money: `usd = subscription_usd + overage_usd`; `list_usd` is carried separately and
//!   never added into `usd`.
//! - `None` is absent (`n/a`), never `0.0` (`$0.00`).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use warmstart_core::orchestrator::{is_orchestrator_preset_id, read_orchestrator_presets, OrchestratorPreset};
use warmstart_cost::{
    attribute, combine_run_price, stamp_quota_freshness, AttributeOptions, Attribution,
    AttributionReason, AttributionRun, BillingWindowRef, CostModel, OverageLayer, PlanOverride,
    PlanRef, PlanSource, PriceReason, PriceVerdict, Reading, RunPrice, RunQuotaSnapshot,
    SeriesDirection, SpendMeterDirection, SpendMeterSpec, SpendMeterUnit, SubscriptionLayer,
};
use warmstart_protocol::QuotaWindow;

use crate::performance::now_ms;
use crate::rpc::system::effective_cost_models;
use crate::rpc::RpcState;

/// Cap on cached detailed `RunPrice` entries (carrying prose `basis` strings).
const MAX_RUN_DETAIL_CACHE: usize = 64;

/// Folded money totals for a task across its work runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskPrice {
    pub usd: Option<f64>,
    pub sub_usd: Option<f64>,
    pub estimated: bool,
    pub partial: bool,
    pub overage_usd: Option<f64>,
    pub overage_partial: bool,
    pub list_usd: Option<f64>,
    pub list_partial: bool,
}

#[derive(Debug, Clone)]
struct MemoizedPrices {
    epoch: u64,
    /// Compact numeric per-run USD map (zero heap `String`s in values).
    run_usd: HashMap<String, Option<f64>>,
    tasks: HashMap<String, TaskPrice>,
}

/// Immutable pricing snapshot pinned to one `Db::pricing_epoch()`.
/// Callers rendering a batch (`task.list`, `task.page`, `task.get`, reports) capture one
/// snapshot so every row shares a consistent view without re-entering the cache lock.
#[derive(Clone)]
pub struct PricingSnapshot(Arc<MemoizedPrices>);

impl PricingSnapshot {
    pub fn run_usd(&self, run_id: &str) -> Option<f64> {
        self.0.run_usd.get(run_id).copied().flatten()
    }

    pub fn price_for_task(&self, task_id: &str) -> Option<&TaskPrice> {
        self.0.tasks.get(task_id)
    }

    pub fn task_usd(&self, task_id: &str) -> Option<f64> {
        self.0.tasks.get(task_id).and_then(|t| t.usd)
    }

    pub fn task_price_layers(&self, task_id: &str) -> (Option<f64>, Option<f64>, Option<f64>, bool) {
        match self.0.tasks.get(task_id) {
            Some(t) => (t.usd, t.sub_usd, t.overage_usd, t.estimated),
            None => (None, None, None, false),
        }
    }

    pub fn all_run_usd(&self) -> &HashMap<String, Option<f64>> {
        &self.0.run_usd
    }
}

#[derive(Debug, Default)]
struct RunDetailCache {
    epoch: u64,
    entries: HashMap<String, RunPrice>,
    order: VecDeque<String>,
}

impl RunDetailCache {
    fn reset(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.entries.clear();
        self.order.clear();
    }

    fn insert(&mut self, run_id: String, price: RunPrice) {
        if !self.entries.contains_key(&run_id) {
            while self.entries.len() >= MAX_RUN_DETAIL_CACHE {
                if let Some(oldest) = self.order.pop_front() {
                    self.entries.remove(&oldest);
                } else {
                    break;
                }
            }
            self.order.push_back(run_id.clone());
        }
        self.entries.insert(run_id, price);
    }

    fn is_fresh(&self, epoch: u64) -> bool {
        self.epoch == epoch
    }
}

/// Thread-safe singleflight cache of derived run and task prices keyed on `Db::pricing_epoch()`.
#[derive(Clone, Default)]
pub struct PricingCache {
    cached: Arc<Mutex<Option<Arc<MemoizedPrices>>>>,
    build_lock: Arc<Mutex<()>>,
    rebuilds: Arc<AtomicU64>,
    run_detail_cache: Arc<Mutex<RunDetailCache>>,
}

impl PricingCache {
    pub fn rebuild_count(&self) -> u64 {
        self.rebuilds.load(Ordering::Acquire)
    }
}

#[derive(Debug)]
struct PricedRunRow {
    id: String,
    task_id: Option<String>,
    worker_id: String,
    started_at: i64,
    ended_at: Option<i64>,
    cost_model_id: Option<String>,
    model: Option<String>,
    plan_id: Option<String>,
    plan_source: Option<String>,
    pricing_override_json: Option<String>,
    list_usd: Option<f64>,
    on_overage: Option<i64>,
}

#[derive(Debug)]
struct WorkerMeta {
    subscription_type: Option<String>,
    presets: Vec<OrchestratorPreset>,
}

#[derive(Debug, Clone)]
struct MeterSeries {
    meter: SpendMeterSpec,
    direction: SeriesDirection,
    readings: Vec<Reading>,
}

/// Return a shared, immutable pricing snapshot for the current `Db::pricing_epoch()`.
/// Concurrent cache misses serialize behind `build_lock` so only one rebuild runs per epoch.
pub fn snapshot(state: &RpcState) -> PricingSnapshot {
    let target_epoch = state.db.pricing_epoch();
    {
        let guard = state
            .pricing_cache
            .cached
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(memo) = guard.as_ref() {
            if memo.epoch == target_epoch {
                return PricingSnapshot(Arc::clone(memo));
            }
        }
    }

    let _build_guard = state
        .pricing_cache
        .build_lock
        .lock()
        .unwrap_or_else(|p| p.into_inner());

    // Re-read epoch after acquiring build_lock in case another writer committed while we waited.
    let epoch = state.db.pricing_epoch();
    {
        let guard = state
            .pricing_cache
            .cached
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(memo) = guard.as_ref() {
            if memo.epoch == epoch {
                return PricingSnapshot(Arc::clone(memo));
            }
        }
    }

    let timer = state.timings.begin("pricing rebuild");
    let built = Arc::new(build(state, epoch, now_ms()));
    state.pricing_cache.rebuilds.fetch_add(1, Ordering::Release);
    timer.finish(false, None);

    let mut guard = state
        .pricing_cache
        .cached
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    *guard = Some(Arc::clone(&built));
    PricingSnapshot(built)
}

/// Look up the derived headline USD for a single run without materializing full `RunPrice` prose.
pub fn run_usd(state: &RpcState, run_id: &str) -> Option<f64> {
    snapshot(state).run_usd(run_id)
}

/// Look up the derived layered price for a single run (bounded detail cache, per-worker compute).
pub fn price_for_run(state: &RpcState, run_id: &str) -> Option<RunPrice> {
    prices_for_runs(state, &[run_id.to_string()]).remove(run_id)
}

/// Look up derived layered prices for a batch of runs, computing each missed worker at most once.
///
/// Tasks with more runs than `MAX_RUN_DETAIL_CACHE` (64) otherwise thrash the bounded detail cache
/// when priced one run at a time, recomputing the worker's entire quota/run history per miss.
pub fn prices_for_runs(state: &RpcState, run_ids: &[String]) -> HashMap<String, RunPrice> {
    let mut out: HashMap<String, RunPrice> = HashMap::with_capacity(run_ids.len());
    if run_ids.is_empty() {
        return out;
    }

    let epoch = state.db.pricing_epoch();
    let mut missed: Vec<String> = Vec::new();
    let mut seen_missed: BTreeSet<&str> = BTreeSet::new();
    {
        let guard = state
            .pricing_cache
            .run_detail_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let fresh = guard.is_fresh(epoch);
        for run_id in run_ids {
            if fresh {
                if let Some(found) = guard.entries.get(run_id) {
                    out.insert(run_id.clone(), found.clone());
                    continue;
                }
            }
            if seen_missed.insert(run_id.as_str()) {
                missed.push(run_id.clone());
            }
        }
    }

    if missed.is_empty() {
        return out;
    }

    let missed_workers: Vec<String> = {
        let mut worker_ids: BTreeSet<String> = BTreeSet::new();
        for chunk in missed.chunks(400) {
            let ids_json = serde_json::to_string(chunk).unwrap_or_else(|_| "[]".to_string());
            if let Ok(found) = state.db.read(|conn| {
                let mut stmt = conn.prepare(
                    "select distinct worker_id
                       from runs
                      where kind = 'work'
                        and id in (select value from json_each(?1))",
                )?;
                let mut rows = stmt.query((&ids_json,))?;
                let mut list = Vec::new();
                while let Some(r) = rows.next()? {
                    list.push(r.get::<_, String>(0)?);
                }
                Ok(list)
            }) {
                worker_ids.extend(found);
            }
        }
        worker_ids.into_iter().collect()
    };

    if missed_workers.is_empty() {
        return out;
    }

    let missed_set: BTreeSet<&str> = missed.iter().map(String::as_str).collect();
    let catalog = effective_cost_models(state);
    let now = now_ms();
    let mut cache_seeds: Vec<(String, RunPrice)> = Vec::new();

    let _ = state.db.read(|conn| {
        let (workers, presets_by_cost_model) = load_worker_meta_conn(conn, state);
        for worker_id in &missed_workers {
            let mut worker_prices = Vec::new();
            process_worker_prices_conn(
                conn,
                worker_id,
                catalog,
                &workers,
                &presets_by_cost_model,
                now,
                |r, price| {
                    if missed_set.contains(r.id.as_str()) {
                        out.insert(r.id.clone(), price.clone());
                    }
                    worker_prices.push((r.id.clone(), price));
                },
            );
            // Keep newest runs first so the bounded detail cache favors recently opened tasks.
            worker_prices.reverse();
            cache_seeds.extend(worker_prices.into_iter().take(MAX_RUN_DETAIL_CACHE));
        }
        Ok(())
    });

    let mut guard = state
        .pricing_cache
        .run_detail_cache
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if !guard.is_fresh(epoch) {
        guard.reset(epoch);
    }
    let seed_cap = MAX_RUN_DETAIL_CACHE;
    // Seed newest worker runs first, then ensure requested missed runs stay hot up to the cap.
    let remaining_for_seeds = seed_cap.saturating_sub(out.len().min(seed_cap));
    for (rid, price) in cache_seeds.into_iter().take(remaining_for_seeds) {
        if !out.contains_key(&rid) {
            guard.insert(rid, price);
        }
    }
    for run_id in missed.iter().take(seed_cap) {
        if let Some(price) = out.get(run_id) {
            guard.insert(run_id.clone(), price.clone());
        }
    }

    out
}

/// Look up the folded derived price for a single task across its work runs.
pub fn price_for_task(state: &RpcState, task_id: &str) -> Option<TaskPrice> {
    snapshot(state).price_for_task(task_id).cloned()
}

/// Return a snapshot map of all derived run headline USD values.
pub fn all_run_usd(state: &RpcState) -> HashMap<String, Option<f64>> {
    snapshot(state).all_run_usd().clone()
}

/// Return `(usd, subscription_usd, overage_usd, estimated)` for a task's work runs.
pub fn task_price_layers(
    state: &RpcState,
    task_id: &str,
) -> (Option<f64>, Option<f64>, Option<f64>, bool) {
    snapshot(state).task_price_layers(task_id)
}

/// Extract a task's headline USD for bulk operations (e.g. `task.page` sorting).
pub fn task_usd_map(state: &RpcState) -> HashMap<String, Option<f64>> {
    let snap = snapshot(state);
    snap.0
        .tasks
        .iter()
        .map(|(k, v)| (k.clone(), v.usd))
        .collect()
}

fn push_quota_reading(
    series: &mut HashMap<String, BTreeMap<String, Vec<Reading>>>,
    worker_id: &str,
    window_id: &str,
    reading: Reading,
) {
    if let Some(by_window) = series.get_mut(worker_id) {
        if let Some(vec) = by_window.get_mut(window_id) {
            vec.push(reading);
        } else {
            by_window.insert(window_id.to_owned(), vec![reading]);
        }
    } else {
        let mut by_window = BTreeMap::new();
        by_window.insert(window_id.to_owned(), vec![reading]);
        series.insert(worker_id.to_owned(), by_window);
    }
}

fn load_worker_meta_conn(
    conn: &warmstart_db::Connection,
    state: &RpcState,
) -> (HashMap<String, WorkerMeta>, HashMap<String, Vec<OrchestratorPreset>>) {
    let mut workers: HashMap<String, WorkerMeta> = HashMap::new();
    let mut presets_by_cost_model: HashMap<String, Vec<OrchestratorPreset>> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "select id, adapter_id, identity_json, orchestrator_presets_json from workers",
    ) {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                let (Ok(id), Ok(adapter_id)) = (r.get::<_, String>(0), r.get::<_, String>(1)) else {
                    break;
                };
                let identity_json: Option<String> = r.get(2).unwrap_or(None);
                let presets_json: Option<String> = r.get(3).unwrap_or(None);
                let presets = presets_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .map(|val| read_orchestrator_presets(&val))
                    .unwrap_or_default();
                if !presets.is_empty() {
                    if let Ok(ad) = state.adapters.get(&adapter_id) {
                        let cm_id = ad.info().policy.cost_model_id.clone();
                        presets_by_cost_model
                            .entry(cm_id)
                            .or_default()
                            .extend(presets.iter().cloned());
                    }
                }
                workers.insert(
                    id,
                    WorkerMeta {
                        subscription_type: subscription_of(identity_json.as_deref()),
                        presets,
                    },
                );
            }
        }
    }
    (workers, presets_by_cost_model)
}

fn load_worker_quota_series_conn(
    conn: &warmstart_db::Connection,
    worker_id: &str,
    series: &mut HashMap<String, BTreeMap<String, Vec<Reading>>>,
) {
    if let Ok(mut stmt) = conn.prepare(
        "select window_id, percent, sampled_at
           from quota_samples
          where worker_id = ? and window_id != ''",
    ) {
        if let Ok(mut rows) = stmt.query((worker_id,)) {
            while let Ok(Some(r)) = rows.next() {
                let Ok(window_id) = warmstart_db::row_str(r, 0) else {
                    continue;
                };
                let (Ok(percent), Ok(sampled_at)) = (r.get::<_, f64>(1), r.get::<_, i64>(2)) else {
                    continue;
                };
                push_quota_reading(
                    series,
                    worker_id,
                    window_id,
                    Reading {
                        at: sampled_at,
                        value: percent,
                        stale: false,
                    },
                );
            }
        }
    }
}

fn load_worker_runs_conn(
    conn: &warmstart_db::Connection,
    worker_id: &str,
    series: &mut HashMap<String, BTreeMap<String, Vec<Reading>>>,
    windows_of_run: &mut HashMap<String, Vec<String>>,
) -> Vec<PricedRunRow> {
    let mut out = Vec::new();
    let Ok(mut stmt) = conn.prepare(
        "select id, task_id, worker_id, started_at, ended_at,
                cost_model_id, model, plan_id, plan_source, pricing_override_json,
                quota_before_json, quota_after_json, list_usd, on_overage
           from runs
          where kind = 'work' and worker_id = ?
          order by started_at asc",
    ) else {
        return out;
    };
    let Ok(mut rows) = stmt.query((worker_id,)) else {
        return out;
    };
    while let Ok(Some(r)) = rows.next() {
        let Ok(id) = r.get::<_, String>(0) else {
            break;
        };
        let quota_before_json: Option<String> = r.get(10).unwrap_or(None);
        let quota_after_json: Option<String> = r.get(11).unwrap_or(None);
        let mut seen = BTreeSet::new();
        for raw in [quota_before_json.as_deref(), quota_after_json.as_deref()] {
            if let Some(q) = parse_run_quota(raw) {
                for w in q.windows {
                    if !w.id.is_empty() {
                        push_quota_reading(
                            series,
                            worker_id,
                            &w.id,
                            Reading {
                                at: q.sampled_at,
                                value: w.percent,
                                stale: q.stale,
                            },
                        );
                        seen.insert(w.id);
                    }
                }
            }
        }
        if !seen.is_empty() {
            windows_of_run.insert(id.clone(), seen.into_iter().collect());
        }
        let (
            Ok(task_id),
            Ok(run_worker_id),
            Ok(started_at),
            Ok(ended_at),
            Ok(cost_model_id),
            Ok(model),
            Ok(plan_id),
            Ok(plan_source),
            Ok(pricing_override_json),
            Ok(list_usd),
            Ok(on_overage),
        ) = (
            r.get(1),
            r.get(2),
            r.get(3),
            r.get(4),
            r.get(5),
            r.get(6),
            r.get(7),
            r.get(8),
            r.get(9),
            r.get(12),
            r.get(13),
        )
        else {
            break;
        };
        out.push(PricedRunRow {
            id,
            task_id,
            worker_id: run_worker_id,
            started_at,
            ended_at,
            cost_model_id,
            model,
            plan_id,
            plan_source,
            pricing_override_json,
            list_usd,
            on_overage,
        });
    }
    out
}

fn load_worker_spend_meters_conn(
    conn: &warmstart_db::Connection,
    worker_id: &str,
) -> HashMap<String, BTreeMap<String, MeterSeries>> {
    let mut meters: HashMap<String, BTreeMap<String, MeterSeries>> = HashMap::new();
    let Ok(mut stmt) = conn.prepare(
        "select meter_id, label, unit, balance, direction, usd_per_unit, sampled_at
           from spend_samples
          where worker_id = ? and meter_id != '' and balance is not null
          order by sampled_at asc",
    ) else {
        return meters;
    };
    let Ok(mut rows) = stmt.query((worker_id,)) else {
        return meters;
    };
    while let Ok(Some(r)) = rows.next() {
        let (Ok(meter_id), Ok(label), Ok(unit_raw), Ok(balance), Ok(dir_raw), Ok(usd_per_unit_raw), Ok(sampled_at)) = (
            warmstart_db::row_str(r, 0),
            warmstart_db::row_str(r, 1),
            warmstart_db::row_str(r, 2),
            r.get::<_, f64>(3),
            warmstart_db::row_str(r, 4),
            r.get::<_, Option<f64>>(5),
            r.get::<_, i64>(6),
        ) else {
            continue;
        };

        let unit = if unit_raw == "credits" {
            SpendMeterUnit::Credits
        } else {
            SpendMeterUnit::Usd
        };
        let direction_spec = if dir_raw == "balance_falls" {
            SpendMeterDirection::BalanceFalls
        } else {
            SpendMeterDirection::SpendRises
        };
        let usd_per_unit = if unit == SpendMeterUnit::Credits {
            usd_per_unit_raw
        } else {
            Some(1.0)
        };
        let dir = SeriesDirection::from(direction_spec);
        let reading = Reading {
            at: sampled_at,
            value: balance,
            stale: false,
        };

        if let Some(by_meter) = meters.get_mut(worker_id) {
            if let Some(existing) = by_meter.get_mut(meter_id) {
                if existing.meter.label != label {
                    existing.meter.label.clear();
                    existing.meter.label.push_str(label);
                }
                existing.meter.unit = unit;
                existing.meter.direction = direction_spec;
                existing.meter.usd_per_unit = usd_per_unit;
                existing.direction = dir;
                existing.readings.push(reading);
                continue;
            }
            by_meter.insert(
                meter_id.to_owned(),
                MeterSeries {
                    meter: SpendMeterSpec {
                        id: meter_id.to_owned(),
                        label: label.to_owned(),
                        unit,
                        direction: direction_spec,
                        usd_per_unit,
                    },
                    direction: dir,
                    readings: vec![reading],
                },
            );
        } else {
            let mut by_meter = BTreeMap::new();
            by_meter.insert(
                meter_id.to_owned(),
                MeterSeries {
                    meter: SpendMeterSpec {
                        id: meter_id.to_owned(),
                        label: label.to_owned(),
                        unit,
                        direction: direction_spec,
                        usd_per_unit,
                    },
                    direction: dir,
                    readings: vec![reading],
                },
            );
            meters.insert(worker_id.to_owned(), by_meter);
        }
    }
    meters
}

fn process_worker_prices_conn(
    conn: &warmstart_db::Connection,
    worker_id: &str,
    catalog: &warmstart_cost::CostModelCatalog,
    workers: &HashMap<String, WorkerMeta>,
    presets_by_cost_model: &HashMap<String, Vec<OrchestratorPreset>>,
    now: i64,
    mut on_price: impl FnMut(&PricedRunRow, RunPrice),
) {
    let mut series: HashMap<String, BTreeMap<String, Vec<Reading>>> = HashMap::with_capacity(1);
    let mut windows_of_run: HashMap<String, Vec<String>> = HashMap::new();
    load_worker_quota_series_conn(conn, worker_id, &mut series);
    let run_rows = load_worker_runs_conn(conn, worker_id, &mut series, &mut windows_of_run);
    if run_rows.is_empty() {
        return;
    }

    let mut worker_windows: HashMap<String, Vec<String>> = HashMap::with_capacity(series.len());
    for (wid, by_window) in &series {
        worker_windows.insert(wid.clone(), by_window.keys().cloned().collect());
    }
    let meters = load_worker_spend_meters_conn(conn, worker_id);
    let mut runs_by_worker: HashMap<String, Vec<AttributionRun>> = HashMap::with_capacity(1);
    runs_by_worker.insert(
        worker_id.to_string(),
        run_rows
            .iter()
            .map(|r| AttributionRun {
                id: r.id.clone(),
                started_at: r.started_at,
                ended_at: r.ended_at,
            })
            .collect(),
    );

    let mut window_attributions: HashMap<(String, String), BTreeMap<String, Attribution>> =
        HashMap::new();
    let mut meter_attributions: HashMap<(String, String), BTreeMap<String, Attribution>> =
        HashMap::new();
    let worker_meta = workers.get(worker_id);

    for r in &run_rows {
        let cm = r.cost_model_id.as_deref().and_then(|id| catalog.get(id));
        let fallback_presets = r
            .cost_model_id
            .as_deref()
            .and_then(|id| presets_by_cost_model.get(id))
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let sub = subscription_part(
            r,
            cm,
            worker_meta,
            fallback_presets,
            &windows_of_run,
            &worker_windows,
            &series,
            &runs_by_worker,
            &mut window_attributions,
            now,
        );
        let overage = overage_part(
            r,
            cm,
            &meters,
            &runs_by_worker,
            &mut meter_attributions,
            now,
        );
        let on_overage = r.on_overage.map(|v| v != 0);
        let price = combine_run_price(sub, overage, r.list_usd, on_overage);
        on_price(r, price);
    }
}

fn build(state: &RpcState, epoch: u64, now: i64) -> MemoizedPrices {
    let catalog = effective_cost_models(state);
    let mut run_usd: HashMap<String, Option<f64>> = HashMap::new();
    let mut task_prices: HashMap<String, TaskPrice> = HashMap::new();

    // Stream one worker at a time on a single consistent reader snapshot so quota/spend
    // series are dropped between workers and no full RunPrice prose map is retained.
    let _ = state.db.read(|conn| {
        let worker_ids: Vec<String> = {
            let mut stmt = conn.prepare("select distinct worker_id from runs where kind = 'work'")?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            out
        };
        if worker_ids.is_empty() {
            return Ok(());
        }

        let (workers, presets_by_cost_model) = load_worker_meta_conn(conn, state);
        for worker_id in worker_ids {
            process_worker_prices_conn(
                conn,
                &worker_id,
                catalog,
                &workers,
                &presets_by_cost_model,
                now,
                |r, price| {
                    if let Some(ref task_id) = r.task_id {
                        let entry = task_prices.entry(task_id.clone()).or_insert(TaskPrice {
                            usd: None,
                            sub_usd: None,
                            estimated: false,
                            partial: false,
                            overage_usd: None,
                            overage_partial: false,
                            list_usd: None,
                            list_partial: false,
                        });
                        match price.usd {
                            None => entry.partial = true,
                            Some(usd) => {
                                entry.usd = Some(entry.usd.unwrap_or(0.0) + usd);
                                entry.estimated = entry.estimated || price.estimated;
                            }
                        }
                        if let Some(sub_usd) = price.subscription_usd {
                            entry.sub_usd = Some(entry.sub_usd.unwrap_or(0.0) + sub_usd);
                        }
                        match price.overage_usd {
                            None => entry.overage_partial = true,
                            Some(ov) => entry.overage_usd = Some(entry.overage_usd.unwrap_or(0.0) + ov),
                        }
                        match price.list_usd {
                            None => entry.list_partial = true,
                            Some(list) => entry.list_usd = Some(entry.list_usd.unwrap_or(0.0) + list),
                        }
                    }
                    run_usd.insert(r.id.clone(), price.usd);
                },
            );
        }
        Ok(())
    });

    MemoizedPrices {
        epoch,
        run_usd,
        tasks: task_prices,
    }
}

#[allow(clippy::too_many_arguments)]
fn subscription_part(
    r: &PricedRunRow,
    cm: Option<&CostModel>,
    worker_meta: Option<&WorkerMeta>,
    fallback_presets: &[OrchestratorPreset],
    windows_of_run: &HashMap<String, Vec<String>>,
    worker_windows: &HashMap<String, Vec<String>>,
    series: &HashMap<String, BTreeMap<String, Vec<Reading>>>,
    runs_by_worker: &HashMap<String, Vec<AttributionRun>>,
    attr_cache: &mut HashMap<(String, String), BTreeMap<String, Attribution>>,
    now: i64,
) -> SubscriptionLayer {
    let na = |reason: PriceReason, basis: String, plan: Option<&PlanRef>| SubscriptionLayer {
        usd: None,
        percent: None,
        estimated: false,
        unmeasured_ms: 0,
        reason,
        basis,
        plan_id: plan.map(|p| p.id.clone()),
        plan_label: plan.map(|p| p.label.clone()),
        plan_source: parse_plan_source(r.plan_source.as_deref()).or_else(|| plan.map(|p| p.source)),
        window_id: None,
        parallel_run_ids: Vec::new(),
    };

    let Some(cm_id) = r.cost_model_id.as_deref().filter(|s| !s.is_empty()) else {
        return na(
            PriceReason::NoPlan,
            "This run predates the cost-model column, so nothing knows what it was billed against."
                .to_string(),
            None,
        );
    };
    let Some(cm) = cm else {
        return na(
            PriceReason::NoPlan,
            format!("No cost model '{cm_id}' is loaded, so this run has no subscription to divide."),
            None,
        );
    };

    let own_windows: &[String] = windows_of_run
        .get(&r.id)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let own_window_refs: Vec<&str> = own_windows.iter().map(String::as_str).collect();

    let override_plan: Option<PlanOverride> = r
        .pricing_override_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<PlanOverride>(raw).ok())
        .filter(|ov| ov.monthly_usd.is_finite() && ov.monthly_usd >= 0.0);

    let plan = if let Some(ref ov) = override_plan {
        PlanRef {
            id: "custom".to_string(),
            label: ov.label.clone(),
            monthly_usd: ov.monthly_usd,
            priced: true,
            source: PlanSource::Override,
        }
    } else {
        let resolved = r
            .plan_id
            .as_deref()
            .and_then(|pid| cm.plan_by_id(pid))
            .or_else(|| {
                cm.resolve_plan(
                    worker_meta.and_then(|w| w.subscription_type.as_deref()),
                    &own_window_refs,
                )
            });
        match resolved {
            Some(p) => p,
            None => {
                return na(
                    PriceReason::NoPlan,
                    format!(
                        "{} declares no subscription plans, so there is no price to divide.",
                        cm.provider()
                    ),
                    None,
                );
            }
        }
    };

    if !plan.priced {
        return na(
            PriceReason::UnpricedPlan,
            format!(
                "{} has no subscription price to divide, so a run on it costs no measurable money.",
                plan.label
            ),
            Some(&plan),
        );
    }

    let pool = r.model.as_deref().and_then(|model| {
        let worker_presets = worker_meta.map(|w| w.presets.as_slice()).unwrap_or(&[]);
        resolve_model_pool(cm, model, worker_presets, fallback_presets)
    });

    let candidates: &[String] = if !own_windows.is_empty() {
        own_windows
    } else {
        worker_windows
            .get(&r.worker_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    };
    let candidate_refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    let windows = cm.billing_windows_for(&candidate_refs, pool.as_deref());
    if windows.is_empty() {
        return na(
            PriceReason::NoWindow,
            format!(
                "{} reported no billing window for this run, so there is nothing to take a fraction of.",
                cm.provider()
            ),
            Some(&plan),
        );
    }

    let mut usage: Vec<(BillingWindowRef, f64)> = Vec::new();
    let mut parallel: BTreeSet<String> = BTreeSet::new();
    let mut estimated = false;
    let mut saw_reset = false;
    let mut unmeasured_ms = 0i64;

    for w in windows {
        let key = (r.worker_id.clone(), w.id.clone());
        let attrs = attr_cache.entry(key.clone()).or_insert_with(|| {
            let worker_runs = runs_by_worker
                .get(&key.0)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let readings = series
                .get(&key.0)
                .and_then(|by_win| by_win.get(&key.1))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            attribute(worker_runs, readings, now, AttributeOptions::default())
        });
        let Some(a) = attrs.get(&r.id) else {
            continue;
        };
        if a.reason == AttributionReason::WindowReset {
            saw_reset = true;
            continue;
        }
        let Some(amount) = a.amount else {
            continue;
        };
        usage.push((w, amount));
        estimated = estimated || a.estimated;
        unmeasured_ms = unmeasured_ms.max(a.unmeasured_ms);
        for id in &a.parallel_run_ids {
            parallel.insert(id.clone());
        }
    }

    if usage.is_empty() {
        return if saw_reset {
            na(
                PriceReason::WindowReset,
                "The account’s weekly window rolled over while this run was in flight, so the difference either side of it is not a cost.".to_string(),
                Some(&plan),
            )
        } else {
            na(
                PriceReason::NoReading,
                "This run has no complete pair of window readings — one before it and one after it — so there is no difference to price.".to_string(),
                Some(&plan),
            )
        };
    }

    let PriceVerdict::Priced {
        value: usd,
        basis: raw_basis,
    } = cm.price_of_window_usage(&plan.id, &usage, override_plan.as_ref())
    else {
        return na(
            PriceReason::UnpricedPlan,
            format!("{} has no subscription price to divide.", plan.label),
            Some(&plan),
        );
    };

    let percent: f64 = usage.iter().map(|(_, p)| *p).sum();
    let window_id = usage
        .iter()
        .map(|(w, _)| w.id.as_str())
        .collect::<Vec<_>>()
        .join(" + ");
    let basis = if unmeasured_ms > 0 {
        format!(
            "{raw_basis} At least this much: {} of this run fell outside the window readings, and whatever it spent there is not in this number.",
            describe_gap(unmeasured_ms)
        )
    } else {
        raw_basis
    };
    let reason = if estimated && !parallel.is_empty() {
        PriceReason::SharedWindow
    } else {
        PriceReason::Measured
    };

    SubscriptionLayer {
        usd: Some(usd),
        percent: Some(percent),
        estimated,
        unmeasured_ms,
        reason,
        basis,
        plan_id: Some(plan.id),
        plan_label: Some(plan.label),
        plan_source: parse_plan_source(r.plan_source.as_deref()).or(Some(plan.source)),
        window_id: Some(window_id),
        parallel_run_ids: parallel.into_iter().collect(),
    }
}

fn overage_part(
    r: &PricedRunRow,
    cm: Option<&CostModel>,
    meters: &HashMap<String, BTreeMap<String, MeterSeries>>,
    runs_by_worker: &HashMap<String, Vec<AttributionRun>>,
    attr_cache: &mut HashMap<(String, String), BTreeMap<String, Attribution>>,
    now: i64,
) -> OverageLayer {
    let Some(by_meter) = meters.get(&r.worker_id).filter(|m| !m.is_empty()) else {
        return OverageLayer {
            usd: None,
            estimated: false,
            basis: "No spend meter has been read for this account, so nothing is known about money billed on top of the subscription.".to_string(),
            parallel_run_ids: Vec::new(),
            meters_count: 0,
        };
    };
    let meters_count = by_meter.len();
    let Some(cm) = cm else {
        return OverageLayer {
            usd: None,
            estimated: false,
            basis: "No cost model is loaded for this run, so its meters cannot be converted to dollars.".to_string(),
            parallel_run_ids: Vec::new(),
            meters_count,
        };
    };

    let mut usd = 0.0f64;
    let mut estimated = false;
    let mut parts: Vec<String> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    let mut parallel: BTreeSet<String> = BTreeSet::new();

    for m in by_meter.values() {
        let key = (r.worker_id.clone(), m.meter.id.clone());
        let attrs = attr_cache.entry(key.clone()).or_insert_with(|| {
            let worker_runs = runs_by_worker
                .get(&key.0)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            attribute(
                worker_runs,
                &m.readings,
                now,
                AttributeOptions {
                    direction: m.direction,
                    reset_threshold: None,
                },
            )
        });
        let Some(a) = attrs.get(&r.id) else {
            unknown.push(format!(
                "{} has no complete pair of readings around this run",
                m.meter.label
            ));
            continue;
        };
        let Some(amount) = a.amount else {
            unknown.push(if a.reason == AttributionReason::WindowReset {
                format!(
                    "{} was topped up or rolled over while this run was in flight",
                    m.meter.label
                )
            } else {
                format!(
                    "{} has no complete pair of readings around this run",
                    m.meter.label
                )
            });
            continue;
        };
        match cm.price_of_meter_usage(&m.meter, amount) {
            PriceVerdict::Priced { value, basis } => {
                usd += value;
                estimated = estimated || a.estimated;
                for id in &a.parallel_run_ids {
                    parallel.insert(id.clone());
                }
                parts.push(basis);
            }
            PriceVerdict::Unpriced { .. } => {
                unknown.push(format!(
                    "{} is metered in credits with no published dollar value",
                    m.meter.label
                ));
            }
        }
    }

    if !unknown.is_empty() {
        return OverageLayer {
            usd: None,
            estimated,
            basis: format!(
                "Directly-billed money is unknown for this run: {}.",
                unknown.join("; ")
            ),
            parallel_run_ids: parallel.into_iter().collect(),
            meters_count,
        };
    }

    OverageLayer {
        usd: Some(usd),
        estimated,
        basis: parts.join(" + "),
        parallel_run_ids: parallel.into_iter().collect(),
        meters_count,
    }
}

pub(crate) fn resolve_model_pool(
    cm: &CostModel,
    model_id: &str,
    worker_presets: &[OrchestratorPreset],
    fallback_presets: &[OrchestratorPreset],
) -> Option<String> {
    if let Some(pool) = cm
        .model_spec(model_id)
        .and_then(|s| s.pool)
        .or_else(|| cm.discovered_model_spec(model_id, Vec::new()).and_then(|s| s.pool))
    {
        return Some(pool);
    }
    if is_orchestrator_preset_id(Some(model_id)) {
        let preset = worker_presets
            .iter()
            .find(|p| p.id == model_id)
            .or_else(|| fallback_presets.iter().find(|p| p.id == model_id))?;
        for role_model in [&preset.planner_model, &preset.executor_model] {
            if let Some(pool) = cm
                .model_spec(role_model)
                .and_then(|s| s.pool)
                .or_else(|| cm.discovered_model_spec(role_model, Vec::new()).and_then(|s| s.pool))
            {
                return Some(pool);
            }
        }
    }
    None
}

fn parse_run_quota(raw: Option<&str>) -> Option<RunQuotaSnapshot> {
    let raw = raw?;
    let v: Value = serde_json::from_str(raw).ok()?;
    let sampled_at = v.get("sampledAt").and_then(Value::as_i64)?;
    let stale = v.get("stale").and_then(Value::as_bool).unwrap_or(false);
    let arr = v.get("windows").and_then(Value::as_array)?;
    let mut windows = Vec::with_capacity(arr.len());
    for item in arr {
        let id = item.get("id").and_then(Value::as_str)?.to_string();
        let label = item
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_string();
        let percent = item.get("percent").and_then(Value::as_f64)?;
        let group = item
            .get("group")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        windows.push(warmstart_cost::RunQuotaWindow {
            id,
            label,
            percent,
            group,
        });
    }
    Some(RunQuotaSnapshot {
        sampled_at,
        stale,
        windows,
    })
}

fn parse_plan_source(raw: Option<&str>) -> Option<PlanSource> {
    match raw? {
        "window_shape" => Some(PlanSource::WindowShape),
        "identity" => Some(PlanSource::Identity),
        "neighbour" => Some(PlanSource::Neighbour),
        "default" => Some(PlanSource::Default),
        "stored" => Some(PlanSource::Stored),
        "override" => Some(PlanSource::Override),
        _ => None,
    }
}

fn subscription_of(identity_json: Option<&str>) -> Option<String> {
    let raw = identity_json?;
    let v: Value = serde_json::from_str(raw).ok()?;
    v.get("subscriptionType")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

fn describe_gap(ms: i64) -> String {
    let seconds = ((ms as f64) / 1000.0).round().max(1.0) as i64;
    if seconds < 90 {
        format!("{seconds}s")
    } else {
        let minutes = ((seconds as f64) / 60.0).round() as i64;
        if minutes < 90 {
            format!("{minutes}m")
        } else {
            format!("{:.1}h", minutes as f64 / 60.0)
        }
    }
}

// --------------------------------------------------------------------------- run metadata stamping

/// Record which subscription plan a run is billed against.
/// Never overwrites `window_shape` or `override` verdicts (mirrors `stampPlan` in `src/daemon/tasks.ts`).
pub fn stamp_run_plan(state: &RpcState, run_id: &str, window_ids: &[&str]) {
    let row: Option<(String, Option<String>, Option<String>)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select worker_id, cost_model_id, plan_source from runs where id = ?",
            )?;
            let mut rows = stmt.query((run_id,))?;
            match rows.next()? {
                Some(r) => Ok(Some((r.get(0)?, r.get(1)?, r.get(2)?))),
                None => Ok(None),
            }
        })
        .ok()
        .flatten();
    let Some((worker_id, Some(cm_id), plan_source)) = row else {
        return;
    };
    if matches!(plan_source.as_deref(), Some("window_shape") | Some("override")) {
        return;
    }
    let catalog = effective_cost_models(state);
    let Some(cm) = catalog.get(&cm_id) else {
        return;
    };
    let identity_json: Option<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select identity_json from workers where id = ?")?;
            let mut rows = stmt.query((&worker_id,))?;
            match rows.next()? {
                Some(r) => Ok(r.get::<_, Option<String>>(0)?),
                None => Ok(None),
            }
        })
        .ok()
        .flatten();
    let raw = subscription_of(identity_json.as_deref());
    let Some(plan) = cm.resolve_plan(raw.as_deref(), window_ids) else {
        return;
    };
    let source_str = match plan.source {
        PlanSource::WindowShape => "window_shape",
        PlanSource::Identity => "identity",
        PlanSource::Neighbour => "neighbour",
        PlanSource::Default => "default",
        PlanSource::Stored => "stored",
        PlanSource::Override => "override",
    };
    let _ = state.db.write(|tx| {
        tx.execute(
            "update runs set plan_id = ?, plan_raw = ?, plan_source = ? where id = ?",
            (&plan.id, raw.as_deref(), source_str, run_id),
        )?;
        Ok(())
    });
}

/// Attach a `before` or `after` `RunQuota` snapshot to a run and upgrade its resolved plan.
pub fn set_run_quota(state: &RpcState, run_id: &str, which: &str, quota: Option<&Value>) {
    let column = if which == "before" {
        "quota_before_json"
    } else {
        "quota_after_json"
    };
    let serialized = quota.and_then(|q| serde_json::to_string(q).ok());
    let sql = format!("update runs set {column} = ? where id = ?");
    let _ = state.db.write(|tx| {
        tx.execute(&sql, (serialized.as_deref(), run_id))?;
        Ok(())
    });
    if let Some(q) = quota {
        let ids: Vec<&str> = q
            .get("windows")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|w| w.get("id").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default();
        if !ids.is_empty() {
            stamp_run_plan(state, run_id, &ids);
        }
    }
}

/// Read the latest quota snapshot for `worker_id` formatted as a `RunQuota` JSON object.
pub fn snapshot_to_run_quota_json(state: &RpcState, worker_id: &str, now: i64) -> Option<Value> {
    let snap = state.db.latest_quota_snapshot(worker_id).ok()??;
    if snap.windows.is_empty() {
        return None;
    }
    let dated = stamp_quota_freshness(snap, false, now);
    let windows: Vec<Value> = dated
        .snapshot
        .windows
        .iter()
        .map(quota_window_to_run_window)
        .collect();
    Some(json!({
        "windows": windows,
        "sampledAt": dated.snapshot.sampled_at,
        "stale": dated.stale,
    }))
}

fn quota_window_to_run_window(w: &QuotaWindow) -> Value {
    let mut obj = serde_json::Map::with_capacity(4);
    obj.insert("id".to_string(), json!(w.id));
    obj.insert("label".to_string(), json!(w.label));
    obj.insert("percent".to_string(), json!(w.percent));
    if let Some(ref g) = w.group {
        obj.insert("group".to_string(), json!(g));
    }
    Value::Object(obj)
}

/// Helper for computing per-run `cost_factors` used by `cost.report`.
pub fn compute_cost_factors(state: &RpcState) -> Value {
    let prices = snapshot(state);
    let catalog = effective_cost_models(state);

    struct Sample {
        adapter_id: Option<String>,
        model: Option<String>,
        warm: Option<bool>,
        priced: f64,
        usd: Option<f64>,
        assumed: bool,
    }

    struct RawFactorRow {
        id: String,
        adapter_id: Option<String>,
        model: Option<String>,
        cost_model_id: Option<String>,
        started_warm: Option<i64>,
        inp: i64,
        out: i64,
        cr: i64,
        cw: i64,
    }

    let raw_rows: Vec<RawFactorRow> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, adapter_id, model, cost_model_id, started_warm,
                        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens
                   from runs
                  where kind = 'work'
                    and outcome = 'completed'
                    and (input_tokens + output_tokens + cache_read_tokens + cache_write_tokens) > 0
                  order by started_at desc
                  limit 200",
            )?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(RawFactorRow {
                    id: r.get(0)?,
                    adapter_id: r.get(1)?,
                    model: r.get(2)?,
                    cost_model_id: r.get(3)?,
                    started_warm: r.get(4)?,
                    inp: r.get(5)?,
                    out: r.get(6)?,
                    cr: r.get(7)?,
                    cw: r.get(8)?,
                });
            }
            Ok(out)
        })
        .unwrap_or_default();

    let mut samples = Vec::with_capacity(raw_rows.len());
    for RawFactorRow {
        id,
        adapter_id,
        model,
        cost_model_id,
        started_warm,
        inp,
        out,
        cr,
        cw,
    } in raw_rows
    {
        let usage = warmstart_cost::RunUsage {
            input_tokens: inp.max(0) as u64,
            output_tokens: out.max(0) as u64,
            cache_read_tokens: cr.max(0) as u64,
            cache_write_tokens: cw.max(0) as u64,
        };
        let (priced, assumed) = if let Some(cm) = cost_model_id.as_deref().and_then(|c| catalog.get(c)) {
            let t = cm.price_run_tokens(usage);
            (t.tokens as f64, t.assumed)
        } else {
            let fallback = usage.input_tokens as f64
                + warmstart_cost::OUTPUT_MULTIPLE * usage.output_tokens as f64
                + warmstart_cost::ASSUMED_CACHE_READ * usage.cache_read_tokens as f64
                + warmstart_cost::ASSUMED_CACHE_WRITE * usage.cache_write_tokens as f64;
            (fallback.round(), true)
        };
        let usd = prices.run_usd(&id);
        samples.push(Sample {
            adapter_id,
            model,
            warm: started_warm.map(|v| v != 0),
            priced,
            usd,
            assumed,
        });
    }

    let shrink = |ratio: f64, n: usize| -> f64 {
        let k = 4.0f64;
        ((n as f64 * ratio + k) / (n as f64 + k)).clamp(0.1, 10.0)
    };
    let median_f64 = |vals: &[f64]| -> Option<f64> {
        if vals.is_empty() {
            return None;
        }
        let mut s = vals.to_vec();
        s.sort_by(f64::total_cmp);
        let mid = s.len() / 2;
        if s.len() % 2 == 1 {
            Some(s[mid])
        } else {
            Some((s[mid - 1] + s[mid]) / 2.0)
        }
    };

    let all_priced: Vec<f64> = samples.iter().map(|s| s.priced).collect();
    let global_priced = median_f64(&all_priced).unwrap_or(0.0);
    let all_usd: Vec<f64> = samples.iter().filter_map(|s| s.usd).collect();
    let global_usd = median_f64(&all_usd).unwrap_or(0.0);

    let mut groups: HashMap<(String, Option<String>), Vec<&Sample>> = HashMap::new();
    for s in &samples {
        let Some(ref aid) = s.adapter_id else {
            continue;
        };
        if s.model.is_some() {
            groups
                .entry((aid.clone(), s.model.clone()))
                .or_default()
                .push(s);
        }
        groups.entry((aid.clone(), None)).or_default().push(s);
    }

    const USD_MIN_SAMPLES: usize = 3;
    let mut keys: Vec<(usize, Value)> = Vec::with_capacity(groups.len());
    let mut factor_lookup: HashMap<(String, Option<String>), f64> = HashMap::new();

    for ((aid, model), list) in &groups {
        let pvals: Vec<f64> = list.iter().map(|s| s.priced).collect();
        let median_priced = median_f64(&pvals).unwrap_or(0.0).round();
        let uvals: Vec<f64> = list.iter().filter_map(|s| s.usd).collect();
        let median_usd = median_f64(&uvals);
        let from_usd =
            uvals.len() >= USD_MIN_SAMPLES && global_usd > 0.0 && median_usd.unwrap_or(0.0) > 0.0;
        let ratio = if from_usd {
            median_usd.unwrap_or(0.0) / global_usd
        } else if global_priced > 0.0 {
            median_priced / global_priced
        } else {
            1.0
        };
        let factor = shrink(ratio, if from_usd { uvals.len() } else { list.len() });
        factor_lookup.insert((aid.clone(), model.clone()), factor);
        let assumed = list.iter().any(|s| s.assumed);
        keys.push((
            list.len(),
            json!({
                "adapterId": aid,
                "model": model,
                "samples": list.len(),
                "medianPriced": median_priced,
                "medianUsd": median_usd,
                "usdSamples": uvals.len(),
                "learnedFrom": if from_usd { "usd" } else { "priced_tokens" },
                "ratio": ratio,
                "factor": factor,
                "assumed": assumed,
            }),
        ));
    }
    keys.sort_by_key(|a| std::cmp::Reverse(a.0));
    let keys_json: Vec<Value> = keys.into_iter().map(|(_, v)| v).collect();

    let factor_of = |aid: &str, model: Option<&str>| -> f64 {
        factor_lookup
            .get(&(aid.to_string(), model.map(ToOwned::to_owned)))
            .or_else(|| factor_lookup.get(&(aid.to_string(), None)))
            .copied()
            .unwrap_or(1.0)
    };

    let mut neutral_vals = Vec::new();
    let mut warm_vals = Vec::new();
    let mut cold_vals = Vec::new();
    for s in &samples {
        let Some(ref aid) = s.adapter_id else {
            continue;
        };
        let f = factor_of(aid, s.model.as_deref());
        let v = s.priced / f;
        neutral_vals.push(v);
        match s.warm {
            Some(true) => warm_vals.push(v),
            Some(false) => cold_vals.push(v),
            None => {}
        }
    }
    let mid_neutral = median_f64(&neutral_vals).unwrap_or(0.0);
    let warm_factor = if mid_neutral > 0.0 && !warm_vals.is_empty() {
        shrink(median_f64(&warm_vals).unwrap_or(0.0) / mid_neutral, warm_vals.len())
    } else {
        1.0
    };
    let cold_factor = if mid_neutral > 0.0 && !cold_vals.is_empty() {
        shrink(median_f64(&cold_vals).unwrap_or(0.0) / mid_neutral, cold_vals.len())
    } else {
        1.0
    };

    let mut usd_neutral = Vec::new();
    let mut raw_totals = Vec::new();
    for s in &samples {
        let divisor = match s.adapter_id.as_deref() {
            Some(aid) => {
                let wf = match s.warm {
                    Some(true) => warm_factor,
                    Some(false) => cold_factor,
                    None => 1.0,
                };
                factor_of(aid, s.model.as_deref()) * wf
            }
            None => 1.0,
        };
        raw_totals.push(s.priced / divisor);
        if let Some(u) = s.usd {
            usd_neutral.push(u / divisor);
        }
    }

    let neutral_priced = mid_neutral.round();
    let neutral_raw = median_f64(&raw_totals).unwrap_or(0.0).round();
    let neutral_usd = median_f64(&usd_neutral);
    let any_assumed = samples.iter().any(|s| s.assumed);

    json!({
        "keys": keys_json,
        "warmFactor": warm_factor,
        "coldFactor": cold_factor,
        "warmSamples": warm_vals.len(),
        "coldSamples": cold_vals.len(),
        "neutralPriced": neutral_priced,
        "neutralRaw": neutral_raw,
        "neutralUsd": neutral_usd,
        "samples": samples.len(),
        "usdSamples": all_usd.len(),
        "assumed": any_assumed,
    })
}

/// Latest spend meter reading per active worker for `cost.report`.
pub fn load_latest_spend_readings(state: &RpcState) -> Vec<Value> {
    let workers: Vec<(String, String)> = state
        .db
        .read(|conn| {
            let mut stmt =
                conn.prepare("select id, label from workers where retired_at is null order by label asc")?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get(0)?, r.get(1)?));
            }
            Ok(out)
        })
        .unwrap_or_default();

    let mut out = Vec::new();
    for (worker_id, label) in workers {
        let reading: Option<(i64, Option<String>, Vec<Value>)> = state
            .db
            .read(|conn| {
                let latest: Option<i64> = conn
                    .query_row(
                        "select max(sampled_at) from spend_samples where worker_id = ?",
                        (&worker_id,),
                        |r| r.get(0),
                    )
                    .ok()
                    .flatten();
                let Some(ts) = latest else {
                    return Ok(None);
                };
                let mut stmt = conn.prepare(
                    "select meter_id, label, unit, balance, direction, usd_per_unit, error
                       from spend_samples
                      where worker_id = ? and sampled_at = ?
                      order by meter_id asc",
                )?;
                let mut rows = stmt.query((&worker_id, ts))?;
                let mut meters = Vec::new();
                let mut unavailable = false;
                let mut last_error: Option<String> = None;
                while let Some(r) = rows.next()? {
                    let meter_id: String = r.get(0)?;
                    let m_label: String = r.get(1)?;
                    let unit: String = r.get(2)?;
                    let balance: Option<f64> = r.get(3)?;
                    let direction: String = r.get(4)?;
                    let usd_per_unit: Option<f64> = r.get(5)?;
                    let err: Option<String> = r.get(6)?;
                    if last_error.is_none() && err.is_some() {
                        last_error = err;
                    }
                    if meter_id.is_empty() {
                        unavailable = true;
                        continue;
                    }
                    meters.push(json!({
                        "id": meter_id,
                        "label": m_label,
                        "unit": unit,
                        "balance": balance,
                        "direction": direction,
                        "usdPerUnit": usd_per_unit,
                    }));
                }
                if unavailable {
                    meters.clear();
                }
                Ok(Some((ts, last_error, meters)))
            })
            .ok()
            .flatten();

        if let Some((sampled_at, error, meters)) = reading {
            out.push(json!({
                "workerId": worker_id,
                "label": label,
                "meters": meters,
                "sampledAt": sampled_at,
                "error": error,
            }));
        }
    }
    out
}
