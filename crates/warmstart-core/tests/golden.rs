//! Golden fixture verification tests against `test/fixtures/shared-golden/*.json`.
//!
//! Each fixture is generated directly from the TypeScript modules in `src/shared/` so any
//! semantic drift between TypeScript and Rust fails `cargo test -p warmstart-core`.

use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use warmstart_core::modelclass::ModelClass;
use warmstart_core::modelroutes::{
    auto_candidates, auto_model_count, auto_routes, is_routable_model, model_offered, not_offered,
    pair_with_tags, read_auto_model_tiers, read_routes, routable_tags, route_effort_for,
    route_label, routes_from_auto_model_tiers, routes_from_legacy, session_matches_tags,
    tag_bound_effort, tags_on_worker, tags_routable, tiers_from_workers, AutoModelTier,
    AutoModelTierEntry, ModelRoute, WorkerRouteView,
};
use warmstart_core::modeltags::{
    as_tier_tag, check_tags, class_tag, clean_tags_json, fleet_tags, inferred_tags, is_tier_tag,
    matches_model_tags, missing_tags, same_tags, tag_class, tag_display, tag_key,
    tags_from_legacy_class, tags_label, tier_heading, tier_slug, toggle_exclusive_tier_tag,
    upgrade_legacy_class, with_exclusive_tier, TaggedWorker,
};
use warmstart_core::quotapace::{
    format_window_pace_tooltip, pool_pace_for, quota_pace_urgency, window_duration_ms,
    window_pace_for, PaceUrgency, PoolPaceTerm, QuotaPacing, QuotaPacingMode, WindowPace,
};
use warmstart_core::tasks::{
    is_worker_view_subscription_expired, pool_verdict, quota_freshness, resolve_model_choice,
    session_window_for, window_exhausted, window_expired, window_high_water, windows_for_pool,
    ModelChoiceConstraints, ModelChoiceWorker, PoolVerdict, QuotaFreshness, QuotaFreshnessInput,
    ResolvedModelChoice, SubscriptionWorkerView,
};
use warmstart_protocol::{QuotaSnapshot, QuotaWindow};

fn assert_close(actual: f64, expected: f64, context: &str) {
    assert!(
        (actual - expected).abs() < 1e-11,
        "{context}: actual {actual} != expected {expected}"
    );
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DurationInputWindow {
    id: String,
    label: String,
    #[serde(default)]
    duration_ms: Option<i64>,
}

#[derive(Deserialize)]
struct DurationCase {
    window: DurationInputWindow,
    expected: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowPaceCase {
    window: QuotaWindow,
    now: i64,
    #[serde(default)]
    pacing: Option<QuotaPacing>,
    expected_pace: Option<WindowPace>,
    expected_urgency: PaceUrgency,
    expected_tooltip: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UrgencyFallbackCase {
    percent_used: f64,
    expected: PaceUrgency,
}

#[derive(Deserialize)]
struct PoolPaceCase {
    name: String,
    windows: Vec<QuotaWindow>,
    now: i64,
    #[serde(default)]
    pacing: Option<QuotaPacing>,
    expected: PoolPaceTerm,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuotaPaceFixture {
    window_duration_ms: Vec<DurationCase>,
    window_pace: Vec<WindowPaceCase>,
    urgency_fallback: Vec<UrgencyFallbackCase>,
    pool_pace: Vec<PoolPaceCase>,
}

#[test]
fn golden_quotapace() {
    let raw = include_str!("../../../test/fixtures/shared-golden/quotapace.json");
    let fixture: QuotaPaceFixture = serde_json::from_str(raw).unwrap();

    for case in &fixture.window_duration_ms {
        let got = window_duration_ms(
            &case.window.id,
            &case.window.label,
            case.window.duration_ms,
        );
        assert_eq!(got, case.expected, "windowDurationMs for {}", case.window.id);
    }

    for case in &fixture.window_pace {
        let mode = case.pacing.map(|p| p.mode).unwrap_or(QuotaPacingMode::Steady);
        let got = window_pace_for(&case.window, case.now, mode);
        match (&got, &case.expected_pace) {
            (None, None) => {}
            (Some(a), Some(e)) => {
                assert_eq!(a.duration_ms, e.duration_ms);
                assert_eq!(a.front_loaded, e.front_loaded, "{}", case.window.label);
                assert_eq!(a.status, e.status);
                assert_close(a.elapsed_pct, e.elapsed_pct, &case.window.label);
                assert_close(a.target_pct, e.target_pct, &case.window.label);
                assert_close(a.used_pct, e.used_pct, &case.window.label);
                assert_close(a.delta_pct, e.delta_pct, &case.window.label);
            }
            _ => panic!(
                "windowPace mismatch for {}: got {:?}, expected {:?}",
                case.window.label, got, case.expected_pace
            ),
        }

        let got_urgency = quota_pace_urgency(case.window.percent, got.as_ref(), fallback_urgency);
        assert_eq!(got_urgency, case.expected_urgency);

        let got_tooltip = format_window_pace_tooltip(&case.window.label, got.as_ref());
        assert_eq!(got_tooltip, case.expected_tooltip);
    }

    for case in &fixture.urgency_fallback {
        assert_eq!(
            quota_pace_urgency(case.percent_used, None, fallback_urgency),
            case.expected
        );
    }

    for case in &fixture.pool_pace {
        let mode = case.pacing.map(|p| p.mode).unwrap_or(QuotaPacingMode::Steady);
        let got = pool_pace_for(&case.windows, case.now, mode);
        assert_eq!(got.measurable, case.expected.measurable, "{}", case.name);
        assert_eq!(got.basis, case.expected.basis, "{}", case.name);
        assert_close(got.value, case.expected.value, &case.name);
    }
}

#[derive(Deserialize)]
struct TagKeyCase {
    input: String,
    expected: String,
}

#[derive(Deserialize)]
struct CleanTagsCase {
    input: Value,
    expected: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckTagsCase {
    input: Value,
    has_input: bool,
    what: String,
    ok: bool,
    #[serde(default)]
    result: Option<Vec<String>>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TierTransformCase {
    input: String,
    as_tier_tag: String,
    tag_display: String,
    tier_slug: String,
    tier_heading: String,
    is_tier_tag: bool,
    tag_class: Option<ModelClass>,
}

#[derive(Deserialize)]
struct ClassTagCase {
    cls: ModelClass,
    expected: String,
}

#[derive(Deserialize)]
struct ExclusiveTierCase {
    input: Vec<String>,
    expected: Vec<String>,
}

#[derive(Deserialize)]
struct ToggleCase {
    selected: Vec<String>,
    tag: String,
    expected: Vec<String>,
}

#[derive(Deserialize)]
struct MatchCase {
    have: Option<Vec<String>>,
    need: Option<Vec<String>>,
    matches: bool,
    missing: Vec<String>,
    same: bool,
    label: String,
}

#[derive(Deserialize)]
struct InferredCase {
    model: Option<String>,
    expected: Vec<String>,
}

#[derive(Deserialize)]
struct FleetTagsCase {
    workers: Vec<Option<TaggedWorker>>,
    expected: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyClassCase {
    model_class: Option<String>,
    ok: bool,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpgradeCase {
    value: Value,
    class_key: String,
    tags_key: String,
    expected: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelTagsFixture {
    tag_key: Vec<TagKeyCase>,
    clean_tags: Vec<CleanTagsCase>,
    check_tags: Vec<CheckTagsCase>,
    tier_transforms: Vec<TierTransformCase>,
    class_tags: Vec<ClassTagCase>,
    with_exclusive_tier: Vec<ExclusiveTierCase>,
    toggle_exclusive_tier_tag: Vec<ToggleCase>,
    matching: Vec<MatchCase>,
    inferred_tags: Vec<InferredCase>,
    fleet_tags: FleetTagsCase,
    tags_from_legacy_class: Vec<LegacyClassCase>,
    upgrade_legacy_class: Vec<UpgradeCase>,
}

#[test]
fn golden_modeltags() {
    let raw = include_str!("../../../test/fixtures/shared-golden/modeltags.json");
    let fixture: ModelTagsFixture = serde_json::from_str(raw).unwrap();

    for c in &fixture.tag_key {
        assert_eq!(tag_key(&c.input), c.expected);
    }

    for c in &fixture.clean_tags {
        assert_eq!(clean_tags_json(&c.input), c.expected);
    }

    for c in &fixture.check_tags {
        let arg = if c.has_input { Some(&c.input) } else { None };
        let res = check_tags(arg, &c.what);
        if c.ok {
            assert_eq!(res.unwrap(), c.result.clone().unwrap());
        } else {
            assert_eq!(res.unwrap_err(), c.error.clone().unwrap());
        }
    }

    for c in &fixture.tier_transforms {
        assert_eq!(as_tier_tag(&c.input), c.as_tier_tag);
        assert_eq!(tag_display(&c.input), c.tag_display);
        assert_eq!(tier_slug(&c.input), c.tier_slug);
        assert_eq!(tier_heading(&c.input), c.tier_heading);
        assert_eq!(is_tier_tag(&c.input), c.is_tier_tag);
        assert_eq!(tag_class(&c.input), c.tag_class);
    }

    for c in &fixture.class_tags {
        assert_eq!(class_tag(c.cls), c.expected);
    }

    for c in &fixture.with_exclusive_tier {
        assert_eq!(with_exclusive_tier(Some(&c.input)), c.expected);
    }

    for c in &fixture.toggle_exclusive_tier_tag {
        assert_eq!(toggle_exclusive_tier_tag(&c.selected, &c.tag), c.expected);
    }

    for c in &fixture.matching {
        assert_eq!(
            matches_model_tags(c.have.as_deref(), c.need.as_deref()),
            c.matches
        );
        assert_eq!(
            missing_tags(c.have.as_deref(), c.need.as_deref()),
            c.missing
        );
        assert_eq!(same_tags(c.have.as_deref(), c.need.as_deref()), c.same);
        assert_eq!(tags_label(c.need.as_deref().unwrap_or(&[])), c.label);
    }

    for c in &fixture.inferred_tags {
        assert_eq!(inferred_tags(c.model.as_deref()), c.expected);
    }

    assert_eq!(fleet_tags(&fixture.fleet_tags.workers), fixture.fleet_tags.expected);

    for c in &fixture.tags_from_legacy_class {
        let res = tags_from_legacy_class(c.model_class.as_deref());
        if c.ok {
            assert_eq!(res.unwrap(), c.tags.clone().unwrap());
        } else {
            assert_eq!(res.unwrap_err(), c.error.clone().unwrap());
        }
    }

    for c in &fixture.upgrade_legacy_class {
        assert_eq!(
            upgrade_legacy_class(c.value.clone(), &c.class_key, &c.tags_key),
            c.expected
        );
    }
}

#[derive(Deserialize)]
struct ReadRoutesCase {
    raw: Value,
    expected: Vec<ModelRoute>,
}

#[derive(Deserialize)]
struct ModelOfferedCase {
    worker: Option<WorkerRouteView>,
    model: Option<String>,
    expected: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TagsOnWorkerCase {
    worker: Option<WorkerRouteView>,
    model: Option<String>,
    effort: Option<String>,
    has_effort: bool,
    expected: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairWithTagsCase {
    worker: Option<WorkerRouteView>,
    model: Option<String>,
    preferred_effort: Option<String>,
    tags: Vec<String>,
    expected: Option<AutoModelTierEntry>,
}

#[derive(Deserialize)]
struct SessionMatchesCase {
    worker: Option<WorkerRouteView>,
    model: Option<String>,
    effort: Option<String>,
    tags: Option<Vec<String>>,
    expected: bool,
}

#[derive(Deserialize)]
struct TagBoundEffortCase {
    worker: Option<WorkerRouteView>,
    model: Option<String>,
    effort: Option<String>,
    tags: Option<Vec<String>>,
    expected: Option<String>,
}

#[derive(Deserialize)]
struct NotOfferedCase {
    worker: WorkerRouteView,
    model: String,
    expected: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerQueryCase {
    name: String,
    worker: WorkerRouteView,
    inherited_model: Option<String>,
    expected_auto_routes: Vec<ModelRoute>,
    expected_auto_candidates_no_tag: Vec<AutoModelTierEntry>,
    expected_auto_candidates_tag: Vec<AutoModelTierEntry>,
    tags: Vec<String>,
    expected_auto_model_count: usize,
    expected_routable_tags: Vec<String>,
    expected_tags_routable_audio: bool,
    expected_tags_routable_high_audio: bool,
    expected_tags_routable_high_zdr: bool,
    expected_effort_for_opus: Option<String>,
    expected_is_routable_haiku: bool,
    expected_is_routable_missing: bool,
}

#[derive(Deserialize)]
struct RoutesFromLegacyCase {
    routable: Option<Vec<String>>,
    efforts: Option<BTreeMap<String, Option<String>>>,
    classes: Option<BTreeMap<String, ModelClass>>,
    expected: Vec<ModelRoute>,
}

#[derive(Deserialize)]
struct RouteLabelCase {
    model: String,
    effort: Option<String>,
    expected: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutoModelTiersCase {
    raw: Value,
    parsed: Vec<AutoModelTier>,
    projected: Vec<ModelRoute>,
    from_workers: Vec<AutoModelTier>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelRoutesFixture {
    read_routes: Vec<ReadRoutesCase>,
    model_offered: Vec<ModelOfferedCase>,
    tags_on_worker: Vec<TagsOnWorkerCase>,
    pair_with_tags: Vec<PairWithTagsCase>,
    session_matches_tags: Vec<SessionMatchesCase>,
    tag_bound_effort: Vec<TagBoundEffortCase>,
    not_offered: NotOfferedCase,
    worker_queries: Vec<WorkerQueryCase>,
    routes_from_legacy: RoutesFromLegacyCase,
    route_label: Vec<RouteLabelCase>,
    auto_model_tiers: AutoModelTiersCase,
}

#[test]
fn golden_modelroutes() {
    let raw = include_str!("../../../test/fixtures/shared-golden/modelroutes.json");
    let fixture: ModelRoutesFixture = serde_json::from_str(raw).unwrap();

    for c in &fixture.read_routes {
        assert_eq!(read_routes(&c.raw), c.expected);
    }

    for c in &fixture.model_offered {
        assert_eq!(
            model_offered(c.worker.as_ref(), c.model.as_deref()),
            c.expected
        );
    }

    for c in &fixture.tags_on_worker {
        let effort_arg = if c.has_effort {
            Some(c.effort.as_deref())
        } else {
            None
        };
        assert_eq!(
            tags_on_worker(c.worker.as_ref(), c.model.as_deref(), effort_arg),
            c.expected
        );
    }

    for c in &fixture.pair_with_tags {
        assert_eq!(
            pair_with_tags(
                c.worker.as_ref(),
                c.model.as_deref(),
                c.preferred_effort.as_deref(),
                &c.tags
            ),
            c.expected
        );
    }

    for c in &fixture.session_matches_tags {
        assert_eq!(
            session_matches_tags(
                c.worker.as_ref(),
                c.model.as_deref(),
                c.effort.as_deref(),
                c.tags.as_deref()
            ),
            c.expected
        );
    }

    for c in &fixture.tag_bound_effort {
        assert_eq!(
            tag_bound_effort(
                c.worker.as_ref(),
                c.model.as_deref(),
                c.effort.as_deref(),
                c.tags.as_deref()
            ),
            c.expected
        );
    }

    assert_eq!(
        not_offered(&fixture.not_offered.worker, &fixture.not_offered.model),
        fixture.not_offered.expected
    );

    for q in &fixture.worker_queries {
        assert_eq!(auto_routes(Some(&q.worker)), q.expected_auto_routes, "{}", q.name);
        assert_eq!(
            auto_candidates(Some(&q.worker), None),
            q.expected_auto_candidates_no_tag,
            "{}",
            q.name
        );
        assert_eq!(
            auto_candidates(Some(&q.worker), Some(&q.tags)),
            q.expected_auto_candidates_tag,
            "{}",
            q.name
        );
        assert_eq!(
            auto_model_count(Some(&q.worker)),
            q.expected_auto_model_count,
            "{}",
            q.name
        );
        assert_eq!(
            routable_tags(Some(&q.worker), q.inherited_model.as_deref()),
            q.expected_routable_tags,
            "{}",
            q.name
        );
        assert_eq!(
            tags_routable(
                Some(&q.worker),
                &["Audio".to_string()],
                q.inherited_model.as_deref()
            ),
            q.expected_tags_routable_audio,
            "{}",
            q.name
        );
        assert_eq!(
            tags_routable(
                Some(&q.worker),
                &["High".to_string(), "Audio".to_string()],
                q.inherited_model.as_deref()
            ),
            q.expected_tags_routable_high_audio,
            "{}",
            q.name
        );
        assert_eq!(
            tags_routable(
                Some(&q.worker),
                &["High".to_string(), "ZDR".to_string()],
                q.inherited_model.as_deref()
            ),
            q.expected_tags_routable_high_zdr,
            "{}",
            q.name
        );
        let probe_model = if q.name == "audioWorker" {
            "claude-opus-5-5"
        } else {
            "gpt-6-sol"
        };
        assert_eq!(
            route_effort_for(Some(&q.worker), Some(probe_model)),
            q.expected_effort_for_opus,
            "{}",
            q.name
        );
        let routable_probe = if q.name == "audioWorker" {
            "claude-haiku-4-5"
        } else {
            "gpt-5.6-terra"
        };
        assert_eq!(
            is_routable_model(Some(&q.worker), Some(routable_probe)),
            q.expected_is_routable_haiku,
            "{}",
            q.name
        );
        let missing_probe = if q.name == "audioWorker" {
            "claude-opus-4-8"
        } else {
            "unknown"
        };
        assert_eq!(
            is_routable_model(Some(&q.worker), Some(missing_probe)),
            q.expected_is_routable_missing,
            "{}",
            q.name
        );
    }

    assert_eq!(
        routes_from_legacy(
            fixture.routes_from_legacy.routable.as_deref(),
            fixture.routes_from_legacy.efforts.as_ref(),
            fixture.routes_from_legacy.classes.as_ref(),
        ),
        fixture.routes_from_legacy.expected
    );

    for c in &fixture.route_label {
        assert_eq!(route_label(&c.model, c.effort.as_deref()), c.expected);
    }

    let tiers = read_auto_model_tiers(&fixture.auto_model_tiers.raw);
    assert_eq!(tiers, fixture.auto_model_tiers.parsed);

    let allowed: HashSet<String> = ["claude-opus-5-5", "claude-sonnet-5"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let existing = vec![ModelRoute {
        model: "claude-opus-5-5".into(),
        effort: Some("high".into()),
        tags: vec!["ZDR".into(), "High".into()],
        auto: true,
    }];
    assert_eq!(
        routes_from_auto_model_tiers(&tiers, Some(&allowed), Some(&existing)),
        fixture.auto_model_tiers.projected
    );

    let worker_list: Vec<Option<WorkerRouteView>> = fixture
        .worker_queries
        .iter()
        .map(|q| Some(q.worker.clone()))
        .collect();
    assert_eq!(
        tiers_from_workers(&worker_list, &["Tier:Ultra".to_string()]),
        fixture.auto_model_tiers.from_workers
    );
}

#[derive(Deserialize)]
struct HighWaterWindow {
    id: Option<String>,
    label: Option<String>,
}

#[derive(Deserialize)]
struct HighWaterCase {
    window: Option<HighWaterWindow>,
    expected: f64,
}

#[derive(Deserialize)]
struct ExhaustedCase {
    percent: f64,
    expected: bool,
}

#[derive(Deserialize)]
struct ExpiredCase {
    window: QuotaWindow,
    now: i64,
    expected: bool,
}

#[derive(Deserialize)]
struct PoolVerdictCase {
    name: String,
    windows: Vec<QuotaWindow>,
    now: i64,
    expected: PoolVerdict,
}

#[derive(Deserialize)]
struct FreshnessCase {
    name: String,
    quota: Option<QuotaFreshnessInput>,
    now: i64,
    expected: QuotaFreshness,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PoolSelectionCase {
    pool: Option<String>,
    windows: Vec<QuotaWindow>,
    expected_session_window: Option<QuotaWindow>,
    expected_pool_windows: Vec<QuotaWindow>,
}

#[derive(Deserialize)]
struct SubExpiredCase {
    worker: SubscriptionWorkerView,
    expected: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolveChoiceCase {
    name: String,
    constraints: Option<ModelChoiceConstraints>,
    worker: Option<ModelChoiceWorker>,
    selectable_effort: bool,
    quota: Option<QuotaSnapshot>,
    expected: ResolvedModelChoice,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuotaHelpersFixture {
    window_high_water: Vec<HighWaterCase>,
    window_exhausted: Vec<ExhaustedCase>,
    window_expired: Vec<ExpiredCase>,
    pool_verdict: Vec<PoolVerdictCase>,
    quota_freshness: Vec<FreshnessCase>,
    pool_selection: Vec<PoolSelectionCase>,
    is_worker_subscription_expired: Vec<SubExpiredCase>,
    resolve_model_choice: Vec<ResolveChoiceCase>,
}

#[test]
fn golden_quota_helpers() {
    let raw = include_str!("../../../test/fixtures/shared-golden/quota_helpers.json");
    let fixture: QuotaHelpersFixture = serde_json::from_str(raw).unwrap();

    for c in &fixture.window_high_water {
        let (id, label) = match &c.window {
            Some(w) => (w.id.as_deref(), w.label.as_deref()),
            None => (None, None),
        };
        assert_close(window_high_water(id, label), c.expected, "windowHighWater");
    }

    for c in &fixture.window_exhausted {
        assert_eq!(window_exhausted(c.percent), c.expected);
    }

    for c in &fixture.window_expired {
        assert_eq!(window_expired(&c.window, c.now), c.expected);
    }

    for c in &fixture.pool_verdict {
        let got = pool_verdict(&c.windows, c.now);
        assert_eq!(got.active, c.expected.active, "{}", c.name);
        assert_eq!(got.turned_over, c.expected.turned_over, "{}", c.name);
        match (&got.blocking, &c.expected.blocking) {
            (None, None) => {}
            (Some(a), Some(e)) => {
                assert_eq!(a.window, e.window, "{}", c.name);
                assert_close(a.threshold, e.threshold, &c.name);
                assert_close(a.deficit, e.deficit, &c.name);
                assert_eq!(a.exhausted, e.exhausted, "{}", c.name);
            }
            _ => panic!("blocking mismatch in {}", c.name),
        }
    }

    for c in &fixture.quota_freshness {
        assert_eq!(
            quota_freshness(c.quota.as_ref(), c.now),
            c.expected,
            "{}",
            c.name
        );
    }

    for c in &fixture.pool_selection {
        assert_eq!(
            session_window_for(&c.windows, c.pool.as_deref()).cloned(),
            c.expected_session_window
        );
        assert_eq!(
            windows_for_pool(&c.windows, c.pool.as_deref()),
            c.expected_pool_windows
        );
    }

    for c in &fixture.is_worker_subscription_expired {
        assert_eq!(is_worker_view_subscription_expired(&c.worker), c.expected);
    }

    for c in &fixture.resolve_model_choice {
        assert_eq!(
            resolve_model_choice(
                c.constraints.as_ref(),
                c.worker.as_ref(),
                c.selectable_effort,
                c.quota.as_ref()
            ),
            c.expected,
            "{}",
            c.name
        );
    }
}

#[test]
fn golden_orchestrator_presets() {
    use warmstart_core::orchestrator::{
        is_orchestrator_model_id, is_orchestrator_preset_id, make_orchestrator_preset_id,
        orchestrator_preset_label, orchestrator_preset_slug, read_orchestrator_presets,
        OrchestratorPreset,
    };

    #[derive(Deserialize)]
    struct IdBool {
        id: Option<String>,
        expected: bool,
    }
    #[derive(Deserialize)]
    struct SlugCase {
        label: String,
        expected: String,
    }
    #[derive(Deserialize)]
    struct MakeIdCase {
        label: String,
        existing: Vec<String>,
        expected: String,
    }
    #[derive(Deserialize)]
    struct LabelCase {
        id: String,
        expected: String,
    }
    #[derive(Deserialize)]
    struct ReadPresetsCase {
        raw: Value,
        expected: Vec<OrchestratorPreset>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ResolveCase {
        name: String,
        constraints: Option<ModelChoiceConstraints>,
        worker: Option<ModelChoiceWorker>,
        selectable_effort: bool,
        expected: ResolvedModelChoice,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Fixture {
        is_preset_id: Vec<IdBool>,
        is_model_id: Vec<IdBool>,
        slugs: Vec<SlugCase>,
        make_id: Vec<MakeIdCase>,
        labels: Vec<LabelCase>,
        read_presets: ReadPresetsCase,
        resolve_orchestrator_choices: Vec<ResolveCase>,
    }

    let raw = include_str!("../../../test/fixtures/shared-golden/orchestrator_presets.json");
    let fixture: Fixture = serde_json::from_str(raw).unwrap();

    for c in &fixture.is_preset_id {
        assert_eq!(is_orchestrator_preset_id(c.id.as_deref()), c.expected);
    }
    for c in &fixture.is_model_id {
        assert_eq!(is_orchestrator_model_id(c.id.as_deref()), c.expected);
    }
    for c in &fixture.slugs {
        assert_eq!(orchestrator_preset_slug(&c.label), c.expected);
    }
    for c in &fixture.make_id {
        let refs: Vec<&str> = c.existing.iter().map(String::as_str).collect();
        assert_eq!(make_orchestrator_preset_id(&c.label, refs), c.expected);
    }
    for c in &fixture.labels {
        assert_eq!(orchestrator_preset_label(&c.id), c.expected);
    }
    assert_eq!(
        read_orchestrator_presets(&fixture.read_presets.raw),
        fixture.read_presets.expected
    );
    for c in &fixture.resolve_orchestrator_choices {
        assert_eq!(
            resolve_model_choice(c.constraints.as_ref(), c.worker.as_ref(), c.selectable_effort, None),
            c.expected,
            "{}",
            c.name
        );
    }
}
