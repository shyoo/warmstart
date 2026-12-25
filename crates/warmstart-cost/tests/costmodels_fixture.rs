use std::path::Path;

use warmstart_cost::{
    attribute, classify_rate_limit, combine_run_price, diff_run_quota, pool_rate_limit_window,
    pool_verdict, quota_freshness, select_active_refusal, select_session_rate_limit,
    session_window_for, stamp_quota_freshness, summarize_falling_spend_series, window_expired,
    AttributeOptions, AttributionReason, AttributionRun, CostModelCatalog, CostModelFile,
    CostModelSource, LiveRateLimit, OverageLayer, PlanOverride, PlanSource, PriceReason,
    PriceVerdict, QuotaDiffVerdict, RateLimitKind, RateLimitWindowScope, Reading, RunQuotaSnapshot,
    RunQuotaWindow, RunUsage, SeriesDirection, SpendMeterDirection, SpendMeterSpec, SpendMeterUnit,
    SubscriptionLayer, UnpricedReason, DAYS_PER_MONTH, QUOTA_STALE_AFTER_MS,
    RATE_STATUS_FRESH_MS,
};
use warmstart_protocol::{QuotaSnapshot, QuotaSource, QuotaWindow};

fn load_repo_catalog() -> CostModelCatalog {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels");
    CostModelCatalog::load_from_dir(&dir).expect("load real costmodels directory")
}

#[test]
fn loads_all_five_repo_cost_models() {
    let catalog = load_repo_catalog();
    assert_eq!(catalog.len(), 5, "expected all 5 costmodels/*.json files");

    for id in [
        "anthropic.subscription.2026-08",
        "google.antigravity.2026-08",
        "openai.codex.2026-08",
        "local.llm.2026-09",
        "meta.muse.2026-09",
    ] {
        let cm = catalog.get(id).unwrap_or_else(|| panic!("missing {id}"));
        assert_eq!(cm.source(), CostModelSource::Bundled);
        assert!(cm.path().is_some());
    }
}

#[test]
fn anthropic_pricing_cache_plans_and_unpriced_models() {
    let catalog = load_repo_catalog();
    let cm = catalog.get("anthropic.subscription.2026-08").unwrap();

    assert!(cm.can_price_cache());
    assert!(cm.can_compact());
    assert!(cm.can_price_money());
    assert_eq!(cm.cache_ttl_ms(), Some(3_600_000));
    assert_eq!(cm.cache_expiry_for(1_000), Some(3_601_000));
    assert_eq!(cm.min_cacheable_tokens(Some("claude-opus-5-5")), 512);
    assert_eq!(cm.min_cacheable_tokens(Some("claude-haiku-4-5")), 4096);

    // Keepalive, compact, and cold start for C = 300k match docs/cost-model.md §3.
    let keepalive = cm.cost_of_keepalive(300_000);
    assert!((keepalive.value().copied().unwrap() - 30_000.0).abs() < 1e-6);
    assert!(keepalive.basis().contains("0.1"));

    let compact = cm.cost_of_compact(300_000);
    assert!((compact.value().copied().unwrap() - (30_000.0 + 5.0 * 5_631.0)).abs() < 1e-6);

    let cold = cm.cost_of_cold_start(300_000);
    assert!((cold.value().copied().unwrap() - 600_000.0).abs() < 1e-6);

    // Run token pricing is exact (not assumed) on Anthropic.
    let usage = RunUsage {
        input_tokens: 1_000,
        output_tokens: 2_000,
        cache_read_tokens: 100_000,
        cache_write_tokens: 10_000,
    };
    let tok_cost = cm.price_run_tokens(usage);
    assert!(!tok_cost.assumed);
    assert_eq!(tok_cost.tokens, 1_000 + 10_000 + 10_000 + 20_000);
    assert!(tok_cost.basis.contains("0.1·cache_read"));

    // List price: priced model vs null-rate model vs absent model vs absent adapter.
    let opus_list = cm.list_price_usd("claude-opus-5-5", usage);
    assert!(opus_list.is_priced());
    let expected_opus =
        (1_000.0 * 4.0 + 2_000.0 * 20.0 + 100_000.0 * 4.0 * 0.1 + 10_000.0 * 4.0 * 2.0) / 1_000_000.0;
    assert!((opus_list.value().copied().unwrap() - expected_opus).abs() < 1e-9);

    let sonnet5_list = cm.list_price_usd("claude-sonnet-5", usage);
    assert!(matches!(
        sonnet5_list,
        PriceVerdict::Unpriced {
            reason: UnpricedReason::UnknownModel,
            ..
        }
    ));
    assert!(sonnet5_list.basis().contains("unpublished token rates"));

    assert!(matches!(
        catalog.lookup_model("anthropic.subscription.2026-08", "nonexistent-model"),
        PriceVerdict::Unpriced {
            reason: UnpricedReason::UnknownModel,
            ..
        }
    ));
    assert!(matches!(
        catalog.lookup_model("nonexistent.adapter", "claude-opus-5-5"),
        PriceVerdict::Unpriced {
            reason: UnpricedReason::UnknownAdapter,
            ..
        }
    ));

    // Subscription window formula: $20/mo * (7 / 30.4375) * 0.05 = $0.229979...
    let pro_5pct = cm.price_of_window_percent("pro", 5.0, None);
    let expected_usd = 20.0 * (7.0 / DAYS_PER_MONTH) * 0.05;
    assert!((pro_5pct.value().copied().unwrap() - expected_usd).abs() < 1e-9);
    assert!(pro_5pct.basis().contains("Claude Pro"));
    assert!(pro_5pct.basis().contains("5.00% of weekly_all"));

    // Free plan is explicitly Unpriced, never $0.00.
    let free_5pct = cm.price_of_window_percent("free", 5.0, None);
    assert!(matches!(
        free_5pct,
        PriceVerdict::Unpriced {
            reason: UnpricedReason::UnpricedPlan,
            ..
        }
    ));
    assert!(free_5pct.basis().contains("not $0.00"));

    // Experimental override records itself in the basis.
    let windows = cm.billing_windows_for(&["session", "weekly_all"], None);
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].id, "weekly_all");
    let override_plan = PlanOverride {
        label: "Team Pilot".to_string(),
        monthly_usd: 50.0,
    };
    let overridden = cm.price_of_window_usage("pro", &[(windows[0].clone(), 10.0)], Some(&override_plan));
    assert!(overridden.is_priced());
    assert!(overridden.basis().contains("experimental override"));
    assert!(
        (overridden.value().copied().unwrap() - 50.0 * (7.0 / DAYS_PER_MONTH) * 0.10).abs() < 1e-9
    );
}

#[test]
fn antigravity_pooled_shares_and_unpriced_cache() {
    let catalog = load_repo_catalog();
    let cm = catalog.get("google.antigravity.2026-08").unwrap();

    assert!(!cm.can_price_cache());
    assert!(cm.can_compact());
    assert!(cm.can_price_money());
    assert_eq!(cm.cache_ttl_ms(), None);

    assert!(matches!(
        cm.cost_of_keepalive(200_000),
        PriceVerdict::Unpriced {
            reason: UnpricedReason::UnpricedCache,
            ..
        }
    ));
    assert!(matches!(
        cm.cost_of_compact(200_000),
        PriceVerdict::Unpriced {
            reason: UnpricedReason::UnpricedCache,
            ..
        }
    ));

    // Token cost explicitly marks assumed multipliers.
    let tok = cm.price_run_tokens(RunUsage {
        input_tokens: 1_000,
        output_tokens: 500,
        cache_read_tokens: 10_000,
        cache_write_tokens: 0,
    });
    assert!(tok.assumed);
    assert!(tok.basis.contains("assumed"));

    // Pooled 90:10 billing windows deduplicate `claude` and `gpt` on the shared window.
    let ids = ["5h:gemini", "weekly:gemini", "5h:claude-and-gpt", "weekly:claude-and-gpt"];
    let all_pools = cm.billing_windows_for(&ids, None);
    assert_eq!(all_pools.len(), 2);
    let gemini = all_pools.iter().find(|w| w.id == "weekly:gemini").unwrap();
    let claude_gpt = all_pools
        .iter()
        .find(|w| w.id == "weekly:claude-and-gpt")
        .unwrap();
    assert!((gemini.share - 0.9).abs() < 1e-9);
    assert!((claude_gpt.share - 0.1).abs() < 1e-9);

    // Filling both pools 100% equals exactly one week of the $20 subscription.
    let full_week = cm.price_of_window_usage(
        "pro",
        &[(gemini.clone(), 100.0), (claude_gpt.clone(), 100.0)],
        None,
    );
    let expected = 20.0 * (7.0 / DAYS_PER_MONTH);
    assert!((full_week.value().copied().unwrap() - expected).abs() < 1e-9);
}

#[test]
fn codex_local_and_muse_models_match_repo_specs() {
    let catalog = load_repo_catalog();

    // Codex: 30m TTL, no headless compaction, window_shape beats identity string.
    let codex = catalog.get("openai.codex.2026-08").unwrap();
    assert!(codex.can_price_cache());
    assert!(!codex.can_compact());
    assert_eq!(codex.cache_ttl_ms(), Some(1_800_000));
    assert!(matches!(
        codex.cost_of_compact(100_000),
        PriceVerdict::Unpriced {
            reason: UnpricedReason::CompactionUnavailable,
            ..
        }
    ));
    assert!(codex.model_spec("gpt-6.3-astra").is_some());
    assert!(codex.model_spec("gpt-6.2-astra").is_some());
    assert!(codex.model_spec("gpt-6.2-sol").is_some());
    assert!(codex.accepts_discovered());

    let shape_free = codex.resolve_plan(Some("plus"), &["30d"]).unwrap();
    assert_eq!(shape_free.id, "free");
    assert_eq!(shape_free.source, PlanSource::WindowShape);
    assert!(!shape_free.priced);

    let shape_paid = codex.resolve_plan(Some("free"), &["5h", "7d"]).unwrap();
    assert_eq!(shape_paid.id, "plus");
    assert_eq!(shape_paid.source, PlanSource::WindowShape);
    assert!(shape_paid.priced);

    // Local LLM: dynamic_models prefix accepts served ids and rejects bare prefix; priced: false.
    let local = catalog.get("local.llm.2026-09").unwrap();
    assert!(!local.can_price_money());
    assert!(local.model_spec("local-llm:qwen3.8-27b.gguf").is_some());
    assert!(local.model_spec("local-llm:").is_none());
    assert!(local.model_spec("qwen3.8-27b.gguf").is_none());
    assert!(matches!(
        local.price_of_window_percent("self_hosted", 50.0, None),
        PriceVerdict::Unpriced {
            reason: UnpricedReason::UnpricedPlan,
            ..
        }
    ));

    // Muse: unpriced cache, priced subscription plans.
    let muse = catalog.get("meta.muse.2026-09").unwrap();
    assert!(!muse.can_price_cache());
    assert!(muse.can_price_money());
    let everyday = muse.price_of_window_percent("everyday", 10.0, None);
    assert!((everyday.value().copied().unwrap() - 5.0 * (7.0 / DAYS_PER_MONTH) * 0.10).abs() < 1e-9);
}

#[test]
fn resolves_versioned_cost_models_by_effective_date() {
    let mut catalog = load_repo_catalog();
    let base_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../costmodels/anthropic.subscription.2026-08.json");
    let raw = std::fs::read_to_string(&base_path).unwrap();
    let mut newer: CostModelFile = serde_json::from_str(&raw).unwrap();
    newer.id = "anthropic.subscription.2026-12".to_string();
    newer.effective_from = "2026-12-01".to_string();
    catalog.insert(warmstart_cost::CostModel::new(
        newer,
        CostModelSource::User,
        None,
    ));

    let aug = catalog
        .resolve_for_effective_date("anthropic", Some("subscription"), "2026-09-15")
        .unwrap();
    assert_eq!(aug.id(), "anthropic.subscription.2026-08");

    let dec = catalog
        .resolve_for_effective_date("anthropic", Some("subscription"), "2026-12-25")
        .unwrap();
    assert_eq!(dec.id(), "anthropic.subscription.2026-12");
}

#[test]
fn spend_meters_and_layered_run_price_exclude_list_usd() {
    let catalog = load_repo_catalog();
    let cm = catalog.get("anthropic.subscription.2026-08").unwrap();

    let usd_meter = SpendMeterSpec {
        id: "extra".to_string(),
        label: "Claude extra usage".to_string(),
        unit: SpendMeterUnit::Usd,
        direction: SpendMeterDirection::SpendRises,
        usd_per_unit: None,
    };
    let metered = cm.price_of_meter_usage(&usd_meter, 1.25);
    assert_eq!(metered.value().copied(), Some(1.25));
    assert!(metered.basis().contains("billed directly"));

    let credits_unpriced = SpendMeterSpec {
        id: "credits".to_string(),
        label: "Vendor credits".to_string(),
        unit: SpendMeterUnit::Credits,
        direction: SpendMeterDirection::BalanceFalls,
        usd_per_unit: None,
    };
    assert!(matches!(
        cm.price_of_meter_usage(&credits_unpriced, 12.0),
        PriceVerdict::Unpriced {
            reason: UnpricedReason::MissingConversionRate,
            ..
        }
    ));

    let combined = combine_run_price(
        SubscriptionLayer {
            usd: Some(0.50),
            percent: Some(2.0),
            estimated: false,
            unmeasured_ms: 0,
            reason: PriceReason::Measured,
            basis: "Claude Pro share".to_string(),
            plan_id: Some("pro".to_string()),
            plan_label: Some("Claude Pro".to_string()),
            plan_source: Some(PlanSource::Identity),
            window_id: Some("weekly_all".to_string()),
            parallel_run_ids: Vec::new(),
        },
        OverageLayer {
            usd: Some(1.25),
            estimated: false,
            basis: metered.basis().to_string(),
            parallel_run_ids: Vec::new(),
            meters_count: 1,
        },
        Some(9.99),
        Some(true),
    );
    assert!((combined.usd.unwrap() - 1.75).abs() < 1e-9);
    assert_eq!(combined.list_usd, Some(9.99));
    assert!(combined.basis.contains("not part of this total: $9.9900"));

    // Missing overage layer yields a lower bound rather than pretending the sum is complete.
    let lower_bound = combine_run_price(
        SubscriptionLayer {
            usd: Some(0.50),
            percent: Some(2.0),
            estimated: false,
            unmeasured_ms: 0,
            reason: PriceReason::Measured,
            basis: "Claude Pro share".to_string(),
            plan_id: Some("pro".to_string()),
            plan_label: Some("Claude Pro".to_string()),
            plan_source: Some(PlanSource::Identity),
            window_id: Some("weekly_all".to_string()),
            parallel_run_ids: Vec::new(),
        },
        OverageLayer {
            usd: None,
            estimated: false,
            basis: "Vendor credits is unpriceable".to_string(),
            parallel_run_ids: Vec::new(),
            meters_count: 1,
        },
        None,
        None,
    );
    assert_eq!(lower_bound.usd, Some(0.50));
    assert!(lower_bound.basis.contains("Lower bound:"));
}

#[test]
fn quota_diff_requires_pair_and_pairs_by_group_and_kind() {
    let before = RunQuotaSnapshot {
        sampled_at: 1_000,
        stale: false,
        windows: vec![
            RunQuotaWindow {
                id: "5h".to_string(),
                label: "Gemini 5h".to_string(),
                percent: 20.0,
                group: Some("gemini".to_string()),
            },
            RunQuotaWindow {
                id: "5h:claude-and-gpt".to_string(),
                label: "Claude/GPT 5h".to_string(),
                percent: 10.0,
                group: Some("claude-and-gpt".to_string()),
            },
        ],
    };

    // Single reading yields None.
    assert!(matches!(
        diff_run_quota(Some(&before), None),
        QuotaDiffVerdict::None { .. }
    ));
    assert!(matches!(
        diff_run_quota(None, Some(&before)),
        QuotaDiffVerdict::None { .. }
    ));

    // Aliased `5h` swaps from Gemini to Claude/GPT between readings; pairing by (group, kind) stays accurate.
    let after = RunQuotaSnapshot {
        sampled_at: 61_000,
        stale: false,
        windows: vec![
            RunQuotaWindow {
                id: "5h:gemini".to_string(),
                label: "Gemini 5h".to_string(),
                percent: 25.0,
                group: Some("gemini".to_string()),
            },
            RunQuotaWindow {
                id: "5h".to_string(),
                label: "Claude/GPT 5h".to_string(),
                percent: 60.0,
                group: Some("claude-and-gpt".to_string()),
            },
        ],
    };

    match diff_run_quota(Some(&before), Some(&after)) {
        QuotaDiffVerdict::Measured { deltas, stale, .. } => {
            assert!(!stale);
            let gem = deltas.iter().find(|d| d.group.as_deref() == Some("gemini")).unwrap();
            let cla = deltas
                .iter()
                .find(|d| d.group.as_deref() == Some("claude-and-gpt"))
                .unwrap();
            assert!((gem.delta_percent.unwrap() - 5.0).abs() < 1e-9);
            assert!((cla.delta_percent.unwrap() - 50.0).abs() < 1e-9);
        }
        other => panic!("expected Measured, got {other:?}"),
    }
}

#[test]
fn attribute_handles_rising_parallel_and_falling_purse_topup() {
    let t1 = 1_000_000;
    let t2 = t1 + 60_000;
    let t3 = t2 + 60_000;
    let t4 = t3 + 60_000;

    let runs = vec![
        AttributionRun {
            id: "task1".to_string(),
            started_at: t1,
            ended_at: Some(t3),
        },
        AttributionRun {
            id: "task2".to_string(),
            started_at: t2,
            ended_at: Some(t4),
        },
    ];

    // Rising worked example from docs/cost-model.md §13: 10% and 7%.
    let rising = [
        Reading { at: t1, value: 0.0, stale: false },
        Reading { at: t2, value: 5.0, stale: false },
        Reading { at: t3, value: 15.0, stale: false },
        Reading { at: t4, value: 17.0, stale: false },
    ];
    let res_r = attribute(&runs, &rising, t4, AttributeOptions::default());
    assert!((res_r["task1"].amount.unwrap() - 10.0).abs() < 1e-9);
    assert!((res_r["task2"].amount.unwrap() - 7.0).abs() < 1e-9);
    assert_eq!(res_r["task1"].reason, AttributionReason::SharedWindow);

    // Mirror-image falling purse: 100 -> 95 -> 85 -> 83 gives the exact same 10 and 7.
    let falling = [
        Reading { at: t1, value: 100.0, stale: false },
        Reading { at: t2, value: 95.0, stale: false },
        Reading { at: t3, value: 85.0, stale: false },
        Reading { at: t4, value: 83.0, stale: false },
    ];
    let res_f = attribute(
        &runs,
        &falling,
        t4,
        AttributeOptions {
            direction: SeriesDirection::Falls,
            reset_threshold: None,
        },
    );
    assert!((res_f["task1"].amount.unwrap() - 10.0).abs() < 1e-9);
    assert!((res_f["task2"].amount.unwrap() - 7.0).abs() < 1e-9);

    // Top-up mid-run poisons overlapping run as WindowReset.
    let topped_up = [
        Reading { at: t1, value: 10.0, stale: false },
        Reading { at: t2, value: 6.0, stale: false },
        Reading { at: t3, value: 50.0, stale: false }, // +44 top-up
        Reading { at: t4, value: 48.0, stale: false },
    ];
    let res_top = attribute(
        &runs,
        &topped_up,
        t4,
        AttributeOptions {
            direction: SeriesDirection::Falls,
            reset_threshold: None,
        },
    );
    assert_eq!(res_top["task1"].reason, AttributionReason::WindowReset);
    assert_eq!(res_top["task1"].amount, None);
    assert_eq!(res_top["task2"].reason, AttributionReason::WindowReset);

    // Purse drawdown summary tracks total spent across a top-up baseline reset.
    let summary = summarize_falling_spend_series(&topped_up);
    assert!((summary.total_spent - 6.0).abs() < 1e-9); // 4.0 + 2.0
    assert_eq!(summary.top_ups.len(), 1);
    assert!((summary.top_ups[0].added - 44.0).abs() < 1e-9);
    assert_eq!(summary.current_balance, Some(48.0));
    assert!(summary.basis.contains("top-up baseline reset"));
}

#[test]
fn quota_freshness_expiry_and_rate_limit_classification() {
    let now = 10_000_000;
    let fresh_snap = QuotaSnapshot {
        worker_id: "w1".to_string(),
        windows: vec![
            QuotaWindow {
                id: "5h:gemini".to_string(),
                label: "Gemini 5h".to_string(),
                percent: 40.0,
                resets_at: Some(now + 3_600_000),
                group: Some("gemini".to_string()),
                duration_ms: None,
            },
            QuotaWindow {
                id: "5h:claude-and-gpt".to_string(),
                label: "Claude/GPT 5h".to_string(),
                percent: 95.0,
                resets_at: Some(now - 1_000), // already expired
                group: Some("claude-and-gpt".to_string()),
                duration_ms: None,
            },
        ],
        sampled_at: now - 60_000,
        source: QuotaSource::Cli,
        error: None,
        vendor_silent: None,
    };

    let dated = stamp_quota_freshness(fresh_snap.clone(), false, now);
    assert!(!dated.stale);
    assert_eq!(dated.age_ms, 60_000);
    assert!(dated.basis.contains("fresh reading (cli, 60s old)"));

    // Prior stale flag is never cleared even when timestamp is fresh.
    assert!(quota_freshness(Some(&fresh_snap), true, now).stale);
    // Past QUOTA_STALE_AFTER_MS is stale.
    assert!(quota_freshness(Some(&fresh_snap), false, fresh_snap.sampled_at + QUOTA_STALE_AFTER_MS + 1).stale);

    assert!(window_expired(&fresh_snap.windows[1], now));
    assert!(!window_expired(&fresh_snap.windows[0], now));
    assert_eq!(
        session_window_for(&fresh_snap.windows, Some("gemini"))
            .unwrap()
            .id,
        "5h:gemini"
    );

    let verdict = pool_verdict(&fresh_snap.windows, now);
    assert!(verdict.turned_over);
    assert!(verdict.blocking.is_none()); // expired 95% window does not block

    // Rate-limit classification: caution vs refusal, named windows, pool-scoped refusal survival.
    let warn_7d = LiveRateLimit {
        status: "allowed_warning".to_string(),
        window_id: "seven_day".to_string(),
        resets_at: Some(now + 86_400_000),
        sampled_at: now - 5_000,
    };
    let reject_pool = LiveRateLimit {
        status: "rejected".to_string(),
        window_id: pool_rate_limit_window(Some("gemini")),
        resets_at: Some(now + 3_600_000),
        sampled_at: now - 30_000,
    };
    let reject_old = LiveRateLimit {
        status: "rejected".to_string(),
        window_id: "five_hour".to_string(),
        resets_at: Some(now + 3_600_000),
        sampled_at: now - RATE_STATUS_FRESH_MS - 1,
    };

    let c_warn = classify_rate_limit(&warn_7d, now);
    assert_eq!(c_warn.kind, RateLimitKind::Caution);
    assert_eq!(c_warn.scope, RateLimitWindowScope::Weekly);
    assert!(c_warn.basis.contains("caution (not a refusal)"));

    let c_ref = classify_rate_limit(&reject_pool, now);
    assert_eq!(c_ref.kind, RateLimitKind::Refusal);
    assert_eq!(c_ref.scope, RateLimitWindowScope::Pool("gemini".to_string()));
    assert!(c_ref.fresh);

    // Newer seven_day caution must NOT hide an active gemini refusal.
    let samples = [reject_old, reject_pool.clone(), warn_7d];
    let gem_refusal = select_active_refusal(&samples, now, Some("gemini")).unwrap();
    assert_eq!(gem_refusal.window_id, "pool:gemini");
    // Unrelated pool does not see the gemini-scoped refusal.
    assert!(select_active_refusal(&samples, now, Some("claude")).is_none());
    // Session selector ignores weekly cautions and pool refusals.
    let session = select_session_rate_limit(&samples, now).unwrap();
    assert_eq!(session.window_id, "five_hour");
    assert!(!session.fresh);
}
