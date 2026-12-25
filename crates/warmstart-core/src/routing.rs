//! Routing model version, weight formulas, signs, and decision report shapes.
//!
//! Ported from `src/shared/routing.ts`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use warmstart_protocol::Objective;

pub const ROUTING_MODEL_VERSION: &str = "1.3";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WeightName {
    CacheWarmth,
    ContextHeld,
    ContextRot,
    ProjectSwitch,
    QuotaRisk,
    Cold,
    CapabilityFit,
    Pace,
    Fitness,
    Price,
    Prepaid,
    QuotaPace,
}

pub const WEIGHT_NAMES: [WeightName; 12] = [
    WeightName::CacheWarmth,
    WeightName::ContextHeld,
    WeightName::ContextRot,
    WeightName::ProjectSwitch,
    WeightName::QuotaRisk,
    WeightName::Cold,
    WeightName::CapabilityFit,
    WeightName::Pace,
    WeightName::Fitness,
    WeightName::Price,
    WeightName::Prepaid,
    WeightName::QuotaPace,
];

impl WeightName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CacheWarmth => "cacheWarmth",
            Self::ContextHeld => "contextHeld",
            Self::ContextRot => "contextRot",
            Self::ProjectSwitch => "projectSwitch",
            Self::QuotaRisk => "quotaRisk",
            Self::Cold => "cold",
            Self::CapabilityFit => "capabilityFit",
            Self::Pace => "pace",
            Self::Fitness => "fitness",
            Self::Price => "price",
            Self::Prepaid => "prepaid",
            Self::QuotaPace => "quotaPace",
        }
    }

    pub fn formula(self) -> &'static str {
        match self {
            Self::CacheWarmth => "1.0 + 2.2×cost − 0.6×velocity",
            Self::ContextHeld => "0.8 + 1.0×cost + 0.4×quality",
            Self::ContextRot => "0.6 + 1.6×quality",
            Self::ProjectSwitch => "0.3 + 0.6×cost",
            Self::QuotaRisk => "0.5 + 1.2×cost",
            Self::Cold => "0.8 + 2.0×cost − 0.7×velocity",
            Self::CapabilityFit => "0.7 + 1.3×quality",
            Self::Pace => "0.3 + 1.7×velocity",
            Self::Fitness => "0.4 + 1.6×quality",
            Self::Price => "0.5 + 2.0×cost",
            Self::Prepaid => "0.6 + 2.0×cost",
            Self::QuotaPace => "0.5 + 1.0×cost",
        }
    }

    pub fn sign(self) -> i8 {
        match self {
            Self::CacheWarmth
            | Self::ContextHeld
            | Self::CapabilityFit
            | Self::Pace
            | Self::Fitness
            | Self::Prepaid
            | Self::QuotaPace => 1,
            Self::ContextRot
            | Self::ProjectSwitch
            | Self::QuotaRisk
            | Self::Cold
            | Self::Price => -1,
        }
    }
}

pub fn weight_formula(name: WeightName) -> &'static str {
    name.formula()
}

pub fn weight_sign(name: WeightName) -> i8 {
    name.sign()
}

/// Evaluate a published weight formula string at one `Objective` vector without eval.
///
/// Grammar: signed terms of `<number>` or `<number>×<var>` where `<var>` is `cost`, `velocity`, or `quality`.
pub fn evaluate_weight_formula(formula: &str, objective: Objective) -> Result<f64, String> {
    let mut total = 0.0;
    let chars: Vec<char> = formula.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        // Scan for next match of /([+−-]?)\s*([\d.]+(?:×[a-z]+)?)/
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let mut factor = 1.0;
        let mut has_sign = false;
        if chars[i] == '+' {
            has_sign = true;
            i += 1;
        } else if chars[i] == '−' || chars[i] == '-' {
            factor = -1.0;
            has_sign = true;
            i += 1;
        }

        let after_sign = i;
        if has_sign {
            while i < len && chars[i].is_whitespace() {
                i += 1;
            }
        }

        if i < len && (chars[i].is_ascii_digit() || chars[i] == '.') {
            let num_start = i;
            while i < len && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            let num_str: String = chars[num_start..i].iter().collect();

            let var_name: Option<String> = if i < len && chars[i] == '×' {
                let after_times = i + 1;
                let mut j = after_times;
                while j < len && chars[j].is_ascii_lowercase() {
                    j += 1;
                }
                if j > after_times {
                    i = j;
                    Some(chars[after_times..j].iter().collect())
                } else {
                    None
                }
            } else {
                None
            };

            let scalar: f64 = num_str.parse().map_err(|_| {
                let body = match &var_name {
                    Some(v) => format!("{num_str}×{v}"),
                    None => num_str.clone(),
                };
                format!("unparsed term: {body} in {formula}")
            })?;

            if let Some(name) = var_name {
                let v = match name.as_str() {
                    "cost" => objective.cost,
                    "velocity" => objective.velocity,
                    "quality" => objective.quality,
                    _ => return Err(format!("unknown variable {name} in {formula}")),
                };
                total += factor * scalar * v;
            } else {
                total += factor * scalar;
            }
        } else if has_sign {
            i = after_sign;
        } else {
            i += 1;
        }
    }

    Ok(total)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutingTerm {
    pub name: String,
    pub weight: f64,
    pub weight_formula: String,
    pub value: f64,
    pub basis: String,
    pub sign: i8,
    pub contribution: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutingCandidate {
    pub worker_id: String,
    pub label: String,
    pub adapter_id: String,
    pub model: Option<String>,
    pub warm: bool,
    pub quota_unverified: bool,
    pub score: f64,
    pub chosen: bool,
    pub terms: Vec<RoutingTerm>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoutingBasis {
    Score,
    Controller,
    Pinned,
    Sticky,
    Explore,
    Reuse,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutingDecision {
    pub id: String,
    pub task_id: Option<String>,
    pub task_seq: Option<i64>,
    pub task_title: String,
    pub project_id: Option<String>,
    pub chosen_worker_id: Option<String>,
    pub chosen_label: Option<String>,
    pub objective: Objective,
    pub weights: BTreeMap<String, f64>,
    pub weight_formulas: BTreeMap<String, String>,
    pub epsilon: f64,
    pub basis: RoutingBasis,
    pub warm: bool,
    pub candidates: Vec<RoutingCandidate>,
    pub decided_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutingDecisionPage {
    pub decisions: Vec<RoutingDecision>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CostConfidence {
    None,
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelReportRow {
    pub worker_id: String,
    pub label: String,
    pub adapter_id: String,
    pub model: String,
    pub routable: bool,
    pub prior: Option<f64>,
    pub prior_basis: String,
    pub prior_source: Option<String>,
    pub clean_composite: Option<f64>,
    pub clean_samples: usize,
    pub fitness: Option<f64>,
    pub fitness_basis: String,
    pub cost_usd: Option<f64>,
    pub cost_confidence: CostConfidence,
    pub pace_factor: Option<f64>,
    pub pace_samples: usize,
    pub pool: Option<String>,
    pub pool_percent: Option<f64>,
    pub dispatches: usize,
    pub explorations: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkSourceRef {
    pub file_id: String,
    pub effective_from: String,
    pub name: String,
    pub url: String,
    pub retrieved: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelReport {
    pub generated_at: i64,
    pub objective: Objective,
    pub active: bool,
    pub fitness_weight: f64,
    pub fitness_formula: String,
    pub price_weight: f64,
    pub price_formula: String,
    pub rows: Vec<ModelReportRow>,
    pub benchmark_sources: Vec<BenchmarkSourceRef>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VelocityWorker {
    pub worker_id: String,
    pub label: String,
    pub adapter_id: String,
    pub median_active_ms: Option<f64>,
    pub samples: usize,
    pub factor: f64,
    pub value: f64,
    pub basis: String,
    pub running: usize,
    pub max_concurrent: usize,
    pub unavailable: Option<String>,
    pub window_percent: Option<f64>,
    pub window_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VelocityReport {
    pub generated_at: i64,
    pub objective: Objective,
    pub pace_weight: f64,
    pub pace_formula: String,
    pub neutral_active_ms: f64,
    pub samples: usize,
    pub workers: Vec<VelocityWorker>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use warmstart_protocol::ObjectivePreset;

    #[test]
    fn evaluates_all_twelve_weight_formulas() {
        let balanced = ObjectivePreset::Balanced.weights();
        let expected = [
            (WeightName::CacheWarmth, 1.0 + 2.2 * 0.3 - 0.6 * 0.3),
            (WeightName::ContextHeld, 0.8 + 1.0 * 0.3 + 0.4 * 0.4),
            (WeightName::ContextRot, 0.6 + 1.6 * 0.4),
            (WeightName::ProjectSwitch, 0.3 + 0.6 * 0.3),
            (WeightName::QuotaRisk, 0.5 + 1.2 * 0.3),
            (WeightName::Cold, 0.8 + 2.0 * 0.3 - 0.7 * 0.3),
            (WeightName::CapabilityFit, 0.7 + 1.3 * 0.4),
            (WeightName::Pace, 0.3 + 1.7 * 0.3),
            (WeightName::Fitness, 0.4 + 1.6 * 0.4),
            (WeightName::Price, 0.5 + 2.0 * 0.3),
            (WeightName::Prepaid, 0.6 + 2.0 * 0.3),
            (WeightName::QuotaPace, 0.5 + 1.0 * 0.3),
        ];

        for (name, exp) in expected {
            let got = evaluate_weight_formula(name.formula(), balanced).unwrap();
            assert!((got - exp).abs() < 1e-12, "{:?}: {got} vs {exp}", name);
        }

        assert!(evaluate_weight_formula("1.0 + 2.0×mystery", balanced)
            .unwrap_err()
            .contains("unknown variable mystery"));
    }
}
