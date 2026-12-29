//! Recurring task schedule parsing, validation, formatting, and next-run calculation.
//!
//! Pure `std` implementation (no external date/time crates) using Howard Hinnant's civil date
//! algorithms, matching `crates/warmstart-mcp/src/schedule.rs` and `crates/warmstart-agent/src/schedule.rs`.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum interval period allowed for `interval` schedules (365 days in minutes).
pub const MAX_INTERVAL_MINUTES: u32 = 365 * 24 * 60;

/// Maximum lookahead window when searching for the next cron occurrence (4 years + leap day).
const MAX_CRON_SEARCH_DAYS: i64 = 4 * 366;

/// Missed-run handling when the daemon wakes past `next_run_at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MissedPolicy {
    /// Fire once if overdue, then advance `next_run_at` strictly past `now`.
    #[default]
    RunOnce,
    /// Skip occurrences overdue by more than the grace window (`15m`).
    Skip,
}

impl MissedPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RunOnce => "run_once",
            Self::Skip => "skip",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "run_once" | "run-once" | "once" => Ok(Self::RunOnce),
            "skip" => Ok(Self::Skip),
            other => Err(format!(
                "invalid missedPolicy '{other}': expected 'run_once' or 'skip'"
            )),
        }
    }
}

/// Overlap handling when a previous spawned task is still active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OverlapPolicy {
    /// Spawn a new task even if the previous one is still running or awaiting human.
    #[default]
    Allow,
    /// Skip this occurrence if the last spawned task is still non-terminal.
    SkipIfActive,
}

impl OverlapPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::SkipIfActive => "skip_if_active",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "allow" => Ok(Self::Allow),
            "skip_if_active" | "skip-if-active" | "skip" => Ok(Self::SkipIfActive),
            other => Err(format!(
                "invalid overlapPolicy '{other}': expected 'allow' or 'skip_if_active'"
            )),
        }
    }
}

/// Structured recurring schedule definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecurrenceSchedule {
    /// Every day at `time` (`"HH:MM"`).
    Daily { time: String },
    /// Every week on `days` (`0` = Sunday .. `6` = Saturday) at `time` (`"HH:MM"`).
    Weekly { days: Vec<u8>, time: String },
    /// Every month on `dayOfMonth` (`1..=31`, clamped to the month's last day) at `time`.
    Monthly {
        #[serde(rename = "dayOfMonth")]
        day_of_month: u8,
        time: String,
    },
    /// Every fixed period of `everyMinutes` (`1..=525600`).
    Interval {
        #[serde(rename = "everyMinutes")]
        every_minutes: u32,
    },
    /// Standard 5-field cron expression (`minute hour day-of-month month day-of-week`).
    Cron { expression: String },
}

/// Parse a timezone spec into an optional fixed UTC offset in minutes.
///
/// Accepts `"local"` (returns `None`), `"UTC"` / `"Z"` (`Some(0)`), or `"+HH:MM"` / `"-HH:MM"` /
/// `"+HHMM"` / `"-HHMM"`.
pub fn parse_timezone_offset(raw: &str) -> Result<Option<i32>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("local") {
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("utc") || trimmed.eq_ignore_ascii_case("z") {
        return Ok(Some(0));
    }
    let bytes = trimmed.as_bytes();
    let sign: i32 = match bytes[0] {
        b'+' => 1,
        b'-' => -1,
        _ => {
            return Err(format!(
                "invalid timezone '{trimmed}': expected 'local', 'UTC', or an offset like '-08:00' / '+09:00'"
            ))
        }
    };
    let tail = &trimmed[1..];
    let (h_str, m_str) = if let Some((h, m)) = tail.split_once(':') {
        (h, m)
    } else if tail.len() == 4 {
        (&tail[..2], &tail[2..])
    } else if tail.len() <= 2 && tail.bytes().all(|b| b.is_ascii_digit()) {
        (tail, "0")
    } else {
        return Err(format!(
            "invalid timezone '{trimmed}': expected 'local', 'UTC', or an offset like '-08:00' / '+09:00'"
        ));
    };
    let hours: i32 = h_str
        .parse()
        .map_err(|_| format!("invalid timezone '{trimmed}': bad hours"))?;
    let mins: i32 = m_str
        .parse()
        .map_err(|_| format!("invalid timezone '{trimmed}': bad minutes"))?;
    if !(0..=14).contains(&hours) || !(0..=59).contains(&mins) {
        return Err(format!(
            "invalid timezone '{trimmed}': offset out of range"
        ));
    }
    Ok(Some(sign * (hours * 60 + mins)))
}

/// Normalize a timezone string into canonical form (`"local"`, `"UTC"`, or `"+HH:MM"`/`"-HH:MM"`).
pub fn normalize_timezone(raw: Option<&str>) -> Result<String, String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok("local".to_string());
    };
    match parse_timezone_offset(s)? {
        None => Ok("local".to_string()),
        Some(0) => Ok("UTC".to_string()),
        Some(offset) => {
            let sign = if offset >= 0 { '+' } else { '-' };
            let abs = offset.abs();
            Ok(format!("{sign}{:02}:{:02}", abs / 60, abs % 60))
        }
    }
}

/// Parse a schedule from either a shorthand string or a structured JSON object.
pub fn parse_schedule_input(value: &Value) -> Result<RecurrenceSchedule, String> {
    match value {
        Value::String(s) => parse_schedule_str(s),
        Value::Object(map) => {
            // Allow `{ "cron": "..." }` or `{ "every": "2h" }` convenience shapes, plus canonical `kind`.
            if !map.contains_key("kind") {
                if let Some(expr) = map.get("cron").and_then(Value::as_str) {
                    return validate_schedule(RecurrenceSchedule::Cron {
                        expression: expr.to_string(),
                    });
                }
                if let Some(every) = map.get("every").and_then(Value::as_str) {
                    let mins = parse_interval_duration_minutes(every)?;
                    return validate_schedule(RecurrenceSchedule::Interval {
                        every_minutes: mins,
                    });
                }
                if let Some(mins) = map.get("everyMinutes").and_then(Value::as_u64) {
                    return validate_schedule(RecurrenceSchedule::Interval {
                        every_minutes: u32::try_from(mins)
                            .map_err(|_| "everyMinutes out of range".to_string())?,
                    });
                }
            }
            // Handle snake_case aliases for structured JSON fields.
            let mut normalized = map.clone();
            if let Some(v) = normalized.remove("day_of_month") {
                normalized.entry("dayOfMonth".to_string()).or_insert(v);
            }
            if let Some(v) = normalized.remove("every_minutes") {
                normalized.entry("everyMinutes".to_string()).or_insert(v);
            }
            if let Some(days_val) = normalized.get("days").cloned() {
                if let Value::Array(arr) = days_val {
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let d = match item {
                            Value::Number(n) => n
                                .as_u64()
                                .and_then(normalize_weekday_num)
                                .ok_or_else(|| format!("invalid weekday number {n}"))?,
                            Value::String(s) => parse_weekday_name(&s)?,
                            other => return Err(format!("invalid weekday value {other}")),
                        };
                        out.push(Value::from(d));
                    }
                    normalized.insert("days".to_string(), Value::Array(out));
                }
            }
            let parsed: RecurrenceSchedule = serde_json::from_value(Value::Object(normalized))
                .map_err(|e| format!("invalid schedule object: {e}"))?;
            validate_schedule(parsed)
        }
        other => Err(format!(
            "invalid schedule ({other}): expected a schedule string (e.g. \"daily 09:00\", \"weekly mon,fri 10:00\", \"every 2h\", \"0 9 * * 1-5\") or schedule object"
        )),
    }
}

/// Parse a human/CLI/MCP shorthand schedule string.
///
/// Supported forms:
/// - `"daily"` / `"daily 09:00"` / `"daily at 9:30"`
/// - `"weekdays"` / `"weekdays 09:00"` / `"weekends 10:00"`
/// - `"weekly 09:00"` / `"weekly mon 09:00"` / `"weekly mon,wed,fri at 14:30"`
/// - `"monthly 1"` / `"monthly 15 09:00"` / `"monthly 1 at 08:30"`
/// - `"every 30m"` / `"every 2 hours"` / `"every 1d"` / `"2h"` / `"30m"` / `"1w"` / `"interval:60"`
/// - `"cron:0 9 * * 1-5"` / `"0 9 * * 1-5"`
pub fn parse_schedule_str(raw: &str) -> Result<RecurrenceSchedule, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("schedule cannot be empty".to_string());
    }

    if let Some(rest) = strip_prefix_ci(trimmed, "cron:") {
        return validate_schedule(RecurrenceSchedule::Cron {
            expression: rest.trim().to_string(),
        });
    }
    if let Some(rest) = strip_prefix_ci(trimmed, "interval:") {
        let rest = rest.trim();
        let mins = if rest.bytes().all(|b| b.is_ascii_digit()) {
            rest.parse::<u32>()
                .map_err(|_| format!("invalid interval '{rest}'"))?
        } else {
            parse_interval_duration_minutes(rest)?
        };
        return validate_schedule(RecurrenceSchedule::Interval {
            every_minutes: mins,
        });
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() == 5 {
        return validate_schedule(RecurrenceSchedule::Cron {
            expression: tokens.join(" "),
        });
    }

    let head = tokens[0].to_ascii_lowercase();
    let tail: Vec<&str> = tokens[1..]
        .iter()
        .copied()
        .filter(|t| !t.eq_ignore_ascii_case("at") && !t.eq_ignore_ascii_case("on"))
        .collect();

    match head.as_str() {
        "daily" => {
            let time = match tail.first() {
                Some(t) => parse_hhmm(t)?,
                None => (9, 0),
            };
            if tail.len() > 1 {
                return Err(format!("unexpected extra tokens in daily schedule '{trimmed}'"));
            }
            validate_schedule(RecurrenceSchedule::Daily {
                time: format_hhmm(time.0, time.1),
            })
        }
        "hourly" => {
            if !tail.is_empty() {
                return Err(format!("unexpected extra tokens in hourly schedule '{trimmed}'"));
            }
            validate_schedule(RecurrenceSchedule::Interval { every_minutes: 60 })
        }
        "weekdays" => {
            let time = match tail.first() {
                Some(t) => parse_hhmm(t)?,
                None => (9, 0),
            };
            validate_schedule(RecurrenceSchedule::Weekly {
                days: vec![1, 2, 3, 4, 5],
                time: format_hhmm(time.0, time.1),
            })
        }
        "weekends" => {
            let time = match tail.first() {
                Some(t) => parse_hhmm(t)?,
                None => (10, 0),
            };
            validate_schedule(RecurrenceSchedule::Weekly {
                days: vec![0, 6],
                time: format_hhmm(time.0, time.1),
            })
        }
        "weekly" => {
            let (days, time) = match tail.as_slice() {
                [] => (vec![1], (9, 0)),
                [only] => {
                    if only.contains(':') {
                        (vec![1], parse_hhmm(only)?)
                    } else {
                        (parse_weekday_list(only)?, (9, 0))
                    }
                }
                [days_tok, time_tok] => (parse_weekday_list(days_tok)?, parse_hhmm(time_tok)?),
                _ => {
                    // Allow "weekly mon, wed 09:00"
                    let last = tail[tail.len() - 1];
                    let time = parse_hhmm(last)?;
                    let joined = tail[..tail.len() - 1].join(",");
                    (parse_weekday_list(&joined)?, time)
                }
            };
            validate_schedule(RecurrenceSchedule::Weekly {
                days,
                time: format_hhmm(time.0, time.1),
            })
        }
        "monthly" => {
            let (dom, time) = match tail.as_slice() {
                [] => (1, (9, 0)),
                [day_tok] => (parse_dom(day_tok)?, (9, 0)),
                [day_tok, time_tok] => (parse_dom(day_tok)?, parse_hhmm(time_tok)?),
                _ => {
                    return Err(format!(
                        "invalid monthly schedule '{trimmed}': expected 'monthly <day 1-31> [HH:MM]'"
                    ))
                }
            };
            validate_schedule(RecurrenceSchedule::Monthly {
                day_of_month: dom,
                time: format_hhmm(time.0, time.1),
            })
        }
        "every" => {
            if tail.is_empty() {
                return Err(format!(
                    "invalid interval schedule '{trimmed}': expected e.g. 'every 2h' or 'every 30m'"
                ));
            }
            let joined = tail.join(" ");
            let mins = parse_interval_duration_minutes(&joined)?;
            validate_schedule(RecurrenceSchedule::Interval {
                every_minutes: mins,
            })
        }
        _ => {
            if let Ok(mins) = parse_interval_duration_minutes(trimmed) {
                return validate_schedule(RecurrenceSchedule::Interval {
                    every_minutes: mins,
                });
            }
            Err(format!(
                "invalid schedule '{trimmed}': expected e.g. 'daily 09:00', 'weekdays 09:00', 'weekly mon,wed,fri 10:00', 'monthly 1 09:00', 'every 2h', or 5-field cron '0 9 * * 1-5'"
            ))
        }
    }
}

/// Validate and return a canonically normalized [`RecurrenceSchedule`].
pub fn validate_schedule(schedule: RecurrenceSchedule) -> Result<RecurrenceSchedule, String> {
    match schedule {
        RecurrenceSchedule::Daily { time } => {
            let (h, m) = parse_hhmm(&time)?;
            Ok(RecurrenceSchedule::Daily {
                time: format_hhmm(h, m),
            })
        }
        RecurrenceSchedule::Weekly { days, time } => {
            let (h, m) = parse_hhmm(&time)?;
            if days.is_empty() {
                return Err("weekly schedule must include at least one day".to_string());
            }
            let mut unique = BTreeSet::new();
            for d in days {
                let norm = normalize_weekday_num(d as u64)
                    .ok_or_else(|| format!("invalid weekday {d}: expected 0 (Sun) through 6 (Sat)"))?;
                unique.insert(norm);
            }
            Ok(RecurrenceSchedule::Weekly {
                days: unique.into_iter().collect(),
                time: format_hhmm(h, m),
            })
        }
        RecurrenceSchedule::Monthly { day_of_month, time } => {
            let (h, m) = parse_hhmm(&time)?;
            if !(1..=31).contains(&day_of_month) {
                return Err(format!(
                    "invalid dayOfMonth {day_of_month}: expected 1 through 31"
                ));
            }
            Ok(RecurrenceSchedule::Monthly {
                day_of_month,
                time: format_hhmm(h, m),
            })
        }
        RecurrenceSchedule::Interval { every_minutes } => {
            if every_minutes == 0 {
                return Err("interval must be at least 1 minute".to_string());
            }
            if every_minutes > MAX_INTERVAL_MINUTES {
                return Err(format!(
                    "interval ({every_minutes}m) exceeds maximum of 365 days ({MAX_INTERVAL_MINUTES}m)"
                ));
            }
            Ok(RecurrenceSchedule::Interval { every_minutes })
        }
        RecurrenceSchedule::Cron { expression } => {
            let normalized = expression.split_whitespace().collect::<Vec<_>>().join(" ");
            // Validate syntax immediately.
            let _ = CompiledCron::parse(&normalized)?;
            Ok(RecurrenceSchedule::Cron {
                expression: normalized,
            })
        }
    }
}

/// Human-readable one-line summary of `schedule` (and optional timezone suffix when non-local).
pub fn describe_schedule(schedule: &RecurrenceSchedule, timezone: &str) -> String {
    let tz_suffix = if timezone.is_empty() || timezone.eq_ignore_ascii_case("local") {
        String::new()
    } else {
        format!(" {timezone}")
    };
    match schedule {
        RecurrenceSchedule::Daily { time } => format!("Daily at {time}{tz_suffix}"),
        RecurrenceSchedule::Weekly { days, time } => {
            let mut sorted = days.clone();
            sorted.sort_unstable();
            sorted.dedup();
            let days_str = if sorted == [1, 2, 3, 4, 5] {
                "Weekdays".to_string()
            } else if sorted == [0, 6] {
                "Weekends".to_string()
            } else if sorted.len() == 7 {
                return format!("Daily at {time}{tz_suffix}");
            } else {
                let names: Vec<&str> = sorted
                    .iter()
                    .map(|d| weekday_short(*d))
                    .collect();
                format!("Weekly {}", names.join(", "))
            };
            format!("{days_str} at {time}{tz_suffix}")
        }
        RecurrenceSchedule::Monthly { day_of_month, time } => {
            format!("Monthly on day {day_of_month} at {time}{tz_suffix}")
        }
        RecurrenceSchedule::Interval { every_minutes } => {
            format!("Every {}", format_interval_minutes(*every_minutes))
        }
        RecurrenceSchedule::Cron { expression } => format!("Cron {expression}{tz_suffix}"),
    }
}

/// Format minutes cleanly (`30m`, `2h`, `1d`, `1w`, `1h 30m`).
pub fn format_interval_minutes(mins: u32) -> String {
    if mins % (7 * 24 * 60) == 0 {
        let w = mins / (7 * 24 * 60);
        if w == 1 { "1w".to_string() } else { format!("{w}w") }
    } else if mins % (24 * 60) == 0 {
        let d = mins / (24 * 60);
        if d == 1 { "1d".to_string() } else { format!("{d}d") }
    } else if mins % 60 == 0 {
        let h = mins / 60;
        if h == 1 { "1h".to_string() } else { format!("{h}h") }
    } else if mins > 60 {
        format!("{}h {}m", mins / 60, mins % 60)
    } else {
        format!("{mins}m")
    }
}

/// Compute the next occurrence strictly after `after_ms`.
pub fn next_occurrence(
    schedule: &RecurrenceSchedule,
    after_ms: i64,
    timezone: &str,
    local_offset_minutes: i32,
) -> Result<i64, String> {
    let validated = validate_schedule(schedule.clone())?;
    let offset_minutes = parse_timezone_offset(timezone)?.unwrap_or(local_offset_minutes);
    let offset_ms = (offset_minutes as i64) * 60_000;

    match validated {
        RecurrenceSchedule::Interval { every_minutes } => {
            Ok(after_ms.saturating_add((every_minutes as i64) * 60_000))
        }
        RecurrenceSchedule::Daily { time } => {
            let (hour, minute) = parse_hhmm(&time)?;
            let local_ms = after_ms.saturating_add(offset_ms);
            let local_days = local_ms.div_euclid(86_400_000);
            let sod_ms = (hour as i64) * 3_600_000 + (minute as i64) * 60_000;
            let today_utc = local_days * 86_400_000 + sod_ms - offset_ms;
            if today_utc > after_ms {
                Ok(today_utc)
            } else {
                Ok((local_days + 1) * 86_400_000 + sod_ms - offset_ms)
            }
        }
        RecurrenceSchedule::Weekly { days, time } => {
            let (hour, minute) = parse_hhmm(&time)?;
            let local_ms = after_ms.saturating_add(offset_ms);
            let local_days = local_ms.div_euclid(86_400_000);
            let sod_ms = (hour as i64) * 3_600_000 + (minute as i64) * 60_000;
            for delta in 0..=7_i64 {
                let day = local_days + delta;
                let dow = weekday_from_days(day);
                if days.contains(&dow) {
                    let cand_utc = day * 86_400_000 + sod_ms - offset_ms;
                    if cand_utc > after_ms {
                        return Ok(cand_utc);
                    }
                }
            }
            Err("could not find next weekly occurrence".to_string())
        }
        RecurrenceSchedule::Monthly { day_of_month, time } => {
            let (hour, minute) = parse_hhmm(&time)?;
            let local_ms = after_ms.saturating_add(offset_ms);
            let local_days = local_ms.div_euclid(86_400_000);
            let (mut year, mut month, _) = civil_from_days(local_days);
            let sod_ms = (hour as i64) * 3_600_000 + (minute as i64) * 60_000;
            for _ in 0..=13 {
                let clamped = day_of_month.min(days_in_month(year, month));
                let day = days_from_civil(year, month, clamped as u32);
                let cand_utc = day * 86_400_000 + sod_ms - offset_ms;
                if cand_utc > after_ms {
                    return Ok(cand_utc);
                }
                if month == 12 {
                    month = 1;
                    year += 1;
                } else {
                    month += 1;
                }
            }
            Err("could not find next monthly occurrence".to_string())
        }
        RecurrenceSchedule::Cron { expression } => {
            let cron = CompiledCron::parse(&expression)?;
            // Advance to the start of the next whole minute strictly after `after_ms`.
            let local_ms = after_ms.saturating_add(offset_ms);
            let start_min = local_ms.div_euclid(60_000) + 1;
            let start_day = start_min.div_euclid(1_440);
            let first_min_of_day = start_min.rem_euclid(1_440) as u32;

            for day_offset in 0..=MAX_CRON_SEARCH_DAYS {
                let day = start_day + day_offset;
                let (_year, month, dom) = civil_from_days(day);
                if !cron.month_matches(month) {
                    continue;
                }
                let dow = weekday_from_days(day);
                if !cron.day_matches(dom, dow) {
                    continue;
                }
                let start_h = if day_offset == 0 {
                    first_min_of_day / 60
                } else {
                    0
                };
                for h in start_h..24 {
                    if !cron.hour_matches(h) {
                        continue;
                    }
                    let start_m = if day_offset == 0 && h == start_h {
                        first_min_of_day % 60
                    } else {
                        0
                    };
                    for m in start_m..60 {
                        if cron.minute_matches(m) {
                            let local_target_ms =
                                day * 86_400_000 + (h as i64) * 3_600_000 + (m as i64) * 60_000;
                            let utc_ms = local_target_ms - offset_ms;
                            if utc_ms > after_ms {
                                return Ok(utc_ms);
                            }
                        }
                    }
                }
            }
            Err(format!(
                "cron expression '{expression}' has no occurrence within the next 4 years"
            ))
        }
    }
}

// ============================================================================ helpers

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn parse_hhmm(raw: &str) -> Result<(u32, u32), String> {
    let trimmed = raw.trim();
    let (h_str, m_str) = trimmed
        .split_once(':')
        .ok_or_else(|| format!("invalid time '{trimmed}': expected HH:MM (24-hour)"))?;
    if h_str.is_empty()
        || m_str.is_empty()
        || !h_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
        || h_str.len() > 2
        || m_str.len() != 2
    {
        return Err(format!("invalid time '{trimmed}': expected HH:MM (24-hour)"));
    }
    let h: u32 = h_str.parse().map_err(|_| format!("invalid time '{trimmed}'"))?;
    let m: u32 = m_str.parse().map_err(|_| format!("invalid time '{trimmed}'"))?;
    if h > 23 || m > 59 {
        return Err(format!(
            "invalid time '{trimmed}': hour must be 00-23 and minute 00-59"
        ));
    }
    Ok((h, m))
}

fn format_hhmm(h: u32, m: u32) -> String {
    format!("{h:02}:{m:02}")
}

fn parse_dom(raw: &str) -> Result<u8, String> {
    let cleaned = raw
        .trim()
        .trim_end_matches("st")
        .trim_end_matches("nd")
        .trim_end_matches("rd")
        .trim_end_matches("th");
    let d: u8 = cleaned
        .parse()
        .map_err(|_| format!("invalid day of month '{raw}': expected 1-31"))?;
    if !(1..=31).contains(&d) {
        return Err(format!("invalid day of month '{raw}': expected 1-31"));
    }
    Ok(d)
}

fn normalize_weekday_num(n: u64) -> Option<u8> {
    match n {
        0..=6 => Some(n as u8),
        7 => Some(0), // cron convention: 7 = Sunday
        _ => None,
    }
}

fn parse_weekday_name(raw: &str) -> Result<u8, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "0" | "7" | "sun" | "sunday" => Ok(0),
        "1" | "mon" | "monday" => Ok(1),
        "2" | "tue" | "tues" | "tuesday" => Ok(2),
        "3" | "wed" | "wednesday" => Ok(3),
        "4" | "thu" | "thur" | "thurs" | "thursday" => Ok(4),
        "5" | "fri" | "friday" => Ok(5),
        "6" | "sat" | "saturday" => Ok(6),
        other => Err(format!(
            "invalid weekday '{other}': expected sun/mon/tue/wed/thu/fri/sat or 0-6"
        )),
    }
}

fn parse_weekday_list(raw: &str) -> Result<Vec<u8>, String> {
    let mut set = BTreeSet::new();
    for part in raw.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if p.eq_ignore_ascii_case("weekdays") {
            for d in 1..=5 {
                set.insert(d);
            }
        } else if p.eq_ignore_ascii_case("weekends") {
            set.insert(0);
            set.insert(6);
        } else if let Some((a, b)) = p.split_once('-') {
            let start = parse_weekday_name(a)?;
            let end = parse_weekday_name(b)?;
            if start <= end {
                for d in start..=end {
                    set.insert(d);
                }
            } else {
                for d in start..=6 {
                    set.insert(d);
                }
                for d in 0..=end {
                    set.insert(d);
                }
            }
        } else {
            set.insert(parse_weekday_name(p)?);
        }
    }
    if set.is_empty() {
        return Err(format!("invalid weekday list '{raw}'"));
    }
    Ok(set.into_iter().collect())
}

fn weekday_short(d: u8) -> &'static str {
    match d {
        0 => "Sun",
        1 => "Mon",
        2 => "Tue",
        3 => "Wed",
        4 => "Thu",
        5 => "Fri",
        6 => "Sat",
        _ => "?",
    }
}

fn parse_interval_duration_minutes(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("interval duration cannot be empty".to_string());
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return Err(format!(
            "invalid interval '{trimmed}': expected e.g. '30m', '2h', '1d', '1w'"
        ));
    }
    let amount: u64 = trimmed[..i]
        .parse()
        .map_err(|_| format!("invalid interval '{trimmed}'"))?;
    let unit = trimmed[i..].trim().to_ascii_lowercase();
    let mult: u64 = match unit.as_str() {
        "m" | "min" | "mins" | "minute" | "minutes" => 1,
        "h" | "hr" | "hrs" | "hour" | "hours" => 60,
        "d" | "day" | "days" => 24 * 60,
        "w" | "wk" | "wks" | "week" | "weeks" => 7 * 24 * 60,
        "" => return Err(format!("missing unit in interval '{trimmed}': use m, h, d, or w")),
        _ => {
            return Err(format!(
                "invalid interval unit '{unit}' in '{trimmed}': use m, h, d, or w"
            ))
        }
    };
    let mins = amount.saturating_mul(mult);
    if mins == 0 {
        return Err("interval must be at least 1 minute".to_string());
    }
    if mins > MAX_INTERVAL_MINUTES as u64 {
        return Err(format!(
            "interval '{trimmed}' exceeds maximum of 365 days"
        ));
    }
    Ok(mins as u32)
}

// ============================================================================ 5-field cron

struct CompiledCron {
    minutes: u64, // bits 0..=59
    hours: u32,   // bits 0..=23
    doms: u32,    // bits 1..=31
    months: u16,  // bits 1..=12
    dows: u8,     // bits 0..=6 (0=Sun)
    dom_any: bool,
    dow_any: bool,
}

impl CompiledCron {
    fn parse(expr: &str) -> Result<Self, String> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "invalid cron expression '{expr}': expected 5 fields (min hour dom mon dow)"
            ));
        }
        let minutes = parse_cron_field(fields[0], 0, 59, CronFieldKind::Number)?;
        let hours = parse_cron_field(fields[1], 0, 23, CronFieldKind::Number)? as u32;
        let dom_any = fields[2] == "*";
        let doms = parse_cron_field(fields[2], 1, 31, CronFieldKind::Number)? as u32;
        let months = parse_cron_field(fields[3], 1, 12, CronFieldKind::Month)? as u16;
        let dow_any = fields[4] == "*";
        let dows = parse_cron_field(fields[4], 0, 6, CronFieldKind::Weekday)? as u8;
        if !dom_any && dow_any {
            let mut possible = false;
            for mon in 1..=12_u32 {
                if (months & (1u16 << mon)) == 0 {
                    continue;
                }
                let max_d = days_in_month(2024, mon) as u32; // leap year allows Feb 29
                if (1..=max_d).any(|d| (doms & (1u32 << d)) != 0) {
                    possible = true;
                    break;
                }
            }
            if !possible {
                return Err(format!(
                    "impossible cron expression '{expr}': no calendar date matches those day/month fields"
                ));
            }
        }
        Ok(Self {
            minutes,
            hours,
            doms,
            months,
            dows,
            dom_any,
            dow_any,
        })
    }

    fn minute_matches(&self, m: u32) -> bool {
        (self.minutes & (1u64 << m)) != 0
    }

    fn hour_matches(&self, h: u32) -> bool {
        (self.hours & (1u32 << h)) != 0
    }

    fn month_matches(&self, mon: u32) -> bool {
        (self.months & (1u16 << mon)) != 0
    }

    fn day_matches(&self, dom: u32, dow: u8) -> bool {
        let dom_hit = (self.doms & (1u32 << dom)) != 0;
        let dow_hit = (self.dows & (1u8 << dow)) != 0;
        match (self.dom_any, self.dow_any) {
            (true, true) => true,
            (true, false) => dow_hit,
            (false, true) => dom_hit,
            // Standard Vixie cron semantics: when both DOM and DOW are restricted, either matches.
            (false, false) => dom_hit || dow_hit,
        }
    }
}

#[derive(Clone, Copy)]
enum CronFieldKind {
    Number,
    Month,
    Weekday,
}

fn parse_cron_value(raw: &str, min: u32, max: u32, kind: CronFieldKind) -> Result<u32, String> {
    let val = match kind {
        CronFieldKind::Number => raw
            .parse::<u32>()
            .map_err(|_| format!("invalid cron value '{raw}'"))?,
        CronFieldKind::Month => match raw.to_ascii_lowercase().as_str() {
            "jan" => 1,
            "feb" => 2,
            "mar" => 3,
            "apr" => 4,
            "may" => 5,
            "jun" => 6,
            "jul" => 7,
            "aug" => 8,
            "sep" => 9,
            "oct" => 10,
            "nov" => 11,
            "dec" => 12,
            _ => raw
                .parse::<u32>()
                .map_err(|_| format!("invalid cron month '{raw}'"))?,
        },
        CronFieldKind::Weekday => {
            if raw == "7" {
                0
            } else {
                parse_weekday_name(raw)? as u32
            }
        }
    };
    if val < min || val > max {
        return Err(format!(
            "cron value {val} out of range ({min}-{max})"
        ));
    }
    Ok(val)
}

fn parse_cron_field(field: &str, min: u32, max: u32, kind: CronFieldKind) -> Result<u64, String> {
    if field.is_empty() {
        return Err("empty cron field".to_string());
    }
    let mut mask: u64 = 0;
    for part in field.split(',') {
        let (base, step) = if let Some((b, s)) = part.split_once('/') {
            let st: u32 = s
                .parse()
                .map_err(|_| format!("invalid cron step '{s}'"))?;
            if st == 0 {
                return Err("cron step must be positive".to_string());
            }
            (b, st)
        } else {
            (part, 1)
        };

        let (start, end) = if base == "*" {
            (min, max)
        } else if let Some((a, b)) = base.split_once('-') {
            let s = parse_cron_value(a, min, max, kind)?;
            let e = parse_cron_value(b, min, max, kind)?;
            if s > e {
                return Err(format!("invalid cron range '{base}'"));
            }
            (s, e)
        } else {
            let v = parse_cron_value(base, min, max, kind)?;
            if part.contains('/') {
                (v, max)
            } else {
                (v, v)
            }
        };

        let mut cur = start;
        while cur <= end {
            mask |= 1u64 << cur;
            match cur.checked_add(step) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }
    if mask == 0 {
        return Err(format!("cron field '{field}' matched no values"));
    }
    Ok(mask)
}

// ============================================================================ calendar math

/// Howard Hinnant's `days_from_civil`: returns days since 1970-01-01.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = m as i64;
    let d = d as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's `civil_from_days`: converts days since 1970-01-01 to `(year, month, day)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m as u32, d as u32)
}

/// Day of week from days since 1970-01-01 (Thursday = 4), returning `0` (Sun) .. `6` (Sat).
fn weekday_from_days(days: i64) -> u8 {
    (days + 4).rem_euclid(7) as u8
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn utc_ms(y: i64, m: u32, d: u32, h: u32, min: u32) -> i64 {
        days_from_civil(y, m, d) * 86_400_000 + (h as i64) * 3_600_000 + (min as i64) * 60_000
    }

    #[test]
    fn parses_shorthand_and_object_schedules() {
        assert_eq!(
            parse_schedule_str("daily 9:05").unwrap(),
            RecurrenceSchedule::Daily {
                time: "09:05".into()
            }
        );
        assert_eq!(
            parse_schedule_str("weekdays at 09:00").unwrap(),
            RecurrenceSchedule::Weekly {
                days: vec![1, 2, 3, 4, 5],
                time: "09:00".into()
            }
        );
        assert_eq!(
            parse_schedule_str("weekly fri,mon,mon 14:30").unwrap(),
            RecurrenceSchedule::Weekly {
                days: vec![1, 5],
                time: "14:30".into()
            }
        );
        assert_eq!(
            parse_schedule_str("monthly 15th 08:00").unwrap(),
            RecurrenceSchedule::Monthly {
                day_of_month: 15,
                time: "08:00".into()
            }
        );
        assert_eq!(
            parse_schedule_str("every 2 hours").unwrap(),
            RecurrenceSchedule::Interval { every_minutes: 120 }
        );
        assert_eq!(
            parse_schedule_str("30m").unwrap(),
            RecurrenceSchedule::Interval { every_minutes: 30 }
        );
        assert_eq!(
            parse_schedule_str("0 9 * * 1-5").unwrap(),
            RecurrenceSchedule::Cron {
                expression: "0 9 * * 1-5".into()
            }
        );
        assert_eq!(
            parse_schedule_input(&json!({ "kind": "weekly", "days": ["wed", "mon"], "time": "9:00" })).unwrap(),
            RecurrenceSchedule::Weekly {
                days: vec![1, 3],
                time: "09:00".into()
            }
        );
        assert_eq!(
            parse_schedule_input(&json!({ "every": "3d" })).unwrap(),
            RecurrenceSchedule::Interval {
                every_minutes: 4320
            }
        );
        assert!(parse_schedule_str("every 0m").is_err());
        assert!(parse_schedule_str("daily 25:00").is_err());
        assert!(parse_schedule_str("monthly 32 09:00").is_err());
        assert!(parse_schedule_str("0 0 31 2 *").is_err());
    }

    #[test]
    fn computes_daily_weekly_monthly_and_interval_next_runs() {
        // 2026-12-28 is a Monday.
        let now = utc_ms(2026, 12, 28, 10, 0);

        let daily = RecurrenceSchedule::Daily {
            time: "09:00".into(),
        };
        assert_eq!(
            next_occurrence(&daily, now, "UTC", 0).unwrap(),
            utc_ms(2026, 12, 29, 9, 0)
        );
        // Same day at 09:00 in UTC-8 is 17:00 UTC (> 10:00 UTC).
        assert_eq!(
            next_occurrence(&daily, now, "-08:00", 0).unwrap(),
            utc_ms(2026, 12, 28, 17, 0)
        );
        assert_eq!(
            next_occurrence(&daily, now, "local", 60).unwrap(),
            utc_ms(2026, 12, 29, 8, 0)
        );

        let weekly = RecurrenceSchedule::Weekly {
            days: vec![3, 5], // Wed, Fri
            time: "12:00".into(),
        };
        assert_eq!(
            next_occurrence(&weekly, now, "UTC", 0).unwrap(),
            utc_ms(2026, 12, 30, 12, 0)
        );

        let monthly = RecurrenceSchedule::Monthly {
            day_of_month: 31,
            time: "08:00".into(),
        };
        assert_eq!(
            next_occurrence(&monthly, utc_ms(2027, 2, 1, 0, 0), "UTC", 0).unwrap(),
            utc_ms(2027, 2, 28, 8, 0)
        );
        assert_eq!(
            next_occurrence(&monthly, utc_ms(2024, 2, 1, 0, 0), "UTC", 0).unwrap(),
            utc_ms(2024, 2, 29, 8, 0)
        );

        let interval = RecurrenceSchedule::Interval { every_minutes: 90 };
        assert_eq!(
            next_occurrence(&interval, now, "UTC", 0).unwrap(),
            now + 90 * 60_000
        );
    }

    #[test]
    fn computes_cron_next_runs_including_leap_year_and_or_semantics() {
        let now = utc_ms(2026, 12, 28, 10, 0); // Monday

        let every_15 = RecurrenceSchedule::Cron {
            expression: "*/15 * * * *".into(),
        };
        assert_eq!(
            next_occurrence(&every_15, now, "UTC", 0).unwrap(),
            utc_ms(2026, 12, 28, 10, 15)
        );

        let weekday_9 = RecurrenceSchedule::Cron {
            expression: "0 9 * * 1-5".into(),
        };
        assert_eq!(
            next_occurrence(&weekday_9, utc_ms(2026, 12, 25, 10, 0), "UTC", 0).unwrap(), // Fri after 9
            utc_ms(2026, 12, 28, 9, 0) // Mon
        );

        let leap = RecurrenceSchedule::Cron {
            expression: "0 0 29 2 *".into(),
        };
        assert_eq!(
            next_occurrence(&leap, utc_ms(2026, 12, 28, 0, 0), "UTC", 0).unwrap(),
            utc_ms(2028, 2, 29, 0, 0)
        );

        // Both DOM (15) and DOW (Mon=1) set -> whichever comes first matches.
        let both = RecurrenceSchedule::Cron {
            expression: "0 9 15 * mon".into(),
        };
        assert_eq!(
            next_occurrence(&both, utc_ms(2026, 12, 10, 0, 0), "UTC", 0).unwrap(), // Thu
            utc_ms(2026, 12, 14, 9, 0) // Mon comes before Tue Dec 15
        );
    }

    #[test]
    fn describes_schedules_clearly() {
        assert_eq!(
            describe_schedule(
                &RecurrenceSchedule::Daily {
                    time: "09:00".into()
                },
                "local"
            ),
            "Daily at 09:00"
        );
        assert_eq!(
            describe_schedule(
                &RecurrenceSchedule::Weekly {
                    days: vec![1, 2, 3, 4, 5],
                    time: "09:00".into()
                },
                "UTC"
            ),
            "Weekdays at 09:00 UTC"
        );
        assert_eq!(
            describe_schedule(&RecurrenceSchedule::Interval { every_minutes: 120 }, "local"),
            "Every 2h"
        );
        assert_eq!(
            describe_schedule(
                &RecurrenceSchedule::Monthly {
                    day_of_month: 1,
                    time: "08:30".into()
                },
                "-08:00"
            ),
            "Monthly on day 1 at 08:30 -08:00"
        );
    }
}
