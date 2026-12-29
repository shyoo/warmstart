//! End-to-end integration tests for `warmstart-scheduler`.

use std::collections::BTreeSet;
use warmstart_core::credits::CreditStatus;
use warmstart_core::modelroutes::read_routes;
use warmstart_core::routing::RoutingBasis;
use warmstart_cost::quota::{stamp_quota_freshness, DatedQuota, LiveRateLimit};
use warmstart_protocol::{ObjectivePreset, QuotaSnapshot, QuotaSource, QuotaWindow};
use warmstart_scheduler::{
    plan_tick, select_target, AccountEligibilityInput, AdapterEligibility, CandidateModelSlot,
    ComplexityBand, HeldSessionInfo, PrepaidTermInput, Priority, ReserveVerdict, SchedulerSettings,
    TaskCandidate, TickAction, UnattendedAuthority, WorkerCandidate, WorkerHealth,
    WorkerHealthState, WorkerIdentityCheck, WorkerRefusalKind, WorkerRole,
};

const NOW: i64 = 1_798_225_200_000;
const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;

fn base_task(id: &str, seq: i64, priority: Priority) -> TaskCandidate {
    TaskCandidate {
        id: id.into(),
        seq,
        project_id: Some("proj-1".into()),
        priority,
        deadline: None,
        created_at: NOW - 10_000 + seq,
        objective: None,
        project_objective: None,
        complexity_band: ComplexityBand::Medium,
        quota_override_until: None,
        is_landing: false,
        sticky_worker_id: None,
        pinned_worker_id: None,
        allowed_worker_ids: vec![],
        pinned_adapter_id: None,
        pinned_model: None,
        pinned_effort: None,
        models_by_worker: Default::default(),
        efforts_by_worker: Default::default(),
        model_tags: vec![],
        inherit_model: false,
        needs: vec![],
    }
}

fn model_slot(model: &str, pool: Option<&str>, fitness: Option<f64>, usd: Option<f64>) -> CandidateModelSlot {
    CandidateModelSlot {
        model: Some(model.into()),
        effort: None,
        pool: pool.map(str::to_string),
        offered: true,
        priceable: true,
        supported_efforts: Some(vec!["low".into(), "medium".into(), "high".into()]),
        estimated_usd: usd,
        estimated_priced_tokens: usd.map(|u| u * 1_000_000.0),
        blended_fitness: fitness.map(|f| (f, "measured".into())),
        pace_factor: None,
        pace_basis: "no measured runs yet".into(),
        prepaid: PrepaidTermInput::default(),
    }
}

fn dated_quota(worker_id: &str, windows: Vec<QuotaWindow>, age_ms: i64) -> DatedQuota {
    stamp_quota_freshness(
        QuotaSnapshot {
            worker_id: worker_id.into(),
            windows,
            sampled_at: NOW - age_ms,
            source: QuotaSource::Cli,
            error: None,
            vendor_silent: None,
        },
        false,
        NOW,
    )
}

fn base_worker(id: &str, label: &str, adapter_id: &str) -> WorkerCandidate {
    WorkerCandidate {
        account: AccountEligibilityInput {
            id: id.into(),
            label: label.into(),
            role: WorkerRole::Both,
            enabled: true,
            human_occupied: false,
            retired_at: None,
            identity: Some(WorkerIdentityCheck {
                logged_in: Some(true),
                subscription_expired: Some(false),
                setup_complete: Some(true),
            }),
            health: Some(WorkerHealth {
                state: WorkerHealthState::Ok,
                reason: String::new(),
            }),
            adapter: AdapterEligibility {
                label: format!("Adapter {adapter_id}"),
                installed: true,
                headless_sandboxed: true,
                selectable_effort: true,
                capabilities: BTreeSet::from(["mcp".to_string()]),
            },
            unattended_authority: UnattendedAuthority::FullUser,
        },
        adapter_id: adapter_id.into(),
        max_concurrent: 1,
        slots_in_use: 0,
        ever_worked: true,
        quota: None,
        last_known_quota: None,
        quota_pacing: warmstart_core::quotapace::QuotaPacingMode::Steady,
        rate_limits: vec![],
        fresh_rate_limit: None,
        reserve_verdict: ReserveVerdict::Unknown,
        credits: None,
        warm_session: None,
        resumable_session: None,
        warm_sessions_by_task: Default::default(),
        resumable_sessions_by_task: Default::default(),
        inherited_model: Some("m-std".into()),
        model_routes: vec![],
        models: vec![model_slot("m-std", None, Some(0.6), Some(0.05))],
    }
}

fn settings(model_routing_active: bool) -> SchedulerSettings {
    SchedulerSettings {
        default_objective: ObjectivePreset::Economy.weights(),
        spend_credits_past_limit: false,
        model_routing_active,
    }
}

#[test]
fn auto_never_scores_a_model_the_account_does_not_offer() {
    let mut worker = base_worker("w", "Worker", "ad");
    worker.models[0].offered = false;
    let choice = select_target(&base_task("t", 1, Priority::P2), &[worker], &settings(false), NOW);
    assert_eq!(choice.worker_id, None);
    assert!(choice.scored.is_empty());
}

#[test]
fn tagged_auto_filters_pairs_before_the_cap_and_keeps_the_matching_effort() {
    let mut worker = base_worker("w", "Worker", "ad");
    worker.models = (0..10)
        .map(|i| model_slot(&format!("other-{i}"), None, None, None))
        .collect();
    let mut model = model_slot("target", None, None, None);
    model.effort = Some("high".into());
    worker.models.push(model);
    worker.model_routes = read_routes(&serde_json::json!([
        {"model":"other-0", "effort":"low", "auto":false, "tags":["Med","ZDR"]},
        {"model":"other-1", "effort":"bad", "auto":true, "tags":["Med","ZDR"]},
        {"model":"target", "effort":"high", "auto":true, "tags":["High","ZDR"]},
        {"model":"target", "effort":"medium", "auto":true, "tags":["Med","ZDR"]}
    ]));
    let mut task = base_task("t", 1, Priority::P2);
    task.model_tags = vec!["tier:med".into(), "zdr".into()];
    task.pinned_effort = Some("high".into());
    let choice = select_target(&task, &[worker.clone()], &settings(false), NOW);
    assert_eq!(choice.scored.len(), 1);
    assert_eq!(choice.model.as_deref(), Some("target"));
    assert_eq!(choice.effort.as_deref(), Some("medium"));

    worker.models.last_mut().unwrap().offered = false;
    let held = select_target(&task, &[worker], &settings(false), NOW);
    assert!(held.worker_id.is_none());
    assert!(
        held.reason.contains("no routable model/effort pair"),
        "{}",
        held.reason
    );
    assert!(held.reason.to_lowercase().contains("med"));
}

#[test]
fn without_auto_rows_only_the_inherited_pair_can_supply_tags() {
    let mut worker = base_worker("w", "Worker", "ad");
    worker.models[0].effort = Some("low".into());
    worker.model_routes = read_routes(&serde_json::json!([
        {"model":"m-std", "auto":false, "effort":"high", "tags":["Med","Audio"]},
        {"model":"m-std", "auto":false, "effort":"low", "tags":["Med"]}
    ]));
    let mut task = base_task("t", 1, Priority::P2);
    task.model_tags = vec!["Med".into(), "Audio".into()];
    let workers = [worker];
    let held = select_target(&task, &workers, &settings(false), NOW);
    assert!(held.worker_id.is_none());
    assert!(held.reason.contains("Med + Audio"));
    task.model_tags.pop();
    let choice = select_target(&task, &workers, &settings(false), NOW);
    assert_eq!(choice.effort.as_deref(), Some("low"));
}

#[test]
fn auto_inherit_and_pin_use_distinct_pairs() {
    let mut worker = base_worker("w", "Worker", "ad");
    worker.models[0].effort = Some("low".into());
    worker.models.push(model_slot("other", None, None, None));
    worker.model_routes = read_routes(&serde_json::json!([
        {"model":"other", "auto":true, "effort":"high", "tags":["High"]}
    ]));
    let workers = [worker];
    let mut task = base_task("t", 1, Priority::P2);
    let pick = |task: &TaskCandidate| select_target(task, &workers, &settings(false), NOW);
    let auto = pick(&task);
    assert_eq!(auto.model.as_deref(), Some("other"));
    assert_eq!(auto.effort.as_deref(), Some("high"));
    task.inherit_model = true;
    let inherited = pick(&task);
    assert_eq!(inherited.model.as_deref(), Some("m-std"));
    assert_eq!(inherited.effort.as_deref(), Some("low"));
    task.pinned_model = Some("other".into());
    task.pinned_effort = Some("medium".into());
    let pinned = pick(&task);
    assert_eq!(pinned.model.as_deref(), Some("other"));
    assert_eq!(pinned.effort.as_deref(), Some("medium"));
}

#[test]
fn pace_aware_selection_routes_new_work_to_spare_bucket_over_hot_bucket() {
    let mut spare = base_worker("w-spare", "SpareAcct", "ad-a");
    spare.quota = Some(dated_quota(
        "w-spare",
        vec![QuotaWindow {
            id: "weekly".into(),
            label: "7d".into(),
            percent: 12.0,
            resets_at: Some(NOW + (3.5 * DAY as f64) as i64),
            group: None,
            duration_ms: Some(7 * DAY),
        }],
        60_000,
    ));

    let mut hot = base_worker("w-hot", "HotAcct", "ad-b");
    hot.quota = Some(dated_quota(
        "w-hot",
        vec![QuotaWindow {
            id: "weekly".into(),
            label: "7d".into(),
            percent: 82.0,
            resets_at: Some(NOW + (3.5 * DAY as f64) as i64),
            group: None,
            duration_ms: Some(7 * DAY),
        }],
        60_000,
    ));

    let task = base_task("t1", 1, Priority::P2);
    let choice = select_target(&task, &[hot, spare], &settings(false), NOW);
    assert_eq!(choice.worker_id.as_deref(), Some("w-spare"));
    let bd = choice.breakdown.unwrap();
    let recomputed: f64 = bd.terms.iter().map(|t| t.contribution).sum();
    assert!((bd.total - recomputed).abs() < 1e-12);
    let qp = bd.terms.iter().find(|t| t.name == "quotaPace").unwrap();
    assert!(qp.contribution > 0.0);
}

#[test]
fn fitness_never_excludes_a_candidate() {
    let mut low_fit = base_worker("w-low", "LowFit", "ad-a");
    low_fit.inherited_model = Some("m-small".into());
    low_fit.models = vec![model_slot("m-small", None, Some(0.10), Some(0.01))];

    let mut task = base_task("t-hard", 2, Priority::P1);
    task.complexity_band = ComplexityBand::High;
    let choice = select_target(&task, &[low_fit], &settings(true), NOW);
    // Low fitness scores 0.0 on the term, yet remains fully eligible and is dispatched.
    assert_eq!(choice.worker_id.as_deref(), Some("w-low"));
    let fit_term = choice
        .breakdown
        .unwrap()
        .terms
        .into_iter()
        .find(|t| t.name == "fitness")
        .unwrap();
    assert_eq!(fit_term.value, 0.0);
}

#[test]
fn stale_blocking_window_still_refuses_and_credits_lift_only_when_funded() {
    let mut w = base_worker("w1", "FullAcct", "ad-a");
    let full_window = QuotaWindow {
        id: "weekly".into(),
        label: "7d".into(),
        percent: 100.0,
        resets_at: Some(NOW + 2 * DAY),
        group: None,
        duration_ms: Some(7 * DAY),
    };
    // Stale reading (30m old) whose window has NOT reset must still refuse.
    w.quota = Some(dated_quota("w1", vec![full_window.clone()], 30 * 60_000));

    let mut task = base_task("t-full", 3, Priority::P1);
    // Even an override cannot buy a turn on a 100% exhausted window.
    task.quota_override_until = Some(NOW + HOUR);

    let refused = select_target(&task, &[w.clone()], &settings(false), NOW);
    assert!(refused.worker_id.is_none());
    assert!(refused.reason.contains("100%"));
    assert!(refused.reason.contains("read 30m ago"));
    assert!(refused.reason.contains("no override can buy a turn on"));
    assert_eq!(refused.hold_until, Some(NOW + 2 * DAY));
    assert_eq!(refused.refusals[0].kind, WorkerRefusalKind::Quota);

    // Turning on spend_credits_past_limit with an empty purse still refuses and explains why.
    let mut cred_settings = settings(false);
    cred_settings.spend_credits_past_limit = true;
    w.credits = Some(CreditStatus {
        enabled: true,
        user_disabled: None,
        disabled_reason: None,
        can_toggle: None,
        ever_enabled: Some(true),
        spend_limit_reached: None,
        monthly_limit: Some(100.0),
        used: Some(100.0),
        currency: Some("USD".into()),
        resets_at: None,
    });
    let empty_purse = select_target(&task, &[w.clone()], &cred_settings, NOW);
    assert!(empty_purse.worker_id.is_none());
    assert!(empty_purse.reason.contains("spent all 100 USD"));

    // Funded credits lift even a 100% exhausted blocking window.
    w.credits.as_mut().unwrap().used = Some(25.0);
    let lifted = select_target(&task, &[w], &cred_settings, NOW);
    assert_eq!(lifted.worker_id.as_deref(), Some("w1"));
}

#[test]
fn vendor_pool_refusal_blocks_until_newer_fresh_reading_clears_it() {
    let mut w = base_worker("w1", "PoolAcct", "ad-a");
    w.models = vec![
        model_slot("m-claude", Some("claude"), Some(0.8), Some(0.05)),
        model_slot("m-gemini", Some("gemini"), Some(0.8), Some(0.05)),
    ];
    w.model_routes = read_routes(&serde_json::json!([
        {"model":"m-claude","auto":true}, {"model":"m-gemini","auto":true}
    ]));
    w.rate_limits = vec![LiveRateLimit {
        status: "rejected".into(),
        window_id: "pool:claude".into(),
        resets_at: Some(NOW + 3 * HOUR),
        sampled_at: NOW - 5 * 60_000,
    }];

    let task = base_task("t-pool", 4, Priority::P2);
    // Claude pool is blocked by refusal; Gemini pool remains routable.
    let choice = select_target(&task, &[w.clone()], &settings(false), NOW);
    assert_eq!(choice.model.as_deref(), Some("m-gemini"));
    assert!(choice.refusals.iter().any(|r| r.why.contains("claude pool")));

    // A fresh below-gate reading strictly newer than the refusal clears it.
    w.quota = Some(dated_quota(
        "w1",
        vec![QuotaWindow {
            id: "5h:claude".into(),
            label: "Claude 5h".into(),
            percent: 15.0,
            resets_at: Some(NOW + 4 * HOUR),
            group: Some("claude".into()),
            duration_ms: Some(5 * HOUR),
        }],
        60_000,
    ));
    let cleared = select_target(&task, &[w], &settings(false), NOW);
    assert!(cleared.refusals.is_empty());
}

#[test]
fn plan_tick_respects_priority_landing_skip_capacity_and_warm_reuse() {
    let mut w = base_worker("w1", "SoloAcct", "ad-a");
    w.max_concurrent = 1;

    let mut t_landing = base_task("t-land", 1, Priority::P0);
    t_landing.is_landing = true;

    let t_low = base_task("t-low", 2, Priority::P3);
    let t_high = base_task("t-high", 3, Priority::P0);

    let plan = plan_tick(&[t_low, t_landing, t_high], &[w.clone()], &settings(false), NOW);
    // Landing task skipped; P0 dispatched; P3 held on capacity (no slot left).
    assert_eq!(plan.dispatched_count, 1);
    assert_eq!(plan.held_count, 1);
    assert!(matches!(&plan.actions[0], TickAction::Dispatch { task_seq: 3, .. }));
    assert!(matches!(&plan.actions[1], TickAction::Hold { task_seq: 2, standing: false, .. }));

    // Warm session reuse bypasses capacity count and wins on Reuse basis.
    w.slots_in_use = 1;
    w.warm_session = Some(HeldSessionInfo {
        project_id: Some("proj-1".into()),
        cache_expires_at: Some(NOW + 30 * 60_000),
        cache_ttl_ms: Some(60 * 60_000),
        context_tokens: 40_000,
        context_window: 200_000,
        live: true,
    });
    let mut w_cold = base_worker("w2", "ColdAcct", "ad-b");
    w_cold.slots_in_use = 0;

    let t_warm = base_task("t-warm", 4, Priority::P1);
    let choice = select_target(&t_warm, &[w_cold, w], &settings(false), NOW);
    assert_eq!(choice.worker_id.as_deref(), Some("w1"));
    assert!(choice.warm);
    assert!(matches!(choice.routed_by, Some(RoutingBasis::Score | RoutingBasis::Reuse)));
}

#[test]
fn capability_and_sandbox_gates_never_branch_on_adapter_name() {
    let mut w = base_worker("w1", "FullAuthAcct", "custom-unknown-adapter");
    w.account.unattended_authority = UnattendedAuthority::SandboxedOnly;
    w.account.adapter.headless_sandboxed = false;

    let task = base_task("t-cap", 5, Priority::P2);
    let sandbox_refused = select_target(&task, &[w.clone()], &settings(false), NOW);
    assert!(sandbox_refused.worker_id.is_none());
    assert!(sandbox_refused.standing);
    assert!(sandbox_refused.reason.contains("sandboxed adapters only"));

    // Allow full-user authority, now require a missing capability.
    w.account.unattended_authority = UnattendedAuthority::FullUser;
    let mut needs_task = base_task("t-need", 6, Priority::P2);
    needs_task.needs = vec!["manualCompact".into()];
    let cap_refused = select_target(&needs_task, &[w.clone()], &settings(false), NOW);
    assert!(cap_refused.worker_id.is_none());
    assert!(cap_refused.standing);
    assert!(cap_refused.reason.contains("lacks manualCompact"));

    // Grant capability via metadata -> now eligible without touching adapter_id.
    w.account.adapter.capabilities.insert("manualCompact".into());
    let ok = select_target(&needs_task, &[w], &settings(false), NOW);
    assert_eq!(ok.worker_id.as_deref(), Some("w1"));
}

#[test]
fn inherit_model_honors_default_model_and_explicit_effort_over_auto_routes() {
    let mut w = base_worker("w-codex", "CodexFirst", "openai-compatible");
    let mut astra = model_slot("gpt-6.3-astra", None, None, None);
    astra.effort = Some("high".into());
    let mut sol = model_slot("gpt-6.2-sol", None, None, None);
    sol.effort = Some("high".into());
    w.models = vec![astra, sol];
    w.inherited_model = Some("gpt-6.2-sol".into());
    w.model_routes = read_routes(&serde_json::json!([
        {"model": "gpt-6.2-sol", "effort": "high", "tags": ["High"], "auto": true},
        {"model": "gpt-6.2-sol", "effort": "medium", "tags": ["Med"], "auto": true}
    ]));

    let mut task = base_task("t1726", 1726, Priority::P2);
    task.pinned_worker_id = Some("w-codex".into());
    task.inherit_model = true;
    task.pinned_effort = Some("medium".into());

    let choice = select_target(&task, &[w], &settings(true), NOW);
    assert_eq!(choice.worker_id.as_deref(), Some("w-codex"));
    assert_eq!(choice.model.as_deref(), Some("gpt-6.2-sol"));
    assert_eq!(choice.effort.as_deref(), Some("medium"));
    assert_eq!(choice.scored.len(), 1);
}

#[test]
fn stale_model_tags_never_veto_inherit_or_explicit_model_pin() {
    let mut w = base_worker("w1", "CodexFirst", "openai-compatible");
    let mut sol = model_slot("gpt-6.2-sol", None, None, None);
    sol.effort = Some("high".into());
    let mut luna = model_slot("gpt-6-luna", None, None, None);
    luna.effort = Some("low".into());
    w.models = vec![sol, luna];
    w.inherited_model = Some("gpt-6.2-sol".into());
    w.model_routes = read_routes(&serde_json::json!([
        {"model": "gpt-6.2-sol", "effort": "high", "tags": ["Med"], "auto": false}
    ]));

    let mut inherit_task = base_task("t-inh", 1, Priority::P2);
    inherit_task.inherit_model = true;
    inherit_task.model_tags = vec!["High".into()];
    inherit_task.pinned_effort = Some("medium".into());
    let inh = select_target(&inherit_task, &[w.clone()], &settings(false), NOW);
    assert_eq!(inh.model.as_deref(), Some("gpt-6.2-sol"));
    assert_eq!(inh.effort.as_deref(), Some("medium"));

    let mut pin_task = base_task("t-pin", 2, Priority::P2);
    pin_task.pinned_model = Some("gpt-6-luna".into());
    pin_task.pinned_effort = Some("low".into());
    pin_task.model_tags = vec!["High".into()];
    let pinned = select_target(&pin_task, &[w], &settings(false), NOW);
    assert_eq!(pinned.model.as_deref(), Some("gpt-6-luna"));
    assert_eq!(pinned.effort.as_deref(), Some("low"));
}

#[test]
fn unpinned_effort_drops_incompatible_slot_default_while_explicit_effort_refuses() {
    let mut w = base_worker("w1", "Antigravity", "antigravity-cli");
    let mut hydrogen = model_slot("gemini-4-hydrogen", None, None, None);
    hydrogen.supported_efforts = Some(vec!["high".into()]);
    hydrogen.effort = Some("medium".into()); // incompatible default
    let mut orch = model_slot("orchestrator:neon", None, None, None);
    orch.supported_efforts = Some(vec![]);
    orch.effort = Some("medium".into());
    w.models = vec![hydrogen, orch];
    w.inherited_model = Some("gemini-4-hydrogen".into());

    let mut unpinned = base_task("t-unpinned", 1, Priority::P2);
    unpinned.pinned_model = Some("gemini-4-hydrogen".into());
    let ok = select_target(&unpinned, &[w.clone()], &settings(false), NOW);
    assert_eq!(ok.model.as_deref(), Some("gemini-4-hydrogen"));
    assert_eq!(ok.effort, None);

    let mut bad_effort = base_task("t-bad", 2, Priority::P2);
    bad_effort.pinned_model = Some("gemini-4-hydrogen".into());
    bad_effort.pinned_effort = Some("medium".into());
    let refused = select_target(&bad_effort, &[w.clone()], &settings(false), NOW);
    assert!(refused.worker_id.is_none());
    assert!(refused.standing);
    assert!(refused.reason.contains("cannot run 'gemini-4-hydrogen' at effort 'medium'"));

    let mut bad_orch = base_task("t-orch", 3, Priority::P2);
    bad_orch.pinned_model = Some("orchestrator:neon".into());
    bad_orch.pinned_effort = Some("medium".into());
    let orch_refused = select_target(&bad_orch, &[w], &settings(false), NOW);
    assert!(orch_refused.worker_id.is_none());
    assert!(orch_refused.standing);
    assert!(orch_refused.reason.contains("cannot run 'orchestrator:neon' at effort 'medium'"));

    // Non-selectable effort adapter refuses explicit effort pin.
    let mut no_eff = base_worker("w-no-eff", "NoEffort", "ad-no-eff");
    no_eff.account.adapter.selectable_effort = false;
    no_eff.inherited_model = Some("m-std".into());
    let mut ask_eff = base_task("t-ask", 4, Priority::P2);
    ask_eff.pinned_effort = Some("low".into());
    let no_eff_refused = select_target(&ask_eff, &[no_eff], &settings(false), NOW);
    assert!(no_eff_refused.worker_id.is_none());
    assert!(no_eff_refused.standing);
    assert!(no_eff_refused.reason.contains("takes no effort flag"));
}

#[test]
fn allowed_worker_ids_models_by_worker_and_efforts_by_worker_are_enforced() {
    let mut w1 = base_worker("w1", "First", "ad-a");
    w1.models = vec![model_slot("m-a", None, None, None)];
    w1.inherited_model = Some("m-a".into());
    let mut w2 = base_worker("w2", "Second", "ad-b");
    w2.models = vec![model_slot("m-b1", None, None, None), model_slot("m-b2", None, None, None)];
    w2.inherited_model = Some("m-b1".into());

    let mut task = base_task("t-split", 10, Priority::P2);
    task.allowed_worker_ids = vec!["w2".into()];
    task.models_by_worker.insert("w2".into(), "m-b2".into());
    task.efforts_by_worker.insert("w2".into(), "low".into());

    let choice = select_target(&task, &[w1, w2], &settings(false), NOW);
    assert_eq!(choice.worker_id.as_deref(), Some("w2"));
    assert_eq!(choice.model.as_deref(), Some("m-b2"));
    assert_eq!(choice.effort.as_deref(), Some("low"));
}

#[test]
fn front_loaded_worker_beats_steady_worker_early_in_week_and_keeps_hard_gates() {
    use warmstart_core::quotapace::QuotaPacingMode;

    // 2% used just 1h after a 7d reset: steady sees ~0.6% elapsed (-1.4pp, slightly hot);
    // front_loaded sees sqrt(1/168) = ~7.7% target (+5.7pp, spare).
    let q = dated_quota(
        "w",
        vec![QuotaWindow {
            id: "7d".into(),
            label: "7d".into(),
            percent: 2.0,
            resets_at: Some(NOW + 167 * HOUR),
            group: None,
            duration_ms: Some(7 * DAY),
        }],
        0,
    );

    let mut steady = base_worker("w-steady", "Steady", "ad-a");
    steady.quota = Some(q.clone());
    steady.last_known_quota = Some(q.clone());
    steady.quota_pacing = QuotaPacingMode::Steady;

    let mut front = base_worker("w-front", "FrontLoaded", "ad-b");
    let mut q_front = q;
    q_front.snapshot.worker_id = "w-front".into();
    front.quota = Some(q_front.clone());
    front.last_known_quota = Some(q_front);
    front.quota_pacing = QuotaPacingMode::FrontLoaded;

    let task = base_task("t-early", 11, Priority::P2);
    let choice = select_target(&task, &[steady.clone(), front.clone()], &settings(false), NOW);
    assert_eq!(choice.worker_id.as_deref(), Some("w-front"));
    let front_term = choice
        .breakdown
        .unwrap()
        .terms
        .into_iter()
        .find(|t| t.name == "quotaPace")
        .unwrap();
    assert!(front_term.value > 0.0);
    assert!(front_term.basis.contains("early target"));

    // Hard 97% 7d dispatch gate is untouched even under Aggressive pacing.
    let q_blocked = dated_quota(
        "w-agg",
        vec![QuotaWindow {
            id: "7d".into(),
            label: "7d".into(),
            percent: 97.0,
            resets_at: Some(NOW + 24 * HOUR),
            group: None,
            duration_ms: Some(7 * DAY),
        }],
        0,
    );
    let mut agg = base_worker("w-agg", "Aggressive", "ad-b");
    agg.quota = Some(q_blocked.clone());
    agg.last_known_quota = Some(q_blocked);
    agg.quota_pacing = QuotaPacingMode::Aggressive;

    let blocked = select_target(&task, &[agg], &settings(false), NOW);
    assert!(blocked.worker_id.is_none());
    assert!(blocked.reason.contains("97%"));
}

#[test]
fn format_dispatch_rationale_covers_score_reuse_sticky_and_single_candidate() {
    use warmstart_core::routing::{RoutingBasis, RoutingCandidate, RoutingTerm};
    use warmstart_scheduler::scheduler::{
        format_dispatch_rationale, DispatchChoice, WorkerRefusal, WorkerRefusalKind,
    };

    let term = |name: &str, contribution: f64| RoutingTerm {
        name: name.into(),
        weight: 1.0,
        weight_formula: "1".into(),
        value: contribution,
        basis: String::new(),
        sign: 1,
        contribution,
    };

    let score_choice = DispatchChoice {
        worker_id: Some("w-agy".into()),
        worker_label: Some("Antigravity".into()),
        model: Some("orchestrator:carbon-high-orchestrator".into()),
        effort: None,
        warm: false,
        score: 2.5,
        routed_by: Some(RoutingBasis::Score),
        reason: String::new(),
        refusals: vec![],
        quota_unverified: false,
        hold_until: None,
        standing: false,
        breakdown: None,
        scored: vec![
            RoutingCandidate {
                worker_id: "w-agy".into(),
                label: "Antigravity".into(),
                adapter_id: "antigravity-cli".into(),
                model: Some("orchestrator:carbon-high-orchestrator".into()),
                warm: false,
                quota_unverified: false,
                score: 2.5,
                chosen: true,
                terms: vec![
                    term("prepaid", 1.2),
                    term("quotaPace", 0.21),
                    term("quotaRisk", 0.0),
                ],
            },
            RoutingCandidate {
                worker_id: "w-codex".into(),
                label: "CodexFirst".into(),
                adapter_id: "openai-compatible".into(),
                model: Some("gpt-6.2-sol".into()),
                warm: false,
                quota_unverified: false,
                score: 1.03,
                chosen: false,
                terms: vec![
                    term("prepaid", 0.2),
                    term("quotaPace", -0.02),
                    term("quotaRisk", -0.25),
                ],
            },
        ],
    };
    let s = format_dispatch_rationale(&score_choice);
    assert!(
        s.starts_with("Picked Antigravity / orchestrator:carbon-high-orchestrator (+1.47 over CodexFirst):"),
        "unexpected rationale: {s}"
    );
    assert!(s.contains("prepaid expiry (+1.00)"), "{s}");
    assert!(s.contains("lower quota risk (+0.25)"), "{s}");

    let mut reuse_choice = score_choice.clone();
    reuse_choice.routed_by = Some(RoutingBasis::Reuse);
    reuse_choice.effort = Some("high".into());
    assert_eq!(
        format_dispatch_rationale(&reuse_choice),
        "Picked Antigravity / orchestrator:carbon-high-orchestrator·high (score tie within 0.10 with CodexFirst; reused existing session)."
    );

    let mut sticky_choice = score_choice.clone();
    sticky_choice.routed_by = Some(RoutingBasis::Sticky);
    sticky_choice.worker_label = Some("CodexFirst".into());
    sticky_choice.model = Some("gpt-6.2-sol".into());
    sticky_choice.effort = Some("high".into());
    assert_eq!(
        format_dispatch_rationale(&sticky_choice),
        "Picked CodexFirst / gpt-6.2-sol·high (continued active conversation session)."
    );

    let single_choice = DispatchChoice {
        worker_id: Some("w-codex".into()),
        worker_label: Some("CodexFirst".into()),
        model: Some("gpt-6.2-sol".into()),
        effort: Some("high".into()),
        warm: false,
        score: 0.5,
        routed_by: Some(RoutingBasis::Pinned),
        reason: String::new(),
        refusals: vec![WorkerRefusal {
            worker_id: "w-agy".into(),
            kind: WorkerRefusalKind::Quota,
            why: "Antigravity at 100% of its 5h window".into(),
        }],
        quota_unverified: false,
        hold_until: None,
        standing: false,
        breakdown: None,
        scored: vec![score_choice.scored[1].clone()],
    };
    assert_eq!(
        format_dispatch_rationale(&single_choice),
        "Picked CodexFirst / gpt-6.2-sol·high (only eligible candidate; Antigravity at 100% of its 5h window)."
    );
}
