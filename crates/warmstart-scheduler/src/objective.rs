//! Objective weight vector resolution and its EXACTLY TWO consumers (`weights` and `policy`).
//!
//! Ported from `src/daemon/objective.ts`. No other module may inspect `objective.{cost,velocity,quality}`
//! directly to branch on a mode name — everything flows through [`weights`] (Consumer 1) or
//! [`policy`] (Consumer 2).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use warmstart_core::routing::{WeightName, WEIGHT_NAMES};
use warmstart_protocol::{Objective, ObjectivePreset};

/// Global default objective (`Balanced`: cost 0.3, velocity 0.3, quality 0.4).
pub const DEFAULT_OBJECTIVE: Objective = Objective {
    cost: 0.3,
    velocity: 0.3,
    quality: 0.4,
};

/// Default prompt-cache TTL when a provider declares none (60 minutes, Anthropic's span).
pub const DEFAULT_CACHE_TTL_MS: i64 = 60 * 60 * 1_000;

/// Scale an objective vector so its non-negative components sum to `1.0`.
/// Falls back to [`DEFAULT_OBJECTIVE`] if the sum is non-positive or non-finite.
pub fn normalise_objective(obj: Objective) -> Objective {
    let c = if obj.cost.is_finite() { obj.cost.max(0.0) } else { 0.0 };
    let v = if obj.velocity.is_finite() { obj.velocity.max(0.0) } else { 0.0 };
    let q = if obj.quality.is_finite() { obj.quality.max(0.0) } else { 0.0 };
    let sum = c + v + q;
    if sum <= 0.0 || !sum.is_finite() {
        return DEFAULT_OBJECTIVE;
    }
    Objective {
        cost: c / sum,
        velocity: v / sum,
        quality: q / sum,
    }
}

/// Match an objective vector to a built-in preset within floating-point tolerance.
pub fn preset_of(obj: Objective) -> Option<ObjectivePreset> {
    let norm = normalise_objective(obj);
    let presets = [
        ObjectivePreset::Economy,
        ObjectivePreset::Balanced,
        ObjectivePreset::Velocity,
        ObjectivePreset::Quality,
    ];
    for preset in presets {
        let p = preset.weights();
        if (norm.cost - p.cost).abs() < 1e-3
            && (norm.velocity - p.velocity).abs() < 1e-3
            && (norm.quality - p.quality).abs() < 1e-3
        {
            return Some(preset);
        }
    }
    None
}

/// Global default -> project override -> task override.
pub fn resolve_objective(
    project: Option<Objective>,
    task: Option<Objective>,
    fallback: Objective,
) -> Objective {
    task.map(normalise_objective)
        .or_else(|| project.map(normalise_objective))
        .unwrap_or_else(|| normalise_objective(fallback))
}

// ---------------------------------------------------------------------------- Consumer 1: weights

/// The 12 routing weights derived strictly from an `Objective` vector.
/// Matches `WEIGHT_FORMULAS` in `warmstart_core::routing` (`Routing Model v1.3`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Weights {
    pub cache_warmth: f64,
    pub context_held: f64,
    pub context_rot: f64,
    pub project_switch: f64,
    pub quota_risk: f64,
    pub cold: f64,
    pub capability_fit: f64,
    pub pace: f64,
    pub fitness: f64,
    pub price: f64,
    pub prepaid: f64,
    pub quota_pace: f64,
}

impl Weights {
    pub fn weight_for(&self, name: WeightName) -> f64 {
        match name {
            WeightName::CacheWarmth => self.cache_warmth,
            WeightName::ContextHeld => self.context_held,
            WeightName::ContextRot => self.context_rot,
            WeightName::ProjectSwitch => self.project_switch,
            WeightName::QuotaRisk => self.quota_risk,
            WeightName::Cold => self.cold,
            WeightName::CapabilityFit => self.capability_fit,
            WeightName::Pace => self.pace,
            WeightName::Fitness => self.fitness,
            WeightName::Price => self.price,
            WeightName::Prepaid => self.prepaid,
            WeightName::QuotaPace => self.quota_pace,
        }
    }

    pub fn as_map(&self) -> BTreeMap<String, f64> {
        let mut map = BTreeMap::new();
        for name in WEIGHT_NAMES {
            map.insert(name.as_str().to_string(), self.weight_for(name));
        }
        map
    }
}

/// Published weight formulas keyed by camelCase term name.
pub fn weight_formulas_map() -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for name in WEIGHT_NAMES {
        map.insert(name.as_str().to_string(), name.formula().to_string());
    }
    map
}

/// Consumer 1 of the objective vector: compute all 12 continuous routing weights.
pub fn weights(objective: Objective) -> Weights {
    let Objective {
        cost,
        velocity,
        quality,
    } = objective;
    Weights {
        cache_warmth: 1.0 + 2.2 * cost - 0.6 * velocity,
        context_held: 0.8 + 1.0 * cost + 0.4 * quality,
        context_rot: 0.6 + 1.6 * quality,
        project_switch: 0.3 + 0.6 * cost,
        quota_risk: 0.5 + 1.2 * cost,
        cold: 0.8 + 2.0 * cost - 0.7 * velocity,
        capability_fit: 0.7 + 1.3 * quality,
        pace: 0.3 + 1.7 * velocity,
        fitness: 0.4 + 1.6 * quality,
        price: 0.5 + 2.0 * cost,
        prepaid: 0.6 + 2.0 * cost,
        quota_pace: 0.5 + 1.0 * cost,
    }
}

// ---------------------------------------------------------------------------- Consumer 2: policy

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationDefault {
    Auto,
    Required,
    NotRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostPolicy {
    pub keepalive_floor_ms: i64,
    pub compact_threshold_ms: i64,
    pub preempt_margin_ms: i64,
    pub concurrency_multiplier: u32,
    pub verification_default: VerificationDefault,
    pub keepalive_when_quota_unknown: bool,
}

/// Consumer 2 of the objective vector: cache, compaction, preemption, and verification policy.
pub fn policy(objective: Objective, cache_ttl_ms: i64) -> CostPolicy {
    let Objective {
        cost,
        velocity,
        quality,
    } = objective;
    let keepalive_floor_ms = (cache_ttl_ms - 5 * 60 * 1_000).max(0);
    let compact_threshold_ms = ((2.0 * 60.0 - 35.0 * cost + 40.0 * velocity) * 60.0 * 1_000.0) as i64;
    let preempt_margin_ms = ((8.0 + 14.0 * cost + 6.0 * quality - 4.0 * velocity) * 60.0 * 1_000.0) as i64;
    let concurrency_multiplier = if velocity > 0.5 { 2 } else { 1 };
    let verification_default = if quality > 0.5 {
        VerificationDefault::Required
    } else {
        VerificationDefault::Auto
    };
    CostPolicy {
        keepalive_floor_ms,
        compact_threshold_ms,
        preempt_margin_ms,
        concurrency_multiplier,
        verification_default,
        keepalive_when_quota_unknown: velocity > 0.4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use warmstart_core::routing::evaluate_weight_formula;

    #[test]
    fn weights_match_every_published_formula_across_all_presets() {
        for preset in [
            ObjectivePreset::Economy,
            ObjectivePreset::Balanced,
            ObjectivePreset::Velocity,
            ObjectivePreset::Quality,
        ] {
            let obj = preset.weights();
            let w = weights(obj);
            assert_eq!(preset_of(obj), Some(preset));
            for name in WEIGHT_NAMES {
                let eval = evaluate_weight_formula(name.formula(), obj).unwrap();
                let got = w.weight_for(name);
                assert!(
                    (eval - got).abs() < 1e-9,
                    "preset {preset:?} term {name:?}: formula={eval} vs code={got}"
                );
            }
        }
    }

    #[test]
    fn normalises_and_resolves_hierarchy() {
        let norm = normalise_objective(Objective {
            cost: 2.0,
            velocity: 1.0,
            quality: 1.0,
        });
        assert!((norm.cost - 0.5).abs() < 1e-9);
        assert!((norm.velocity - 0.25).abs() < 1e-9);
        assert!((norm.quality - 0.25).abs() < 1e-9);

        assert_eq!(
            normalise_objective(Objective {
                cost: 0.0,
                velocity: 0.0,
                quality: 0.0,
            }),
            DEFAULT_OBJECTIVE
        );

        let proj = ObjectivePreset::Economy.weights();
        let task = ObjectivePreset::Quality.weights();
        assert_eq!(resolve_objective(None, None, DEFAULT_OBJECTIVE), DEFAULT_OBJECTIVE);
        assert_eq!(resolve_objective(Some(proj), None, DEFAULT_OBJECTIVE), proj);
        assert_eq!(resolve_objective(Some(proj), Some(task), DEFAULT_OBJECTIVE), task);
    }

    #[test]
    fn cost_policy_uses_provider_ttl_and_objective_axes() {
        let econ = policy(ObjectivePreset::Economy.weights(), DEFAULT_CACHE_TTL_MS);
        let vel = policy(ObjectivePreset::Velocity.weights(), 30 * 60 * 1_000);
        let qual = policy(ObjectivePreset::Quality.weights(), DEFAULT_CACHE_TTL_MS);

        assert_eq!(econ.keepalive_floor_ms, 55 * 60 * 1_000);
        assert_eq!(vel.keepalive_floor_ms, 25 * 60 * 1_000);
        assert!(econ.compact_threshold_ms < vel.compact_threshold_ms);
        assert!(econ.preempt_margin_ms > vel.preempt_margin_ms);
        assert_eq!(econ.concurrency_multiplier, 1);
        assert_eq!(vel.concurrency_multiplier, 2);
        assert!(!econ.keepalive_when_quota_unknown);
        assert!(vel.keepalive_when_quota_unknown);
        assert_eq!(qual.verification_default, VerificationDefault::Required);
        assert_eq!(econ.verification_default, VerificationDefault::Auto);
    }
}
