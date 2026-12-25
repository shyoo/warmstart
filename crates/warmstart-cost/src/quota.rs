//! Quota reading freshness/age stamping, window expiry, and rate-limit window classification.
//!
//! Mirrors `src/daemon/quota.ts` and `src/shared/tasks.ts`:
//! - A quota reading is never shown without its age (`age_ms`, `stale`, `basis`).
//! - A rate-limit signal names a window and distinguishes **caution** (`allowed_warning`) from
//!   **refusal** (`rejected`).
//! - A refusal on one window is never hidden by a newer advisory on another window.

use serde::{Deserialize, Serialize};
use warmstart_protocol::{QuotaSnapshot, QuotaWindow};

/// Beyond this age, a quota sample is reported with its age but must not be trusted as current.
pub const QUOTA_STALE_AFTER_MS: i64 = 15 * 60 * 1_000;

/// How long a rate-limit status remains fresh enough for gates to act on.
pub const RATE_STATUS_FRESH_MS: i64 = 10 * 60 * 1_000;

/// Default high-water mark for 5-hour / session windows.
pub const WINDOW_HIGH_WATER: f64 = 92.0;

/// Default high-water mark for 7-day / weekly windows.
pub const WINDOW_7D_HIGH_WATER: f64 = 97.0;

/// Exhaustion ceiling that no override lifts.
pub const WINDOW_EXHAUSTED: f64 = 100.0;

/// Prefix used to scope vendor refusals to one metered pool.
pub const POOL_REFUSAL_PREFIX: &str = "pool:";

/// Freshness assessment for a quota snapshot at `now_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaFreshness {
    pub age_ms: i64,
    pub stale: bool,
}

/// Quota snapshot stamped with its age, staleness flag, and human-readable basis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatedQuota {
    pub snapshot: QuotaSnapshot,
    pub age_ms: i64,
    pub stale: bool,
    pub basis: String,
}

/// Compute the age and staleness of `snapshot` at `now_ms`.
///
/// `prior_stale` is OR'd in and never cleared (e.g. when a newer failed probe fell back to an older
/// good reading).
pub fn quota_freshness(
    snapshot: Option<&QuotaSnapshot>,
    prior_stale: bool,
    now_ms: i64,
) -> QuotaFreshness {
    let Some(snap) = snapshot else {
        return QuotaFreshness {
            age_ms: 0,
            stale: true,
        };
    };
    let age_ms = (now_ms - snap.sampled_at).max(0);
    let stale = prior_stale || snap.windows.is_empty() || age_ms > QUOTA_STALE_AFTER_MS;
    QuotaFreshness { age_ms, stale }
}

/// Stamp a `QuotaSnapshot` with its age, staleness, and basis string.
pub fn stamp_quota_freshness(
    snapshot: QuotaSnapshot,
    prior_stale: bool,
    now_ms: i64,
) -> DatedQuota {
    let freshness = quota_freshness(Some(&snapshot), prior_stale, now_ms);
    let age_label = format_age(freshness.age_ms);
    let source_label = match snapshot.source {
        warmstart_protocol::QuotaSource::Cli => "cli",
        warmstart_protocol::QuotaSource::ConfigCache => "config-cache",
        warmstart_protocol::QuotaSource::Stream => "stream",
        warmstart_protocol::QuotaSource::Unknown => "unknown",
    };
    let basis = if snapshot.windows.is_empty() {
        format!("no windows reported ({source_label}, {age_label} old; stale)")
    } else if freshness.stale {
        format!("stale reading ({source_label}, {age_label} old)")
    } else {
        format!("fresh reading ({source_label}, {age_label} old)")
    };
    DatedQuota {
        snapshot,
        age_ms: freshness.age_ms,
        stale: freshness.stale,
        basis,
    }
}

fn format_age(age_ms: i64) -> String {
    let secs = (age_ms / 1_000).max(0);
    if secs < 90 {
        format!("{secs}s")
    } else {
        let mins = secs / 60;
        if mins < 90 {
            format!("{mins}m")
        } else {
            format!("{:.1}h", mins as f64 / 60.0)
        }
    }
}

/// Has this window already rolled over (`resets_at <= now_ms`)?
pub fn window_expired(window: &QuotaWindow, now_ms: i64) -> bool {
    window.resets_at.is_some_and(|r| r <= now_ms)
}

/// Does this window represent a 7-day / weekly quota window?
pub fn is_weekly_window(window: &QuotaWindow) -> bool {
    let id = window.id.to_ascii_lowercase();
    let label = window.label.to_ascii_lowercase();
    id.contains("weekly") || id.contains("7d") || label.contains("weekly") || label.contains("7d")
}

/// High-water percentage threshold for `window`.
pub fn window_high_water(window: Option<&QuotaWindow>) -> f64 {
    if window.is_some_and(is_weekly_window) {
        WINDOW_7D_HIGH_WATER
    } else {
        WINDOW_HIGH_WATER
    }
}

/// Has this window been spent outright (`>= 100%`)?
pub fn window_exhausted(window: &QuotaWindow) -> bool {
    window.percent >= WINDOW_EXHAUSTED
}

/// Pick the 5h/session window governing `pool`, falling back to bare `session`/`5h`.
pub fn session_window_for<'a>(
    windows: &'a [QuotaWindow],
    pool: Option<&str>,
) -> Option<&'a QuotaWindow> {
    let fallback = windows.iter().find(|w| w.id == "session" || w.id == "5h");
    let Some(p) = pool else {
        return fallback;
    };
    windows
        .iter()
        .find(|w| {
            (w.id.starts_with("5h") || w.id == "session")
                && w.group.as_deref().is_some_and(|g| g.contains(p))
        })
        .or(fallback)
}

/// All quota windows that apply to `pool` (by containment on `group`, or ungrouped fallback).
pub fn windows_for_pool<'a>(
    windows: &'a [QuotaWindow],
    pool: Option<&str>,
) -> Vec<&'a QuotaWindow> {
    let Some(p) = pool else {
        let ungrouped: Vec<&QuotaWindow> = windows.iter().filter(|w| w.group.is_none()).collect();
        return if ungrouped.is_empty() {
            windows.iter().collect()
        } else {
            ungrouped
        };
    };
    let matched: Vec<&QuotaWindow> = windows
        .iter()
        .filter(|w| w.group.as_deref().is_some_and(|g| g.contains(p)))
        .collect();
    if !matched.is_empty() {
        return matched;
    }
    let ungrouped: Vec<&QuotaWindow> = windows.iter().filter(|w| w.group.is_none()).collect();
    if ungrouped.is_empty() {
        windows.iter().collect()
    } else {
        ungrouped
    }
}

/// The window furthest past its high-water gate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockingWindow {
    pub window: QuotaWindow,
    pub threshold: f64,
    pub deficit: f64,
    pub exhausted: bool,
}

/// Verdict on whether one pool's windows allow new work.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolVerdict {
    pub active: Vec<QuotaWindow>,
    pub turned_over: bool,
    pub blocking: Option<BlockingWindow>,
}

/// Evaluate whether a set of windows blocks new work at `now_ms`.
pub fn pool_verdict(windows: &[QuotaWindow], now_ms: i64) -> PoolVerdict {
    let mut active = Vec::new();
    let mut turned_over = false;
    let mut blocking: Option<BlockingWindow> = None;

    for w in windows {
        if window_expired(w, now_ms) {
            turned_over = true;
            continue;
        }
        active.push(w.clone());
        let threshold = window_high_water(Some(w));
        if w.percent < threshold {
            continue;
        }
        let deficit = w.percent - threshold;
        let exhausted = window_exhausted(w);
        let better = match &blocking {
            None => true,
            Some(prev) => {
                (exhausted && !prev.exhausted)
                    || (exhausted == prev.exhausted && deficit > prev.deficit)
            }
        };
        if better {
            blocking = Some(BlockingWindow {
                window: w.clone(),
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

/// Severity classification of a vendor rate-limit signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RateLimitKind {
    Allowed,
    Caution,
    Refusal,
}

/// Which window scope a rate-limit signal names.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub enum RateLimitWindowScope {
    Session,
    Weekly,
    Pool(String),
    Other(String),
}

/// Raw live rate-limit event emitted by a stream or refusal handler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveRateLimit {
    pub status: String,
    pub window_id: String,
    pub resets_at: Option<i64>,
    pub sampled_at: i64,
}

/// Classified rate-limit reading naming the window, severity, freshness, and basis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifiedRateLimit {
    pub kind: RateLimitKind,
    pub status: String,
    pub window_id: String,
    pub scope: RateLimitWindowScope,
    pub age_ms: i64,
    pub fresh: bool,
    pub expired: bool,
    pub resets_at: Option<i64>,
    pub basis: String,
}

/// Is `status` a hard vendor refusal (`rejected`)?
pub fn is_refusal(status: &str) -> bool {
    status == "rejected"
}

/// Is `window_id` one of the short session rate-limit pools?
pub fn is_session_rate_window(window_id: &str) -> bool {
    matches!(window_id, "five_hour" | "5h" | "session")
}

/// Build the window id used for a pool-scoped refusal sample.
pub fn pool_rate_limit_window(pool: Option<&str>) -> String {
    match pool {
        Some(p) if !p.is_empty() => format!("{POOL_REFUSAL_PREFIX}{p}"),
        _ => "quota".to_string(),
    }
}

/// Classify a vendor rate-limit sample, naming its window and separating caution from refusal.
pub fn classify_rate_limit(sample: &LiveRateLimit, now_ms: i64) -> ClassifiedRateLimit {
    let kind = if is_refusal(&sample.status) {
        RateLimitKind::Refusal
    } else if sample.status == "allowed" {
        RateLimitKind::Allowed
    } else {
        // `allowed_warning` and any other non-`allowed`, non-`rejected` status is a caution.
        RateLimitKind::Caution
    };

    let scope = if let Some(pool) = sample.window_id.strip_prefix(POOL_REFUSAL_PREFIX) {
        RateLimitWindowScope::Pool(pool.to_string())
    } else if is_session_rate_window(&sample.window_id) {
        RateLimitWindowScope::Session
    } else if matches!(sample.window_id.as_str(), "seven_day" | "7d" | "weekly")
        || sample.window_id.to_ascii_lowercase().contains("weekly")
    {
        RateLimitWindowScope::Weekly
    } else {
        RateLimitWindowScope::Other(sample.window_id.clone())
    };

    let age_ms = (now_ms - sample.sampled_at).max(0);
    let expired = sample.resets_at.is_some_and(|r| r <= now_ms);
    let fresh = !expired && age_ms <= RATE_STATUS_FRESH_MS;
    let kind_label = match kind {
        RateLimitKind::Allowed => "allowed",
        RateLimitKind::Caution => "caution (not a refusal)",
        RateLimitKind::Refusal => "refusal",
    };
    let freshness_label = if expired {
        "expired"
    } else if fresh {
        "fresh"
    } else {
        "stale"
    };
    let basis = format!(
        "window '{}' reported '{}' → {kind_label} ({freshness_label}, {} old)",
        sample.window_id,
        sample.status,
        format_age(age_ms)
    );

    ClassifiedRateLimit {
        kind,
        status: sample.status.clone(),
        window_id: sample.window_id.clone(),
        scope,
        age_ms,
        fresh,
        expired,
        resets_at: sample.resets_at,
        basis,
    }
}

/// Select the newest fresh, unexpired **refusal** matching `pool` (never hidden by a newer caution).
pub fn select_active_refusal(
    samples: &[LiveRateLimit],
    now_ms: i64,
    pool: Option<&str>,
) -> Option<ClassifiedRateLimit> {
    let target_pool_id = pool.map(|p| format!("{POOL_REFUSAL_PREFIX}{p}"));
    samples
        .iter()
        .filter(|s| is_refusal(&s.status))
        .filter(|s| match &target_pool_id {
            Some(pid) => s.window_id == *pid || !s.window_id.starts_with(POOL_REFUSAL_PREFIX),
            None => !s.window_id.starts_with(POOL_REFUSAL_PREFIX),
        })
        .max_by_key(|s| s.sampled_at)
        .map(|s| classify_rate_limit(s, now_ms))
        .filter(|c| c.fresh && !c.expired)
}

/// Select the newest unexpired sample on the **session** window (`five_hour` / `5h` / `session`).
pub fn select_session_rate_limit(
    samples: &[LiveRateLimit],
    now_ms: i64,
) -> Option<ClassifiedRateLimit> {
    samples
        .iter()
        .filter(|s| is_session_rate_window(&s.window_id))
        .filter(|s| !s.resets_at.is_some_and(|r| r <= now_ms))
        .max_by_key(|s| s.sampled_at)
        .map(|s| classify_rate_limit(s, now_ms))
}
