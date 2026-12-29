//! Routing Model v1.2 — prepaid expiry pressure (`docs/routing.md` §3.3a).
//!
//! Ported from `src/daemon/prepaid.ts`. Pure evidence calculation plus field normalization — no
//! database or scheduler globals, so arithmetic is directly unit-testable and cannot drift from
//! `score_candidate`.

use warmstart_cost::catalog::{
    BillingWindowRef, CostModel, PlanOverride, PlanRef, PlanSource, PriceVerdict,
};
use warmstart_protocol::QuotaWindow;

use crate::scoring::PrepaidTermInput;

const MS_PER_HOUR: f64 = 3_600.0 * 1_000.0;

/// One billing window's priced evidence, or the reason it contributes nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct PrepaidWindowEvidence {
    pub win_ref: BillingWindowRef,
    pub window: Option<QuotaWindow>,
    pub remaining_usd: f64,
    pub hours_left: f64,
    /// Remaining dollars per hour to reset — the pressure this window exerts.
    pub pressure: f64,
    /// Full-window dollars per billing hour — the ordinary rate pressure is behind or ahead of.
    pub steady: f64,
    /// False for a vendor-silent inferred window, whose reset was projected, not read.
    pub observed: bool,
    /// Empty when counted; the reason this window contributes nothing when not.
    pub skipped: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepaidKind {
    PayNow,
    Subscription,
    None,
}

/// One candidate's raw prepaid evidence, before the field denominator is known.
#[derive(Debug, Clone, PartialEq)]
pub struct PrepaidRawRecord {
    pub kind: PrepaidKind,
    /// Final for `PayNow`/`None`; the classification half for `Subscription`.
    pub basis: String,
    pub plan: Option<PlanRef>,
    pub windows: Vec<PrepaidWindowEvidence>,
    pub raw_pressure: f64,
    pub steady_pressure: f64,
    /// The probe reading behind empty `windows` is stale rather than absent.
    pub stale_evidence: bool,
}

/// Inputs required to evaluate one candidate's prepaid allowance evidence.
pub struct PrepaidEvidenceInput<'a> {
    pub cost_model: Option<&'a CostModel>,
    pub subscription_type: Option<&'a str>,
    pub pricing_override: Option<(&'a str, f64)>,
    pub pool: Option<&'a str>,
    pub trusted_windows: &'a [QuotaWindow],
    pub inferred_ids: &'a [String],
    pub stale_evidence: bool,
    pub pay_now_blocking: bool,
    pub now_ms: i64,
}

fn none_record(basis: impl Into<String>) -> PrepaidRawRecord {
    PrepaidRawRecord {
        kind: PrepaidKind::None,
        basis: basis.into(),
        plan: None,
        windows: Vec::new(),
        raw_pressure: 0.0,
        steady_pressure: 0.0,
        stale_evidence: false,
    }
}

fn skipped_window(
    win_ref: BillingWindowRef,
    window: Option<QuotaWindow>,
    reason: &str,
) -> PrepaidWindowEvidence {
    PrepaidWindowEvidence {
        win_ref,
        window,
        remaining_usd: 0.0,
        hours_left: 0.0,
        pressure: 0.0,
        steady: 0.0,
        observed: true,
        skipped: reason.to_string(),
    }
}

fn price_window(
    cm: &CostModel,
    plan: &PlanRef,
    win_ref: BillingWindowRef,
    trusted_windows: &[QuotaWindow],
    inferred_ids: &[String],
    now_ms: i64,
) -> PrepaidWindowEvidence {
    let Some(win) = trusted_windows.iter().find(|w| w.id == win_ref.id).cloned() else {
        return skipped_window(win_ref, None, "no trusted reading of this billing window");
    };
    let Some(resets_at) = win.resets_at.filter(|&r| r > now_ms) else {
        return skipped_window(
            win_ref,
            Some(win),
            "no trusted reset time on this billing window",
        );
    };

    let override_plan = (plan.source == PlanSource::Override).then(|| PlanOverride {
        label: plan.label.clone(),
        monthly_usd: plan.monthly_usd,
    });
    let remaining_pct = (100.0 - win.percent).max(0.0);
    let remaining = cm.price_of_window_usage(
        &plan.id,
        &[(win_ref.clone(), remaining_pct)],
        override_plan.as_ref(),
    );
    let full = cm.price_of_window_usage(
        &plan.id,
        &[(win_ref.clone(), 100.0)],
        override_plan.as_ref(),
    );
    let (
        PriceVerdict::Priced {
            value: remaining_usd,
            ..
        },
        PriceVerdict::Priced {
            value: full_usd, ..
        },
    ) = (remaining, full)
    else {
        return skipped_window(win_ref, Some(win), "plan has no price to divide");
    };

    let hours_left = (resets_at - now_ms) as f64 / MS_PER_HOUR;
    if !hours_left.is_finite() || hours_left <= 0.0 {
        return skipped_window(
            win_ref,
            Some(win),
            "no trusted reset time on this billing window",
        );
    }
    let full_hours = ((win_ref.days as f64) * 24.0).max(f64::EPSILON);
    let observed = !inferred_ids.iter().any(|id| id == &win.id);
    PrepaidWindowEvidence {
        win_ref,
        window: Some(win),
        remaining_usd,
        hours_left,
        pressure: remaining_usd / hours_left,
        steady: full_usd / full_hours,
        observed,
        skipped: String::new(),
    }
}

/// Compute raw prepaid evidence for one `(worker, model)` candidate.
pub fn prepaid_evidence(input: &PrepaidEvidenceInput<'_>) -> PrepaidRawRecord {
    if input.pay_now_blocking {
        return PrepaidRawRecord {
            kind: PrepaidKind::PayNow,
            basis: "dispatching past a blocking window on usage credits — real money, spent now"
                .to_string(),
            plan: None,
            windows: Vec::new(),
            raw_pressure: 0.0,
            steady_pressure: 0.0,
            stale_evidence: false,
        };
    }

    let Some(cm) = input.cost_model else {
        return none_record("billing is unknown, so this scores 0");
    };
    if !cm.has_plans() {
        return none_record("billing is unknown (no plans declared), so this scores 0");
    }
    if cm.plans_priced() == Some(false) {
        return none_record("no prepaid allowance (local / free plan)");
    }

    let window_ids: Vec<&str> = input.trusted_windows.iter().map(|w| w.id.as_str()).collect();
    let plan: Option<PlanRef> = if let Some((label, monthly_usd)) = input.pricing_override {
        Some(PlanRef {
            id: "custom".to_string(),
            label: label.to_string(),
            monthly_usd,
            priced: true,
            source: PlanSource::Override,
        })
    } else {
        cm.resolve_plan(input.subscription_type, &window_ids)
    };

    if let Some(ref p) = plan {
        if !p.priced || p.monthly_usd == 0.0 {
            return none_record("no prepaid allowance (local / free plan)");
        }
    }
    if !cm.has_billing_window() {
        return PrepaidRawRecord {
            kind: PrepaidKind::PayNow,
            basis: "money paid now (priced, no subscription window)".to_string(),
            plan,
            windows: Vec::new(),
            raw_pressure: 0.0,
            steady_pressure: 0.0,
            stale_evidence: false,
        };
    }
    let Some(plan) = plan else {
        return none_record("billing is unknown (no plan resolves), so this scores 0");
    };

    let billing = cm.billing_windows_for(&window_ids, input.pool);
    let basis_head = format!("{} ({})", plan.label, format!("{:?}", plan.source).to_ascii_lowercase());
    let windows: Vec<PrepaidWindowEvidence> = billing
        .into_iter()
        .map(|win_ref| {
            price_window(
                cm,
                &plan,
                win_ref,
                input.trusted_windows,
                input.inferred_ids,
                input.now_ms,
            )
        })
        .collect();
    let raw_pressure: f64 = windows.iter().map(|w| w.pressure).sum();
    let steady_pressure: f64 = windows.iter().map(|w| w.steady).sum();

    PrepaidRawRecord {
        kind: PrepaidKind::Subscription,
        basis: basis_head,
        plan: Some(plan),
        windows,
        raw_pressure,
        steady_pressure,
        stale_evidence: input.stale_evidence,
    }
}

/// Shared denominator across the entire candidate field. Pay-now candidates do not enter it.
pub fn prepaid_denominator(records: &[PrepaidRawRecord]) -> f64 {
    records
        .iter()
        .filter(|r| r.kind == PrepaidKind::Subscription)
        .fold(0.0_f64, |d, r| d.max(r.raw_pressure).max(r.steady_pressure))
}

fn usd(n: f64) -> String {
    format!("${n:.3}")
}

fn finalize_prepaid(r: &PrepaidRawRecord, denominator: f64) -> PrepaidTermInput {
    match r.kind {
        PrepaidKind::PayNow => {
            return PrepaidTermInput {
                value: -1.0,
                basis: r.basis.clone(),
                behind_schedule_window_ids: Vec::new(),
                skip_note: String::new(),
            };
        }
        PrepaidKind::None => {
            return PrepaidTermInput {
                value: 0.0,
                basis: r.basis.clone(),
                behind_schedule_window_ids: Vec::new(),
                skip_note: String::new(),
            };
        }
        PrepaidKind::Subscription => {}
    }

    let counted: Vec<&PrepaidWindowEvidence> =
        r.windows.iter().filter(|w| w.skipped.is_empty()).collect();
    let skipped: Vec<&PrepaidWindowEvidence> =
        r.windows.iter().filter(|w| !w.skipped.is_empty()).collect();
    let behind: Vec<&&PrepaidWindowEvidence> =
        counted.iter().filter(|w| w.pressure > w.steady).collect();

    let behind_schedule_window_ids: Vec<String> = behind
        .iter()
        .map(|w| {
            w.window
                .as_ref()
                .map(|win| win.id.clone())
                .unwrap_or_else(|| w.win_ref.id.clone())
        })
        .collect();
    let skip_note = if behind.is_empty() {
        String::new()
    } else {
        let joined: Vec<String> = behind
            .iter()
            .map(|w| {
                let label = w
                    .window
                    .as_ref()
                    .filter(|win| !win.label.is_empty())
                    .map(|win| win.label.as_str())
                    .unwrap_or(&w.win_ref.id);
                format!("{label} at {}/h against {}/h steady", usd(w.pressure), usd(w.steady))
            })
            .collect();
        format!("behind its spend schedule: {}", joined.join("; "))
    };

    let mut parts: Vec<String> = counted
        .iter()
        .map(|w| {
            let label = w
                .window
                .as_ref()
                .filter(|win| !win.label.is_empty())
                .map(|win| win.label.as_str())
                .unwrap_or(&w.win_ref.id);
            let pct = w
                .window
                .as_ref()
                .map(|win| win.percent.round() as i64)
                .unwrap_or(0);
            let obs = if w.observed {
                "observed"
            } else {
                "inferred, reset projected"
            };
            format!(
                "{label} {pct}% used — {} left, {:.1}h to reset ({}/h, {obs})",
                usd(w.remaining_usd),
                w.hours_left,
                usd(w.pressure)
            )
        })
        .collect();
    for w in skipped {
        let label = w
            .window
            .as_ref()
            .filter(|win| !win.label.is_empty())
            .map(|win| win.label.as_str())
            .unwrap_or(&w.win_ref.id);
        parts.push(format!("{label} skipped: {}", w.skipped));
    }

    if counted.is_empty() {
        let missing = if r.stale_evidence {
            "its probe reading is stale"
        } else {
            "no trusted billing-window reading to price"
        };
        let detail = if parts.is_empty() {
            String::new()
        } else {
            format!(": {}", parts.join("; "))
        };
        return PrepaidTermInput {
            value: 0.0,
            basis: format!("{} but {missing}{detail} — unknown scores 0, never a guess", r.basis),
            behind_schedule_window_ids,
            skip_note,
        };
    }

    if !denominator.is_finite() || denominator <= 0.0 {
        return PrepaidTermInput {
            value: 0.0,
            basis: format!(
                "{}: {}; no measurable expiry pressure in this field",
                r.basis,
                parts.join("; ")
            ),
            behind_schedule_window_ids,
            skip_note,
        };
    }

    let value = (r.raw_pressure / denominator).clamp(0.0, 1.0);
    PrepaidTermInput {
        value,
        basis: format!(
            "{}: {}; field denominator {}/h; prepaid {value:.2}",
            r.basis,
            parts.join("; "),
            usd(denominator)
        ),
        behind_schedule_window_ids,
        skip_note,
    }
}

/// Finalize every candidate's `prepaid` term against the shared field denominator.
pub fn normalize_prepaid_field(records: &[PrepaidRawRecord]) -> Vec<PrepaidTermInput> {
    let denominator = prepaid_denominator(records);
    records
        .iter()
        .map(|r| finalize_prepaid(r, denominator))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use warmstart_cost::CostModelCatalog;

    fn load_catalog() -> CostModelCatalog {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels");
        CostModelCatalog::load_from_dir(dir).expect("load costmodels")
    }

    #[test]
    fn pay_now_and_unknown_billing_classify_honestly() {
        let pay_now = prepaid_evidence(&PrepaidEvidenceInput {
            cost_model: None,
            subscription_type: None,
            pricing_override: None,
            pool: None,
            trusted_windows: &[],
            inferred_ids: &[],
            stale_evidence: false,
            pay_now_blocking: true,
            now_ms: 1_000_000,
        });
        assert_eq!(pay_now.kind, PrepaidKind::PayNow);

        let unknown = prepaid_evidence(&PrepaidEvidenceInput {
            cost_model: None,
            subscription_type: None,
            pricing_override: None,
            pool: None,
            trusted_windows: &[],
            inferred_ids: &[],
            stale_evidence: false,
            pay_now_blocking: false,
            now_ms: 1_000_000,
        });
        assert_eq!(unknown.kind, PrepaidKind::None);

        let finalized = normalize_prepaid_field(&[pay_now, unknown]);
        assert_eq!(finalized[0].value, -1.0);
        assert_eq!(finalized[1].value, 0.0);
        assert!(finalized[1].basis.contains("unknown"));
    }

    #[test]
    fn subscription_pressure_normalizes_and_flags_behind_schedule_windows() {
        let catalog = load_catalog();
        let cm = catalog
            .get("anthropic.subscription.2026-08")
            .expect("claude cost model");
        let now = 1_798_225_200_000;
        let urgent_wins = vec![QuotaWindow {
            id: "weekly".to_string(),
            label: "7d".to_string(),
            percent: 20.0,
            resets_at: Some(now + 4 * 3_600_000),
            group: None,
            duration_ms: Some(7 * 24 * 3_600_000),
        }];
        let calm_wins = vec![QuotaWindow {
            id: "weekly".to_string(),
            label: "7d".to_string(),
            percent: 50.0,
            resets_at: Some(now + 6 * 24 * 3_600_000),
            group: None,
            duration_ms: Some(7 * 24 * 3_600_000),
        }];
        let r_urgent = prepaid_evidence(&PrepaidEvidenceInput {
            cost_model: Some(cm),
            subscription_type: Some("max_20x"),
            pricing_override: None,
            pool: None,
            trusted_windows: &urgent_wins,
            inferred_ids: &[],
            stale_evidence: false,
            pay_now_blocking: false,
            now_ms: now,
        });
        let r_calm = prepaid_evidence(&PrepaidEvidenceInput {
            cost_model: Some(cm),
            subscription_type: Some("max_20x"),
            pricing_override: None,
            pool: None,
            trusted_windows: &calm_wins,
            inferred_ids: &[],
            stale_evidence: false,
            pay_now_blocking: false,
            now_ms: now,
        });
        assert_eq!(r_urgent.kind, PrepaidKind::Subscription);
        assert!(r_urgent.raw_pressure > r_calm.raw_pressure);

        let terms = normalize_prepaid_field(&[r_urgent, r_calm]);
        assert!((terms[0].value - 1.0).abs() < 1e-9);
        assert!(terms[1].value > 0.0 && terms[1].value < terms[0].value);
        assert!(terms[0]
            .behind_schedule_window_ids
            .iter()
            .any(|id| id == "weekly"));
        assert!(terms[0].skip_note.contains("behind its spend schedule"));
    }

    #[test]
    fn stale_subscription_evidence_scores_zero_honestly() {
        let catalog = load_catalog();
        let cm = catalog
            .get("anthropic.subscription.2026-08")
            .expect("claude cost model");
        let rec = prepaid_evidence(&PrepaidEvidenceInput {
            cost_model: Some(cm),
            subscription_type: Some("max_20x"),
            pricing_override: None,
            pool: None,
            trusted_windows: &[],
            inferred_ids: &[],
            stale_evidence: true,
            pay_now_blocking: false,
            now_ms: 1_798_225_200_000,
        });
        let out = normalize_prepaid_field(&[rec]);
        assert_eq!(out[0].value, 0.0);
        assert!(out[0].basis.contains("stale"));
    }
}
