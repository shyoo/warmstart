//! Pure quota, pool, subscription, and model-choice helpers from `src/shared/tasks.ts`.

use crate::modelroutes::{
    model_offered, pair_with_tags, route_effort_for, ModelRoute, WorkerRouteView,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use warmstart_protocol::{QuotaSnapshot, QuotaWindow};

pub use crate::quotapace::window_duration_ms as effective_window_duration;

/// The share of a five-hour window past which this fleet stops starting new work on an account.
pub const WINDOW_HIGH_WATER: f64 = 92.0;

/// The share of a 7-day (weekly) window past which this fleet stops starting new work
/// or reserves compaction on an account.
pub const WINDOW_7D_HIGH_WATER: f64 = 97.0;

/// The percentage at which the provider has nothing left to sell on this window.
pub const WINDOW_EXHAUSTED: f64 = 100.0;

/// Beyond this, a reading is reported but must not be treated as the current state of the window.
pub const QUOTA_STALE_AFTER_MS: i64 = 15 * 60 * 1000;

pub fn is_weekly_window(id: Option<&str>, label: Option<&str>) -> bool {
    let id_lower = id.unwrap_or("").to_lowercase();
    let label_lower = label.unwrap_or("").to_lowercase();
    id_lower.contains("weekly")
        || id_lower.contains("7d")
        || label_lower.contains("weekly")
        || label_lower.contains("7d")
}

pub fn window_high_water(id: Option<&str>, label: Option<&str>) -> f64 {
    if is_weekly_window(id, label) {
        WINDOW_7D_HIGH_WATER
    } else {
        WINDOW_HIGH_WATER
    }
}

/// Convenience helper for a `QuotaWindow`.
pub fn window_high_water_of(window: Option<&QuotaWindow>) -> f64 {
    match window {
        Some(w) => window_high_water(Some(&w.id), Some(&w.label)),
        None => WINDOW_HIGH_WATER,
    }
}

/// Has this window been spent outright? See `WINDOW_EXHAUSTED`.
pub fn window_exhausted(percent: f64) -> bool {
    percent >= WINDOW_EXHAUSTED
}

/// A window that has already turned over, and therefore counts nothing.
pub fn window_expired(window: &QuotaWindow, now_ms: i64) -> bool {
    window.resets_at.is_some_and(|r| r <= now_ms)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockingWindow {
    pub window: QuotaWindow,
    pub threshold: f64,
    pub deficit: f64,
    pub exhausted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolVerdict {
    pub active: Vec<QuotaWindow>,
    pub turned_over: bool,
    pub blocking: Option<BlockingWindow>,
}

/// Does this pool's reading refuse new work, and on which window?
pub fn pool_verdict(windows: &[QuotaWindow], now_ms: i64) -> PoolVerdict {
    let mut active = Vec::new();
    let mut turned_over = false;
    let mut blocking: Option<BlockingWindow> = None;

    for window in windows {
        if window_expired(window, now_ms) {
            turned_over = true;
            continue;
        }
        active.push(window.clone());
        let threshold = window_high_water_of(Some(window));
        if window.percent < threshold {
            continue;
        }
        let deficit = window.percent - threshold;
        let exhausted = window_exhausted(window.percent);
        let better = match &blocking {
            None => true,
            Some(prev) => {
                (exhausted && !prev.exhausted)
                    || (exhausted == prev.exhausted && deficit > prev.deficit)
            }
        };
        if better {
            blocking = Some(BlockingWindow {
                window: window.clone(),
                threshold,
                deficit,
                exhausted,
            });
        }
    }

    PoolVerdict {
        active,
        turned_over,
        blocking,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaFreshnessInput {
    pub sampled_at: i64,
    #[serde(default)]
    pub windows: Vec<Value>,
    #[serde(default)]
    pub stale: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaFreshness {
    pub age_ms: i64,
    pub stale: bool,
}

/// How old this reading is *now*, and whether anything may still be believed about it.
pub fn quota_freshness(quota: Option<&QuotaFreshnessInput>, now_ms: i64) -> QuotaFreshness {
    let Some(q) = quota else {
        return QuotaFreshness {
            age_ms: 0,
            stale: true,
        };
    };
    quota_freshness_parts(q.sampled_at, q.windows.len(), q.stale, now_ms)
}

/// Freshness calculation when the caller already holds `(sampled_at, windows_len, stale)`.
pub fn quota_freshness_parts(
    sampled_at: i64,
    windows_len: usize,
    stale: Option<bool>,
    now_ms: i64,
) -> QuotaFreshness {
    let age_ms = (now_ms - sampled_at).max(0);
    QuotaFreshness {
        age_ms,
        stale: stale.unwrap_or(false) || windows_len == 0 || age_ms > QUOTA_STALE_AFTER_MS,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionIdentityView {
    #[serde(default)]
    pub subscription_expired: Option<bool>,
    #[serde(default)]
    pub subscription_type: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionHealthView {
    #[serde(default)]
    pub subscription_expired: Option<bool>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionWorkerView {
    #[serde(default)]
    pub identity: Option<SubscriptionIdentityView>,
    #[serde(default)]
    pub health: Option<SubscriptionHealthView>,
}

/// Does this account have an expired or disabled subscription?
pub fn is_worker_subscription_expired(
    identity_expired: Option<bool>,
    health_expired: Option<bool>,
    subscription_type: Option<&str>,
    health_reason: Option<&str>,
) -> bool {
    if identity_expired == Some(true) || health_expired == Some(true) {
        return true;
    }
    if subscription_type == Some("expired") {
        return true;
    }
    let reason = health_reason.unwrap_or("").to_lowercase();
    reason.contains("disabled claude subscription access")
        || reason.contains("subscription has expired")
        || reason.contains("subscription expired")
        || reason.contains("subscription access for claude code")
}

pub fn is_worker_view_subscription_expired(worker: &SubscriptionWorkerView) -> bool {
    is_worker_subscription_expired(
        worker.identity.as_ref().and_then(|i| i.subscription_expired),
        worker.health.as_ref().and_then(|h| h.subscription_expired),
        worker
            .identity
            .as_ref()
            .and_then(|i| i.subscription_type.as_deref()),
        worker.health.as_ref().and_then(|h| h.reason.as_deref()),
    )
}

/// The five-hour window that governs *this* model pool, on a provider that meters more than one pool.
pub fn session_window_for<'a>(
    windows: &'a [QuotaWindow],
    pool: Option<&str>,
) -> Option<&'a QuotaWindow> {
    let fallback = windows.iter().find(|w| w.id == "session" || w.id == "5h");
    let Some(pool) = pool.filter(|p| !p.is_empty()) else {
        return fallback;
    };
    let mine = windows.iter().find(|w| {
        (w.id.starts_with("5h") || w.id == "session")
            && w.group.as_deref().is_some_and(|g| g.contains(pool))
    });
    mine.or(fallback)
}

/// All quota windows that apply to a given pool (e.g. 5h and 7d for `gemini` or `claude`).
pub fn windows_for_pool(windows: &[QuotaWindow], pool: Option<&str>) -> Vec<QuotaWindow> {
    let ungrouped_or_all = || -> Vec<QuotaWindow> {
        let ungrouped: Vec<QuotaWindow> = windows
            .iter()
            .filter(|w| w.group.as_deref().is_none_or(str::is_empty))
            .cloned()
            .collect();
        if !ungrouped.is_empty() {
            ungrouped
        } else {
            windows.to_vec()
        }
    };

    let Some(pool) = pool.filter(|p| !p.is_empty()) else {
        return ungrouped_or_all();
    };
    let matched: Vec<QuotaWindow> = windows
        .iter()
        .filter(|w| w.group.as_deref().is_some_and(|g| g.contains(pool)))
        .cloned()
        .collect();
    if !matched.is_empty() {
        matched
    } else {
        ungrouped_or_all()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelSource {
    Task,
    Worker,
    Cli,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedModelChoice {
    pub model: Option<String>,
    pub model_source: ModelSource,
    pub effort: Option<String>,
    pub effort_source: ModelSource,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelChoiceConstraints {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub models_by_worker: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub efforts_by_worker: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub model_tags: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelChoiceWorker {
    #[serde(default)]
    pub id: Option<String>,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    #[serde(default)]
    pub default_models: Option<BTreeMap<String, Option<String>>>,
    #[serde(default)]
    pub default_efforts: Option<BTreeMap<String, Option<String>>>,
    #[serde(default)]
    pub model_routes: Option<Vec<ModelRoute>>,
    #[serde(default)]
    pub identity: Option<crate::modelroutes::WorkerRouteIdentity>,
    #[serde(default)]
    pub orchestrator_presets: Option<Vec<crate::orchestrator::OrchestratorPreset>>,
}

/// Look up the per-pool default effort configured for `model` on a multi-pool worker.
pub fn pool_default_effort(
    default_models: Option<&BTreeMap<String, Option<String>>>,
    default_efforts: Option<&BTreeMap<String, Option<String>>>,
    selected_pool: Option<&str>,
    model: Option<&str>,
) -> Option<String> {
    let efforts = default_efforts?;
    if let Some(pool) = selected_pool {
        if let Some(e) = efforts
            .get(pool)
            .and_then(|v| v.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(e.to_string());
        }
    }
    let model = model.map(str::trim).filter(|s| !s.is_empty())?;
    let models = default_models?;
    for (pool, m) in models {
        if m.as_deref().map(str::trim) != Some(model) {
            continue;
        }
        if let Some(e) = efforts
            .get(pool)
            .and_then(|v| v.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(e.to_string());
        }
    }
    None
}

/// Task, then worker (with budget-aware balance across pools when configured), then whatever the CLI does on its own.
pub fn resolve_model_choice(
    constraints: Option<&ModelChoiceConstraints>,
    worker: Option<&ModelChoiceWorker>,
    selectable_effort: bool,
    quota: Option<&QuotaSnapshot>,
) -> ResolvedModelChoice {
    let worker_id = worker.and_then(|w| w.id.as_deref()).filter(|s| !s.is_empty());
    let worker_specific_model = worker_id.and_then(|id| {
        constraints
            .and_then(|c| c.models_by_worker.as_ref())
            .and_then(|m| m.get(id))
            .filter(|s| !s.is_empty())
            .cloned()
    });
    let model = worker_specific_model
        .or_else(|| constraints.and_then(|c| c.model.clone()).filter(|s| !s.is_empty()));

    let route_view = worker.map(|w| WorkerRouteView {
        label: None,
        model_routes: w.model_routes.clone(),
        default_model: w.default_model.clone(),
        default_effort: w.default_effort.clone(),
        default_models: w.default_models.clone(),
        identity: w.identity.clone(),
        orchestrator_presets: w.orchestrator_presets.clone(),
    });

    let mut worker_model: Option<String> = None;
    let mut selected_pool: Option<&str> = None;
    if let Some(dm) = worker.and_then(|w| w.default_models.as_ref()) {
        let pool_entries: Vec<(&str, &str)> = dm
            .iter()
            .filter_map(|(k, v)| {
                let val = v.as_deref()?.trim();
                if val.is_empty() {
                    None
                } else {
                    Some((k.as_str(), v.as_deref().unwrap()))
                }
            })
            .collect();
        if pool_entries.len() == 1 {
            selected_pool = Some(pool_entries[0].0);
            worker_model = Some(pool_entries[0].1.to_string());
        } else if pool_entries.len() > 1 {
            if let Some(q) = quota.filter(|q| !q.windows.is_empty()) {
                let mut best: Option<(&str, f64, bool, &str)> = None;
                for &(pool, m) in &pool_entries {
                    let wins = windows_for_pool(&q.windows, Some(pool));
                    let worst_win = wins.iter().fold(None::<&QuotaWindow>, |worst, w| {
                        match worst {
                            None => Some(w),
                            Some(prev) if w.percent > prev.percent => Some(w),
                            Some(prev) => Some(prev),
                        }
                    });
                    let percent = worst_win.map_or(0.0, |w| w.percent);
                    let blocked =
                        worst_win.is_some_and(|w| w.percent >= window_high_water_of(Some(w)));
                    let replace = match best {
                        None => true,
                        Some((_, _, prev_blocked, _)) if prev_blocked && !blocked => true,
                        Some((_, prev_pct, prev_blocked, _))
                            if prev_blocked == blocked && percent < prev_pct =>
                        {
                            true
                        }
                        _ => false,
                    };
                    if replace {
                        best = Some((pool, percent, blocked, m));
                    }
                }
                if let Some((pool, _, _, m)) = best {
                    selected_pool = Some(pool);
                    worker_model = Some(m.to_string());
                } else {
                    selected_pool = Some(pool_entries[0].0);
                    worker_model = Some(pool_entries[0].1.to_string());
                }
            } else {
                let fallback_model = worker.and_then(|w| w.default_model.as_deref());
                if let Some((pool, m)) = fallback_model
                    .and_then(|fm| pool_entries.iter().copied().find(|&(_, m)| m == fm))
                {
                    selected_pool = Some(pool);
                    worker_model = Some(m.to_string());
                } else if let Some(fm) = fallback_model {
                    worker_model = Some(fm.to_string());
                } else {
                    selected_pool = Some(pool_entries[0].0);
                    worker_model = Some(pool_entries[0].1.to_string());
                }
            }
        }
    }

    if worker_model.is_none() {
        worker_model = worker.and_then(|w| w.default_model.clone());
    }
    if let Some(ref wm) = worker_model {
        if !model_offered(route_view.as_ref(), Some(wm)) {
            worker_model = None;
        }
    }

    let resolved_model = model.clone().or_else(|| worker_model.clone());
    let model_source = if model.is_some() {
        ModelSource::Task
    } else if worker_model.is_some() {
        ModelSource::Worker
    } else {
        ModelSource::Cli
    };

    if !selectable_effort
        || crate::orchestrator::is_orchestrator_model_id(resolved_model.as_deref())
    {
        return ResolvedModelChoice {
            model: resolved_model,
            model_source,
            effort: None,
            effort_source: ModelSource::Cli,
        };
    }

    let worker_specific_effort = worker_id.and_then(|id| {
        constraints
            .and_then(|c| c.efforts_by_worker.as_ref())
            .and_then(|m| m.get(id))
            .filter(|s| !s.is_empty())
            .cloned()
    });
    let asked = worker_specific_effort
        .or_else(|| constraints.and_then(|c| c.effort.clone()).filter(|s| !s.is_empty()));

    let class_pair = match (
        constraints
            .and_then(|c| c.model_tags.as_deref())
            .filter(|t| !t.is_empty()),
        resolved_model.as_deref(),
    ) {
        (Some(tags), Some(rm)) => pair_with_tags(route_view.as_ref(), Some(rm), asked.as_deref(), tags),
        _ => None,
    };

    let effort = match (
        class_pair.as_ref().and_then(|p| p.effort.as_deref()),
        asked.as_deref(),
    ) {
        (Some(cp_eff), Some(a)) if a != cp_eff => None,
        (Some(_), None) => None,
        _ => asked.clone(),
    };

    let worker_effort = class_pair
        .and_then(|p| p.effort)
        .or_else(|| {
            pool_default_effort(
                worker.and_then(|w| w.default_models.as_ref()),
                worker.and_then(|w| w.default_efforts.as_ref()),
                if model.is_none() { selected_pool } else { None },
                resolved_model.as_deref(),
            )
        })
        .or_else(|| {
            if resolved_model.is_some()
                && resolved_model == worker.and_then(|w| w.default_model.clone())
            {
                worker.and_then(|w| w.default_effort.clone())
            } else {
                None
            }
        })
        .or_else(|| route_effort_for(route_view.as_ref(), resolved_model.as_deref()))
        .or_else(|| worker.and_then(|w| w.default_effort.clone()));

    let final_effort = effort.clone().or_else(|| worker_effort.clone());
    let effort_source = if effort.is_some() {
        ModelSource::Task
    } else if worker_effort.is_some() {
        ModelSource::Worker
    } else {
        ModelSource::Cli
    };

    ResolvedModelChoice {
        model: resolved_model,
        model_source,
        effort: final_effort,
        effort_source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_798_225_200_000;
    const FIVE_HOURS: i64 = 5 * 3_600_000;

    fn win(id: &str, label: &str, percent: f64, resets_at: Option<i64>) -> QuotaWindow {
        QuotaWindow {
            id: id.to_string(),
            label: label.to_string(),
            percent,
            resets_at,
            group: None,
            duration_ms: None,
        }
    }

    #[test]
    fn pool_verdict_gates_and_exhaustion() {
        let empty = pool_verdict(&[], NOW);
        assert!(empty.blocking.is_none());
        assert!(empty.active.is_empty());
        assert!(!empty.turned_over);

        assert_eq!(
            pool_verdict(&[win("5h", "GPT 5h", 95.0, Some(NOW + FIVE_HOURS))], NOW)
                .blocking
                .unwrap()
                .threshold,
            92.0
        );
        assert!(
            pool_verdict(&[win("7d", "GPT 7d", 95.0, Some(NOW + FIVE_HOURS))], NOW)
                .blocking
                .is_none()
        );
        assert_eq!(
            pool_verdict(&[win("7d", "GPT 7d", 98.0, Some(NOW + FIVE_HOURS))], NOW)
                .blocking
                .unwrap()
                .threshold,
            97.0
        );

        assert!(
            !pool_verdict(&[win("5h", "GPT 5h", 99.9, Some(NOW + FIVE_HOURS))], NOW)
                .blocking
                .unwrap()
                .exhausted
        );
        assert!(
            pool_verdict(&[win("5h", "GPT 5h", 100.0, Some(NOW + FIVE_HOURS))], NOW)
                .blocking
                .unwrap()
                .exhausted
        );

        // Expired window drops and sets turned_over
        let expired = pool_verdict(&[win("5h", "GPT 5h", 100.0, Some(NOW - 1000))], NOW);
        assert!(expired.blocking.is_none());
        assert!(expired.active.is_empty());
        assert!(expired.turned_over);

        // Exhausted beats higher deficit
        let mixed = pool_verdict(
            &[
                win("5h", "GPT 5h", 96.0, Some(NOW + FIVE_HOURS)),
                win("7d", "GPT 7d", 100.0, Some(NOW + FIVE_HOURS)),
            ],
            NOW,
        );
        let b = mixed.blocking.unwrap();
        assert_eq!(b.window.label, "GPT 7d");
        assert!(b.exhausted);
    }

    #[test]
    fn quota_freshness_respects_age_empty_and_flag() {
        let none = quota_freshness(None, NOW);
        assert!(none.stale);
        assert_eq!(none.age_ms, 0);

        let fresh = quota_freshness_parts(NOW - 60_000, 1, None, NOW);
        assert!(!fresh.stale);
        assert_eq!(fresh.age_ms, 60_000);

        let boundary = quota_freshness_parts(NOW - QUOTA_STALE_AFTER_MS, 1, None, NOW);
        assert!(!boundary.stale);

        let old = quota_freshness_parts(NOW - QUOTA_STALE_AFTER_MS - 1, 1, None, NOW);
        assert!(old.stale);

        let empty_wins = quota_freshness_parts(NOW - 1000, 0, Some(false), NOW);
        assert!(empty_wins.stale);

        let flagged = quota_freshness_parts(NOW - 1000, 1, Some(true), NOW);
        assert!(flagged.stale);
    }

    #[test]
    fn session_and_pool_window_selection() {
        let windows = vec![
            QuotaWindow {
                id: "5h".into(),
                label: "Busy 5h".into(),
                percent: 96.0,
                resets_at: None,
                group: Some("claude-and-gpt".into()),
                duration_ms: None,
            },
            QuotaWindow {
                id: "5h:gemini".into(),
                label: "Gemini 5h".into(),
                percent: 4.0,
                resets_at: None,
                group: Some("gemini".into()),
                duration_ms: None,
            },
            QuotaWindow {
                id: "weekly:gemini".into(),
                label: "Gemini 7d".into(),
                percent: 12.0,
                resets_at: None,
                group: Some("gemini".into()),
                duration_ms: None,
            },
        ];
        assert_eq!(session_window_for(&windows, Some("gemini")).unwrap().percent, 4.0);
        assert_eq!(session_window_for(&windows, Some("claude")).unwrap().percent, 96.0);
        assert_eq!(session_window_for(&windows, None).unwrap().percent, 96.0);
        assert_eq!(windows_for_pool(&windows, Some("gemini")).len(), 2);
    }

    #[test]
    fn resolve_model_choice_drops_effort_for_orchestrator_models() {
        let worker = ModelChoiceWorker {
            id: Some("w-agy".into()),
            default_model: Some("claude-opus-5-5".into()),
            default_effort: Some("medium".into()),
            ..Default::default()
        };
        for model in [
            "orchestrator:neon-high-orchestrator",
            "gemini-pro-orchestrator",
            "gemini-pro-orchestrator-neon",
        ] {
            let constraints = ModelChoiceConstraints {
                model: Some(model.into()),
                effort: Some("high".into()),
                ..Default::default()
            };
            let resolved = resolve_model_choice(Some(&constraints), Some(&worker), true, None);
            assert_eq!(resolved.model.as_deref(), Some(model));
            assert_eq!(resolved.model_source, ModelSource::Task);
            assert_eq!(resolved.effort, None, "effort must be None for {model}");
            assert_eq!(resolved.effort_source, ModelSource::Cli);

            // Even with no task-level effort pin, worker.default_effort must not leak onto orchestrators.
            let no_pin_effort = ModelChoiceConstraints {
                model: Some(model.into()),
                ..Default::default()
            };
            let r2 = resolve_model_choice(Some(&no_pin_effort), Some(&worker), true, None);
            assert_eq!(r2.effort, None, "worker default effort must not leak onto {model}");
            assert_eq!(r2.effort_source, ModelSource::Cli);
        }
    }

    #[test]
    fn resolve_model_choice_uses_independent_default_efforts_per_pool() {
        let mut default_models = BTreeMap::new();
        default_models.insert("gemini".into(), Some("gemini-4-helium".into()));
        default_models.insert("claude".into(), Some("claude-opus-5-5".into()));
        let mut default_efforts = BTreeMap::new();
        default_efforts.insert("gemini".into(), Some("high".into()));
        default_efforts.insert("claude".into(), Some("medium".into()));
        let worker = ModelChoiceWorker {
            id: Some("w-agy".into()),
            default_model: Some("gemini-4-helium".into()),
            default_effort: Some("high".into()),
            default_models: Some(default_models),
            default_efforts: Some(default_efforts),
            ..Default::default()
        };

        // Quota prefers Gemini -> high effort.
        let q_gemini = QuotaSnapshot {
            worker_id: "w-agy".into(),
            windows: vec![
                QuotaWindow {
                    id: "gemini_7d".into(),
                    label: "Gemini 7d".into(),
                    percent: 10.0,
                    resets_at: None,
                    group: Some("gemini".into()),
                    duration_ms: None,
                },
                QuotaWindow {
                    id: "claude_7d".into(),
                    label: "Claude 7d".into(),
                    percent: 80.0,
                    resets_at: None,
                    group: Some("claude".into()),
                    duration_ms: None,
                },
            ],
            sampled_at: NOW,
            source: warmstart_protocol::QuotaSource::Cli,
            error: None,
            vendor_silent: None,
        };
        let r_gemini = resolve_model_choice(None, Some(&worker), true, Some(&q_gemini));
        assert_eq!(r_gemini.model.as_deref(), Some("gemini-4-helium"));
        assert_eq!(r_gemini.effort.as_deref(), Some("high"));

        // Quota prefers Claude -> medium effort (not Gemini's high).
        let q_claude = QuotaSnapshot {
            worker_id: "w-agy".into(),
            windows: vec![
                QuotaWindow {
                    id: "gemini_7d".into(),
                    label: "Gemini 7d".into(),
                    percent: 90.0,
                    resets_at: None,
                    group: Some("gemini".into()),
                    duration_ms: None,
                },
                QuotaWindow {
                    id: "claude_7d".into(),
                    label: "Claude 7d".into(),
                    percent: 10.0,
                    resets_at: None,
                    group: Some("claude".into()),
                    duration_ms: None,
                },
            ],
            sampled_at: NOW,
            source: warmstart_protocol::QuotaSource::Cli,
            error: None,
            vendor_silent: None,
        };
        let r_claude = resolve_model_choice(None, Some(&worker), true, Some(&q_claude));
        assert_eq!(r_claude.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(r_claude.effort.as_deref(), Some("medium"));

        // Explicit pin to Claude pool default with no effort -> medium effort.
        let pin_claude = ModelChoiceConstraints {
            model: Some("claude-opus-5-5".into()),
            ..Default::default()
        };
        let r_pin = resolve_model_choice(Some(&pin_claude), Some(&worker), true, None);
        assert_eq!(r_pin.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(r_pin.effort.as_deref(), Some("medium"));
    }
}
