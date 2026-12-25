//! Schedule timestamp parsing (`parse_schedule_time`) and UTC ISO-8601 formatting.
//!
//! Mirrors `parseScheduleTime` in `src/shared/tasks.ts` (lines 3982-4089) in pure `std`.
//! Date-only strings default to `00:00:00.000Z`, and date+time strings without an explicit
//! timezone offset are interpreted as UTC.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

const MAX_RELATIVE_SCHEDULE_MS: f64 = 10.0 * 365.0 * 86_400_000.0;
const MIN_EPOCH_MS: f64 = 1e11;
const MAX_SAFE_INTEGER: u64 = (1u64 << 53) - 1;

const SCHEDULE_FORMAT_HINT: &str =
    "expected an ISO-8601 timestamp (e.g. \"2026-12-27T10:00:00-08:00\" or \"2026-12-27T18:00:00Z\"), a relative delay (e.g. \"+2h\", \"30m\", \"+2d\"), or Unix epoch milliseconds";

/// Current wall-clock time as Unix epoch milliseconds.
pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Parse a JSON value (`String` or `Number`) as a `not_before` schedule timestamp.
pub fn parse_schedule_value(val: &Value, now_ms: i64) -> Result<i64, String> {
    match val {
        Value::Number(n) => match n.as_f64() {
            Some(f) => parse_schedule_number(f),
            None => Err(format!(
                "invalid not_before ({val}): {SCHEDULE_FORMAT_HINT}"
            )),
        },
        Value::String(s) => parse_schedule_str(s, now_ms),
        _ => Err(format!(
            "invalid not_before ({val}): {SCHEDULE_FORMAT_HINT}"
        )),
    }
}

pub fn parse_schedule_number(raw: f64) -> Result<i64, String> {
    if !raw.is_finite() {
        return Err(format!(
            "invalid not_before ({raw}): {SCHEDULE_FORMAT_HINT}"
        ));
    }
    if raw < MIN_EPOCH_MS {
        return Err(format!(
            "invalid not_before ({raw}): looks too small for Unix epoch milliseconds (did you pass seconds?); {SCHEDULE_FORMAT_HINT}"
        ));
    }
    Ok(raw.trunc() as i64)
}

pub fn parse_schedule_str(raw: &str, now_ms: i64) -> Result<i64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "invalid not_before (empty string): {SCHEDULE_FORMAT_HINT}"
        ));
    }

    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(n) = trimmed.parse::<u64>() {
            if n <= MAX_SAFE_INTEGER && (n as f64) >= MIN_EPOCH_MS {
                return Ok(n as i64);
            }
        }
        return Err(format!(
            "invalid not_before (\"{trimmed}\"): looks too small for Unix epoch milliseconds (did you pass seconds?); {SCHEDULE_FORMAT_HINT}"
        ));
    }

    if let Some(res) = parse_relative(trimmed, now_ms) {
        return res;
    }

    if let Some(res) = parse_iso8601(trimmed) {
        return res;
    }

    Err(format!(
        "invalid not_before (\"{trimmed}\"): {SCHEDULE_FORMAT_HINT}"
    ))
}

fn parse_relative(trimmed: &str, now_ms: i64) -> Option<Result<i64, String>> {
    let rest = if let Some(s) = trimmed.strip_prefix('+') {
        s
    } else if trimmed.len() >= 3
        && trimmed[..2].eq_ignore_ascii_case("in")
        && trimmed.as_bytes()[2].is_ascii_whitespace()
    {
        trimmed[2..].trim_start()
    } else {
        trimmed
    };

    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        let dot = i;
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == dot + 1 {
            return None;
        }
    }
    let num_str = &rest[..i];
    let unit_str = rest[i..].trim_start();
    if unit_str.is_empty() {
        return None;
    }

    let unit_lower = unit_str.to_ascii_lowercase();
    let mult = match unit_lower.as_str() {
        "s" | "sec" | "secs" | "second" | "seconds" => 1_000.0,
        "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
        "d" | "day" | "days" => 86_400_000.0,
        _ => return None,
    };

    let Ok(amount) = num_str.parse::<f64>() else {
        return Some(Err(format!(
            "invalid not_before (\"{trimmed}\"): {SCHEDULE_FORMAT_HINT}"
        )));
    };
    if !amount.is_finite() || amount <= 0.0 {
        return Some(Err(format!(
            "invalid not_before (\"{trimmed}\"): relative delay must be positive; {SCHEDULE_FORMAT_HINT}"
        )));
    }
    let delta = amount * mult;
    if !delta.is_finite() || delta > MAX_RELATIVE_SCHEDULE_MS {
        return Some(Err(format!(
            "invalid not_before (\"{trimmed}\"): relative delay exceeds 10 years; {SCHEDULE_FORMAT_HINT}"
        )));
    }
    Some(Ok((now_ms as f64 + delta).round() as i64))
}

fn parse_digits(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok()
}

fn parse_iso8601(trimmed: &str) -> Option<Result<i64, String>> {
    // Expect YYYY-MM-DD prefix.
    if trimmed.len() < 10 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = parse_digits(&trimmed[0..4])?;
    let month = parse_digits(&trimmed[5..7])? as u32;
    let day = parse_digits(&trimmed[8..10])? as u32;

    let mut hour: u32 = 0;
    let mut minute: u32 = 0;
    let mut second: u32 = 0;
    let mut millis: i64 = 0;
    let mut offset_secs: i64 = 0;
    let mut has_time = false;

    if trimmed.len() > 10 {
        let sep = bytes[10];
        if sep != b'T' && sep != b't' && sep != b' ' {
            return None;
        }
        has_time = true;
        let rest = &trimmed[11..];
        if rest.len() < 5 || rest.as_bytes()[2] != b':' {
            return None;
        }
        hour = parse_digits(&rest[0..2])? as u32;
        minute = parse_digits(&rest[3..5])? as u32;
        let mut pos = 5;
        if pos < rest.len() && rest.as_bytes()[pos] == b':' {
            if rest.len() < pos + 3 {
                return None;
            }
            second = parse_digits(&rest[pos + 1..pos + 3])? as u32;
            pos += 3;
            if pos < rest.len() && rest.as_bytes()[pos] == b'.' {
                pos += 1;
                let frac_start = pos;
                while pos < rest.len() && rest.as_bytes()[pos].is_ascii_digit() {
                    pos += 1;
                }
                if pos == frac_start {
                    return None;
                }
                let frac = &rest[frac_start..pos];
                let mut m: i64 = 0;
                for idx in 0..3 {
                    let digit = frac
                        .as_bytes()
                        .get(idx)
                        .map(|b| (b - b'0') as i64)
                        .unwrap_or(0);
                    m = m * 10 + digit;
                }
                millis = m;
            }
        }

        let tz = &rest[pos..];
        if !tz.is_empty() {
            if tz.eq_ignore_ascii_case("Z") {
                offset_secs = 0;
            } else {
                let sign: i64 = match tz.as_bytes()[0] {
                    b'+' => 1,
                    b'-' => -1,
                    _ => return None,
                };
                let tz_digits = &tz[1..];
                let (oh, om) = if tz_digits.len() == 5 && tz_digits.as_bytes()[2] == b':' {
                    (
                        parse_digits(&tz_digits[0..2])?,
                        parse_digits(&tz_digits[3..5])?,
                    )
                } else if tz_digits.len() == 4 {
                    (
                        parse_digits(&tz_digits[0..2])?,
                        parse_digits(&tz_digits[2..4])?,
                    )
                } else {
                    return None;
                };
                if oh > 23 || om > 59 {
                    return Some(Err(format!(
                        "invalid not_before (\"{trimmed}\"): invalid time of day; {SCHEDULE_FORMAT_HINT}"
                    )));
                }
                offset_secs = sign * (oh * 3600 + om * 60);
            }
        }
    }

    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Some(Err(format!(
            "invalid not_before (\"{trimmed}\"): invalid calendar date; {SCHEDULE_FORMAT_HINT}"
        )));
    }
    let days = days_from_civil(year, month, day);
    let (cy, cm, cd) = civil_from_days(days);
    if cy != year || cm != month || cd != day {
        return Some(Err(format!(
            "invalid not_before (\"{trimmed}\"): invalid calendar date; {SCHEDULE_FORMAT_HINT}"
        )));
    }

    if has_time && (hour > 23 || minute > 59 || second > 59) {
        return Some(Err(format!(
            "invalid not_before (\"{trimmed}\"): invalid time of day; {SCHEDULE_FORMAT_HINT}"
        )));
    }

    let local_secs = days * 86_400 + (hour as i64) * 3600 + (minute as i64) * 60 + (second as i64);
    let utc_secs = local_secs - offset_secs;
    Some(Ok(utc_secs * 1000 + millis))
}

/// Format Unix epoch milliseconds as `YYYY-MM-DDTHH:MM:SS.mmmZ` (matching JS `Date.prototype.toISOString`).
pub fn format_iso_utc_ms(ms: i64) -> String {
    let total_secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = total_secs.div_euclid(86_400);
    let sod = total_secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    let (year, month, day) = civil_from_days(days);
    if year >= 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
    } else {
        format!("-{:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z", -year)
    }
}

/// Howard Hinnant's `days_from_civil`: returns days since 1970-01-01.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400; // [0, 399]
    let m = m as i64;
    let d = d as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's `civil_from_days`: converts days since 1970-01-01 to `(year, month, day)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = mp + if mp < 10 { 3 } else { -9 }; // [1, 12]
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_iso_relative_and_epoch_ms() {
        let now = 1_798_300_800_000_i64; // 2026-12-26T16:00:00.000Z
        let target = 1_798_394_400_000_i64; // 2026-12-27T18:00:00.000Z

        assert_eq!(
            parse_schedule_str("2026-12-27T10:00:00-08:00", now).unwrap(),
            target
        );
        assert_eq!(
            parse_schedule_str("2026-12-27T18:00:00Z", now).unwrap(),
            target
        );
        assert_eq!(
            parse_schedule_str("2026-12-27 18:00:00Z", now).unwrap(),
            target
        );
        assert_eq!(
            parse_schedule_str("2026-12-27", now).unwrap(),
            1_798_329_600_000_i64
        );
        assert_eq!(
            parse_schedule_str("2026-12-27T18:00:00.123Z", now).unwrap(),
            target + 123
        );
        assert_eq!(
            parse_schedule_str("2026-12-27T10:00:00-0800", now).unwrap(),
            target
        );
        assert_eq!(
            parse_schedule_str("+2h", now).unwrap(),
            now + 2 * 3_600_000
        );
        assert_eq!(parse_schedule_str("30m", now).unwrap(), now + 30 * 60_000);
        assert_eq!(
            parse_schedule_str("in 2d", now).unwrap(),
            now + 2 * 86_400_000
        );
        assert_eq!(
            parse_schedule_value(&json!(now + 60_000), now).unwrap(),
            now + 60_000
        );
        assert_eq!(
            parse_schedule_str(&(now + 60_000).to_string(), now).unwrap(),
            now + 60_000
        );
        assert_eq!(format_iso_utc_ms(target), "2026-12-27T18:00:00.000Z");
        assert_eq!(format_iso_utc_ms(target + 42), "2026-12-27T18:00:00.042Z");
        assert_eq!(format_iso_utc_ms(0), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn rejects_invalid_schedule_inputs() {
        let now = 1_798_300_800_000_i64;
        assert!(parse_schedule_number(1_798_394_400.0).is_err());
        assert!(parse_schedule_str("1798394400", now).is_err());
        assert!(parse_schedule_str("2026-02-31T10:00:00Z", now).is_err());
        assert!(parse_schedule_str("2026-12-27T25:00:00Z", now).is_err());
        assert!(parse_schedule_str("0m", now).is_err());
        assert!(parse_schedule_str("next sunday", now).is_err());
        assert!(parse_schedule_str("", now).is_err());
        assert!(parse_schedule_str("+5000d", now).is_err());
        assert!(parse_schedule_number(f64::NAN).is_err());
        assert!(parse_schedule_number(f64::INFINITY).is_err());
        assert!(parse_schedule_value(&json!(true), now).is_err());
    }
}
