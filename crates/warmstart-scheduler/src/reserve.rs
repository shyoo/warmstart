//! Compaction reserve math matching `src/daemon/reserve.ts`.
//!
//! `unknown` is its own verdict — never collapsed into `ok`. Window pressure (fresh percentage at
//! or above a pool's high-water gate) can promote a worker to `at_risk` even before token
//! calibration samples exist.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use warmstart_cost::catalog::{CostModel, PriceVerdict};
use warmstart_cost::quota::{
    window_expired, window_high_water, windows_for_pool, DatedQuota, LiveRateLimit,
    QUOTA_STALE_AFTER_MS,
};

pub const MIN_CALIBRATION_SAMPLES: u64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReserveVerdict {
    Ok,
    AtRisk,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReserveSession {
    pub adapter_id: String,
    pub context_tokens: u64,
    pub model: Option<String>,
    /// Metered quota pool this session draws from (resolved from cost model data, never name guesses).
    pub pool: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalibrationSample {
    pub tokens_per_percent: f64,
    pub samples: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequiredReserve {
    pub tokens: u64,
    pub sessions: usize,
    pub unpriced: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemainingTokens {
    pub tokens: Option<u64>,
    pub basis: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowPressure {
    pub percent: f64,
    pub label: String,
    pub threshold: f64,
    pub sampled_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReserveState {
    pub worker_id: String,
    pub verdict: ReserveVerdict,
    pub required_tokens: u64,
    pub remaining_tokens: Option<u64>,
    pub live_sessions: usize,
    pub unpriced_sessions: usize,
    pub reason: String,
}

/// Update a worker's rolling-mean percent→token calibration sample.
/// Only call when a single session was active across the sampled span.
pub fn update_rolling_calibration(
    existing: Option<CalibrationSample>,
    tokens: u64,
    percent_delta: f64,
) -> Option<CalibrationSample> {
    if !percent_delta.is_finite() || percent_delta <= 0.0 || tokens == 0 {
        return None;
    }
    let observed = tokens as f64 / percent_delta;
    let samples = existing.map_or(1, |c| c.samples + 1);
    let tokens_per_percent = match existing {
        Some(prev) => prev.tokens_per_percent + (observed - prev.tokens_per_percent) / samples as f64,
        None => observed,
    };
    Some(CalibrationSample {
        tokens_per_percent,
        samples,
    })
}

/// Total input-token equivalents needed to compact every live session on a worker.
pub fn required_reserve<'a, F>(sessions: &[ReserveSession], cost_model_for: F) -> RequiredReserve
where
    F: Fn(&str) -> Option<&'a CostModel>,
{
    let mut tokens = 0.0;
    let mut unpriced = 0usize;
    for session in sessions {
        let Some(model) = cost_model_for(&session.adapter_id) else {
            unpriced += 1;
            continue;
        };
        match model.cost_of_compact(session.context_tokens) {
            PriceVerdict::Priced { value, .. } => tokens += value,
            PriceVerdict::Unpriced { .. } => unpriced += 1,
        }
    }
    RequiredReserve {
        tokens: tokens.round().max(0.0) as u64,
        sessions: sessions.len(),
        unpriced,
    }
}

/// Estimate remaining tokens from a fresh 5h/session percentage and a learned calibration.
pub fn remaining_tokens_from(
    fresh_session_percent: Option<(f64, i64)>,
    has_metered_turn: bool,
    calibration: Option<CalibrationSample>,
    now_ms: i64,
) -> RemainingTokens {
    let Some((percent, sampled_at)) = fresh_session_percent else {
        return RemainingTokens {
            tokens: None,
            basis: "no fresh percentage".to_string(),
        };
    };
    if percent <= 0.0 || now_ms - sampled_at >= QUOTA_STALE_AFTER_MS {
        return RemainingTokens {
            tokens: None,
            basis: "no fresh percentage".to_string(),
        };
    }
    if !has_metered_turn {
        return RemainingTokens {
            tokens: None,
            basis: "no metered turn to calibrate against".to_string(),
        };
    }
    let Some(cal) = calibration.filter(|c| c.samples >= MIN_CALIBRATION_SAMPLES) else {
        return RemainingTokens {
            tokens: None,
            basis: "percent→token conversion not learned yet".to_string(),
        };
    };
    let remaining_pct = (100.0 - percent).max(0.0);
    RemainingTokens {
        tokens: Some((remaining_pct * cal.tokens_per_percent).round().max(0.0) as u64),
        basis: format!(
            "{}% × {} tok/% ({} samples)",
            remaining_pct.round() as i64,
            cal.tokens_per_percent.round() as i64,
            cal.samples
        ),
    }
}

/// Worst fresh, unexpired quota window across the pools currently used by live sessions.
pub fn window_pressure(
    quota: Option<&DatedQuota>,
    sessions: &[ReserveSession],
    now_ms: i64,
) -> Option<WindowPressure> {
    let quota = quota?;
    if quota.stale || quota.snapshot.windows.is_empty() || sessions.is_empty() {
        return None;
    }

    let pools: BTreeSet<Option<&str>> = sessions.iter().map(|s| s.pool.as_deref()).collect();
    let mut worst: Option<(WindowPressure, f64)> = None;

    for pool in pools {
        for window in windows_for_pool(&quota.snapshot.windows, pool) {
            if window_expired(window, now_ms) {
                continue;
            }
            let threshold = window_high_water(Some(window));
            let deficit = window.percent - threshold;
            let replace = match &worst {
                None => true,
                Some((_, prev_deficit)) => deficit > *prev_deficit,
            };
            if replace {
                let label = if window.label.is_empty() {
                    window.id.clone()
                } else {
                    window.label.clone()
                };
                worst = Some((
                    WindowPressure {
                        percent: window.percent,
                        label,
                        threshold,
                        sampled_at: quota.snapshot.sampled_at,
                    },
                    deficit,
                ));
            }
        }
    }

    worst.map(|(p, _)| p)
}

/// Evaluate a worker's compaction reserve state (matches `reserveState` in `src/daemon/reserve.ts`).
pub fn evaluate_reserve(
    worker_id: &str,
    required: RequiredReserve,
    remaining: &RemainingTokens,
    quota: Option<&DatedQuota>,
    sessions: &[ReserveSession],
    last_rate_limit: Option<&LiveRateLimit>,
    now_ms: i64,
) -> ReserveState {
    if required.sessions == 0 {
        return ReserveState {
            worker_id: worker_id.to_string(),
            verdict: ReserveVerdict::Ok,
            required_tokens: 0,
            remaining_tokens: remaining.tokens,
            live_sessions: 0,
            unpriced_sessions: 0,
            reason: "nothing to save".to_string(),
        };
    }

    if let Some(pressure) = window_pressure(quota, sessions, now_ms) {
        if pressure.percent >= pressure.threshold {
            let pct_suffix = if remaining.tokens.is_none() {
                format!(" ({}, so this is the percentage level)", remaining.basis)
            } else {
                String::new()
            };
            return ReserveState {
                worker_id: worker_id.to_string(),
                verdict: ReserveVerdict::AtRisk,
                required_tokens: required.tokens,
                remaining_tokens: remaining.tokens,
                live_sessions: required.sessions,
                unpriced_sessions: required.unpriced,
                reason: format!(
                    "{}% of its {} window used - at or past the {}% mark where this fleet stops sending it work, so the {} session(s) it still holds should be saved now{pct_suffix}",
                    pressure.percent.round() as i64,
                    pressure.label,
                    pressure.threshold.round() as i64,
                    required.sessions
                ),
            };
        }
    }

    let Some(rem_tokens) = remaining.tokens else {
        let rate_note = match last_rate_limit {
            Some(rate) => format!(" · last live status: {}", rate.status),
            None => String::new(),
        };
        return ReserveState {
            worker_id: worker_id.to_string(),
            verdict: ReserveVerdict::Unknown,
            required_tokens: required.tokens,
            remaining_tokens: None,
            live_sessions: required.sessions,
            unpriced_sessions: required.unpriced,
            reason: format!(
                "{}{rate_note} · would need {} tokens to save {} session(s)",
                remaining.basis, required.tokens, required.sessions
            ),
        };
    };

    let verdict = if rem_tokens >= required.tokens {
        ReserveVerdict::Ok
    } else {
        ReserveVerdict::AtRisk
    };
    ReserveState {
        worker_id: worker_id.to_string(),
        verdict,
        required_tokens: required.tokens,
        remaining_tokens: Some(rem_tokens),
        live_sessions: required.sessions,
        unpriced_sessions: required.unpriced,
        reason: format!(
            "{rem_tokens} left vs {} needed to save {} session(s) · {}",
            required.tokens, required.sessions, remaining.basis
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use warmstart_cost::quota::stamp_quota_freshness;
    use warmstart_protocol::{QuotaSnapshot, QuotaSource, QuotaWindow};

    const NOW: i64 = 1_798_225_200_000;

    fn session(pool: Option<&str>) -> ReserveSession {
        ReserveSession {
            adapter_id: "sample".into(),
            context_tokens: 200_000,
            model: Some("m1".into()),
            pool: pool.map(str::to_string),
        }
    }

    fn dated(windows: Vec<QuotaWindow>, age_ms: i64) -> DatedQuota {
        stamp_quota_freshness(
            QuotaSnapshot {
                worker_id: "w1".into(),
                windows,
                sampled_at: NOW - age_ms,
                source: QuotaSource::Cli,
                error: None,
                vendor_silent: None,
            },
            false,
            NOW,
        )
    }

    #[test]
    fn rolling_calibration_computes_exact_mean_and_requires_three_samples() {
        let s1 = update_rolling_calibration(None, 100_000, 10.0).unwrap();
        assert_eq!(s1.samples, 1);
        assert!((s1.tokens_per_percent - 10_000.0).abs() < 1e-6);

        let s2 = update_rolling_calibration(Some(s1), 200_000, 10.0).unwrap();
        assert_eq!(s2.samples, 2);
        assert!((s2.tokens_per_percent - 15_000.0).abs() < 1e-6);

        let not_ready = remaining_tokens_from(Some((50.0, NOW - 1_000)), true, Some(s2), NOW);
        assert!(not_ready.tokens.is_none());
        assert!(not_ready.basis.contains("not learned yet"));

        let s3 = update_rolling_calibration(Some(s2), 300_000, 10.0).unwrap();
        assert_eq!(s3.samples, 3);
        assert!((s3.tokens_per_percent - 20_000.0).abs() < 1e-6);

        let ready = remaining_tokens_from(Some((40.0, NOW - 1_000)), true, Some(s3), NOW);
        assert_eq!(ready.tokens, Some(1_200_000));
    }

    #[test]
    fn reserve_returns_ok_when_empty_unknown_without_evidence_and_at_risk_on_pressure() {
        let unknown_rem = RemainingTokens {
            tokens: None,
            basis: "no fresh percentage".into(),
        };

        // Zero sessions -> ok
        let empty = evaluate_reserve(
            "w1",
            RequiredReserve {
                tokens: 0,
                sessions: 0,
                unpriced: 0,
            },
            &unknown_rem,
            None,
            &[],
            None,
            NOW,
        );
        assert_eq!(empty.verdict, ReserveVerdict::Ok);

        // Live session with no calibration and no pressure -> unknown (NOT ok)
        let sessions = vec![session(Some("claude"))];
        let req = RequiredReserve {
            tokens: 50_000,
            sessions: 1,
            unpriced: 0,
        };
        let unk = evaluate_reserve("w1", req, &unknown_rem, None, &sessions, None, NOW);
        assert_eq!(unk.verdict, ReserveVerdict::Unknown);

        // Fresh window at 92% promotes to at_risk even when remaining tokens are unknown
        let q = dated(
            vec![QuotaWindow {
                id: "5h".into(),
                label: "5h".into(),
                percent: 92.0,
                resets_at: Some(NOW + 3_600_000),
                group: Some("claude".into()),
                duration_ms: Some(5 * 3_600_000),
            }],
            60_000,
        );
        let at_risk = evaluate_reserve("w1", req, &unknown_rem, Some(&q), &sessions, None, NOW);
        assert_eq!(at_risk.verdict, ReserveVerdict::AtRisk);
        assert!(at_risk.reason.contains("92%"));

        // Stale window at 99% does NOT trigger window_pressure
        let stale = dated(q.snapshot.windows.clone(), 20 * 60_000);
        assert!(window_pressure(Some(&stale), &sessions, NOW).is_none());

        // Fresh window on a DIFFERENT pool does NOT affect this session's pool
        let other_pool = vec![session(Some("gemini"))];
        let gemini_q = dated(
            vec![
                QuotaWindow {
                    id: "5h:claude".into(),
                    label: "Claude 5h".into(),
                    percent: 95.0,
                    resets_at: Some(NOW + 3_600_000),
                    group: Some("claude".into()),
                    duration_ms: Some(5 * 3_600_000),
                },
                QuotaWindow {
                    id: "5h:gemini".into(),
                    label: "Gemini 5h".into(),
                    percent: 20.0,
                    resets_at: Some(NOW + 3_600_000),
                    group: Some("gemini".into()),
                    duration_ms: Some(5 * 3_600_000),
                },
            ],
            60_000,
        );
        let p = window_pressure(Some(&gemini_q), &other_pool, NOW).unwrap();
        assert_eq!(p.percent, 20.0);

        // Token-based comparison when calibrated and below pressure
        let ok_rem = RemainingTokens {
            tokens: Some(80_000),
            basis: "calibrated".into(),
        };
        let low_rem = RemainingTokens {
            tokens: Some(20_000),
            basis: "calibrated".into(),
        };
        assert_eq!(
            evaluate_reserve("w1", req, &ok_rem, None, &sessions, None, NOW).verdict,
            ReserveVerdict::Ok
        );
        assert_eq!(
            evaluate_reserve("w1", req, &low_rem, None, &sessions, None, NOW).verdict,
            ReserveVerdict::AtRisk
        );
    }

    #[test]
    fn required_reserve_counts_unpriced_sessions_honestly() {
        let sessions = vec![session(None), session(None)];
        let req = required_reserve(&sessions, |_| None);
        assert_eq!(req.tokens, 0);
        assert_eq!(req.sessions, 2);
        assert_eq!(req.unpriced, 2);
    }
}
