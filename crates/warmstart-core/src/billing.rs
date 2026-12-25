//! When an account is next billed, as far as anything on this machine can say (t906).
//!
//! Ported from `src/shared/billing.ts`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BillingBasis {
    Published,
    Inferred,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerBilling {
    pub basis: BillingBasis,
    pub period_ends_at: Option<i64>,
    pub monthly_from: Option<i64>,
    pub source: String,
    pub vendor_checked_at: Option<i64>,
}

const MS_PER_DAY: i64 = 86_400_000;

/// Howard Hinnant's proleptic Gregorian days-from-civil (`1970-01-01` = 0).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m_i = m as i64;
    let d_i = d as i64;
    let doy = (153 * (m_i + if m_i > 2 { -3 } else { 9 }) + 2) / 5 + d_i - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's proleptic Gregorian civil-from-days (`1970-01-01` = 0).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m as u32, d as u32)
}

fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Parse an ISO-8601 timestamp string into Unix epoch milliseconds.
fn parse_iso_timestamp_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 10 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if s.len() == 10 {
        return Some(days * MS_PER_DAY);
    }

    if bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ' {
        return None;
    }
    let rest = &s[11..];
    if rest.len() < 5 || rest.as_bytes()[2] != b':' {
        return None;
    }
    let hour: i64 = rest[0..2].parse().ok()?;
    let minute: i64 = rest[3..5].parse().ok()?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    let mut idx = 5;
    let mut second: i64 = 0;
    let mut millis: i64 = 0;

    if idx < rest.len() && rest.as_bytes()[idx] == b':' {
        if rest.len() < idx + 3 {
            return None;
        }
        second = rest[idx + 1..idx + 3].parse().ok()?;
        if !(0..=59).contains(&second) {
            return None;
        }
        idx += 3;
        if idx < rest.len() && rest.as_bytes()[idx] == b'.' {
            idx += 1;
            let frac_start = idx;
            while idx < rest.len() && rest.as_bytes()[idx].is_ascii_digit() {
                idx += 1;
            }
            if idx == frac_start {
                return None;
            }
            let frac = &rest[frac_start..idx];
            let mut ms_digits = [b'0'; 3];
            for (k, b) in frac.bytes().take(3).enumerate() {
                ms_digits[k] = b;
            }
            let ms_str = std::str::from_utf8(&ms_digits).ok()?;
            millis = ms_str.parse().ok()?;
        }
    }

    let tz_str = &rest[idx..];
    let offset_ms: i64 = if tz_str.is_empty() || tz_str == "Z" || tz_str == "z" {
        0
    } else {
        let tz_bytes = tz_str.as_bytes();
        let sign = match tz_bytes.first().copied() {
            Some(b'+') => 1i64,
            Some(b'-') => -1i64,
            _ => return None,
        };
        let digits = &tz_str[1..];
        let (off_h, off_m): (i64, i64) = if digits.len() == 5 && digits.as_bytes()[2] == b':' {
            (digits[0..2].parse().ok()?, digits[3..5].parse().ok()?)
        } else if digits.len() == 4 {
            (digits[0..2].parse().ok()?, digits[2..4].parse().ok()?)
        } else {
            return None;
        };
        if !(0..=23).contains(&off_h) || !(0..=59).contains(&off_m) {
            return None;
        }
        sign * (off_h * 3_600_000 + off_m * 60_000)
    };

    let utc_ms =
        days * MS_PER_DAY + hour * 3_600_000 + minute * 60_000 + second * 1_000 + millis - offset_ms;
    Some(utc_ms)
}

/// The first monthly anniversary of `anchor` strictly after `now`.
pub fn next_monthly_anniversary(anchor_ms: i64, now_ms: i64) -> Option<i64> {
    let anchor_days = anchor_ms.div_euclid(MS_PER_DAY);
    let anchor_tod = anchor_ms.rem_euclid(MS_PER_DAY);
    let (_, _, anchor_day) = civil_from_days(anchor_days);

    let now_days = now_ms.div_euclid(MS_PER_DAY);
    let (mut y, mut m, _) = civil_from_days(now_days);

    let at = |year: i64, month: u32| -> i64 {
        let last = days_in_month(year, month);
        let d = anchor_day.min(last);
        days_from_civil(year, month, d) * MS_PER_DAY + anchor_tod
    };

    let mut candidate = at(y, m);
    for _ in 0..12 {
        if candidate > now_ms {
            break;
        }
        m += 1;
        if m > 12 {
            m = 1;
            y += 1;
        }
        candidate = at(y, m);
    }

    if candidate > now_ms {
        Some(candidate)
    } else {
        None
    }
}

/// The date this reading points at, as of `now`. `None` when nothing is known.
pub fn billing_date(billing: Option<&WorkerBilling>, now_ms: i64) -> Option<i64> {
    let b = billing?;
    match b.basis {
        BillingBasis::Published => b.period_ends_at,
        BillingBasis::Inferred => b
            .monthly_from
            .and_then(|anchor| next_monthly_anniversary(anchor, now_ms)),
    }
}

/// Claude: the monthly anniversary of `oauthAccount.subscriptionCreatedAt`.
pub fn claude_billing(
    subscription_created_at: Option<&str>,
    billing_type: Option<&str>,
) -> Option<WorkerBilling> {
    let created = subscription_created_at.filter(|s| !s.is_empty())?;
    if billing_type == Some("none") {
        return None;
    }
    let anchor = parse_iso_timestamp_ms(created)?;
    let prefix: String = created.chars().take(10).collect();
    Some(WorkerBilling {
        basis: BillingBasis::Inferred,
        period_ends_at: None,
        monthly_from: Some(anchor),
        source: format!(
            "Monthly anniversary of the subscription start ({prefix}, `.claude.json` → oauthAccount.subscriptionCreatedAt). Claude publishes no renewal date, and an annual plan would renew yearly instead."
        ),
        vendor_checked_at: None,
    })
}

/// Codex: the `id_token`'s `chatgpt_subscription_active_until`, as published.
pub fn codex_billing(auth_claim: Option<&Value>) -> Option<WorkerBilling> {
    let obj = auth_claim?.as_object()?;
    let until = obj
        .get("chatgpt_subscription_active_until")
        .and_then(Value::as_str)?;
    let end = parse_iso_timestamp_ms(until)?;
    let checked = obj
        .get("chatgpt_subscription_last_checked")
        .and_then(Value::as_str)
        .and_then(parse_iso_timestamp_ms);
    Some(WorkerBilling {
        basis: BillingBasis::Published,
        period_ends_at: Some(end),
        monthly_from: None,
        source: "The end of the paid period, as ChatGPT states it in the sign-in token (chatgpt_subscription_active_until).".to_string(),
        vendor_checked_at: checked,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn monthly_anniversary_clamps_short_months_and_rolls_forward() {
        // 2026-01-31T12:00:00Z -> next in Feb is 2026-02-28T12:00:00Z
        let anchor = parse_iso_timestamp_ms("2026-01-31T12:00:00Z").unwrap();
        let now_feb = parse_iso_timestamp_ms("2026-02-15T00:00:00Z").unwrap();
        let feb_expected = parse_iso_timestamp_ms("2026-02-28T12:00:00Z").unwrap();
        assert_eq!(next_monthly_anniversary(anchor, now_feb), Some(feb_expected));

        // Past Feb 28 12:00 -> March 31 12:00
        let now_mar = parse_iso_timestamp_ms("2026-02-28T12:00:00Z").unwrap();
        let mar_expected = parse_iso_timestamp_ms("2026-03-31T12:00:00Z").unwrap();
        assert_eq!(next_monthly_anniversary(anchor, now_mar), Some(mar_expected));
    }

    #[test]
    fn claude_and_codex_billing_readers() {
        assert!(claude_billing(Some("2026-08-21T12:17:45.681Z"), Some("none")).is_none());
        let cb = claude_billing(
            Some("2026-08-21T12:17:45.681Z"),
            Some("stripe_subscription"),
        )
        .unwrap();
        assert_eq!(cb.basis, BillingBasis::Inferred);
        let now = parse_iso_timestamp_ms("2026-09-13T05:00:00Z").unwrap();
        let expected_next = parse_iso_timestamp_ms("2026-09-21T12:17:45.681Z").unwrap();
        assert_eq!(billing_date(Some(&cb), now), Some(expected_next));

        let codex = codex_billing(Some(&json!({
            "chatgpt_subscription_active_until": "2026-10-02T03:22:22Z",
            "chatgpt_subscription_last_checked": "2026-10-01T00:00:00Z"
        })))
        .unwrap();
        assert_eq!(codex.basis, BillingBasis::Published);
        assert_eq!(
            billing_date(Some(&codex), now),
            parse_iso_timestamp_ms("2026-10-02T03:22:22Z")
        );
        assert_eq!(
            codex.vendor_checked_at,
            parse_iso_timestamp_ms("2026-10-01T00:00:00Z")
        );
    }
}
