//! Versioned cost model catalog and pricing arithmetic.
//!
//! Mirrors `src/daemon/costmodel.ts` and `docs/cost-model.md`.
//! All pricing arithmetic lives here so callers ask the cost model object instead of inlining
//! formulas, and every unpriceable case returns an explicit [`PriceVerdict::Unpriced`] with its
//! basis rather than inventing a price or returning `$0.00`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::CostError;

/// Output tokens are billed at 5x input; token costs are expressed in input-token-equivalents.
pub const OUTPUT_MULTIPLE: f64 = 5.0;

/// Assumed cache read multiplier used only when a provider's cache pricing is unpublished.
/// Every result using this sets `assumed = true` and names the assumption in `basis`.
pub const ASSUMED_CACHE_READ: f64 = 0.1;

/// Assumed cache write multiplier used only when a provider's cache pricing is unpublished.
pub const ASSUMED_CACHE_WRITE: f64 = 1.25;

/// Days in an average Gregorian month (`365.25 / 12.0`).
pub const DAYS_PER_MONTH: f64 = 365.25 / 12.0;

/// Reason a price or token cost could not be determined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnpricedReason {
    UnknownAdapter,
    UnknownModel,
    UnpricedCache,
    UnpricedPlan,
    NoBillingWindow,
    MissingConversionRate,
    CompactionUnavailable,
    MissingReadings,
    WindowReset,
}

/// Explicit pricing result carrying either a measured/derived value or an unpriced verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PriceVerdict<T> {
    Priced { value: T, basis: String },
    Unpriced { reason: UnpricedReason, basis: String },
}

impl<T> PriceVerdict<T> {
    pub fn priced(value: T, basis: impl Into<String>) -> Self {
        Self::Priced {
            value,
            basis: basis.into(),
        }
    }

    pub fn unpriced(reason: UnpricedReason, basis: impl Into<String>) -> Self {
        Self::Unpriced {
            reason,
            basis: basis.into(),
        }
    }

    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Priced { value, .. } => Some(value),
            Self::Unpriced { .. } => None,
        }
    }

    pub fn is_priced(&self) -> bool {
        matches!(self, Self::Priced { .. })
    }

    pub fn is_unpriced(&self) -> bool {
        matches!(self, Self::Unpriced { .. })
    }

    pub fn basis(&self) -> &str {
        match self {
            Self::Priced { basis, .. } | Self::Unpriced { basis, .. } => basis,
        }
    }
}

/// Origin of a loaded cost model file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CostModelSource {
    User,
    Bundled,
    Builtin,
}

/// How a subscription plan was resolved for a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanSource {
    WindowShape,
    Identity,
    Neighbour,
    Default,
    Stored,
    Override,
}

/// Direction a TTL is measured from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtlMeasuredFrom {
    RequestStart,
    ResponseEnd,
}

/// One prompt-cache TTL tier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheTtl {
    pub id: String,
    pub seconds: u64,
    pub write_multiplier: Option<f64>,
}

/// Prompt caching configuration in a versioned `costmodels/*.json` file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheConfig {
    pub kind: String,
    pub read_multiplier: Option<f64>,
    pub read_refreshes_ttl: bool,
    pub ttl_measured_from: TtlMeasuredFrom,
    #[serde(default)]
    pub ttls: Vec<CacheTtl>,
    pub default_ttl: Option<String>,
    #[serde(default)]
    pub max_breakpoints: Option<u32>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub min_cacheable_tokens: BTreeMap<String, u64>,
}

/// Compaction parameters in a versioned `costmodels/*.json` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionConfig {
    #[serde(default)]
    pub available: Option<bool>,
    pub summary_output_tokens: u64,
    pub post_context_tokens: u64,
    pub duration_ms: u64,
    pub breakeven_context_tokens: u64,
    pub min_tokens_since_compact: u64,
}

/// One model entry inside `costmodels/*.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSpec {
    pub id: String,
    pub context_window: Option<u64>,
    pub input_per_mtok: Option<f64>,
    pub output_per_mtok: Option<f64>,
    pub tokenizer: String,
    pub context_awareness: bool,
    #[serde(default)]
    pub effort_levels: Vec<String>,
    #[serde(default)]
    pub pool: Option<String>,
    #[serde(default)]
    pub retired: Option<String>,
    #[serde(default)]
    pub discovered: Option<String>,
}

/// Template for dynamically served models (e.g. `local-llm:*`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DynamicModelsTemplate {
    pub id_prefix: String,
    pub context_window: Option<u64>,
    pub input_per_mtok: Option<f64>,
    pub output_per_mtok: Option<f64>,
    pub tokenizer: String,
    pub context_awareness: bool,
    #[serde(default)]
    pub effort_levels: Vec<String>,
}

/// Template for CLI-discovered unlisted models (`discovered_models`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredModelsTemplate {
    pub context_window: Option<u64>,
    pub input_per_mtok: Option<f64>,
    pub output_per_mtok: Option<f64>,
    pub tokenizer: String,
    pub context_awareness: bool,
    #[serde(default)]
    pub pool_by_prefix: BTreeMap<String, String>,
}

/// Billing window configuration under `plans.billing_window`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BillingWindowSpec {
    pub days: u32,
    #[serde(rename = "match")]
    pub match_ids: Vec<String>,
    #[serde(default)]
    pub pooled: bool,
}

/// Window-shape detector on a subscription plan entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanDetect {
    #[serde(default)]
    pub windows_all_of: Vec<String>,
    #[serde(default)]
    pub windows_none_of: Vec<String>,
}

/// One subscription plan entry under `plans.catalog`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub id: String,
    pub label: String,
    pub monthly_usd: f64,
    #[serde(default)]
    pub priced: Option<bool>,
    #[serde(rename = "match", default)]
    pub match_tokens: Vec<String>,
    #[serde(default)]
    pub detect: Option<PlanDetect>,
}

/// Subscription catalogue block under `plans`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlansBlock {
    #[serde(default)]
    pub priced: Option<bool>,
    pub billing_window: Option<BillingWindowSpec>,
    #[serde(default)]
    pub pool_shares: BTreeMap<String, f64>,
    pub default_plan: String,
    #[serde(default)]
    pub catalog: Vec<PlanEntry>,
}

/// Raw JSON schema for a versioned `costmodels/*.json` file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CostModelFile {
    pub id: String,
    pub provider: String,
    #[serde(default)]
    pub channel: Option<String>,
    pub schema_version: u32,
    pub effective_from: String,
    pub cache: CacheConfig,
    pub compaction: CompactionConfig,
    #[serde(default)]
    pub models: Vec<ModelSpec>,
    #[serde(default)]
    pub dynamic_models: Option<DynamicModelsTemplate>,
    #[serde(default)]
    pub discovered_models: Option<DiscoveredModelsTemplate>,
    #[serde(default)]
    pub quota: Option<serde_json::Value>,
    #[serde(default)]
    pub plans: Option<PlansBlock>,
}

/// Resolved subscription plan carrying its resolution basis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanRef {
    pub id: String,
    pub label: String,
    pub monthly_usd: f64,
    pub priced: bool,
    pub source: PlanSource,
}

/// Optional experimental per-worker monthly subscription price override.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanOverride {
    pub label: String,
    pub monthly_usd: f64,
}

/// Selected billing window and its share of a subscription.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BillingWindowRef {
    pub id: String,
    pub days: u32,
    pub pool: Option<String>,
    pub share: f64,
}

/// Four token counters recorded for a run or turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

/// Run cost expressed in input-token-equivalents, with explicit assumption flag and basis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenRunCost {
    pub tokens: u64,
    pub assumed: bool,
    pub basis: String,
}

/// Unit reported by a vendor spend meter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpendMeterUnit {
    Usd,
    Credits,
}

/// Direction a vendor spend meter moves as money is spent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendMeterDirection {
    SpendRises,
    BalanceFalls,
}

/// Minimal spend meter metadata needed for dollar conversion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpendMeterSpec {
    pub id: String,
    pub label: String,
    pub unit: SpendMeterUnit,
    pub direction: SpendMeterDirection,
    pub usd_per_unit: Option<f64>,
}

/// Separately metered quota pool declared by a cost model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostModelPool {
    pub id: String,
    pub label: String,
    pub models: Vec<String>,
}

/// Summary metadata for a loaded cost model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostModelSummary {
    pub id: String,
    pub provider: String,
    pub channel: Option<String>,
    pub effective_from: String,
    pub source: CostModelSource,
    pub path: Option<String>,
}

/// Loaded, versioned cost model for one provider/channel.
#[derive(Debug, Clone)]
pub struct CostModel {
    data: CostModelFile,
    source: CostModelSource,
    path: Option<PathBuf>,
}

impl CostModel {
    pub fn new(data: CostModelFile, source: CostModelSource, path: Option<PathBuf>) -> Self {
        Self { data, source, path }
    }

    pub fn id(&self) -> &str {
        &self.data.id
    }

    pub fn provider(&self) -> &str {
        &self.data.provider
    }

    pub fn channel(&self) -> Option<&str> {
        self.data.channel.as_deref()
    }

    pub fn effective_from(&self) -> &str {
        &self.data.effective_from
    }

    pub fn source(&self) -> CostModelSource {
        self.source
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn compaction(&self) -> &CompactionConfig {
        &self.data.compaction
    }

    pub fn cache(&self) -> &CacheConfig {
        &self.data.cache
    }

    pub fn summary(&self) -> CostModelSummary {
        CostModelSummary {
            id: self.data.id.clone(),
            provider: self.data.provider.clone(),
            channel: self.data.channel.clone(),
            effective_from: self.data.effective_from.clone(),
            source: self.source,
            path: self.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
        }
    }

    /// Whether this provider's prompt cache can be priced and steered.
    pub fn can_price_cache(&self) -> bool {
        self.data.cache.kind != "unpriced" && self.data.cache.read_multiplier.is_some()
    }

    /// Whether this provider supports compaction.
    pub fn can_compact(&self) -> bool {
        self.data.compaction.available.unwrap_or(true)
    }

    /// Whether this provider has a subscription price to divide over a billing window.
    pub fn can_price_money(&self) -> bool {
        self.data
            .plans
            .as_ref()
            .is_some_and(|p| p.priced != Some(false) && p.billing_window.is_some())
    }

    pub fn has_plans(&self) -> bool {
        self.data.plans.is_some()
    }

    pub fn plans_priced(&self) -> Option<bool> {
        self.data.plans.as_ref().map(|p| p.priced != Some(false))
    }

    pub fn has_billing_window(&self) -> bool {
        self.data
            .plans
            .as_ref()
            .is_some_and(|p| p.billing_window.is_some())
    }

    pub fn default_ttl(&self) -> Option<&CacheTtl> {
        if let Some(wanted) = &self.data.cache.default_ttl {
            if let Some(found) = self.data.cache.ttls.iter().find(|t| &t.id == wanted) {
                return Some(found);
            }
        }
        self.data.cache.ttls.first()
    }

    pub fn cache_ttl_ms(&self) -> Option<i64> {
        self.default_ttl()
            .and_then(|t| i64::try_from(t.seconds.saturating_mul(1_000)).ok())
    }

    pub fn cache_expiry_for(&self, last_request_started_at_ms: i64) -> Option<i64> {
        if last_request_started_at_ms <= 0 {
            return None;
        }
        self.cache_ttl_ms()
            .map(|ttl| last_request_started_at_ms.saturating_add(ttl))
    }

    pub fn min_cacheable_tokens(&self, model: Option<&str>) -> u64 {
        let Some(model_id) = model else {
            return 0;
        };
        if self.data.cache.min_cacheable_tokens.is_empty() {
            return 0;
        }
        if let Some(&exact) = self.data.cache.min_cacheable_tokens.get(model_id) {
            return exact;
        }
        self.data
            .cache
            .min_cacheable_tokens
            .values()
            .copied()
            .max()
            .unwrap_or(0)
    }

    /// Cost of one keepalive turn in input-token-equivalents.
    pub fn cost_of_keepalive(&self, context_tokens: u64) -> PriceVerdict<f64> {
        let Some(read_mult) = self.data.cache.read_multiplier else {
            return PriceVerdict::unpriced(
                UnpricedReason::UnpricedCache,
                format!("{} cache pricing is unpriced", self.data.id),
            );
        };
        if !self.can_price_cache() {
            return PriceVerdict::unpriced(
                UnpricedReason::UnpricedCache,
                format!("{} cache kind is '{}'", self.data.id, self.data.cache.kind),
            );
        }
        let cost = read_mult * context_tokens as f64;
        PriceVerdict::priced(
            cost,
            format!("{read_mult}·cache_read over {context_tokens} context tokens ({})", self.data.id),
        )
    }

    /// Cost of compacting a warm session in input-token-equivalents.
    pub fn cost_of_compact(&self, context_tokens: u64) -> PriceVerdict<f64> {
        if !self.can_compact() {
            return PriceVerdict::unpriced(
                UnpricedReason::CompactionUnavailable,
                format!("{} does not support headless compaction", self.data.id),
            );
        }
        let Some(read_mult) = self.data.cache.read_multiplier else {
            return PriceVerdict::unpriced(
                UnpricedReason::UnpricedCache,
                format!("{} cache pricing is unpriced", self.data.id),
            );
        };
        if !self.can_price_cache() {
            return PriceVerdict::unpriced(
                UnpricedReason::UnpricedCache,
                format!("{} cache kind is '{}'", self.data.id, self.data.cache.kind),
            );
        }
        let summary = self.data.compaction.summary_output_tokens;
        let cost = read_mult * context_tokens as f64 + OUTPUT_MULTIPLE * summary as f64;
        PriceVerdict::priced(
            cost,
            format!(
                "{read_mult}·{context_tokens} + {OUTPUT_MULTIPLE}·{summary} summary output tokens ({})",
                self.data.id
            ),
        )
    }

    /// Cost of rebuilding a lapsed prefix from scratch in input-token-equivalents.
    pub fn cost_of_cold_start(&self, tokens: u64) -> PriceVerdict<f64> {
        let Some(ttl) = self.default_ttl() else {
            return PriceVerdict::unpriced(
                UnpricedReason::UnpricedCache,
                format!("{} declares no cache TTL", self.data.id),
            );
        };
        let Some(write_mult) = ttl.write_multiplier else {
            return PriceVerdict::unpriced(
                UnpricedReason::UnpricedCache,
                format!("{} declares no write multiplier for TTL '{}'", self.data.id, ttl.id),
            );
        };
        let cost = write_mult * tokens as f64;
        PriceVerdict::priced(
            cost,
            format!("{write_mult}·{tokens} cold cache write at TTL '{}' ({})", ttl.id, self.data.id),
        )
    }

    /// Price a whole run in input-token-equivalents, marking unpublished cache multipliers as `assumed`.
    pub fn price_run_tokens(&self, usage: RunUsage) -> TokenRunCost {
        let assumed = !self.can_price_cache();
        let read = if assumed {
            ASSUMED_CACHE_READ
        } else {
            self.data.cache.read_multiplier.unwrap_or(ASSUMED_CACHE_READ)
        };
        let write = if assumed {
            ASSUMED_CACHE_WRITE
        } else {
            self.default_ttl()
                .and_then(|t| t.write_multiplier)
                .unwrap_or(ASSUMED_CACHE_WRITE)
        };
        let raw = usage.input_tokens as f64
            + OUTPUT_MULTIPLE * usage.output_tokens as f64
            + read * usage.cache_read_tokens as f64
            + write * usage.cache_write_tokens as f64;
        let suffix = if assumed {
            format!(
                " ({} cache pricing is unpublished; multipliers assumed)",
                self.data.provider
            )
        } else {
            String::new()
        };
        TokenRunCost {
            tokens: raw.round().max(0.0) as u64,
            assumed,
            basis: format!(
                "input + {OUTPUT_MULTIPLE}·output + {read}·cache_read + {write}·cache_write{suffix}"
            ),
        }
    }

    /// Compute API-equivalent list price in USD for a model's token usage, if per-MTok rates exist.
    ///
    /// Never invents a price: returns `Unpriced` if the model is unknown or its rates are `null`.
    pub fn list_price_usd(&self, model_id: &str, usage: RunUsage) -> PriceVerdict<f64> {
        let Some(spec) = self.model_spec(model_id) else {
            return PriceVerdict::unpriced(
                UnpricedReason::UnknownModel,
                format!("model '{model_id}' is not listed in cost model '{}'", self.data.id),
            );
        };
        let (Some(in_rate), Some(out_rate)) = (spec.input_per_mtok, spec.output_per_mtok) else {
            return PriceVerdict::unpriced(
                UnpricedReason::UnknownModel,
                format!(
                    "model '{model_id}' has unpublished token rates in cost model '{}'",
                    self.data.id
                ),
            );
        };
        let assumed = !self.can_price_cache();
        let read_mult = if assumed {
            ASSUMED_CACHE_READ
        } else {
            self.data.cache.read_multiplier.unwrap_or(ASSUMED_CACHE_READ)
        };
        let write_mult = if assumed {
            ASSUMED_CACHE_WRITE
        } else {
            self.default_ttl()
                .and_then(|t| t.write_multiplier)
                .unwrap_or(ASSUMED_CACHE_WRITE)
        };
        let input_usd = (usage.input_tokens as f64 / 1_000_000.0) * in_rate;
        let output_usd = (usage.output_tokens as f64 / 1_000_000.0) * out_rate;
        let cache_read_usd = (usage.cache_read_tokens as f64 / 1_000_000.0) * in_rate * read_mult;
        let cache_write_usd =
            (usage.cache_write_tokens as f64 / 1_000_000.0) * in_rate * write_mult;
        let total = input_usd + output_usd + cache_read_usd + cache_write_usd;
        let note = if assumed {
            "; cache multipliers assumed"
        } else {
            ""
        };
        PriceVerdict::priced(
            total,
            format!(
                "{} '{model_id}' list price: ${in_rate}/MTok in, ${out_rate}/MTok out, {read_mult}x cache read, {write_mult}x cache write{note}",
                self.data.id
            ),
        )
    }

    /// Resolve a model specification by exact id, dynamic template, legacy effort suffix, or date suffix.
    pub fn model_spec(&self, id: &str) -> Option<ModelSpec> {
        if let Some(listed) = self.data.models.iter().find(|m| m.id == id) {
            return Some(listed.clone());
        }
        if let Some(dyn_tpl) = &self.data.dynamic_models {
            if let Some(rest) = id.strip_prefix(&dyn_tpl.id_prefix) {
                if !rest.is_empty() {
                    return Some(ModelSpec {
                        id: id.to_string(),
                        context_window: dyn_tpl.context_window,
                        input_per_mtok: dyn_tpl.input_per_mtok,
                        output_per_mtok: dyn_tpl.output_per_mtok,
                        tokenizer: dyn_tpl.tokenizer.clone(),
                        context_awareness: dyn_tpl.context_awareness,
                        effort_levels: dyn_tpl.effort_levels.clone(),
                        pool: None,
                        retired: None,
                        discovered: None,
                    });
                }
            }
        }
        for suffix in ["-high", "-medium", "-med", "-low"] {
            if let Some(base_id) = id.strip_suffix(suffix) {
                if let Some(base) = self.data.models.iter().find(|m| m.id == base_id) {
                    let mut spec = base.clone();
                    spec.id = id.to_string();
                    return Some(spec);
                }
            }
        }
        if id.len() > 9 && id.as_bytes()[id.len() - 9] == b'-' {
            let tail = &id[id.len() - 8..];
            if tail.bytes().all(|b| b.is_ascii_digit()) {
                let base_id = &id[..id.len() - 9];
                if let Some(base) = self.data.models.iter().find(|m| m.id == base_id) {
                    let mut spec = base.clone();
                    spec.id = id.to_string();
                    return Some(spec);
                }
            }
        }
        None
    }

    /// All model ids listed in this cost model (including retired models).
    pub fn model_ids(&self) -> Vec<&str> {
        self.data.models.iter().map(|m| m.id.as_str()).collect()
    }

    /// Non-retired model ids that a picker may offer.
    pub fn offered_model_ids(&self) -> Vec<&str> {
        self.data
            .models
            .iter()
            .filter(|m| m.retired.is_none())
            .map(|m| m.id.as_str())
            .collect()
    }

    pub fn dynamic_model_prefix(&self) -> Option<&str> {
        self.data
            .dynamic_models
            .as_ref()
            .map(|d| d.id_prefix.as_str())
    }

    pub fn accepts_discovered(&self) -> bool {
        self.data.discovered_models.is_some()
    }

    /// Separately metered quota pools declared by this cost model (plus any extra `(model_id, pool)` pairs
    /// from discovered models or custom orchestrator presets), or empty if single-pool.
    pub fn pools_with_extras(&self, extras: &[(&str, Option<&str>)]) -> Vec<CostModelPool> {
        let mut pool_order: Vec<String> = Vec::new();
        let mut pool_map: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();

        if let Some(windows) = self
            .data
            .quota
            .as_ref()
            .and_then(|q| q.get("windows"))
            .and_then(serde_json::Value::as_array)
        {
            for w in windows {
                let Some(pool) = w.get("pool").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                if pool.is_empty() || pool_map.contains_key(pool) {
                    continue;
                }
                let raw_label = w
                    .get("label")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(pool);
                let clean = raw_label
                    .trim()
                    .strip_suffix(" 5h")
                    .or_else(|| raw_label.trim().strip_suffix(" 7d"))
                    .or_else(|| raw_label.trim().strip_suffix(" session"))
                    .or_else(|| raw_label.trim().strip_suffix(" 5H"))
                    .or_else(|| raw_label.trim().strip_suffix(" 7D"))
                    .unwrap_or(raw_label.trim())
                    .to_string();
                pool_order.push(pool.to_string());
                pool_map.insert(pool.to_string(), (clean, Vec::new()));
            }
        }

        let mut push_model = |id: &str, pool: Option<&str>| {
            let Some(p) = pool.filter(|s| !s.is_empty()) else {
                return;
            };
            let target = if p == "gpt" && pool_map.contains_key("claude") {
                "claude"
            } else {
                p
            };
            if !pool_map.contains_key(target) {
                let mut chars = target.chars();
                let label = match chars.next() {
                    Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                    None => target.to_string(),
                };
                pool_order.push(target.to_string());
                pool_map.insert(target.to_string(), (label, Vec::new()));
            }
            if let Some((_, models)) = pool_map.get_mut(target) {
                if !models.iter().any(|existing| existing == id) {
                    models.push(id.to_string());
                }
            }
        };

        for m in &self.data.models {
            push_model(&m.id, m.pool.as_deref());
        }
        for &(id, pool) in extras {
            push_model(id, pool);
        }

        if pool_map.len() <= 1 {
            return Vec::new();
        }
        pool_order
            .into_iter()
            .filter_map(|id| {
                pool_map
                    .remove(&id)
                    .map(|(label, models)| CostModelPool { id, label, models })
            })
            .collect()
    }

    /// Build a [`ModelSpec`] for a CLI-discovered model ID if this cost model accepts discovered models
    /// and (when multi-pool) `pool_by_prefix` places it in a quota pool.
    pub fn discovered_model_spec(&self, id: &str, effort_levels: Vec<String>) -> Option<ModelSpec> {
        let template = self.data.discovered_models.as_ref()?;
        if id.is_empty() || self.data.models.iter().any(|m| m.id == id) {
            return None;
        }
        let mut prefixes: Vec<(&String, &String)> = template.pool_by_prefix.iter().collect();
        prefixes.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
        let pool = prefixes
            .into_iter()
            .find(|(prefix, _)| id.starts_with(prefix.as_str()))
            .map(|(_, p)| p.clone());
        let has_pools = !self.pools_with_extras(&[]).is_empty();
        if has_pools && pool.is_none() {
            return None;
        }
        Some(ModelSpec {
            id: id.to_string(),
            context_window: template.context_window,
            input_per_mtok: template.input_per_mtok,
            output_per_mtok: template.output_per_mtok,
            tokenizer: template.tokenizer.clone(),
            context_awareness: template.context_awareness,
            retired: None,
            discovered: None,
            pool,
            effort_levels,
        })
    }

    pub fn plan_by_id(&self, id: &str) -> Option<PlanRef> {
        self.data
            .plans
            .as_ref()?
            .catalog
            .iter()
            .find(|p| p.id == id)
            .map(|entry| self.to_plan_ref(entry, PlanSource::Stored))
    }

    pub fn plan_ids(&self) -> Vec<&str> {
        self.data
            .plans
            .as_ref()
            .map(|p| p.catalog.iter().map(|e| e.id.as_str()).collect())
            .unwrap_or_default()
    }

    /// Resolve which subscription plan a run was on.
    /// Priority: `detect` (window shape) -> `match` (identity string) -> `default_plan`.
    pub fn resolve_plan(
        &self,
        subscription_type: Option<&str>,
        window_ids: &[&str],
    ) -> Option<PlanRef> {
        let plans = self.data.plans.as_ref()?;
        if !window_ids.is_empty() {
            for entry in &plans.catalog {
                if let Some(detect) = &entry.detect {
                    if matches_shape(detect, window_ids) {
                        return Some(self.to_plan_ref(entry, PlanSource::WindowShape));
                    }
                }
            }
        }
        if let Some(raw) = subscription_type {
            let trimmed = raw.trim().to_ascii_lowercase();
            if !trimmed.is_empty() {
                for entry in &plans.catalog {
                    if entry
                        .match_tokens
                        .iter()
                        .any(|tok| matches_token(tok, &trimmed))
                    {
                        return Some(self.to_plan_ref(entry, PlanSource::Identity));
                    }
                }
            }
        }
        plans
            .catalog
            .iter()
            .find(|p| p.id == plans.default_plan)
            .map(|entry| self.to_plan_ref(entry, PlanSource::Default))
    }

    /// Select the billing window(s) a run carried, deduplicating pooled windows by largest share.
    pub fn billing_windows_for(
        &self,
        window_ids: &[&str],
        pool: Option<&str>,
    ) -> Vec<BillingWindowRef> {
        let Some(plans) = &self.data.plans else {
            return Vec::new();
        };
        if plans.priced == Some(false) {
            return Vec::new();
        }
        let Some(bw) = &plans.billing_window else {
            return Vec::new();
        };
        if !bw.pooled {
            return pick_window(&bw.match_ids, window_ids)
                .map(|id| {
                    vec![BillingWindowRef {
                        id: id.to_string(),
                        days: bw.days,
                        pool: None,
                        share: 1.0,
                    }]
                })
                .unwrap_or_default();
        }

        let keys: Vec<&str> = match pool {
            Some(p) if plans.pool_shares.contains_key(p) => vec![p],
            _ => plans.pool_shares.keys().map(String::as_str).collect(),
        };
        let mut best: BTreeMap<String, (String, f64)> = BTreeMap::new();
        for key in keys {
            let key_lower = key.to_ascii_lowercase();
            let scoped: Vec<&str> = window_ids
                .iter()
                .copied()
                .filter(|w| w.to_ascii_lowercase().contains(&key_lower))
                .collect();
            let Some(id) = pick_window(&bw.match_ids, &scoped) else {
                continue;
            };
            let share = plans.pool_shares.get(key).copied().unwrap_or(0.0);
            match best.get(id) {
                Some((_, existing_share)) if *existing_share >= share => {}
                _ => {
                    best.insert(id.to_string(), (key.to_string(), share));
                }
            }
        }
        best.into_iter()
            .map(|(id, (pool_name, share))| BillingWindowRef {
                id,
                days: bw.days,
                pool: Some(pool_name),
                share,
            })
            .collect()
    }

    /// Subscription dollar share for a single window percentage.
    pub fn price_of_window_percent(
        &self,
        plan_id: &str,
        percent: f64,
        pool: Option<&str>,
    ) -> PriceVerdict<f64> {
        if self.plans_priced() == Some(false) {
            return PriceVerdict::unpriced(
                UnpricedReason::UnpricedPlan,
                format!(
                    "cost model '{}' is marked unpriced (no subscription to divide)",
                    self.data.id
                ),
            );
        }
        let Some(bw) = self.data.plans.as_ref().and_then(|p| p.billing_window.as_ref()) else {
            return PriceVerdict::unpriced(
                UnpricedReason::NoBillingWindow,
                format!("cost model '{}' declares no billing window", self.data.id),
            );
        };
        let share = match pool {
            Some(p) => self
                .data
                .plans
                .as_ref()
                .and_then(|pl| pl.pool_shares.get(p).copied())
                .unwrap_or(1.0),
            None => 1.0,
        };
        let win_ref = BillingWindowRef {
            id: bw.match_ids.first().cloned().unwrap_or_else(|| "weekly".to_string()),
            days: bw.days,
            pool: pool.map(ToOwned::to_owned),
            share,
        };
        self.price_of_window_usage(plan_id, &[(win_ref, percent)], None)
    }

    /// Subscription dollar share summed across one or more billing windows.
    ///
    /// Formula (matches `src/daemon/costmodel.ts` and `docs/cost-model.md` §13):
    /// `usd = monthly_usd * pool_share * (days / DAYS_PER_MONTH) * (percent / 100.0)`
    pub fn price_of_window_usage(
        &self,
        plan_id: &str,
        usage: &[(BillingWindowRef, f64)],
        override_plan: Option<&PlanOverride>,
    ) -> PriceVerdict<f64> {
        if !self.can_price_money() {
            return PriceVerdict::unpriced(
                UnpricedReason::UnpricedPlan,
                format!("cost model '{}' has no priced subscription billing window", self.data.id),
            );
        }
        let (label, monthly_usd, priced) = if let Some(ov) = override_plan {
            (format!("{} (experimental override)", ov.label), ov.monthly_usd, true)
        } else {
            let Some(entry) = self
                .data
                .plans
                .as_ref()
                .and_then(|p| p.catalog.iter().find(|c| c.id == plan_id))
            else {
                return PriceVerdict::unpriced(
                    UnpricedReason::UnpricedPlan,
                    format!("plan '{plan_id}' is not in cost model '{}'", self.data.id),
                );
            };
            (entry.label.clone(), entry.monthly_usd, entry.priced != Some(false))
        };

        if !priced {
            return PriceVerdict::unpriced(
                UnpricedReason::UnpricedPlan,
                format!("{label} has no subscription price to divide (unpriced, not $0.00)"),
            );
        }
        if usage.is_empty() {
            return PriceVerdict::unpriced(
                UnpricedReason::NoBillingWindow,
                format!("no billing window usage supplied for {label}"),
            );
        }

        let mut usd = 0.0;
        let mut parts = Vec::with_capacity(usage.len());
        for (window, percent) in usage {
            let per_window = monthly_usd * (window.days as f64 / DAYS_PER_MONTH);
            usd += per_window * window.share * (*percent / 100.0);
            if (window.share - 1.0).abs() < f64::EPSILON {
                parts.push(format!("{percent:.2}% of {}", window.id));
            } else {
                parts.push(format!(
                    "{percent:.2}% of {} ({}% of the subscription)",
                    window.id,
                    (window.share * 100.0).round() as i64
                ));
            }
        }
        let days = usage[0].0.days;
        let per_full_window = monthly_usd * (days as f64 / DAYS_PER_MONTH);
        PriceVerdict::priced(
            usd,
            format!(
                "{label}, ${monthly_usd}/month over a {days}-day window (${per_full_window:.3} per full window): {}",
                parts.join(" + ")
            ),
        )
    }

    /// Convert a directly billed spend meter movement into USD.
    ///
    /// A `credits` meter without `usd_per_unit` returns `Unpriced` (never `$0.00`).
    pub fn price_of_meter_usage(&self, meter: &SpendMeterSpec, amount: f64) -> PriceVerdict<f64> {
        if !amount.is_finite() {
            return PriceVerdict::unpriced(
                UnpricedReason::MissingReadings,
                format!("meter '{}' movement is non-finite", meter.label),
            );
        }
        match meter.unit {
            SpendMeterUnit::Usd => PriceVerdict::priced(
                amount,
                format!("${amount:.4} billed directly on {}", meter.label),
            ),
            SpendMeterUnit::Credits => match meter.usd_per_unit {
                Some(rate) if rate.is_finite() => PriceVerdict::priced(
                    amount * rate,
                    format!("{amount:.2} credits on {} at ${rate}/credit", meter.label),
                ),
                _ => PriceVerdict::unpriced(
                    UnpricedReason::MissingConversionRate,
                    format!(
                        "{} is metered in credits with no published dollar conversion rate",
                        meter.label
                    ),
                ),
            },
        }
    }

    fn to_plan_ref(&self, entry: &PlanEntry, source: PlanSource) -> PlanRef {
        PlanRef {
            id: entry.id.clone(),
            label: entry.label.clone(),
            monthly_usd: entry.monthly_usd,
            priced: entry.priced != Some(false) && self.can_price_money(),
            source,
        }
    }
}

fn pick_window<'a>(match_ids: &[String], window_ids: &[&'a str]) -> Option<&'a str> {
    let lower: Vec<String> = window_ids.iter().map(|w| w.to_ascii_lowercase()).collect();
    for want in match_ids {
        let want_lower = want.to_ascii_lowercase();
        if let Some(idx) = lower.iter().position(|id| id == &want_lower) {
            return Some(window_ids[idx]);
        }
    }
    for want in match_ids {
        let want_lower = want.to_ascii_lowercase();
        if let Some(idx) = lower.iter().position(|id| id.contains(&want_lower)) {
            return Some(window_ids[idx]);
        }
    }
    None
}

fn matches_token(token: &str, haystack: &str) -> bool {
    let t = token.trim().to_ascii_lowercase();
    !t.is_empty() && (haystack == t || haystack.contains(&t))
}

fn matches_shape(detect: &PlanDetect, window_ids: &[&str]) -> bool {
    if detect.windows_all_of.is_empty() {
        return false;
    }
    let has = |want: &str| window_ids.iter().any(|id| id.eq_ignore_ascii_case(want));
    if !detect.windows_all_of.iter().all(|w| has(w)) {
        return false;
    }
    !detect.windows_none_of.iter().any(|w| has(w))
}

/// Registry of versioned cost model JSON files loaded from one or more directories.
#[derive(Debug, Clone, Default)]
pub struct CostModelCatalog {
    models: BTreeMap<String, CostModel>,
}

impl CostModelCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Load all `*.json` cost model files from a single directory.
    pub fn load_from_dir(dir: impl AsRef<Path>) -> Result<Self, CostError> {
        Self::load_from_dirs([(dir.as_ref(), CostModelSource::Bundled)])
    }

    /// Load cost models from multiple directories in precedence order (earlier dirs win on duplicate id).
    pub fn load_from_dirs<I, P>(dirs: I) -> Result<Self, CostError>
    where
        I: IntoIterator<Item = (P, CostModelSource)>,
        P: AsRef<Path>,
    {
        let mut models = BTreeMap::new();
        for (dir_ref, source) in dirs {
            let dir = dir_ref.as_ref();
            if !dir.exists() {
                continue;
            }
            let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
                .filter_map(|e| e.ok().map(|entry| entry.path()))
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
                .collect();
            entries.sort();

            for path in entries {
                let raw = fs::read_to_string(&path)?;
                let parsed: CostModelFile = serde_json::from_str(&raw)?;
                if parsed.id.trim().is_empty() {
                    return Err(CostError::InvalidCatalog {
                        path,
                        reason: "cost model id cannot be empty".to_string(),
                    });
                }
                if parsed.effective_from.trim().is_empty() {
                    return Err(CostError::InvalidCatalog {
                        path,
                        reason: "cost model effective_from cannot be empty".to_string(),
                    });
                }
                models
                    .entry(parsed.id.clone())
                    .or_insert_with(|| CostModel::new(parsed, source, Some(path)));
            }
        }
        Ok(Self { models })
    }

    pub fn insert(&mut self, model: CostModel) {
        self.models.insert(model.id().to_string(), model);
    }

    pub fn len(&self) -> usize {
        self.models.len()
    }

    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&CostModel> {
        self.models.get(id)
    }

    pub fn all(&self) -> Vec<&CostModel> {
        self.models.values().collect()
    }

    /// Resolve the active cost model version for `(provider, channel)` on `effective_date`
    /// (`YYYY-MM-DD`): returns the latest entry with `effective_from <= effective_date`.
    pub fn resolve_for_effective_date(
        &self,
        provider: &str,
        channel: Option<&str>,
        effective_date: &str,
    ) -> Option<&CostModel> {
        self.models
            .values()
            .filter(|m| m.provider() == provider)
            .filter(|m| match channel {
                Some(ch) => m.channel() == Some(ch),
                None => true,
            })
            .filter(|m| m.effective_from() <= effective_date)
            .max_by(|a, b| a.effective_from().cmp(b.effective_from()).then_with(|| a.id().cmp(b.id())))
    }

    /// Look up a model spec inside a cost model, returning an explicit `Unpriced` verdict
    /// when either the adapter/cost model or the model id is absent.
    pub fn lookup_model(&self, cost_model_id: &str, model_id: &str) -> PriceVerdict<ModelSpec> {
        let Some(cm) = self.get(cost_model_id) else {
            return PriceVerdict::unpriced(
                UnpricedReason::UnknownAdapter,
                format!("no cost model '{cost_model_id}' is loaded"),
            );
        };
        match cm.model_spec(model_id) {
            Some(spec) => PriceVerdict::priced(
                spec,
                format!("model '{model_id}' resolved from cost model '{}' (effective {})", cm.id(), cm.effective_from()),
            ),
            None => PriceVerdict::unpriced(
                UnpricedReason::UnknownModel,
                format!("model '{model_id}' is absent from cost model '{}'", cm.id()),
            ),
        }
    }
}
