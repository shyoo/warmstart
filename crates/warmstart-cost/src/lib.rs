//! Versioned cost model catalog, layered money pricing, and quota accounting.
//!
//! Modules:
//! - [`catalog`] — loads versioned `costmodels/*.json`, returns explicit `Unpriced` verdicts, and
//!   centralizes all token, cache, plan, window, and meter pricing formulas.
//! - [`pricing`] — interval-sweep attribution for rising quota windows and falling credit purses,
//!   purse drawdown top-up detection, quota cost-as-difference, and layered `RunPrice` combination.
//! - [`quota`] — quota freshness/age stamping, window expiry, pool verdicts, and rate-limit window
//!   classification distinguishing caution from refusal.

use std::path::PathBuf;

pub mod catalog;
pub mod pricing;
pub mod quota;

pub use catalog::{
    BillingWindowRef, BillingWindowSpec, CacheConfig, CacheTtl, CompactionConfig, CostModel,
    CostModelCatalog, CostModelFile, CostModelPool, CostModelSource, CostModelSummary,
    DiscoveredModelsTemplate, DynamicModelsTemplate, ModelSpec, PlanDetect, PlanEntry,
    PlanOverride, PlanRef, PlanSource, PlansBlock, PriceVerdict, RunUsage, SpendMeterDirection,
    SpendMeterSpec, SpendMeterUnit, TokenRunCost, TtlMeasuredFrom, UnpricedReason,
    ASSUMED_CACHE_READ, ASSUMED_CACHE_WRITE,
    DAYS_PER_MONTH, OUTPUT_MULTIPLE,
};
pub use pricing::{
    attribute, combine_run_price, diff_run_quota, summarize_falling_spend_series, AttributeOptions,
    Attribution, AttributionReason, AttributionRun, OverageLayer, PriceReason, PurseSeriesSummary,
    QuotaDiffVerdict, Reading, RunPrice, RunQuotaSnapshot, RunQuotaWindow, SeriesDirection,
    SubscriptionLayer, TopUpEvent, WindowQuotaDelta, ANCHOR_MAX_MS, ANCHOR_STALE_MS, EPS,
    RESET_DROP_PERCENT,
};
pub use quota::{
    classify_rate_limit, is_refusal, is_session_rate_window, pool_rate_limit_window, pool_verdict,
    quota_freshness, select_active_refusal, select_session_rate_limit, session_window_for,
    stamp_quota_freshness, window_exhausted, window_expired, window_high_water, windows_for_pool,
    BlockingWindow, ClassifiedRateLimit, DatedQuota, LiveRateLimit, PoolVerdict, QuotaFreshness,
    RateLimitKind, RateLimitWindowScope, POOL_REFUSAL_PREFIX, QUOTA_STALE_AFTER_MS,
    RATE_STATUS_FRESH_MS, WINDOW_7D_HIGH_WATER, WINDOW_EXHAUSTED, WINDOW_HIGH_WATER,
};

#[derive(Debug, thiserror::Error)]
pub enum CostError {
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("invalid cost model catalog at {path}: {reason}")]
    InvalidCatalog { path: PathBuf, reason: String },
}
