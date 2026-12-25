//! Schedule time parsing and UTC ISO-8601 formatting matching `src/shared/tasks.ts`.

const MAX_RELATIVE_SCHEDULE_MS: f64 = 10.0 * 365.0 * 86_400_000.0;
const MIN_EPOCH_MS: f64 = 1e11;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

const SCHEDULE_FORMAT_HINT: &str =
    "expected an ISO-8601 timestamp (e.g. \"2026-12-27T10:00:00-08:00\" or \"2026-12-27T18:00:00Z\"), \
a relative delay (e.g. \"+2h\", \"30m\", \"+2d\"), or Unix epoch milliseconds";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedSchedule {
    EpochMs(i64),
    /// Validated timezone-less local ISO-8601 datetime (`YYYY-MM-DDTHH:MM...`), forwarded as a
    /// string so the daemon parses it in its local timezone.
    LocalIso(String),
}

impl ParsedSchedule {
    pub fn to_json_value(&self) -> serde_json::Value {
        match self {
            Self::EpochMs(ms) => serde_json::json!(ms),
            Self::LocalIso(s) => serde_json::json!(s),
        }
    }
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let m = month as i64;
    let d = day as i64;
    let y = year - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400; // [0, 399]
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days-to-civil algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m, d)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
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
        _ => 0,
    }
}

/// Format Unix epoch milliseconds as `YYYY-MM-DDTHH:MM:SS.fffZ`, matching JS `Date.prototype.toISOString()`.
pub fn format_iso_utc(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3_600_000;
    let minute = (rem % 3_600_000) / 60_000;
    let second = (rem % 60_000) / 1_000;
    let millis = rem % 1_000;
    if (0..=9999).contains(&year) {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
    } else if year < 0 {
        format!(
            "-{:06}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z",
            year.unsigned_abs()
        )
    } else {
        format!("+{year:06}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
    }
}

pub fn parse_schedule_time_number(raw: f64) -> Result<ParsedSchedule, String> {
    if !raw.is_finite() {
        return Err(format!(
            "invalid not_before ({raw}): {SCHEDULE_FORMAT_HINT}"
        ));
    }
    if raw < MIN_EPOCH_MS {
        let display = if raw.fract() == 0.0 {
            format!("{}", raw as i64)
        } else {
            format!("{raw}")
        };
        return Err(format!(
            "invalid not_before ({display}): looks too small for Unix epoch milliseconds (did you pass seconds?); {SCHEDULE_FORMAT_HINT}"
        ));
    }
    Ok(ParsedSchedule::EpochMs(raw.trunc() as i64))
}

fn parse_relative(trimmed: &str, now_ms: i64) -> Option<Result<ParsedSchedule, String>> {
    let lower = trimmed.to_ascii_lowercase();
    let rest = if let Some(s) = lower.strip_prefix("in") {
        // Must have at least one whitespace after "in".
        let after = s.strip_prefix(|c: char| c.is_ascii_whitespace())?;
        after.trim_start()
    } else if let Some(s) = lower.strip_prefix('+') {
        s
    } else {
        &lower
    };

    // Parse leading digits with optional fractional digits.
    let mut i = 0;
    let bytes = rest.as_bytes();
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        let frac_start = i + 1;
        let mut j = frac_start;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j == frac_start {
            return None;
        }
        i = j;
    }
    let num_str = &rest[..i];
    let unit = rest[i..].trim_start();
    let mult = match unit {
        "s" | "sec" | "secs" | "second" | "seconds" => 1_000.0,
        "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
        "d" | "day" | "days" => 86_400_000.0,
        _ => return None,
    };

    let amount: f64 = match num_str.parse() {
        Ok(v) => v,
        Err(_) => {
            return Some(Err(format!(
                "invalid not_before (\"{trimmed}\"): {SCHEDULE_FORMAT_HINT}"
            )));
        }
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
    Some(Ok(ParsedSchedule::EpochMs(
        (now_ms as f64 + delta).round() as i64
    )))
}

fn parse_exact_digits(s: &str, len: usize) -> Option<u32> {
    if s.len() != len || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn parse_iso_offset(s: &str) -> Option<i64> {
    if s.eq_ignore_ascii_case("z") {
        return Some(0);
    }
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let sign: i64 = match bytes[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let tail = &s[1..];
    let (oh, om) = if let Some((h, m)) = tail.split_once(':') {
        (parse_exact_digits(h, 2)?, parse_exact_digits(m, 2)?)
    } else if tail.len() == 4 {
        (parse_exact_digits(&tail[..2], 2)?, parse_exact_digits(&tail[2..], 2)?)
    } else {
        return None;
    };
    if oh > 23 || om > 59 {
        return None;
    }
    Some(sign * ((oh as i64) * 3_600_000 + (om as i64) * 60_000))
}

fn parse_iso(trimmed: &str) -> Option<Result<ParsedSchedule, String>> {
    let bytes = trimmed.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = parse_exact_digits(&trimmed[0..4], 4)? as i64;
    let month = parse_exact_digits(&trimmed[5..7], 2)?;
    let day = parse_exact_digits(&trimmed[8..10], 2)?;

    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return Some(Err(format!(
            "invalid not_before (\"{trimmed}\"): invalid calendar date; {SCHEDULE_FORMAT_HINT}"
        )));
    }

    if bytes.len() == 10 {
        // Date-only ISO-8601 parses as UTC midnight in JavaScript `Date.parse("YYYY-MM-DD")`.
        let ms = days_from_civil(year, month, day) * 86_400_000;
        return Some(Ok(ParsedSchedule::EpochMs(ms)));
    }

    let sep = bytes[10];
    if sep != b'T' && sep != b't' && sep != b' ' {
        return None;
    }
    let time_part = &trimmed[11..];
    if time_part.len() < 5 || time_part.as_bytes()[2] != b':' {
        return None;
    }
    let hour = parse_exact_digits(&time_part[0..2], 2)?;
    let minute = parse_exact_digits(&time_part[3..5], 2)?;
    let mut pos = 5;

    let mut second: u32 = 0;
    let mut millis: u32 = 0;
    if pos < time_part.len() && time_part.as_bytes()[pos] == b':' {
        if pos + 3 > time_part.len() {
            return None;
        }
        second = parse_exact_digits(&time_part[pos + 1..pos + 3], 2)?;
        pos += 3;
        if pos < time_part.len() && time_part.as_bytes()[pos] == b'.' {
            let frac_start = pos + 1;
            let mut j = frac_start;
            while j < time_part.len() && time_part.as_bytes()[j].is_ascii_digit() {
                j += 1;
            }
            if j == frac_start {
                return None;
            }
            let frac = &time_part[frac_start..j];
            // JavaScript `Date.parse` keeps millisecond precision (first 3 digits, zero-padded).
            let mut ms_chars = [b'0'; 3];
            for (k, b) in frac.bytes().take(3).enumerate() {
                ms_chars[k] = b;
            }
            millis = std::str::from_utf8(&ms_chars).ok()?.parse().ok()?;
            pos = j;
        }
    }

    if hour > 23 || minute > 59 || second > 59 {
        return Some(Err(format!(
            "invalid not_before (\"{trimmed}\"): invalid time of day; {SCHEDULE_FORMAT_HINT}"
        )));
    }

    let tz_part = &time_part[pos..];
    if tz_part.is_empty() {
        let normalized = format!("{}T{}", &trimmed[..10], time_part);
        return Some(Ok(ParsedSchedule::LocalIso(normalized)));
    }

    let offset_ms = parse_iso_offset(tz_part)?;
    let utc_ms = days_from_civil(year, month, day) * 86_400_000
        + (hour as i64) * 3_600_000
        + (minute as i64) * 60_000
        + (second as i64) * 1_000
        + (millis as i64)
        - offset_ms;
    Some(Ok(ParsedSchedule::EpochMs(utc_ms)))
}

/// Parse a schedule time string matching `parseScheduleTime` in `src/shared/tasks.ts`.
pub fn parse_schedule_time_str(raw: &str, now_ms: i64) -> Result<ParsedSchedule, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "invalid not_before (empty string): {SCHEDULE_FORMAT_HINT}"
        ));
    }

    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let parsed = trimmed.parse::<i128>().unwrap_or(-1);
        if parsed < MIN_EPOCH_MS as i128 || parsed > MAX_SAFE_INTEGER as i128 {
            return Err(format!(
                "invalid not_before (\"{trimmed}\"): looks too small for Unix epoch milliseconds (did you pass seconds?); {SCHEDULE_FORMAT_HINT}"
            ));
        }
        return Ok(ParsedSchedule::EpochMs(parsed as i64));
    }

    if let Some(res) = parse_relative(trimmed, now_ms) {
        return res;
    }

    if let Some(res) = parse_iso(trimmed) {
        return res;
    }

    Err(format!(
        "invalid not_before (\"{trimmed}\"): {SCHEDULE_FORMAT_HINT}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iso_offsets_utc_space_and_date_only() {
        let now = 1_798_200_000_000_i64;
        // 2026-12-27T18:00:00.000Z
        let expected = parse_schedule_time_str("2026-12-27T18:00:00Z", now).unwrap();
        let ParsedSchedule::EpochMs(expected_ms) = expected else {
            panic!("expected EpochMs");
        };
        assert_eq!(format_iso_utc(expected_ms), "2026-12-27T18:00:00.000Z");

        assert_eq!(
            parse_schedule_time_str("2026-12-27T10:00:00-08:00", now).unwrap(),
            ParsedSchedule::EpochMs(expected_ms)
        );
        assert_eq!(
            parse_schedule_time_str("2026-12-27T10:00:00-0800", now).unwrap(),
            ParsedSchedule::EpochMs(expected_ms)
        );
        assert_eq!(
            parse_schedule_time_str("2026-12-27 18:00:00Z", now).unwrap(),
            ParsedSchedule::EpochMs(expected_ms)
        );
        assert_eq!(
            parse_schedule_time_str("2026-12-27", now).unwrap(),
            ParsedSchedule::EpochMs(expected_ms - 18 * 3_600_000)
        );
        // Timezone-less local time is normalized and forwarded for daemon local parsing.
        assert_eq!(
            parse_schedule_time_str("2026-12-27 10:30:00", now).unwrap(),
            ParsedSchedule::LocalIso("2026-12-27T10:30:00".to_string())
        );
    }

    #[test]
    fn parses_relative_delays_and_epoch_ms() {
        let now = 1_798_200_000_000_i64;
        assert_eq!(
            parse_schedule_time_str("+2h", now).unwrap(),
            ParsedSchedule::EpochMs(now + 2 * 3_600_000)
        );
        assert_eq!(
            parse_schedule_time_str("30m", now).unwrap(),
            ParsedSchedule::EpochMs(now + 30 * 60_000)
        );
        assert_eq!(
            parse_schedule_time_str("in 2d", now).unwrap(),
            ParsedSchedule::EpochMs(now + 2 * 86_400_000)
        );
        assert_eq!(
            parse_schedule_time_str("1.5 hours", now).unwrap(),
            ParsedSchedule::EpochMs(now + 5_400_000)
        );
        assert_eq!(
            parse_schedule_time_number((now + 60_000) as f64).unwrap(),
            ParsedSchedule::EpochMs(now + 60_000)
        );
        assert_eq!(
            parse_schedule_time_str(&(now + 60_000).to_string(), now).unwrap(),
            ParsedSchedule::EpochMs(now + 60_000)
        );
    }

    #[test]
    fn rejects_invalid_dates_seconds_and_zero_delays() {
        let now = 1_798_200_000_000_i64;
        assert!(parse_schedule_time_number(1_798_394_400.0).is_err());
        assert!(parse_schedule_time_str("1798394400", now).is_err());
        assert!(parse_schedule_time_str("2026-02-31T10:00:00Z", now).is_err());
        assert!(parse_schedule_time_str("2026-02-29T10:00:00Z", now).is_err());
        assert!(parse_schedule_time_str("2024-02-29T10:00:00Z", now).is_ok());
        assert!(parse_schedule_time_str("2026-12-27T25:00:00Z", now).is_err());
        assert!(parse_schedule_time_str("0m", now).is_err());
        assert!(parse_schedule_time_str("9999d", now).is_err());
        assert!(parse_schedule_time_str("next sunday", now).is_err());
        assert!(parse_schedule_time_str("", now).is_err());
    }

    #[test]
    fn format_iso_utc_matches_epoch_and_modern_dates() {
        assert_eq!(format_iso_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_iso_utc(1_798_394_400_123), "2026-12-27T18:00:00.123Z");
    }
}
