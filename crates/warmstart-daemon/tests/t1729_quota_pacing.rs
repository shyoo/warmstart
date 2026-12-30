//! Integration tests for task t1729: aggressive early quota pacing.
//!
//! Covers:
//! 1. `worker.update` persists `quotaPacing` (`front_loaded`, `aggressive`, `steady` -> null, `null`),
//!    rejects invalid modes, and `worker.get` / `worker.list` / `fleet.list` expose it.
//! 2. `quota.resetSummary` summarizes early vs scheduled resets from `quota_samples`, ignoring idle
//!    0% sliding clocks and short 5h windows.
//! 3. `scheduler_loop::run_tick_once` routes a cold task to a `front_loaded` worker over an
//!    otherwise identical `steady` worker right after a weekly reset.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;
use warmstart_adapters::AdapterRegistry;
use warmstart_cost::CostModelCatalog;
use std::time::{SystemTime, UNIX_EPOCH};
use warmstart_daemon::performance::TimingMetrics;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
use warmstart_daemon::rpc::dispatch_rpc;
use warmstart_daemon::RpcState;
use warmstart_db::{Db, NewWorker};
use warmstart_protocol::{QuotaSnapshot, QuotaSource, QuotaWindow, RpcId, RpcRequest};
use warmstart_runner::{AgentTokenStore, SessionRegistry};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-t1729-{tag}-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TestEnv {
    tmp: TempDir,
    state: RpcState,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        let tmp = TempDir::new(tag);
        let db = Arc::new(Db::open(tmp.0.join("warmstart.db")).expect("open db"));
        let cost_models = Arc::new(CostModelCatalog::default());
        let adapters = Arc::new(AdapterRegistry::builtin());
        let tokens = Arc::new(AgentTokenStore::new());
        let sessions = Arc::new(SessionRegistry::new(tokens, Some(Arc::clone(&db))));
        let timings = Arc::new(TimingMetrics::default());
        let (events_tx, _) = broadcast::channel(64);
        let (shutdown_tx, _) = watch::channel(false);
        let state = RpcState::new(
            db,
            cost_models,
            adapters,
            sessions,
            timings,
            events_tx,
            "0.3.18-t1729".to_string(),
            0,
            shutdown_tx,
            tmp.0.clone(),
        );
        Self { tmp, state }
    }

    fn rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let req = RpcRequest {
            id: RpcId::Number(1),
            method: method.to_string(),
            params: Some(params),
        };
        let (status, resp) = dispatch_rpc(&self.state, &req);
        let body = serde_json::to_value(&resp).expect("serialize RpcResponse");
        if status == 200 && body.get("error").is_none() {
            Ok(body.get("result").cloned().unwrap_or(Value::Null))
        } else {
            Err(body
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_string())
        }
    }

    fn seed_worker(&self, id: &str, label: &str) {
        self.state
            .db
            .insert_worker(&NewWorker {
                id: id.into(),
                adapter_id: "claude-code".into(),
                label: label.into(),
                isolation_root: self.tmp.0.join(id).to_string_lossy().into_owned(),
                created_at: now_ms(),
            })
            .expect("insert worker");
    }
}

#[test]
fn worker_update_persists_quota_pacing_and_rejects_invalid_mode() {
    let env = TestEnv::new("persist");
    env.seed_worker("w1", "CodexFirst");

    let initial = env.rpc("worker.get", json!({ "id": "w1" })).unwrap();
    assert!(initial["quotaPacing"].is_null());

    let front = env
        .rpc(
            "worker.update",
            json!({ "id": "w1", "quotaPacing": { "mode": "front_loaded" } }),
        )
        .unwrap();
    assert_eq!(front["quotaPacing"], json!({ "mode": "front_loaded" }));

    let listed = env.rpc("worker.list", json!({})).unwrap();
    assert_eq!(listed[0]["quotaPacing"], json!({ "mode": "front_loaded" }));

    let fleet = env.rpc("fleet.list", json!({})).unwrap();
    assert_eq!(
        fleet[0]["worker"]["quotaPacing"],
        json!({ "mode": "front_loaded" })
    );

    let agg = env
        .rpc(
            "worker.update",
            json!({ "id": "w1", "quotaPacing": { "mode": "aggressive" } }),
        )
        .unwrap();
    assert_eq!(agg["quotaPacing"], json!({ "mode": "aggressive" }));

    // Setting mode 'steady' normalizes stored JSON back to null.
    let steady = env
        .rpc(
            "worker.update",
            json!({ "id": "w1", "quotaPacing": { "mode": "steady" } }),
        )
        .unwrap();
    assert!(steady["quotaPacing"].is_null());
    assert_eq!(
        env.state.db.get_worker("w1").unwrap().unwrap().quota_pacing_json,
        None
    );

    let err = env
        .rpc(
            "worker.update",
            json!({ "id": "w1", "quotaPacing": { "mode": "turbo" } }),
        )
        .unwrap_err();
    assert!(err.contains("quotaPacing.mode"));
}

#[test]
fn quota_reset_summary_computes_early_and_scheduled_resets() {
    let env = TestEnv::new("summary");
    env.seed_worker("w1", "CodexFirst");
    env.seed_worker("w2", "ClaudeFirst");

    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 24 * HOUR;
    let now = now_ms();
    let t0 = now - 20 * DAY;
    let dur = 7 * DAY;

    let put = |wid: &str, sampled_at: i64, win_id: &str, label: &str, pct: f64, resets_at: i64| {
        env.state
            .db
            .put_quota_snapshot(&QuotaSnapshot {
                worker_id: wid.into(),
                sampled_at,
                source: QuotaSource::Cli,
                error: None,
                vendor_silent: None,
                windows: vec![QuotaWindow {
                    id: win_id.into(),
                    label: label.into(),
                    percent: pct,
                    resets_at: Some(resets_at),
                    group: None,
                    duration_ms: Some(dur),
                }],
            })
            .expect("put quota snapshot");
    };

    // w1: 1 early reset (2.0d, max 35%) + 1 scheduled reset (max 60%), plus a 5h window (ignored).
    let r1 = t0 + dur;
    let t_early = t0 + 2 * DAY;
    let r2 = t_early + dur;
    let t_sched = r2 + 30 * 60_000;
    let r3 = t_sched + dur;

    put("w1", t0, "7d", "GPT 7d", 10.0, r1);
    put("w1", t0 + DAY, "7d", "GPT 7d", 35.0, r1);
    put("w1", t_early, "7d", "GPT 7d", 0.0, r2);
    put("w1", t_early + DAY, "7d", "GPT 7d", 60.0, r2);
    put("w1", t_sched, "7d", "GPT 7d", 0.0, r3);
    // Short 5h window should never appear in long-window reset summaries.
    put("w1", t0, "5h", "GPT 5h", 80.0, t0 + 5 * HOUR);
    put("w1", t0 + 2 * HOUR, "5h", "GPT 5h", 0.0, t0 + 7 * HOUR);

    // w2: idle 0% sliding reset clock only -> no counted cycles.
    put("w2", t0, "weekly_all", "Claude 7d", 0.0, t0 + dur);
    put("w2", t0 + 2 * DAY, "weekly_all", "Claude 7d", 0.0, t0 + 2 * DAY + dur);

    let all = env
        .rpc("quota.resetSummary", json!({ "lookbackDays": 90 }))
        .unwrap();
    let arr = all.as_array().unwrap();
    assert_eq!(arr.len(), 2);

    let w1 = arr.iter().find(|e| e["workerId"] == "w1").unwrap();
    let wins1 = w1["windows"].as_array().unwrap();
    assert_eq!(wins1.len(), 1);
    assert_eq!(wins1[0]["windowId"], "7d");
    assert_eq!(wins1[0]["totalCycles"], 2);
    assert_eq!(wins1[0]["earlyResets"], 1);
    assert_eq!(wins1[0]["scheduledResets"], 1);
    assert!((wins1[0]["medianEarlyDays"].as_f64().unwrap() - 2.0).abs() < 1e-6);
    assert!((wins1[0]["medianEarlyUsedPct"].as_f64().unwrap() - 35.0).abs() < 1e-6);

    let w2 = arr.iter().find(|e| e["workerId"] == "w2").unwrap();
    assert!(w2["windows"].as_array().unwrap().is_empty());

    // Filtered single-worker lookup.
    let single = env
        .rpc(
            "quota.resetSummary",
            json!({ "workerId": "w1", "lookbackDays": 90 }),
        )
        .unwrap();
    assert_eq!(single.as_array().unwrap().len(), 1);
    assert_eq!(single[0]["workerId"], "w1");
}

#[test]
fn quota_history_filters_7d_groups_aliases_and_detects_resets() {
    let env = TestEnv::new("history");
    env.seed_worker("w1", "ClaudeFirst");
    env.seed_worker("w2", "Antigravity");
    env.seed_worker("w3", "QuietWorker");

    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 24 * HOUR;
    let now = now_ms();
    let t0 = now - 20 * DAY;
    let dur = 7 * DAY;

    let put = |wid: &str,
               sampled_at: i64,
               win_id: &str,
               label: &str,
               pct: f64,
               resets_at: Option<i64>,
               group: Option<&str>| {
        env.state
            .db
            .put_quota_snapshot(&QuotaSnapshot {
                worker_id: wid.into(),
                sampled_at,
                source: QuotaSource::Cli,
                error: None,
                vendor_silent: None,
                windows: vec![QuotaWindow {
                    id: win_id.into(),
                    label: label.into(),
                    percent: pct,
                    resets_at,
                    group: group.map(str::to_string),
                    duration_ms: None,
                }],
            })
            .expect("put quota snapshot");
    };

    // w1: 7d early reset + scheduled reset + missing-reset drop, plus 5h window (ignored).
    let r1 = t0 + dur;
    let t_early = t0 + 2 * DAY;
    let r2 = t_early + dur;
    let t_sched = r2 + 20 * 60_000;
    let r3 = t_sched + dur;

    put("w1", t0, "weekly_all", "Claude 7d", 12.0, Some(r1), None);
    put("w1", t0 + DAY, "weekly_all", "Claude 7d", 44.0, Some(r1), None);
    put("w1", t_early, "weekly_all", "Claude 7d", 0.0, Some(r2), None);
    put("w1", t_early + 2 * DAY, "weekly_all", "Claude 7d", 68.0, Some(r2), None);
    put("w1", t_sched, "weekly_all", "Claude 7d", 0.0, Some(r3), None);
    put("w1", t_sched + DAY, "weekly_all", "Claude 7d", 50.0, None, None);
    put("w1", t_sched + 2 * DAY, "weekly_all", "Claude 7d", 5.0, None, None);
    // 5h window must be excluded.
    put("w1", t_sched + 2 * DAY + HOUR, "5h", "Claude 5h", 90.0, Some(t_sched + 2 * DAY + 5 * HOUR), None);

    // w2: Antigravity aliases `weekly` and `weekly:gemini` under the same `group: "gemini"`.
    put("w2", t0 + DAY, "weekly", "Gemini 7d", 15.0, Some(t0 + 8 * DAY), Some("gemini"));
    put("w2", t0 + 2 * DAY, "weekly:gemini", "Gemini 7d", 42.0, Some(t0 + 8 * DAY), Some("gemini"));

    let report = env
        .rpc(
            "quota.history",
            json!({ "since": now - 30 * DAY, "until": now, "maxPoints": 50 }),
        )
        .unwrap();

    let workers = report["workers"].as_array().unwrap();
    assert_eq!(workers.len(), 3);

    let w1 = workers.iter().find(|w| w["workerId"] == "w1").unwrap();
    let s1 = w1["series"].as_array().unwrap();
    assert_eq!(s1.len(), 1);
    assert_eq!(s1[0]["label"], "Claude 7d");
    assert_eq!(s1[0]["totalSamples"], 7);
    let resets = s1[0]["resets"].as_array().unwrap();
    assert_eq!(resets.len(), 3);
    assert_eq!(resets[0]["kind"], "early");
    assert_eq!(resets[1]["kind"], "scheduled");
    assert_eq!(resets[2]["kind"], "drop");

    let w2 = workers.iter().find(|w| w["workerId"] == "w2").unwrap();
    let s2 = w2["series"].as_array().unwrap();
    assert_eq!(s2.len(), 1);
    assert_eq!(s2[0]["seriesId"], "7d:gemini");
    assert_eq!(s2[0]["totalSamples"], 2);

    let w3 = workers.iter().find(|w| w["workerId"] == "w3").unwrap();
    assert!(w3["series"].as_array().unwrap().is_empty());

    // Narrow range omits older readings while keeping all active workers listed.
    let narrow = env
        .rpc("quota.history", json!({ "since": now - 6 * HOUR, "until": now }))
        .unwrap();
    let narrow_w1 = narrow["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workerId"] == "w1")
        .unwrap();
    assert!(narrow_w1["series"].as_array().unwrap().is_empty());
}

#[test]
fn select_target_via_persisted_worker_pacing_prefers_front_loaded_early_in_week() {
    use warmstart_core::quotapace::QuotaPacingMode;
    use warmstart_cost::stamp_quota_freshness;
    use warmstart_protocol::ObjectivePreset;
    use warmstart_scheduler::eligibility::{
        AdapterEligibility, AccountEligibilityInput, WorkerHealth, WorkerHealthState,
        WorkerIdentityCheck, WorkerRole,
    };
    use warmstart_scheduler::reserve::ReserveVerdict;
    use warmstart_scheduler::scheduler::{
        select_target, CandidateModelSlot, Priority, SchedulerSettings, TaskCandidate,
        WorkerCandidate,
    };
    use warmstart_scheduler::scoring::{ComplexityBand, PrepaidTermInput};

    let env = TestEnv::new("route");
    env.seed_worker("w-steady", "Steady");
    env.seed_worker("w-front", "FrontLoaded");
    env.rpc(
        "worker.update",
        json!({ "id": "w-front", "quotaPacing": { "mode": "front_loaded" } }),
    )
    .unwrap();

    let now = now_ms();
    let hour = 3_600_000_i64;
    let day = 24 * hour;
    let mk_wc = |id: &str| {
        let w = env.state.db.get_worker(id).unwrap().unwrap();
        let q = stamp_quota_freshness(
            QuotaSnapshot {
                worker_id: id.into(),
                sampled_at: now,
                source: QuotaSource::Cli,
                error: None,
                vendor_silent: None,
                windows: vec![QuotaWindow {
                    id: "7d".into(),
                    label: "7d".into(),
                    percent: 2.0,
                    resets_at: Some(now + 167 * hour),
                    group: None,
                    duration_ms: Some(7 * day),
                }],
            },
            false,
            now,
        );
        WorkerCandidate {
            account: AccountEligibilityInput {
                id: w.id.clone(),
                label: w.label.clone(),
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
                    label: "Test".into(),
                    installed: true,
                    headless_sandboxed: true,
                    selectable_effort: true,
                    capabilities: Default::default(),
                },
                unattended_authority: warmstart_scheduler::eligibility::UnattendedAuthority::FullUser,
            },
            adapter_id: w.adapter_id,
            max_concurrent: 1,
            slots_in_use: 0,
            ever_worked: true,
            quota: Some(q.clone()),
            last_known_quota: Some(q),
            quota_pacing: QuotaPacingMode::parse_json(w.quota_pacing_json.as_deref()),
            rate_limits: vec![],
            fresh_rate_limit: None,
            reserve_verdict: ReserveVerdict::Unknown,
            credits: None,
            warm_session: None,
            resumable_session: None,
            warm_sessions_by_task: Default::default(),
            resumable_sessions_by_task: Default::default(),
            inherited_model: Some("m".into()),
            model_routes: vec![],
            models: vec![CandidateModelSlot {
                model: Some("m".into()),
                effort: None,
                pool: None,
                offered: true,
                priceable: true,
                supported_efforts: None,
                estimated_usd: None,
                estimated_priced_tokens: None,
                blended_fitness: None,
                pace_factor: None,
                pace_basis: "none".into(),
                prepaid: PrepaidTermInput::default(),
            }],
        }
    };

    let task = TaskCandidate {
        id: "t1".into(),
        seq: 1,
        project_id: None,
        priority: Priority::P2,
        deadline: None,
        created_at: now,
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
    };
    let settings = SchedulerSettings {
        default_objective: ObjectivePreset::Balanced.weights(),
        spend_credits_past_limit: false,
        model_routing_active: false,
    };

    let choice = select_target(
        &task,
        &[mk_wc("w-steady"), mk_wc("w-front")],
        &settings,
        now,
    );
    assert_eq!(choice.worker_id.as_deref(), Some("w-front"));
}
