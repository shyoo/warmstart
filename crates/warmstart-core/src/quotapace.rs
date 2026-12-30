//! Shared quota pace calculations for the fleet strip, mobile gauges, and router.
//!
//! Ported from `src/shared/quotapace.ts` (`t1611` pace/hot/spare math and thresholds verbatim).

use serde::{Deserialize, Serialize};
use warmstart_protocol::QuotaWindow;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaceStatus {
    Spare,
    OnPace,
    Hot,
    VeryHot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaceUrgency {
    Ok,
    Warn,
    Danger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaPacingMode {
    #[default]
    Steady,
    FrontLoaded,
    Aggressive,
}

impl QuotaPacingMode {
    /// Exponent α in `target(t) = t^α` for long windows (`>= 24h`).
    pub fn alpha(self) -> f64 {
        match self {
            Self::Steady => 1.0,
            Self::FrontLoaded => 0.50,
            Self::Aggressive => 0.35,
        }
    }

    pub fn is_front_loaded(self) -> bool {
        self != Self::Steady
    }

    /// Parse stored `workers.quota_pacing_json`, falling back to `Steady` when absent or invalid.
    pub fn parse_json(raw: Option<&str>) -> Self {
        let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::Steady;
        };
        serde_json::from_str::<QuotaPacing>(text)
            .map(|p| p.mode)
            .unwrap_or(Self::Steady)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaPacing {
    #[serde(default)]
    pub mode: QuotaPacingMode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowPace {
    pub duration_ms: i64,
    pub elapsed_pct: f64,
    /// Pace target percentage: equal to `elapsed_pct` when linear, or `100 * (elapsed_pct / 100)^α`
    /// on long windows (`>= 24h`) when front-loaded.
    pub target_pct: f64,
    /// True only when a non-steady pacing curve actually applied to this window (`>= 24h`).
    pub front_loaded: bool,
    pub used_pct: f64,
    /// `target_pct - used_pct`: positive is spare (under pace), negative is hot (ahead of pace).
    pub delta_pct: f64,
    pub status: PaceStatus,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaResetSample {
    pub percent: f64,
    pub resets_at: i64,
    pub sampled_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaResetKind {
    Scheduled,
    Early,
    Drop,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaHistorySample {
    pub sampled_at: i64,
    pub percent: f64,
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaResetEvent {
    pub sampled_at: i64,
    pub kind: QuotaResetKind,
    pub from_percent: f64,
    pub to_percent: f64,
    pub prev_resets_at: Option<i64>,
    pub next_resets_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowResetStats {
    pub total_cycles: usize,
    pub early_resets: usize,
    pub scheduled_resets: usize,
    pub median_early_days: Option<f64>,
    pub median_early_used_pct: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolPaceTerm {
    /// Signed routing value in `[-1, +1]`: positive is spare, negative is hot, `0` is neutral/unknown.
    pub value: f64,
    pub measurable: bool,
    pub basis: String,
}

pub const PACE_SPARE_THRESHOLD: f64 = 5.0;
pub const PACE_HOT_THRESHOLD: f64 = -5.0;
pub const PACE_VERY_HOT_THRESHOLD: f64 = -20.0;
pub const PACE_LONG_WEIGHT: f64 = 0.65;
pub const PACE_SHORT_WEIGHT: f64 = 0.35;
pub const PACE_SKEW_TOLERANCE_MS: i64 = 5 * 60_000;

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
const LONG_WINDOW_THRESHOLD_MS: i64 = 24 * HOUR_MS;
const RESET_JUMP_MS: i64 = 6 * HOUR_MS;
const SCHEDULED_GRACE_MS: i64 = 2 * HOUR_MS;
const REVERT_WINDOW_MS: i64 = 2 * HOUR_MS;
const DROP_THRESHOLD_PCT: f64 = 10.0;

fn is_js_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Match JS regex `/\b(\d+)<unit>\b/i`.
fn find_duration_unit(text: &str, unit_lower: u8) -> Option<i64> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        if bytes[i].is_ascii_digit() {
            let left_boundary = i == 0 || !is_js_word_byte(bytes[i - 1]);
            let start = i;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if left_boundary && i < len && bytes[i].to_ascii_lowercase() == unit_lower {
                let right_boundary = i + 1 == len || !is_js_word_byte(bytes[i + 1]);
                if right_boundary {
                    if let Ok(n) = text[start..i].parse::<i64>() {
                        if n > 0 {
                            return Some(n);
                        }
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Match JS regex `/\bweekly\b/i`.
fn contains_weekly_word(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let needle = b"weekly";
    let mut start = 0;
    while let Some(pos) = lower[start..].find("weekly") {
        let idx = start + pos;
        let left_ok = idx == 0 || !is_js_word_byte(bytes[idx - 1]);
        let end = idx + needle.len();
        let right_ok = end == bytes.len() || !is_js_word_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn parse_duration_from_text(text: &str) -> Option<i64> {
    if let Some(days) = find_duration_unit(text, b'd') {
        return days.checked_mul(DAY_MS);
    }
    if let Some(hours) = find_duration_unit(text, b'h') {
        return hours.checked_mul(HOUR_MS);
    }
    None
}

/// Resolve a quota window's period in ms, or `None` when unknown (never guessed).
pub fn window_duration_ms(id: &str, label: &str, duration_ms: Option<i64>) -> Option<i64> {
    if let Some(d) = duration_ms {
        if d > 0 {
            return Some(d);
        }
    }
    if let Some(from_id) = parse_duration_from_text(id) {
        return Some(from_id);
    }
    if let Some(from_label) = parse_duration_from_text(label) {
        return Some(from_label);
    }
    let lower_id = id.to_ascii_lowercase();
    if lower_id == "session" || lower_id == "5h" || lower_id.starts_with("5h:") {
        return Some(5 * HOUR_MS);
    }
    if lower_id == "weekly"
        || lower_id.starts_with("weekly:")
        || lower_id.starts_with("weekly_")
        || contains_weekly_word(label)
    {
        return Some(7 * DAY_MS);
    }
    None
}

/// Convenience wrapper taking a `QuotaWindow`.
pub fn window_duration_ms_of(window: &QuotaWindow) -> Option<i64> {
    window_duration_ms(&window.id, &window.label, window.duration_ms)
}

/// Compute how far a quota window is ahead or behind steady (linear) burn pace.
pub fn window_pace(window: &QuotaWindow, now_ms: i64) -> Option<WindowPace> {
    window_pace_for(window, now_ms, QuotaPacingMode::Steady)
}

/// Compute how far a quota window is ahead or behind the configured burn pace curve.
/// Short windows (`< 24h`) always remain strictly linear even under front-loaded pacing.
pub fn window_pace_for(
    window: &QuotaWindow,
    now_ms: i64,
    mode: QuotaPacingMode,
) -> Option<WindowPace> {
    let resets_at = window.resets_at?;
    let remaining_ms = resets_at - now_ms;
    if remaining_ms <= 0 {
        return None;
    }

    let duration_ms = window_duration_ms_of(window)?;
    if remaining_ms > duration_ms + PACE_SKEW_TOLERANCE_MS {
        return None;
    }

    let elapsed_pct =
        ((1.0 - (remaining_ms as f64) / (duration_ms as f64)) * 100.0).clamp(0.0, 100.0);
    let front_loaded = mode.is_front_loaded() && duration_ms >= LONG_WINDOW_THRESHOLD_MS;
    let target_pct = if front_loaded {
        ((elapsed_pct / 100.0).powf(mode.alpha()) * 100.0).clamp(0.0, 100.0)
    } else {
        elapsed_pct
    };
    let used_pct = if window.percent.is_nan() {
        f64::NAN
    } else {
        window.percent.clamp(0.0, 100.0)
    };
    let delta_pct = target_pct - used_pct;

    let status = if delta_pct <= PACE_VERY_HOT_THRESHOLD {
        PaceStatus::VeryHot
    } else if delta_pct <= PACE_HOT_THRESHOLD {
        PaceStatus::Hot
    } else if delta_pct >= PACE_SPARE_THRESHOLD {
        PaceStatus::Spare
    } else {
        PaceStatus::OnPace
    };

    Some(WindowPace {
        duration_ms,
        elapsed_pct,
        target_pct,
        front_loaded,
        used_pct,
        delta_pct,
        status,
    })
}

/// Map a quota reading to its visual bar tone.
pub fn quota_pace_urgency<F>(
    percent_used: f64,
    pace: Option<&WindowPace>,
    fallback: F,
) -> PaceUrgency
where
    F: FnOnce(f64) -> PaceUrgency,
{
    let Some(p) = pace else {
        return fallback(percent_used);
    };
    match p.status {
        PaceStatus::VeryHot => PaceUrgency::Danger,
        PaceStatus::Hot => PaceUrgency::Warn,
        PaceStatus::Spare | PaceStatus::OnPace => PaceUrgency::Ok,
    }
}

pub fn pace_status_label(status: PaceStatus) -> &'static str {
    match status {
        PaceStatus::Spare => "spare",
        PaceStatus::OnPace => "on pace",
        PaceStatus::Hot => "hot",
        PaceStatus::VeryHot => "very hot",
    }
}

/// JavaScript `Math.round(x)` semantics: `Math.floor(x + 0.5)`.
fn js_round(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

fn format_signed_delta(delta_pct: f64) -> String {
    let rounded = js_round(delta_pct);
    if rounded > 0 {
        format!("+{rounded}%")
    } else if rounded < 0 {
        format!("\u{2212}{}%", rounded.abs())
    } else {
        "0%".to_string()
    }
}

pub fn format_window_pace_tooltip(label: &str, pace: Option<&WindowPace>) -> String {
    let Some(p) = pace else {
        return label.to_string();
    };
    if p.front_loaded {
        format!(
            "{label}\n{}% used · {}% early target ({}% elapsed, {} {})",
            js_round(p.used_pct),
            js_round(p.target_pct),
            js_round(p.elapsed_pct),
            format_signed_delta(p.delta_pct),
            pace_status_label(p.status)
        )
    } else {
        format!(
            "{label}\n{}% used · {}% elapsed ({} {})",
            js_round(p.used_pct),
            js_round(p.elapsed_pct),
            format_signed_delta(p.delta_pct),
            pace_status_label(p.status)
        )
    }
}

fn describe_window_pace(window: &QuotaWindow, pace: &WindowPace) -> String {
    let label = if window.label.is_empty() {
        window.id.as_str()
    } else {
        window.label.as_str()
    };
    if pace.front_loaded {
        format!(
            "{label} {}% used vs {}% early target ({}% elapsed, {} {})",
            js_round(pace.used_pct),
            js_round(pace.target_pct),
            js_round(pace.elapsed_pct),
            format_signed_delta(pace.delta_pct),
            pace_status_label(pace.status)
        )
    } else {
        format!(
            "{label} {}% used vs {}% elapsed ({} {})",
            js_round(pace.used_pct),
            js_round(pace.elapsed_pct),
            format_signed_delta(pace.delta_pct),
            pace_status_label(pace.status)
        )
    }
}

fn pick_tightest<'a>(
    entries: &'a [(&'a QuotaWindow, WindowPace)],
) -> &'a (&'a QuotaWindow, WindowPace) {
    let mut best = &entries[0];
    for item in &entries[1..] {
        if item.1.delta_pct < best.1.delta_pct {
            best = item;
        }
    }
    best
}

/// Compute the signed `quotaPace` routing term for a candidate's trusted quota windows (steady curve).
pub fn pool_pace(trusted_windows: &[QuotaWindow], now_ms: i64) -> PoolPaceTerm {
    pool_pace_for(trusted_windows, now_ms, QuotaPacingMode::Steady)
}

/// Compute the signed `quotaPace` routing term for a candidate's trusted quota windows
/// under the configured pacing mode (front-loading applies only to long windows `>= 24h`).
pub fn pool_pace_for(
    trusted_windows: &[QuotaWindow],
    now_ms: i64,
    mode: QuotaPacingMode,
) -> PoolPaceTerm {
    let mut short_list: Vec<(&QuotaWindow, WindowPace)> = Vec::new();
    let mut long_list: Vec<(&QuotaWindow, WindowPace)> = Vec::new();

    for w in trusted_windows {
        let Some(pace) = window_pace_for(w, now_ms, mode) else {
            continue;
        };
        if pace.duration_ms < LONG_WINDOW_THRESHOLD_MS {
            short_list.push((w, pace));
        } else {
            long_list.push((w, pace));
        }
    }

    if short_list.is_empty() && long_list.is_empty() {
        return PoolPaceTerm {
            value: 0.0,
            measurable: false,
            basis: "no trusted quota window with a known reset duration — unknown scores 0, never a guess".to_string(),
        };
    }

    let long_pick = if long_list.is_empty() {
        None
    } else {
        Some(pick_tightest(&long_list))
    };
    let short_pick = if short_list.is_empty() {
        None
    } else {
        Some(pick_tightest(&short_list))
    };

    let (raw_value, detail) = match (long_pick, short_pick) {
        (Some(lp), Some(sp)) => {
            let rv = PACE_LONG_WEIGHT * (lp.1.delta_pct / 100.0)
                + PACE_SHORT_WEIGHT * (sp.1.delta_pct / 100.0);
            let det = format!(
                "{}; {} (65% long / 35% short)",
                describe_window_pace(lp.0, &lp.1),
                describe_window_pace(sp.0, &sp.1)
            );
            (rv, det)
        }
        (Some(lp), None) => (
            lp.1.delta_pct / 100.0,
            describe_window_pace(lp.0, &lp.1),
        ),
        (None, Some(sp)) => (
            sp.1.delta_pct / 100.0,
            describe_window_pace(sp.0, &sp.1),
        ),
        (None, None) => unreachable!(),
    };

    let value = raw_value.clamp(-1.0, 1.0);
    let formatted = if value > 0.0 {
        format!("+{value:.2}")
    } else if value < 0.0 {
        format!("\u{2212}{:.2}", value.abs())
    } else {
        "0.00".to_string()
    };

    PoolPaceTerm {
        value,
        measurable: true,
        basis: format!("{detail} → {formatted}"),
    }
}

fn sorted_median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1] + values[mid]) / 2.0)
    }
}

/// Summarize observed early vs scheduled resets from chronologically ordered samples of one long window.
///
/// Only long windows (`>= 24h`) are summarized. Idle 0% sliding reset clocks, transient glitches
/// that revert within 2 hours, and monitoring gaps spanning more than one full cycle are excluded.
pub fn summarize_window_resets(
    samples: &[QuotaResetSample],
    duration_ms: i64,
) -> Option<WindowResetStats> {
    if duration_ms < LONG_WINDOW_THRESHOLD_MS {
        return None;
    }
    let valid: Vec<QuotaResetSample> = samples
        .iter()
        .copied()
        .filter(|s| s.resets_at > s.sampled_at && (s.resets_at - s.sampled_at) <= duration_ms + HOUR_MS)
        .collect();
    if valid.len() < 2 {
        return None;
    }

    let mut cyc_resets_at = valid[0].resets_at;
    let mut cyc_max_pct = valid[0].percent;
    let mut scheduled_resets = 0usize;
    let mut early_days: Vec<f64> = Vec::new();
    let mut early_used_pcts: Vec<f64> = Vec::new();

    for i in 1..valid.len() {
        let s = valid[i];
        if s.resets_at - cyc_resets_at > RESET_JUMP_MS {
            let end = (i + 5).min(valid.len());
            let reverts = valid[i + 1..end].iter().any(|next| {
                (next.resets_at - cyc_resets_at).abs() <= RESET_JUMP_MS
                    && (next.sampled_at - s.sampled_at) < REVERT_WINDOW_MS
            });
            if reverts {
                continue;
            }
            let scheduled_passed = s.sampled_at >= cyc_resets_at - SCHEDULED_GRACE_MS;
            if cyc_max_pct > 0.0 {
                if !scheduled_passed {
                    if s.percent < cyc_max_pct {
                        let inferred_start = cyc_resets_at - duration_ms;
                        let elapsed = s.sampled_at - inferred_start;
                        if elapsed > 0 && elapsed < duration_ms - RESET_JUMP_MS {
                            early_days.push(elapsed as f64 / DAY_MS as f64);
                            early_used_pcts.push(cyc_max_pct);
                        }
                    }
                } else if s.sampled_at - cyc_resets_at <= duration_ms {
                    scheduled_resets += 1;
                }
            }
            cyc_resets_at = s.resets_at;
            cyc_max_pct = s.percent;
        } else {
            if s.percent > cyc_max_pct {
                cyc_max_pct = s.percent;
            }
            if cyc_max_pct == 0.0 {
                cyc_resets_at = s.resets_at;
            }
        }
    }

    let early_resets = early_days.len();
    let total_cycles = early_resets + scheduled_resets;
    if total_cycles == 0 {
        return None;
    }

    Some(WindowResetStats {
        total_cycles,
        early_resets,
        scheduled_resets,
        median_early_days: sorted_median(early_days),
        median_early_used_pct: sorted_median(early_used_pcts),
    })
}

/// Detect reset events from chronologically ordered samples of one long quota window.
///
/// Reuses the same `resets_at` jump, scheduled grace, and transient-glitch filtering as
/// [`summarize_window_resets`], while also emitting `QuotaResetKind::Drop` when `resets_at` is
/// absent and usage drops sharply (`>= 10pp`) without rebounding within 2 hours.
pub fn detect_window_resets(
    samples: &[QuotaHistorySample],
    duration_ms: i64,
) -> Vec<QuotaResetEvent> {
    if samples.len() < 2 || duration_ms <= 0 {
        return Vec::new();
    }

    let mut events = Vec::new();
    let mut prev_percent = samples[0].percent;
    let mut cyc_resets_at = samples[0]
        .resets_at
        .filter(|&r| r > samples[0].sampled_at && (r - samples[0].sampled_at) <= duration_ms + HOUR_MS);
    let mut cyc_max_pct = samples[0].percent;

    for i in 1..samples.len() {
        let s = samples[i];
        let valid_reset = s
            .resets_at
            .filter(|&r| r > s.sampled_at && (r - s.sampled_at) <= duration_ms + HOUR_MS);

        if let (Some(prev_r), Some(curr_r)) = (cyc_resets_at, valid_reset) {
            if curr_r - prev_r > RESET_JUMP_MS {
                let end = (i + 5).min(samples.len());
                let reverts = samples[i + 1..end].iter().any(|next| {
                    next.resets_at
                        .is_some_and(|nr| (nr - prev_r).abs() <= RESET_JUMP_MS)
                        && (next.sampled_at - s.sampled_at) < REVERT_WINDOW_MS
                });
                if reverts {
                    continue;
                }
                let scheduled_passed = s.sampled_at >= prev_r - SCHEDULED_GRACE_MS;
                if cyc_max_pct > 0.0 {
                    let from_percent = if prev_percent > 0.0 {
                        prev_percent
                    } else {
                        cyc_max_pct
                    };
                    if !scheduled_passed {
                        if s.percent < cyc_max_pct {
                            let inferred_start = prev_r - duration_ms;
                            let elapsed = s.sampled_at - inferred_start;
                            if elapsed > 0 && elapsed < duration_ms - RESET_JUMP_MS {
                                events.push(QuotaResetEvent {
                                    sampled_at: s.sampled_at,
                                    kind: QuotaResetKind::Early,
                                    from_percent,
                                    to_percent: s.percent,
                                    prev_resets_at: Some(prev_r),
                                    next_resets_at: Some(curr_r),
                                });
                            }
                        }
                    } else if s.sampled_at - prev_r <= duration_ms {
                        events.push(QuotaResetEvent {
                            sampled_at: s.sampled_at,
                            kind: QuotaResetKind::Scheduled,
                            from_percent,
                            to_percent: s.percent,
                            prev_resets_at: Some(prev_r),
                            next_resets_at: Some(curr_r),
                        });
                    }
                }
                cyc_resets_at = Some(curr_r);
                cyc_max_pct = s.percent;
                prev_percent = s.percent;
                continue;
            }
            if s.percent > cyc_max_pct {
                cyc_max_pct = s.percent;
            }
            if cyc_max_pct == 0.0 {
                cyc_resets_at = Some(curr_r);
            }
            prev_percent = s.percent;
            continue;
        }

        // No pair of valid reset timestamps to compare — detect sharp non-reverting drops.
        if prev_percent > 0.0 && prev_percent - s.percent >= DROP_THRESHOLD_PCT {
            let end = (i + 5).min(samples.len());
            let rebounds = samples[i + 1..end].iter().any(|next| {
                next.percent >= prev_percent - (DROP_THRESHOLD_PCT * 0.5)
                    && (next.sampled_at - s.sampled_at) < REVERT_WINDOW_MS
            });
            if !rebounds {
                events.push(QuotaResetEvent {
                    sampled_at: s.sampled_at,
                    kind: QuotaResetKind::Drop,
                    from_percent: prev_percent,
                    to_percent: s.percent,
                    prev_resets_at: cyc_resets_at,
                    next_resets_at: valid_reset,
                });
                cyc_max_pct = s.percent;
            }
        } else if s.percent > cyc_max_pct {
            cyc_max_pct = s.percent;
        }

        if let Some(curr_r) = valid_reset {
            if cyc_resets_at.is_none() || cyc_max_pct == 0.0 {
                cyc_resets_at = Some(curr_r);
            }
        }
        prev_percent = s.percent;
    }

    events
}

/// Downsample a chronologically ordered quota history series while keeping first/last points,
/// every point immediately before and after a detected reset, and per-bucket min/max extremes.
pub fn downsample_quota_history(
    samples: &[QuotaHistorySample],
    reset_timestamps: &[i64],
    max_points: usize,
) -> (Vec<QuotaHistorySample>, bool) {
    use std::collections::{BTreeSet, HashSet};

    if samples.len() <= max_points || max_points < 4 {
        return (samples.to_vec(), false);
    }

    let mut keep: BTreeSet<usize> = BTreeSet::new();
    keep.insert(0);
    keep.insert(samples.len() - 1);

    let reset_set: HashSet<i64> = reset_timestamps.iter().copied().collect();
    for (idx, s) in samples.iter().enumerate() {
        if reset_set.contains(&s.sampled_at) {
            if idx > 0 {
                keep.insert(idx - 1);
            }
            keep.insert(idx);
        }
    }

    let remaining = max_points.saturating_sub(keep.len());
    if remaining >= 2 && samples.len() > 2 {
        let interior_len = samples.len() - 2;
        let buckets = (remaining / 2).max(1).min(interior_len);
        for b in 0..buckets {
            let start = 1 + (b * interior_len) / buckets;
            let end = (1 + ((b + 1) * interior_len) / buckets).min(samples.len() - 1);
            if start >= end {
                continue;
            }
            let mut min_idx = start;
            let mut max_idx = start;
            for idx in (start + 1)..end {
                if samples[idx].percent < samples[min_idx].percent {
                    min_idx = idx;
                }
                if samples[idx].percent > samples[max_idx].percent {
                    max_idx = idx;
                }
            }
            keep.insert(min_idx);
            keep.insert(max_idx);
        }
    }

    let out: Vec<QuotaHistorySample> = keep.into_iter().map(|i| samples[i]).collect();
    let downsampled = out.len() < samples.len();
    (out, downsampled)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 24 * HOUR;
    const NOW: i64 = 1_798_225_200_000; // 2026-12-25T19:00:00Z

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

    fn fallback_urgency(percent_used: f64) -> PaceUrgency {
        if percent_used >= 90.0 {
            PaceUrgency::Danger
        } else if percent_used >= 70.0 {
            PaceUrgency::Warn
        } else {
            PaceUrgency::Ok
        }
    }

    #[test]
    fn window_duration_resolution() {
        assert_eq!(window_duration_ms("5h", "GPT 5h", Some(6 * HOUR)), Some(6 * HOUR));
        assert_eq!(window_duration_ms("session", "Claude 5h", None), Some(5 * HOUR));
        assert_eq!(window_duration_ms("5h", "Muse 5h", None), Some(5 * HOUR));
        assert_eq!(window_duration_ms("5h:gemini", "Gemini 5h", None), Some(5 * HOUR));
        assert_eq!(window_duration_ms("weekly_all", "Claude 7d", None), Some(7 * DAY));
        assert_eq!(window_duration_ms("weekly:claude-gpt", "Claude/GPT 7d", None), Some(7 * DAY));
        assert_eq!(window_duration_ms("weekly", "Weekly limit", None), Some(7 * DAY));
        assert_eq!(window_duration_ms("7d", "GPT 7d", None), Some(7 * DAY));
        assert_eq!(window_duration_ms("30d", "30d", None), Some(30 * DAY));
        assert_eq!(window_duration_ms("12h", "12h", None), Some(12 * HOUR));
        assert_eq!(window_duration_ms("context", "Context · 1M", None), None);
    }

    #[test]
    fn window_pace_examples_and_null_cases() {
        let gemini_7d = window_pace(&win("weekly:gemini", "Gemini 7d", 20.0, Some(NOW + 27 * HOUR)), NOW).unwrap();
        assert!((gemini_7d.elapsed_pct - 83.93).abs() < 0.1);
        assert!((gemini_7d.delta_pct - 63.93).abs() < 0.1);
        assert_eq!(gemini_7d.status, PaceStatus::Spare);

        let claude_7d = window_pace(
            &win("weekly:claude-gpt", "Claude/GPT 7d", 49.0, Some(NOW + 133 * HOUR)),
            NOW,
        )
        .unwrap();
        assert!((claude_7d.elapsed_pct - 20.83).abs() < 0.1);
        assert!((claude_7d.delta_pct - (-28.17)).abs() < 0.1);
        assert_eq!(claude_7d.status, PaceStatus::VeryHot);

        let codex_5h = window_pace(
            &win("5h", "GPT 5h", 20.0, Some(NOW + (2 * 60 + 28) * 60_000)),
            NOW,
        )
        .unwrap();
        assert!((codex_5h.elapsed_pct - 50.67).abs() < 0.1);
        assert_eq!(codex_5h.status, PaceStatus::Spare);

        let codex_7d = window_pace(&win("7d", "GPT 7d", 24.0, Some(NOW + 6 * DAY)), NOW).unwrap();
        assert_eq!(codex_7d.status, PaceStatus::Hot);

        let on_pace = window_pace(&win("5h", "GPT 5h", 52.0, Some(NOW + 9_000_000)), NOW).unwrap();
        assert_eq!(on_pace.status, PaceStatus::OnPace);
        assert!((on_pace.delta_pct - (-2.0)).abs() < 1e-5);

        assert!(window_pace(&win("5h:claude-gpt", "Claude/GPT 5h", 0.0, None), NOW).is_none());
        assert!(window_pace(&win("5h", "GPT 5h", 50.0, Some(NOW)), NOW).is_none());
        assert!(window_pace(&win("5h", "GPT 5h", 50.0, Some(NOW - 1000)), NOW).is_none());
        assert!(window_pace(&win("context", "Context · 1M", 30.0, Some(NOW + HOUR)), NOW).is_none());
        assert!(window_pace(&win("5h:claude-gpt", "Claude/GPT 5h", 100.0, Some(NOW + 4 * DAY)), NOW).is_none());
    }

    #[test]
    fn urgency_tooltip_and_pool_pace() {
        let on_pace_high = window_pace(
            &win("7d", "GPT 7d", 95.0, Some(NOW + (0.04 * (7 * DAY) as f64) as i64)),
            NOW,
        )
        .unwrap();
        assert_eq!(on_pace_high.status, PaceStatus::OnPace);
        assert_eq!(
            quota_pace_urgency(95.0, Some(&on_pace_high), fallback_urgency),
            PaceUrgency::Ok
        );
        assert_eq!(quota_pace_urgency(95.0, None, fallback_urgency), PaceUrgency::Danger);

        let g7 = window_pace(&win("weekly:gemini", "Gemini 7d", 20.0, Some(NOW + 27 * HOUR)), NOW).unwrap();
        assert_eq!(
            format_window_pace_tooltip("Gemini 7d", Some(&g7)),
            "Gemini 7d\n20% used · 84% elapsed (+64% spare)"
        );

        let blended = pool_pace(
            &[
                win("7d", "GPT 7d", 16.0, Some(NOW + (1.4 * DAY as f64) as i64)),
                win("5h", "GPT 5h", 0.0, Some(NOW + (4.95 * HOUR as f64) as i64)),
            ],
            NOW,
        );
        assert!(blended.measurable);
        assert!((blended.value - (0.65 * 0.64 + 0.35 * 0.01)).abs() < 1e-4);
        assert!(blended.basis.contains("65% long / 35% short"));
    }

    #[test]
    fn front_loaded_and_aggressive_curves_apply_to_long_windows_only() {
        assert_eq!(QuotaPacingMode::Steady.alpha(), 1.0);
        assert_eq!(QuotaPacingMode::FrontLoaded.alpha(), 0.50);
        assert_eq!(QuotaPacingMode::Aggressive.alpha(), 0.35);
        assert_eq!(
            QuotaPacingMode::parse_json(Some(r#"{"mode":"front_loaded"}"#)),
            QuotaPacingMode::FrontLoaded
        );
        assert_eq!(
            QuotaPacingMode::parse_json(Some(r#"{"mode":"aggressive"}"#)),
            QuotaPacingMode::Aggressive
        );
        assert_eq!(QuotaPacingMode::parse_json(Some("not-json")), QuotaPacingMode::Steady);
        assert_eq!(QuotaPacingMode::parse_json(None), QuotaPacingMode::Steady);

        // Day 1.5 of a 7d window: elapsed = 1.5/7 = 21.43%, sqrt = 46.29%
        let w7_d15 = win("7d", "GPT 7d", 25.0, Some(NOW + (5.5 * DAY as f64) as i64));
        let steady = window_pace_for(&w7_d15, NOW, QuotaPacingMode::Steady).unwrap();
        assert!(!steady.front_loaded);
        assert!((steady.target_pct - steady.elapsed_pct).abs() < 1e-10);
        assert_eq!(steady.status, PaceStatus::OnPace);

        let front = window_pace_for(&w7_d15, NOW, QuotaPacingMode::FrontLoaded).unwrap();
        assert!(front.front_loaded);
        assert!((front.elapsed_pct - (1.5 / 7.0) * 100.0).abs() < 1e-9);
        assert!((front.target_pct - (1.5_f64 / 7.0).sqrt() * 100.0).abs() < 1e-9);
        assert!(front.delta_pct > 20.0);
        assert_eq!(front.status, PaceStatus::Spare);
        assert_eq!(
            format_window_pace_tooltip("GPT 7d", Some(&front)),
            "GPT 7d\n25% used · 46% early target (21% elapsed, +21% spare)"
        );

        // Day 1 of a 7d window under aggressive: t^0.35 = (1/7)^0.35 ~= 50.61%
        let w7_d1 = win("7d", "GPT 7d", 30.0, Some(NOW + 6 * DAY));
        let agg = window_pace_for(&w7_d1, NOW, QuotaPacingMode::Aggressive).unwrap();
        assert!(agg.front_loaded);
        assert!((agg.target_pct - (1.0_f64 / 7.0).powf(0.35) * 100.0).abs() < 1e-9);
        assert_eq!(agg.status, PaceStatus::Spare);

        // Short 5h window stays strictly linear even under Aggressive.
        let w5 = win("5h", "GPT 5h", 40.0, Some(NOW + 4 * HOUR));
        let agg_5h = window_pace_for(&w5, NOW, QuotaPacingMode::Aggressive).unwrap();
        assert!(!agg_5h.front_loaded);
        assert!((agg_5h.target_pct - 20.0).abs() < 1e-9);
        assert_eq!(agg_5h.status, PaceStatus::VeryHot);
        assert_eq!(
            format_window_pace_tooltip("GPT 5h", Some(&agg_5h)),
            "GPT 5h\n40% used · 20% elapsed (\u{2212}20% very hot)"
        );

        let blended = pool_pace_for(&[w7_d15, w5], NOW, QuotaPacingMode::FrontLoaded);
        assert!(blended.measurable);
        assert!(blended.basis.contains("GPT 7d 25% used vs 46% early target (21% elapsed, +21% spare)"));
        assert!(blended.basis.contains("GPT 5h 40% used vs 20% elapsed"));
    }

    #[test]
    fn summarize_window_resets_filters_glitches_idle_and_gaps() {
        let dur = 7 * DAY;
        let t0 = NOW;
        let r1 = t0 + dur;
        // Cycle 1: builds usage to 30%, has a transient 10m glitch jumping resets_at forward then back,
        // then genuinely resets early at Day 2.0 (percent drops to 0%, resets_at = t0 + 2d + 7d).
        let t_glitch = t0 + DAY;
        let t_early1 = t0 + 2 * DAY;
        let r2 = t_early1 + dur;
        // Cycle 2: builds usage to 40%, resets early at Day 1.0 (3d elapsed -> wait 1d from t_early1).
        let t_early2 = t_early1 + DAY;
        let r3 = t_early2 + dur;
        // Cycle 3: stays at 0% idle while resets_at slides forward (must be ignored!).
        let t_idle_slide = t_early2 + 2 * DAY;
        let r4 = t_idle_slide + dur;
        // Cycle 4: builds usage to 60%, reaches scheduled reset cleanly at r4 + 10m.
        let t_sched = r4 + 10 * 60_000;
        let r5 = t_sched + dur;
        // Cycle 5: monitoring gap spans > 1 full cycle past r5 (must be ignored!).
        let t_gap = r5 + dur + DAY;
        let r6 = t_gap + dur;

        let samples = vec![
            QuotaResetSample { percent: 10.0, resets_at: r1, sampled_at: t0 },
            QuotaResetSample { percent: 30.0, resets_at: r1, sampled_at: t0 + 18 * HOUR },
            // Transient glitch
            QuotaResetSample { percent: 0.0, resets_at: t_glitch + dur, sampled_at: t_glitch },
            QuotaResetSample { percent: 30.0, resets_at: r1, sampled_at: t_glitch + 10 * 60_000 },
            // Genuine early reset #1 at 2.0d, max 30%
            QuotaResetSample { percent: 0.0, resets_at: r2, sampled_at: t_early1 },
            // Genuine early reset #2 at 1.0d, max 40%
            QuotaResetSample { percent: 40.0, resets_at: r2, sampled_at: t_early1 + 12 * HOUR },
            QuotaResetSample { percent: 0.0, resets_at: r3, sampled_at: t_early2 },
            // Idle 0% sliding reset
            QuotaResetSample { percent: 0.0, resets_at: r4, sampled_at: t_idle_slide },
            // Scheduled reset after reaching 60%
            QuotaResetSample { percent: 60.0, resets_at: r4, sampled_at: r4 - HOUR },
            QuotaResetSample { percent: 0.0, resets_at: r5, sampled_at: t_sched },
            // Large gap cycle
            QuotaResetSample { percent: 25.0, resets_at: r5, sampled_at: t_sched + HOUR },
            QuotaResetSample { percent: 0.0, resets_at: r6, sampled_at: t_gap },
        ];

        let stats = summarize_window_resets(&samples, dur).expect("stats");
        assert_eq!(stats.early_resets, 2);
        assert_eq!(stats.scheduled_resets, 1);
        assert_eq!(stats.total_cycles, 3);
        assert!((stats.median_early_days.unwrap() - 1.5).abs() < 1e-9);
        assert!((stats.median_early_used_pct.unwrap() - 35.0).abs() < 1e-9);

        // Short 5h window always returns None.
        assert!(summarize_window_resets(&samples, 5 * HOUR).is_none());
    }

    #[test]
    fn detect_window_resets_and_downsample_preserve_cliffs() {
        let dur = 7 * DAY;
        let t0 = NOW;
        let r1 = t0 + dur;
        let t_early = t0 + 2 * DAY;
        let r2 = t_early + dur;
        let t_sched = r2 + 15 * 60_000;
        let r3 = t_sched + dur;

        let samples = vec![
            QuotaHistorySample { sampled_at: t0, percent: 5.0, resets_at: Some(r1) },
            QuotaHistorySample { sampled_at: t0 + DAY, percent: 48.0, resets_at: Some(r1) },
            // Transient glitch (reverts in 10m) — ignored.
            QuotaHistorySample { sampled_at: t0 + DAY + HOUR, percent: 0.0, resets_at: Some(t0 + DAY + HOUR + dur) },
            QuotaHistorySample { sampled_at: t0 + DAY + HOUR + 10 * 60_000, percent: 48.0, resets_at: Some(r1) },
            // Early reset
            QuotaHistorySample { sampled_at: t_early, percent: 0.0, resets_at: Some(r2) },
            // Climb then scheduled reset
            QuotaHistorySample { sampled_at: t_early + 3 * DAY, percent: 77.0, resets_at: Some(r2) },
            QuotaHistorySample { sampled_at: t_sched, percent: 0.0, resets_at: Some(r3) },
            // Missing resets_at sharp drop (not reverting)
            QuotaHistorySample { sampled_at: t_sched + HOUR, percent: 35.0, resets_at: None },
            QuotaHistorySample { sampled_at: t_sched + 2 * HOUR, percent: 2.0, resets_at: None },
            // Rebounding drop without resets_at — ignored.
            QuotaHistorySample { sampled_at: t_sched + 4 * HOUR, percent: 40.0, resets_at: None },
            QuotaHistorySample { sampled_at: t_sched + 4 * HOUR + 10 * 60_000, percent: 10.0, resets_at: None },
            QuotaHistorySample { sampled_at: t_sched + 4 * HOUR + 20 * 60_000, percent: 40.0, resets_at: None },
        ];

        let resets = detect_window_resets(&samples, dur);
        assert_eq!(resets.len(), 3);
        assert_eq!(resets[0].kind, QuotaResetKind::Early);
        assert_eq!(resets[0].sampled_at, t_early);
        assert!((resets[0].from_percent - 48.0).abs() < 1e-9);
        assert_eq!(resets[1].kind, QuotaResetKind::Scheduled);
        assert_eq!(resets[1].sampled_at, t_sched);
        assert!((resets[1].from_percent - 77.0).abs() < 1e-9);
        assert_eq!(resets[2].kind, QuotaResetKind::Drop);
        assert_eq!(resets[2].sampled_at, t_sched + 2 * HOUR);
        assert!((resets[2].from_percent - 35.0).abs() < 1e-9);

        // Downsample a dense saw-tooth series and verify reset boundaries survive.
        let mut dense = Vec::new();
        for i in 0..200 {
            let cycle = i / 50;
            let pos = i % 50;
            let ts = t0 + (i as i64) * HOUR;
            dense.push(QuotaHistorySample {
                sampled_at: ts,
                percent: (pos * 2) as f64,
                resets_at: Some(t0 + ((cycle + 1) as i64) * 50 * HOUR),
            });
        }
        let reset_ts = vec![t0 + 50 * HOUR, t0 + 100 * HOUR, t0 + 150 * HOUR];
        let (thinned, downsampled) = downsample_quota_history(&dense, &reset_ts, 40);
        assert!(downsampled);
        assert!(thinned.len() <= 40);
        assert_eq!(thinned.first().unwrap().sampled_at, dense.first().unwrap().sampled_at);
        assert_eq!(thinned.last().unwrap().sampled_at, dense.last().unwrap().sampled_at);
        for rt in &reset_ts {
            assert!(thinned.iter().any(|p| p.sampled_at == *rt));
            assert!(thinned.iter().any(|p| p.sampled_at == *rt - HOUR));
        }
        // Output stays strictly sorted by sampled_at.
        for pair in thinned.windows(2) {
            assert!(pair[0].sampled_at < pair[1].sampled_at);
        }
    }
}
