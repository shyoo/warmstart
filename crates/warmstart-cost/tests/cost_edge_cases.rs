//! Phase 4 — `warmstart-cost` edge-case suite covering catalog plans, billing window dedup,
//! unpriced honesty, falling spend purse top-up resets, and quota freshness/refusal selection.

use std::path::Path;
use warmstart_cost::catalog::{CostModelCatalog, PriceVerdict, RunUsage};
use warmstart_cost::pricing::summarize_falling_spend_series;
use warmstart_cost::quota::{
    pool_verdict, select_active_refusal, stamp_quota_freshness, window_expired, window_high_water,
    LiveRateLimit,
};
use warmstart_protocol::{QuotaSnapshot, QuotaSource, QuotaWindow};

fn load_catalog() -> CostModelCatalog {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels");
    CostModelCatalog::load_from_dir(dir).expect("load bundled costmodels")
}

#[test]
fn catalog_prices_known_models_and_returns_unpriced_for_unknown() {
    let catalog = load_catalog();
    let claude = catalog
        .get("anthropic.subscription.2026-08")
        .expect("claude model");
    let usage = RunUsage {
        input_tokens: 100_000,
        output_tokens: 10_000,
        cache_read_tokens: 50_000,
        cache_write_tokens: 0,
    };
    match claude.list_price_usd("claude-opus-5-5", usage) {
        PriceVerdict::Priced { value, basis } => {
            assert!(value > 0.0);
            assert!(!basis.is_empty());
        }
        other => panic!("expected Priced, got {other:?}"),
    }
    match claude.list_price_usd("nonexistent-model-xyz", usage) {
        PriceVerdict::Unpriced { basis, .. } => assert!(!basis.is_empty()),
        other => panic!("unknown model must be Unpriced, never $0: {other:?}"),
    }
}

#[test]
fn catalog_billing_windows_and_plan_resolution_dedup_properly() {
    let catalog = load_catalog();
    let claude = catalog
        .get("anthropic.subscription.2026-08")
        .expect("claude model");
    assert!(claude.has_plans());
    assert!(claude.has_billing_window());
    let plan = claude
        .resolve_plan(Some("max_20x"), &["5h", "weekly"])
        .expect("resolved plan");
    assert!(plan.monthly_usd > 0.0);
    let billing = claude.billing_windows_for(&["5h", "weekly", "weekly"], None);
    assert_eq!(billing.len(), 1, "duplicate window ids must dedup: {billing:?}");
}

#[test]
fn falling_spend_series_detects_top_up_reset_without_negative_spend() {
    use warmstart_cost::pricing::Reading;
    let readings = vec![
        Reading { at: 1000, value: 100.0, stale: false },
        Reading { at: 2000, value: 75.0, stale: false },
        // Top-up reset: balance rises from 75 -> 200.
        Reading { at: 3000, value: 200.0, stale: false },
        Reading { at: 4000, value: 180.0, stale: false },
    ];
    let summary = summarize_falling_spend_series(&readings);
    assert!(
        (summary.total_spent - 45.0).abs() < 1e-6,
        "expected 25 + 20 spent, got {summary:?}"
    );
    assert_eq!(summary.top_ups.len(), 1);
    assert!((summary.top_ups[0].added - 125.0).abs() < 1e-6);
}

#[test]
fn quota_verdict_distinguishes_expired_exhausted_caution_and_refusal() {
    let now = 1_798_225_200_000;
    let expired_win = QuotaWindow {
        id: "5h".into(),
        label: "5h".into(),
        percent: 100.0,
        resets_at: Some(now - 1_000),
        group: None,
        duration_ms: Some(5 * 3_600_000),
    };
    assert!(window_expired(&expired_win, now));
    let v_exp = pool_verdict(&[expired_win], now);
    assert!(v_exp.turned_over);
    assert!(v_exp.blocking.is_none());

    let full_win = QuotaWindow {
        id: "5h".into(),
        label: "5h".into(),
        percent: 100.0,
        resets_at: Some(now + 3_600_000),
        group: None,
        duration_ms: Some(5 * 3_600_000),
    };
    assert!(window_high_water(Some(&full_win)) > 50.0);
    let v_full = pool_verdict(&[full_win], now);
    assert!(v_full.blocking.is_some_and(|b| b.exhausted));

    // Caution is NOT a refusal!
    let caution = LiveRateLimit {
        window_id: "five_hour".into(),
        status: "allowed_warning".into(),
        resets_at: Some(now + 3_600_000),
        sampled_at: now - 1_000,
    };
    assert!(select_active_refusal(&[caution], now, None).is_none());

    let refusal = LiveRateLimit {
        window_id: "five_hour".into(),
        status: "rejected".into(),
        resets_at: Some(now + 3_600_000),
        sampled_at: now - 1_000,
    };
    assert!(select_active_refusal(&[refusal], now, None).is_some());

    let fresh = stamp_quota_freshness(
        QuotaSnapshot {
            worker_id: "w1".into(),
            windows: vec![],
            sampled_at: now - 10_000,
            source: QuotaSource::Cli,
            error: None,
            vendor_silent: None,
        },
        false,
        now,
    );
    assert_eq!(fresh.age_ms, 10_000);
}
