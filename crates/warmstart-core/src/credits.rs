//! Usage credits status classification, purse-empty checks, and operator notes.
//!
//! Ported from `src/shared/credits.ts`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditStatus {
    pub enabled: bool,
    #[serde(default)]
    pub user_disabled: Option<bool>,
    #[serde(default)]
    pub disabled_reason: Option<String>,
    #[serde(default)]
    pub can_toggle: Option<bool>,
    #[serde(default)]
    pub ever_enabled: Option<bool>,
    #[serde(default)]
    pub spend_limit_reached: Option<bool>,
    #[serde(default)]
    pub monthly_limit: Option<f64>,
    #[serde(default)]
    pub used: Option<f64>,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CreditsMismatchKind {
    PurseEmpty,
    UserOff,
    NeverOffered,
    Off,
}

/// Has this account already spent every credit it was allowed this month?
pub fn credits_purse_empty(credits: Option<&CreditStatus>) -> bool {
    let Some(c) = credits else {
        return false;
    };
    if c.spend_limit_reached == Some(true) {
        return true;
    }
    match (c.monthly_limit, c.used) {
        (Some(limit), Some(used)) if limit > 0.0 => used >= limit,
        _ => false,
    }
}

/// Which of the four mismatch reasons applies — or `None` where there is no mismatch to name.
pub fn credits_mismatch_kind(credits: Option<&CreditStatus>) -> Option<CreditsMismatchKind> {
    let c = credits?;
    if c.enabled {
        return None;
    }
    if credits_purse_empty(Some(c)) {
        return Some(CreditsMismatchKind::PurseEmpty);
    }
    if c.user_disabled == Some(true) {
        return Some(CreditsMismatchKind::UserOff);
    }
    if c.ever_enabled == Some(false) {
        return Some(CreditsMismatchKind::NeverOffered);
    }
    Some(CreditsMismatchKind::Off)
}

/// Should the fleet card draw its credits gauge at all?
pub fn credit_gauge_visible(credits: Option<&CreditStatus>) -> bool {
    let Some(c) = credits else {
        return false;
    };
    if c.enabled {
        return true;
    }
    c.used.is_some_and(|u| u > 0.0)
}

/// A price, or the honest absence of one, in whatever currency the vendor named.
pub fn credit_amount(value: Option<f64>, currency: Option<&str>) -> String {
    let Some(v) = value else {
        return "n/a".to_string();
    };
    let fixed = format!("{v:.2}");
    match currency {
        None | Some("USD") => format!("${fixed}"),
        Some(curr) => format!("{fixed} {curr}"),
    }
}

/// Whole days until the purse refills, as a phrase — or `""` where there is no date to name.
pub fn credit_refill_phrase(resets_at: Option<i64>, now_ms: i64) -> String {
    let Some(ts) = resets_at else {
        return String::new();
    };
    if ts == 0 || ts <= now_ms {
        return String::new();
    }
    let days = (((ts - now_ms) as f64) / 86_400_000.0).ceil() as i64;
    format!("refills in {days} day{}", if days == 1 { "" } else { "s" })
}

/// The short clause for the account row: what the vendor is doing, and what would change it.
pub fn credits_mismatch_note(credits: Option<&CreditStatus>, now_ms: i64) -> String {
    let Some(kind) = credits_mismatch_kind(credits) else {
        return String::new();
    };
    let Some(c) = credits else {
        return String::new();
    };
    let why = match c.disabled_reason.as_deref().filter(|s| !s.is_empty()) {
        Some(r) => format!(" ({r})"),
        None => String::new(),
    };
    match kind {
        CreditsMismatchKind::PurseEmpty => {
            let spent = credit_amount(c.used, c.currency.as_deref());
            let against = match c.monthly_limit {
                None => String::new(),
                Some(limit) => {
                    format!(
                        " — {spent} of {} used",
                        credit_amount(Some(limit), c.currency.as_deref())
                    )
                }
            };
            let refill = credit_refill_phrase(c.resets_at, now_ms);
            let refill_part = if refill.is_empty() {
                String::new()
            } else {
                format!(", {refill}")
            };
            format!("This month’s usage credits are spent{against}{refill_part}.")
        }
        CreditsMismatchKind::UserOff => {
            format!("Usage credits are switched off on the account{why}, not by this app.")
        }
        CreditsMismatchKind::NeverOffered => {
            format!("This account has never been offered usage credits{why}.")
        }
        CreditsMismatchKind::Off => format!("Vendor reports credits off{why}."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_789_275_600_000; // 2026-09-13T05:00:00Z

    fn spent() -> CreditStatus {
        CreditStatus {
            enabled: false,
            user_disabled: Some(false),
            disabled_reason: Some("org_level_disabled_until".into()),
            can_toggle: Some(false),
            ever_enabled: Some(true),
            spend_limit_reached: Some(true),
            monthly_limit: Some(17.3),
            used: Some(20.57),
            currency: Some("USD".into()),
            resets_at: Some(1_789_993_065_681), // 2026-09-21T12:17:45.681Z
        }
    }

    fn user_off() -> CreditStatus {
        CreditStatus {
            enabled: false,
            user_disabled: Some(true),
            disabled_reason: Some("org_level_disabled".into()),
            can_toggle: Some(false),
            ever_enabled: Some(true),
            spend_limit_reached: Some(false),
            monthly_limit: None,
            used: None,
            currency: Some("USD".into()),
            resets_at: None,
        }
    }

    #[test]
    fn purse_empty_and_mismatch_kind() {
        let mut s = spent();
        s.monthly_limit = None;
        s.used = None;
        assert!(credits_purse_empty(Some(&s)));

        let mut cmp = spent();
        cmp.spend_limit_reached = None;
        assert!(credits_purse_empty(Some(&cmp)));
        cmp.used = Some(1.0);
        assert!(!credits_purse_empty(Some(&cmp)));

        assert!(!credits_purse_empty(Some(&user_off())));
        assert!(!credits_purse_empty(None));

        assert_eq!(
            credits_mismatch_kind(Some(&spent())),
            Some(CreditsMismatchKind::PurseEmpty)
        );
        assert_eq!(
            credits_mismatch_kind(Some(&user_off())),
            Some(CreditsMismatchKind::UserOff)
        );
        let mut off = user_off();
        off.user_disabled = Some(false);
        assert_eq!(
            credits_mismatch_kind(Some(&off)),
            Some(CreditsMismatchKind::Off)
        );
        off.user_disabled = None;
        off.ever_enabled = Some(false);
        assert_eq!(
            credits_mismatch_kind(Some(&off)),
            Some(CreditsMismatchKind::NeverOffered)
        );

        let mut on = spent();
        on.enabled = true;
        assert_eq!(credits_mismatch_kind(Some(&on)), None);
        assert_eq!(credits_mismatch_kind(None), None);
    }

    #[test]
    fn notes_gauge_and_formatting() {
        let note = credits_mismatch_note(Some(&spent()), NOW);
        assert!(note.contains("$20.57 of $17.30 used"));
        assert!(note.contains("refills in 9 days"));
        assert!(!note.contains("switched off"));

        let mut bare = spent();
        bare.resets_at = None;
        bare.monthly_limit = None;
        assert_eq!(
            credits_mismatch_note(Some(&bare), NOW),
            "This month’s usage credits are spent."
        );

        assert!(credit_gauge_visible(Some(&spent())));
        assert!(!credit_gauge_visible(Some(&user_off())));

        assert_eq!(credit_amount(None, Some("USD")), "n/a");
        assert_eq!(credit_amount(Some(0.0), Some("USD")), "$0.00");
        assert_eq!(credit_amount(Some(20.5), Some("EUR")), "20.50 EUR");

        assert_eq!(credit_refill_phrase(Some(NOW + 86_400_000), NOW), "refills in 1 day");
        assert_eq!(credit_refill_phrase(Some(NOW + 3 * 86_400_000), NOW), "refills in 3 days");
        assert_eq!(credit_refill_phrase(Some(NOW - 1), NOW), "");
    }
}
