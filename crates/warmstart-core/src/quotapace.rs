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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowPace {
    pub duration_ms: i64,
    pub elapsed_pct: f64,
    pub used_pct: f64,
    /// `elapsed_pct - used_pct`: positive is spare (under pace), negative is hot (ahead of pace).
    pub delta_pct: f64,
    pub status: PaceStatus,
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

/// Compute how far a quota window is ahead or behind steady burn pace.
pub fn window_pace(window: &QuotaWindow, now_ms: i64) -> Option<WindowPace> {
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
    let used_pct = if window.percent.is_nan() {
        f64::NAN
    } else {
        window.percent.clamp(0.0, 100.0)
    };
    let delta_pct = elapsed_pct - used_pct;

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
    format!(
        "{label}\n{}% used · {}% elapsed ({} {})",
        js_round(p.used_pct),
        js_round(p.elapsed_pct),
        format_signed_delta(p.delta_pct),
        pace_status_label(p.status)
    )
}

fn describe_window_pace(window: &QuotaWindow, pace: &WindowPace) -> String {
    let label = if window.label.is_empty() {
        window.id.as_str()
    } else {
        window.label.as_str()
    };
    format!(
        "{label} {}% used vs {}% elapsed ({} {})",
        js_round(pace.used_pct),
        js_round(pace.elapsed_pct),
        format_signed_delta(pace.delta_pct),
        pace_status_label(pace.status)
    )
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

/// Compute the signed `quotaPace` routing term for a candidate's trusted quota windows.
pub fn pool_pace(trusted_windows: &[QuotaWindow], now_ms: i64) -> PoolPaceTerm {
    let mut short_list: Vec<(&QuotaWindow, WindowPace)> = Vec::new();
    let mut long_list: Vec<(&QuotaWindow, WindowPace)> = Vec::new();

    for w in trusted_windows {
        let Some(pace) = window_pace(w, now_ms) else {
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
}
